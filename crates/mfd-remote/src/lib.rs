//! The remote screen of a NEON chartplotter in a browser.
//!
//! The chartplotter runs a WebRTC screen-mirroring sender and a signalling server (TLS, :8444). The browser
//! answers the chartplotter's WebRTC offer itself; the video and the input data channels go peer to peer
//! between browser and chartplotter. This side is only what a browser cannot do: pairing with the
//! chartplotter's WiFi password, and the signalling socket, which wants an `Authorization: Bearer` header
//! and trust-all TLS. It passes the signalling messages through unchanged.
//!
//! The older NOS units and Garmin plotters have no browser-side WebRTC: for them this side plays the
//! chartplotter's part itself (see [`screen`], which drives each vendor through [`mfd_net::screen`]).
//!
//! Routes, all relative so the router can be nested:
//!   GET    /                                -> the remote screen page (`?plotter=<serial>`)
//!   GET    /api/plotters                    -> [{ serial, model, brand, osVersion, name, address, online, hasPassword }]
//!   POST   /api/plotters/{serial}/password  -> { password }: pairs with it, and keeps it when it works
//!   DELETE /api/plotters/{serial}/password  -> forgets it
//!   GET    /api/plotters/{serial}/export.gpx -> its waypoints and routes (and a NOS unit's tracks), as GPX
//!   GET    /api/plotters/{serial}/backup/{WaypointsRoutesTracks.usr|Settings.set} -> a NOS unit's own backups
//!   GET    /api/plotters/{serial}/screenshot.h264 -> about a second of its screen, as H.264 (see [`screen::key_frame`])
//!   GET    /api/plotters/{serial}/screenshot.png  -> its last picture as PNG, when ffmpeg is installed
//!   POST   /api/plotters/{serial}/tap?x=&y=[&long=true] -> one tap on its screen, at fractions (0 to 1) of its width and height
//!   GET    /signal?plotter=<serial>&key=<n> -> WebSocket to the chartplotter's /ws/receiver/<n>
//!   GET    /signal/furuno?plotter=<serial>  -> WebSocket to a Furuno unit's remote (see [`furuno`])
//!
//! A Furuno TimeZero unit shares no screen: its page (`furuno.html`) is a remote control instead.

mod crypto;
mod furuno;
mod gpx;
mod h264;
mod screen;
mod usr;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use mfd_net::api::{self, PairError};
use mfd_net::credentials::Credentials;
use mfd_net::discovery::{Discovery, Plotter, PlotterView};
use mfd_net::ws::{self as upstream, ConnectError};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message as UpMessage;

/// Close codes the page acts on.
pub mod close {
    /// The chartplotter's password is not known, or no longer works: ask for it.
    pub const PASSWORD: u16 = 4001;
    /// Pairing failed for another reason.
    pub const PAIRING: u16 = 4002;
    /// The chartplotter closed the session at the page's `receiver-online`, without a word: it will not
    /// share its screen (a Zeus S on 2.5.208). Retrying does not help, so the page stops.
    pub const REFUSED: u16 = 4003;
    /// No such chartplotter, or it does not answer.
    pub const UNKNOWN: u16 = 4004;
    pub const UPSTREAM: u16 = 1011;
}

/// A chartplotter's screen mirroring breaks, until the chartplotter is restarted, when a new receiver
/// comes online the moment the last one left, as a page reload does: so a new session to a chartplotter
/// waits until this long after the last one closed.
const SETTLE: Duration = Duration::from_secs(2);

#[derive(RustEmbed)]
#[folder = "web/"]
struct Assets;

#[derive(Clone)]
pub struct Remote {
    discovery: Discovery,
    credentials: Credentials,
    /// Access tokens by serial: they stay valid for a long time, so pair once and reuse.
    tokens: Arc<Mutex<HashMap<String, String>>>,
    /// When the last signalling session to each chartplotter (by serial) closed: see [`SETTLE`].
    closed_at: Arc<Mutex<HashMap<String, Instant>>>,
    identity: Arc<(String, String)>,
    /// NOS units' screens
    feeds: screen::Feeds,
    /// What NOS units know this program by
    nos_mac: [u8; 6],
}

impl Remote {
    /// `email` and `device_name` go into the pairing request; the chartplotter lists them as the paired app.
    pub fn new(
        discovery: Discovery,
        credentials: Credentials,
        email: &str,
        device_name: &str,
    ) -> Self {
        Remote {
            discovery,
            credentials,
            tokens: Default::default(),
            closed_at: Default::default(),
            identity: Arc::new((email.to_string(), device_name.to_string())),
            feeds: Default::default(),
            nos_mac: screen::client_mac(&format!("{device_name}@{}", hostname())),
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/api/plotters", get(plotters))
            .route(
                "/api/plotters/{serial}/password",
                post(set_password).delete(forget_password),
            )
            .route("/api/plotters/{serial}/export.gpx", get(export_gpx))
            .route("/api/plotters/{serial}/backup/{file}", get(nos_backup))
            .route(
                "/api/plotters/{serial}/screenshot.h264",
                get(screenshot_h264),
            )
            .route("/api/plotters/{serial}/screenshot.png", get(screenshot_png))
            .route("/api/plotters/{serial}/tap", post(tap))
            .route("/signal", get(signal))
            .route("/signal/furuno", get(signal_furuno))
            .fallback(get(asset))
            .with_state(self.clone())
    }

    pub fn discovery(&self) -> &Discovery {
        &self.discovery
    }

    /// Whether the chartplotter's screen can be opened without asking for a password: a NOS unit needs none,
    /// nor does a Furuno unit's remote.
    pub fn has_password(&self, serial: &str) -> bool {
        self.discovery
            .get(serial)
            .is_some_and(|p| p.screen.is_some() || p.furuno.is_some())
            || self.credentials.password(serial).is_some()
    }

    fn cached_token(&self, serial: &str) -> Option<String> {
        self.tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(serial)
            .cloned()
    }

    fn set_token(&self, serial: &str, token: Option<String>) {
        let mut g = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        match token {
            Some(t) => g.insert(serial.to_string(), t),
            None => g.remove(serial),
        };
    }

    async fn pair(&self, p: &Plotter, password: &str) -> Result<String, PairError> {
        let who = api::Identity {
            email: &self.identity.0,
            device_name: &self.identity.1,
        };
        let token = api::pair(p.addr, password, &who).await?;
        log::info!("paired with {} ({})", p.model, p.serial);
        self.set_token(&p.serial, Some(token.clone()));
        Ok(token)
    }

    /// All waypoints and routes of a chartplotter (read only), pairing first when needed.
    async fn waypoints_and_routes(
        &self,
        serial: &str,
    ) -> Result<(Plotter, Vec<serde_json::Value>, Vec<serde_json::Value>), (StatusCode, String)>
    {
        use api::{SyncError, SyncKind};
        let Some(p) = self.discovery.get(serial).filter(|p| p.online()) else {
            return Err((
                StatusCode::NOT_FOUND,
                format!("chartplotter {serial} not found"),
            ));
        };
        let Some(password) = self.credentials.password(serial) else {
            return Err((
                StatusCode::FORBIDDEN,
                "no password for this chartplotter yet".into(),
            ));
        };
        let mut fresh = false;
        loop {
            let token = match self.cached_token(serial) {
                Some(t) if !fresh => t,
                _ => {
                    fresh = true;
                    self.pair(&p, &password)
                        .await
                        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?
                }
            };
            let read = async {
                let w = api::sync_read(p.addr, &token, SyncKind::Waypoints).await?;
                let r = api::sync_read(p.addr, &token, SyncKind::Routes).await?;
                Ok::<_, SyncError>((w, r))
            };
            match read.await {
                Ok((w, r)) => return Ok((p, w, r)),
                Err(SyncError::Unauthorized) if !fresh => {
                    self.set_token(serial, None);
                    fresh = true;
                }
                Err(e) => return Err((StatusCode::BAD_GATEWAY, e.to_string())),
            }
        }
    }

    /// The chartplotter's signalling socket for receiver `key`, pairing first when needed.
    async fn open_upstream(
        &self,
        serial: &str,
        key: u64,
    ) -> Result<upstream::Receiver, (u16, String)> {
        let Some(p) = self.discovery.get(serial).filter(|p| p.online()) else {
            return Err((close::UNKNOWN, format!("chartplotter {serial} not found")));
        };
        let Some(password) = self.credentials.password(serial) else {
            return Err((close::PASSWORD, "password needed".into()));
        };
        let mut fresh = false;
        loop {
            let token = match self.cached_token(serial) {
                Some(t) if !fresh => t,
                _ => {
                    fresh = true;
                    match self.pair(&p, &password).await {
                        Ok(t) => t,
                        Err(PairError::WrongPassword) => {
                            return Err((close::PASSWORD, "the password no longer works".into()))
                        }
                        Err(PairError::Other(e)) => return Err((close::PAIRING, e)),
                    }
                }
            };
            match upstream::connect_receiver(p.addr, key, &token).await {
                Ok(u) => return Ok(u),
                // an old token: pair again, once
                Err(ConnectError::Unauthorized) if !fresh => {
                    log::info!("token for {serial} refused, pairing again");
                    self.set_token(serial, None);
                    fresh = true;
                }
                Err(e) => return Err((close::UPSTREAM, e.to_string())),
            }
        }
    }

    /// Waits until [`SETTLE`] after the last session to this chartplotter closed.
    async fn settle(&self, serial: &str) {
        let since = self
            .closed_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(serial)
            .map(|t| t.elapsed());
        if let Some(wait) = since.and_then(|e| SETTLE.checked_sub(e)) {
            log::debug!(
                "signalling for {serial}: waiting {wait:?} for the last session to be released"
            );
            tokio::time::sleep(wait).await;
        }
    }

    async fn bridge(self, browser: WebSocket, serial: String, key: u64) {
        if let Some(p) = self.discovery.get(&serial).filter(|p| p.screen.is_some()) {
            if p.online() {
                let name = self.identity.1.clone();
                return screen::serve(self.feeds.clone(), browser, p, key, self.nos_mac, name)
                    .await;
            }
        }
        self.settle(&serial).await;
        let (mut to_browser, mut from_browser) = browser.split();
        let up = match self.open_upstream(&serial, key).await {
            Ok(u) => u,
            Err((code, reason)) => {
                log::info!("signalling for {serial}: {reason}");
                let _ = to_browser.send(close_message(code, &reason)).await;
                return;
            }
        };
        log::info!("signalling for {serial} open (receiver {key})");
        let (mut to_plotter, mut from_plotter) = up.split();
        // whether the chartplotter said anything, and whether the page asked it for its screen
        let (mut heard, mut asked) = (false, false);
        loop {
            tokio::select! {
                m = from_plotter.next() => match m {
                    Some(Ok(UpMessage::Text(t))) => {
                        heard = true;
                        log::debug!("signalling for {serial}: from the chartplotter: {}", brief(t.as_str()));
                        if to_browser.send(Message::Text(t.as_str().into())).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(UpMessage::Binary(b))) => {
                        if to_browser.send(Message::Binary(b)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(UpMessage::Close(f))) => {
                        let (code, reason) = f
                            .map(|f| (u16::from(f.code), f.reason.to_string()))
                            .unwrap_or((1000, String::new()));
                        log::info!("signalling for {serial}: closed by the chartplotter ({code} {reason})");
                        let m = if asked && !heard && code == 1000 {
                            log::info!("signalling for {serial}: the chartplotter refuses to share its screen");
                            close_message(close::REFUSED, "the chartplotter refuses to share its screen")
                        } else {
                            close_message(if sendable(code) { code } else { close::UPSTREAM }, &reason)
                        };
                        let _ = to_browser.send(m).await;
                        break;
                    }
                    Some(Ok(_)) => {} // ping, pong: tungstenite answers them
                    Some(Err(e)) => {
                        log::info!("signalling for {serial}: {e}");
                        let _ = to_browser.send(close_message(close::UPSTREAM, &e.to_string())).await;
                        break;
                    }
                    None => {
                        let _ = to_browser.send(close_message(close::UPSTREAM, "chartplotter went away")).await;
                        break;
                    }
                },
                m = from_browser.next() => match m {
                    Some(Ok(Message::Text(t))) => {
                        log::debug!("signalling for {serial}: from the page: {}", brief(t.as_str()));
                        asked |= t.as_str().contains("\"receiver-online\"");
                        if to_plotter.send(UpMessage::Text(t.as_str().into())).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(b))) => {
                        if to_plotter.send(UpMessage::Binary(b)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
            }
        }
        let _ = to_plotter.send(UpMessage::Close(None)).await;
        self.closed_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(serial.clone(), Instant::now());
        log::info!("signalling for {serial} closed");
    }
}

/// This machine's name, for what a NOS unit knows this program by.
/// A signalling message for the log: SDP and candidates run long.
fn brief(t: &str) -> &str {
    match t.char_indices().nth(300) {
        Some((i, _)) => &t[..i],
        None => t,
    }
}

fn hostname() -> String {
    ["/proc/sys/kernel/hostname", "/etc/hostname"]
        .iter()
        .find_map(|f| std::fs::read_to_string(f).ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Close codes a server may send.
fn sendable(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1011 | 3000..=4999)
}

fn close_message(code: u16, reason: &str) -> Message {
    // a close frame's reason is at most 123 bytes
    let mut end = reason.len().min(123);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    Message::Close(Some(CloseFrame {
        code,
        reason: reason[..end].into(),
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlotterJson {
    #[serde(flatten)]
    view: PlotterView,
    has_password: bool,
}

async fn plotters(State(r): State<Remote>) -> Json<Vec<PlotterJson>> {
    Json(
        r.discovery
            .list()
            .iter()
            .map(|p| PlotterJson {
                view: p.into(),
                has_password: r.has_password(&p.serial),
            })
            .collect(),
    )
}

fn fail(status: StatusCode, error: impl Into<String>) -> Response {
    (status, Json(json!({ "ok": false, "error": error.into() }))).into_response()
}

#[derive(Deserialize)]
struct PasswordBody {
    password: String,
}

async fn set_password(
    State(r): State<Remote>,
    Path(serial): Path<String>,
    Json(body): Json<PasswordBody>,
) -> Response {
    let Some(p) = r.discovery.get(&serial) else {
        return fail(
            StatusCode::NOT_FOUND,
            format!("chartplotter {serial} not found"),
        );
    };
    if body.password.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "no password");
    }
    match r.pair(&p, &body.password).await {
        Ok(_) => {}
        Err(PairError::WrongPassword) => return fail(StatusCode::UNAUTHORIZED, "wrong password"),
        Err(PairError::Other(e)) => return fail(StatusCode::BAD_GATEWAY, e),
    }
    if let Err(e) = r.credentials.set_password(&serial, &body.password) {
        log::error!("cannot store the password: {e}");
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("paired, but cannot store the password: {e}"),
        );
    }
    log::info!("password for {} ({serial}) stored", p.model);
    Json(json!({ "ok": true })).into_response()
}

async fn forget_password(State(r): State<Remote>, Path(serial): Path<String>) -> Response {
    r.set_token(&serial, None);
    match r.credentials.forget(&serial) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn export_gpx(State(r): State<Remote>, Path(serial): Path<String>) -> Response {
    // a Garmin unit: pull its waypoints and routes off the user-data bus (no HTTP endpoint, no tracks)
    if let Some(p) = r
        .discovery
        .get(&serial)
        .filter(|p| matches!(&p.screen, Some(mfd_net::screen::Screen::Garmin(_))))
    {
        return match mfd_net::garmin_userdata::fetch(p.addr.ip()).await {
            Ok((waypoints, routes)) => gpx_response(&p, &waypoints, &routes, &[], &serial),
            Err(e) => fail(StatusCode::BAD_GATEWAY, e.to_string()),
        };
    }
    let (p, waypoints, routes, tracks) = match r
        .discovery
        .get(&serial)
        .filter(|p| matches!(&p.screen, Some(mfd_net::screen::Screen::Navico(_))))
    {
        // a NOS unit: its own backup, read
        Some(p) => {
            let d = match mfd_net::nos::fetch(p.addr.ip(), mfd_net::nos::WAYPOINTS).await {
                Ok(d) => d,
                Err(e) => return fail(StatusCode::BAD_GATEWAY, e.to_string()),
            };
            match usr::parse(&d) {
                Ok(u) => (p, u.waypoints, u.routes, u.tracks),
                Err(e) => {
                    log::info!("the waypoints of {serial}: {e}");
                    return fail(
                        StatusCode::BAD_GATEWAY,
                        format!("the chartplotter's file: {e}"),
                    );
                }
            }
        }
        None => match r.waypoints_and_routes(&serial).await {
            Ok((p, w, rt)) => (p, w, rt, Vec::new()),
            Err((status, e)) => return fail(status, e),
        },
    };
    gpx_response(&p, &waypoints, &routes, &tracks, &serial)
}

/// How long a screenshot waits for a whole picture: a unit sends one about once a second, or, while another
/// app watches, only when its stream is restarted.
const SCREENSHOT_WAIT: Duration = Duration::from_secs(15);

/// A plotter's screen as H.264 that decodes on its own, its last picture the screenshot; or the status and
/// error to give instead.
async fn screenshot(r: &Remote, serial: &str) -> Result<Vec<u8>, (StatusCode, String)> {
    let Some(p) = r.discovery.get(serial) else {
        return Err((StatusCode::NOT_FOUND, "no such chartplotter".into()));
    };
    if p.screen.is_none() {
        // a NEON unit's screen goes from the chartplotter to the browser, past this program
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            "no screenshot of this chartplotter: its screen goes straight to the browser".into(),
        ));
    }
    screen::key_frame(&r.feeds, &p, SCREENSHOT_WAIT)
        .await
        .map_err(|why| (StatusCode::GATEWAY_TIMEOUT, why.into()))
}

#[derive(Deserialize)]
struct TapQuery {
    x: f64,
    y: f64,
    #[serde(default)]
    long: bool,
}

async fn tap(
    State(r): State<Remote>,
    Path(serial): Path<String>,
    Query(q): Query<TapQuery>,
) -> Response {
    let Some(p) = r.discovery.get(&serial) else {
        return fail(StatusCode::NOT_FOUND, "no such chartplotter");
    };
    if !(0.0..=1.0).contains(&q.x) || !(0.0..=1.0).contains(&q.y) {
        return fail(
            StatusCode::BAD_REQUEST,
            "x and y are fractions of the screen, 0 to 1",
        );
    }
    let name = r.identity.1.clone();
    // a task of its own: a client that hangs up drops this handler, which must not leave the finger down
    let mac = r.nos_mac;
    let tap = tokio::spawn(async move { screen::tap(&p, mac, name, q.x, q.y, q.long).await });
    match tap.await {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err((status, e))) => fail(status, e),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn screenshot_h264(State(r): State<Remote>, Path(serial): Path<String>) -> Response {
    match screenshot(&r, &serial).await {
        Ok(d) => ([(header::CONTENT_TYPE, "video/h264")], d).into_response(),
        Err((status, e)) => fail(status, e),
    }
}

/// ffmpeg processes decoding screenshots at once, across all requests: each takes a core for a moment,
/// and a small computer (a Raspberry Pi) has few.
static PNG_DECODERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

async fn screenshot_png(State(r): State<Remote>, Path(serial): Path<String>) -> Response {
    let d = match screenshot(&r, &serial).await {
        Ok(d) => d,
        Err((status, e)) => return fail(status, e),
    };
    let Ok(Ok(_decoder)) =
        tokio::time::timeout(Duration::from_secs(10), PNG_DECODERS.acquire()).await
    else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many screenshots at once: try again",
        );
    };
    match to_png(&d).await {
        Ok(png) => ([(header::CONTENT_TYPE, "image/png")], png).into_response(),
        Err((status, e)) => {
            log::info!("screenshot of {serial}: {e}");
            fail(status, e)
        }
    }
}

/// An H.264 picture as PNG, by ffmpeg: there is no H.264 decoder in this program. The error comes with
/// the status to answer: 501 only when there is no ffmpeg.
async fn to_png(h264: &[u8]) -> Result<Vec<u8>, (StatusCode, String)> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let failed = |e: String| (StatusCode::INTERNAL_SERVER_ERROR, e);
    let mut child = tokio::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-f", "h264", "-i", "pipe:0"])
        // the last picture: the stream may start with a black one (see screen::key_frame)
        .args(["-vf", "reverse", "-frames:v", "1", "-f", "image2pipe", "-c:v", "png", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                (
                    StatusCode::NOT_IMPLEMENTED,
                    "a PNG screenshot needs ffmpeg on the computer running mfd-bosun; screenshot.h264 works without it".into(),
                )
            } else {
                failed(format!("ffmpeg does not start: {e}"))
            }
        })?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| failed("ffmpeg: no stdin".into()))?;
    let input = h264.to_vec();
    // written while the output is read, so that neither side waits for the other
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
    });
    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .map_err(|_| failed("ffmpeg took too long".into()))?
        .map_err(|e| failed(format!("ffmpeg: {e}")))?;
    let _ = writer.await;
    if !out.status.success() || out.stdout.is_empty() {
        return Err(failed(format!(
            "ffmpeg could not decode the picture: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

/// A GPX download from a plotter's waypoints, routes and tracks (deleted items are dropped by [`gpx::gpx`]).
fn gpx_response(
    p: &mfd_net::discovery::Plotter,
    waypoints: &[serde_json::Value],
    routes: &[serde_json::Value],
    tracks: &[gpx::Track],
    serial: &str,
) -> Response {
    let live = |v: &[serde_json::Value]| {
        v.iter()
            .filter(|x| x.get("deleted_at").and_then(|d| d.as_i64()).unwrap_or(0) <= 0)
            .count()
    };
    log::info!(
        "GPX of {} ({serial}): {} waypoints, {} routes, {} tracks",
        p.model,
        live(waypoints),
        live(routes),
        tracks.len()
    );
    let name = p.name.clone().unwrap_or_else(|| p.model.clone());
    (
        [
            (header::CONTENT_TYPE, "application/gpx+xml".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}.gpx\"", file_name(&name)),
            ),
        ],
        gpx::gpx(&format!("mfd-bosun ({name})"), waypoints, routes, tracks),
    )
        .into_response()
}

/// A NOS unit's own backups, as its vendor's app makes them: `WaypointsRoutesTracks.usr` or `Settings.set`.
async fn nos_backup(
    State(r): State<Remote>,
    Path((serial, file)): Path<(String, String)>,
) -> Response {
    let path = match file.as_str() {
        "WaypointsRoutesTracks.usr" => mfd_net::nos::WAYPOINTS,
        "Settings.set" => mfd_net::nos::SETTINGS,
        _ => return fail(StatusCode::NOT_FOUND, "no such backup"),
    };
    let Some(p) = r
        .discovery
        .get(&serial)
        .filter(|p| matches!(&p.screen, Some(mfd_net::screen::Screen::Navico(_))))
    else {
        return fail(StatusCode::NOT_FOUND, format!("no NOS unit {serial}"));
    };
    match mfd_net::nos::fetch(p.addr.ip(), path).await {
        Ok(d) => {
            let name = p.name.clone().unwrap_or_else(|| p.model.clone());
            log::info!("{file} of {} ({serial}): {} bytes", p.model, d.len());
            (
                [
                    (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{}-{file}\"", file_name(&name)),
                    ),
                ],
                d,
            )
                .into_response()
        }
        Err(e) => fail(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

/// A chartplotter's name as part of a file name.
fn file_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[derive(Deserialize)]
struct SignalQuery {
    plotter: String,
    key: u64,
}

async fn signal(
    ws: WebSocketUpgrade,
    Query(q): Query<SignalQuery>,
    State(r): State<Remote>,
) -> Response {
    ws.on_upgrade(move |socket| r.bridge(socket, q.plotter, q.key))
}

#[derive(Deserialize)]
struct FurunoQuery {
    plotter: String,
}

async fn signal_furuno(
    ws: WebSocketUpgrade,
    Query(q): Query<FurunoQuery>,
    State(r): State<Remote>,
) -> Response {
    ws.on_upgrade(move |socket| furuno::serve(r.discovery, socket, q.plotter))
}

async fn asset(uri: Uri) -> Response {
    let path = match uri.path().trim_start_matches('/') {
        "" => "index.html",
        p => p,
    };
    serve_embedded::<Assets>(path)
}

/// A file of an embedded folder, with its content type. Pages are never cached, so an update shows at once.
pub fn serve_embedded<A: RustEmbed>(path: &str) -> Response {
    let Some(f) = A::get(path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    (
        [
            (header::CONTENT_TYPE, content_type(path)),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        f.data,
    )
        .into_response()
}

pub fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}
