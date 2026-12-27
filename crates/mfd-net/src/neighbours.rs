//! Finding NOS units that do not announce themselves. A Vulcan 12 answers mDNS on Ethernet only: with
//! WiFi alone it sends no announcement and answers no query, while its remote-control port (6633) works
//! there; a Zeus3S on WiFi was seen to do the same. So the ARP table is searched for the makers of their
//! network chips, and only those addresses are tried on that port.
//!
//! The table only has the addresses this computer talked to, and ARP cannot ask who is there, only who has
//! one address. So first a small UDP packet goes to every address of the network, for which the system asks
//! that; this needs no privilege. The makers do not tell a NOS unit apart (Texas Instruments chips are in
//! much else): the session on 6633 does.

use crate::netif::Iface;
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

/// The largest network that is searched: a /24, as boats have.
const MAX_HOSTS: u32 = 254;
/// Between two packets: a whole /24 takes some 5 seconds.
const PACE: Duration = Duration::from_millis(20);
/// For the last answers: a system asks three times, a second apart.
const SETTLE: Duration = Duration::from_secs(3);
/// Discard (RFC 863): nothing is to come of the packet itself.
const DISCARD: u16 = 9;

/// A network to search: our address there, and all others.
pub type Network = (Ipv4Addr, Vec<Ipv4Addr>);

/// The addresses in the ARP table that are on one of these networks, and whose maker is one of a NOS unit's.
pub async fn candidates(nets: &[Network]) -> BTreeSet<Ipv4Addr> {
    let table = tokio::task::spawn_blocking(table).await;
    match table {
        Ok(Ok(t)) => parse(&t)
            .into_iter()
            .filter(|(ip, mac)| may_be_nos(mac) && nets.iter().any(|(_, hosts)| hosts.contains(ip)))
            .map(|(ip, _)| ip)
            .collect(),
        Ok(Err(e)) => {
            log::debug!("ARP table: {e}");
            BTreeSet::new()
        }
        Err(_) => BTreeSet::new(),
    }
}

/// Has the system ask for every address of these networks, to fill its ARP table.
pub async fn ask_all(nets: &[Network]) {
    for (own, hosts) in nets {
        let s = match tokio::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(*own), 0)).await {
            Ok(s) => s,
            Err(e) => {
                log::debug!("asking for the addresses around {own}: {e}");
                continue;
            }
        };
        log::debug!("asking for {} addresses around {own}", hosts.len());
        for ip in hosts {
            // an address that nobody has may give an error for the packet before
            let _ = s.send_to(&[0], (*ip, DISCARD)).await;
            tokio::time::sleep(PACE).await;
        }
    }
    tokio::time::sleep(SETTLE).await;
}

/// The networks to search, of those this computer is on: private ones of at most [`MAX_HOSTS`].
pub fn networks(ifaces: &[Iface]) -> Vec<Network> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (own, mask) in ifaces
        .iter()
        .filter(|i| !i.is_virtual())
        .flat_map(|i| i.addrs.iter().copied())
    {
        let (a, m) = (u32::from(own), u32::from(mask));
        // 169.254/16 is not private by this, and too large
        let last = !m;
        if !own.is_private() || last < 3 || last - 1 > MAX_HOSTS || !seen.insert((a & m, m)) {
            continue;
        }
        let hosts = (1..last)
            .map(|h| Ipv4Addr::from((a & m) | h))
            .filter(|ip| *ip != own)
            .collect();
        out.push((own, hosts));
    }
    out
}

#[cfg(target_os = "linux")]
fn table() -> std::io::Result<String> {
    std::fs::read_to_string("/proc/net/arp")
}

#[cfg(not(target_os = "linux"))]
fn table() -> std::io::Result<String> {
    // -n: no names, which would take a DNS query each
    let (cmd, arg) = if cfg!(windows) {
        ("arp", "-a")
    } else {
        ("/usr/sbin/arp", "-an")
    };
    let out = std::process::Command::new(cmd).arg(arg).output()?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The lines of an ARP table that have an IPv4 and a MAC address, whatever is around them: Linux's
/// /proc/net/arp, and what `arp` prints on macOS (which leaves out leading zeros) and on Windows (which
/// has dashes, and text in the user's language).
fn parse(table: &str) -> Vec<(Ipv4Addr, [u8; 6])> {
    table
        .lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace().map(|w| w.trim_matches(['(', ')']));
            let ip = words.find_map(|w| w.parse().ok())?;
            Some((ip, words.find_map(parse_mac)?))
        })
        .collect()
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let v: Option<Vec<u8>> = s
        .split([':', '-'])
        .map(|h| u8::from_str_radix(h, 16).ok())
        .collect();
    v?.try_into().ok()
}

fn may_be_nos(mac: &[u8; 6]) -> bool {
    let oui = u32::from_be_bytes([0, mac[0], mac[1], mac[2]]);
    oui == NAVICO || TEXAS_INSTRUMENTS.binary_search(&oui).is_ok()
}

/// Navico Auckland: Ethernet.
const NAVICO: u32 = 0x000E91;

/// Texas Instruments: the WiFi of a Vulcan 12 (C8FD19) and a Zeus3S (F82E0C). All its ranges, of the IEEE's
/// list of December 2026, in order.
#[rustfmt::skip]
const TEXAS_INSTRUMENTS: &[u32] = &[
    0x001237, 0x00124B, 0x0012D1, 0x0012D2, 0x001783, 0x0017E3, 0x0017E4, 0x0017E5, 0x0017E6, 0x0017E7,
    0x0017E8, 0x0017E9, 0x0017EA, 0x0017EB, 0x0017EC, 0x00182F, 0x001830, 0x001831, 0x001832, 0x001833,
    0x001834, 0x001AB6, 0x0021BA, 0x0022A5, 0x0023D4, 0x0024BA, 0x0035FF, 0x0081F9, 0x00AAFD, 0x042322,
    0x0425E8, 0x044707, 0x0479B7, 0x04A316, 0x04E451, 0x04EE03, 0x080028, 0x0804B4, 0x08D593, 0x0C0ADF,
    0x0C1C57, 0x0C4BEE, 0x0C61CF, 0x0CAE7D, 0x0CB2B7, 0x0CEC80, 0x0CFEE5, 0x10082C, 0x102EAF, 0x10CABF,
    0x10CEA9, 0x10DBA2, 0x1442FC, 0x147F0F, 0x149CEF, 0x14BBCC, 0x1804ED, 0x1814F4, 0x182C65, 0x184516,
    0x1862E4, 0x1893D7, 0x1C4593, 0x1C6349, 0x1CBA8C, 0x1CDF52, 0x1CE2CC, 0x200B16, 0x209148, 0x20C38F,
    0x20CD39, 0x20D778, 0x247189, 0x247625, 0x247D4D, 0x249F89, 0x283C90, 0x289E1E, 0x28B5E8, 0x28EC9A,
    0x2C6B7D, 0x2CA774, 0x2CAB33, 0x2CD3AD, 0x3030D0, 0x304511, 0x30AF7E, 0x30E283, 0x3403DE, 0x3408E1,
    0x34105D, 0x3414B5, 0x341513, 0x342AF1, 0x3468B5, 0x3484E4, 0x34B1F7, 0x34C459, 0x380B3C, 0x384E56,
    0x3881D7, 0x38AB41, 0x38D269, 0x38E2C4, 0x3C2DB7, 0x3C7DB1, 0x3CA308, 0x3CE002, 0x3CE064, 0x3CE4B0,
    0x4006A0, 0x402E71, 0x405FC2, 0x407912, 0x40984E, 0x40BD32, 0x40F3B0, 0x443E8A, 0x446B1F, 0x448346,
    0x4488BE, 0x44C15C, 0x44EAD8, 0x44EE14, 0x48701E, 0x48849D, 0x48A3BD, 0x4C2498, 0x4C3FD3, 0x4CDA38,
    0x50338B, 0x5051A9, 0x505663, 0x506583, 0x507224, 0x508CB1, 0x509893, 0x50EEB5, 0x50F14A, 0x544538,
    0x544A16, 0x546C0E, 0x547DCD, 0x54FEEB, 0x582B0A, 0x587A62, 0x5893D8, 0x58A15F, 0x58D15A, 0x5C313E,
    0x5C6B32, 0x5CA2A2, 0x5CF821, 0x602602, 0x6046D4, 0x606405, 0x607771, 0x609866, 0x60B6E1, 0x60E85B,
    0x641C10, 0x6433DB, 0x64694E, 0x647060, 0x647BD4, 0x648CBB, 0x649B8F, 0x649C8E, 0x649EF1, 0x64CFD9,
    0x6823B0, 0x684406, 0x684749, 0x685E1C, 0x689E19, 0x68C90B, 0x68E74A, 0x6C1AEA, 0x6C302A, 0x6C79B8,
    0x6CB2FD, 0x6CC374, 0x6CECEB, 0x7086C1, 0x70B950, 0x70E56E, 0x70FF76, 0x7402E1, 0x742981, 0x7446B3,
    0x746A84, 0x74A58C, 0x74B839, 0x74D285, 0x74D6EA, 0x74DAEA, 0x74E182, 0x780473, 0x787871, 0x78A504,
    0x78C5E5, 0x78CD55, 0x78DB2F, 0x78DEE4, 0x7C010A, 0x7C3866, 0x7C669D, 0x7C72E7, 0x7C8EE4, 0x7CE269,
    0x7CEC79, 0x8030DC, 0x806FB0, 0x8099CF, 0x80C41B, 0x80F5B5, 0x847293, 0x847E40, 0x8498A7, 0x84BB26,
    0x84C692, 0x84DD20, 0x84EB18, 0x8801F9, 0x880CE0, 0x883314, 0x883F4A, 0x884AEA, 0x88546B, 0x88C255,
    0x88CFCD, 0x8C0879, 0x8C8B83, 0x8CD066, 0x9006F2, 0x904846, 0x9059AF, 0x907065, 0x907BC6, 0x909A77,
    0x90CEB8, 0x90D7EB, 0x90E202, 0x942AD6, 0x945044, 0x948854, 0x94A9A8, 0x94E36D, 0x98038A, 0x98072D,
    0x985945, 0x985DAD, 0x987BF3, 0x9884E3, 0x988924, 0x98F07B, 0x98F487, 0x9C1D58, 0xA06C65, 0xA0D91A,
    0xA0E6F8, 0xA0F6FD, 0xA406E9, 0xA434F1, 0xA45C25, 0xA4B0F5, 0xA4C34E, 0xA4D578, 0xA4DA32, 0xA81087,
    0xA81B6A, 0xA861EC, 0xA863F2, 0xA8E2C1, 0xA8E77D, 0xAC1F0F, 0xAC4D16, 0xAC9A3F, 0xACA899, 0xB010A0,
    0xB07E11, 0xB09122, 0xB0B113, 0xB0B448, 0xB0D278, 0xB0D5CC, 0xB4107B, 0xB452A9, 0xB4994C, 0xB4AC9D,
    0xB4BC7C, 0xB4EED4, 0xB82227, 0xB83DF6, 0xB8804F, 0xB894D9, 0xB8DA5E, 0xB8FFFE, 0xBC0DA5, 0xBC192F,
    0xBC6A29, 0xC04A0E, 0xC06380, 0xC0D60A, 0xC0E422, 0xC44E5D, 0xC45746, 0xC4619A, 0xC464E3, 0xC4BE84,
    0xC4D36A, 0xC4EDBA, 0xC4F312, 0xC83E99, 0xC8A030, 0xC8C83F, 0xC8DF84, 0xC8FD19, 0xCC037B, 0xCC3331,
    0xCC45A5, 0xCC78AB, 0xCC8CE3, 0xCCB54C, 0xCCDAB5, 0xD003EB, 0xD00790, 0xD02EAB, 0xD03761, 0xD03972,
    0xD05FB8, 0xD08CB5, 0xD0B5C2, 0xD0FF50, 0xD4060F, 0xD43639, 0xD494A1, 0xD4E95E, 0xD4F513, 0xD81BF4,
    0xD81D13, 0xD852FA, 0xD8543A, 0xD8714D, 0xD8952F, 0xD8A98B, 0xD8B673, 0xD8DDFD, 0xD8F02F, 0xDC1B48,
    0xDCBE04, 0xDCDEE3, 0xDCF31C, 0xE06234, 0xE07DEA, 0xE0928F, 0xE095B3, 0xE0C79D, 0xE0D7BA, 0xE0DEF2,
    0xE0E5CF, 0xE0FFF1, 0xE415F6, 0xE4521E, 0xE45D39, 0xE4E112, 0xE4FA5B, 0xE8EB11, 0xEC09C9, 0xEC1127,
    0xEC24B8, 0xEC9A34, 0xECBFD0, 0xF010A5, 0xF045DA, 0xF05ECD, 0xF0B163, 0xF0B5D1, 0xF0C77F, 0xF0F8F2,
    0xF4063C, 0xF45EAB, 0xF46077, 0xF4844C, 0xF4B85E, 0xF4B898, 0xF4E11E, 0xF4FC32, 0xF82E0C, 0xF83002,
    0xF83331, 0xF8369B, 0xF85548, 0xF88A5E, 0xF8916F, 0xF8FB90, 0xFC0F4B, 0xFC45C3, 0xFC6947, 0xFCA89B,
    0xFCDEC5,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_arp_table_of_each_system() {
        let vulcan = (
            Ipv4Addr::new(192, 168, 99, 40),
            [0x00, 0x0e, 0x91, 0xff, 0xb2, 0x0f],
        );
        let linux = "IP address       HW type     Flags       HW address            Mask     Device\n\
                     192.168.99.40    0x1         0x2         00:0e:91:ff:b2:0f     *        eth0\n";
        let macos = "? (192.168.99.40) at 0:e:91:ff:b2:f on en0 ifscope [ethernet]\n\
                     ? (192.168.99.41) at (incomplete) on en0 ifscope [ethernet]\n";
        let windows = "\r\nInterface: 192.168.99.5 --- 0x6\r\n  Internet Address      Physical Address      Type\r\n\
                       \x20 192.168.99.40         00-0e-91-ff-b2-0f     dynamic\r\n";
        for t in [linux, macos, windows] {
            assert_eq!(parse(t), vec![vulcan], "{t}");
        }
    }

    #[test]
    fn only_the_makers_of_nos_units() {
        assert!(TEXAS_INSTRUMENTS.is_sorted());
        assert!(may_be_nos(&[0x00, 0x0e, 0x91, 1, 2, 3])); // Ethernet
        assert!(may_be_nos(&[0xc8, 0xfd, 0x19, 1, 2, 3])); // a Vulcan 12's WiFi
        assert!(may_be_nos(&[0xf8, 0x2e, 0x0c, 1, 2, 3])); // a Zeus3S's WiFi
        assert!(!may_be_nos(&[0xa0, 0x85, 0xe3, 1, 2, 3])); // Espressif
        assert!(!may_be_nos(&[0; 6])); // nobody answered
        assert!(!may_be_nos(&[0xff; 6]));
    }

    #[test]
    fn searches_small_private_networks_only() {
        let iface = |name: &str, addrs: &[([u8; 4], [u8; 4])]| Iface {
            name: name.into(),
            index: 1,
            mac: None,
            addrs: addrs
                .iter()
                .map(|(a, m)| ((*a).into(), (*m).into()))
                .collect(),
            lan: true,
        };
        let c = [255, 255, 255, 0];
        let found = networks(&[
            iface(
                "eth0",
                &[
                    ([192, 168, 1, 173], c),
                    ([169, 254, 3, 4], [255, 255, 0, 0]),
                ],
            ),
            iface("wlan0", &[([192, 168, 1, 20], c)]), // the same network
            iface("eth1", &[([10, 1, 2, 3], [255, 255, 0, 0])]), // too large
            iface("eth2", &[([203, 0, 113, 7], c)]),   // public
            iface("eth3", &[([10, 0, 0, 1], [255, 255, 255, 255])]),
            iface("docker0", &[([172, 17, 0, 1], c)]),
        ]);
        assert_eq!(found.len(), 1);
        let (own, hosts) = &found[0];
        assert_eq!(*own, Ipv4Addr::new(192, 168, 1, 173));
        assert_eq!(hosts.len(), 253);
        assert_eq!(hosts[0], Ipv4Addr::new(192, 168, 1, 1));
        assert_eq!(hosts[252], Ipv4Addr::new(192, 168, 1, 254));
        assert!(!hosts.contains(own));

        // one within the other: both, or the rest of the larger is missed
        let nested = networks(&[
            iface("eth0", &[([192, 168, 1, 10], [255, 255, 255, 128])]),
            iface("wlan0", &[([192, 168, 1, 200], c)]),
        ]);
        assert_eq!(nested.len(), 2);
    }
}
