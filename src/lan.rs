//! tailnet の端末が、同じ LAN のどの IPv4・MAC にいるかを求める。
//!
//! `tailscale status` の `CurAddr`(直接経路の相手)は、IPv4 のことも IPv6 のこともある。
//! IPv6 が使える LAN では、同じ LAN の相手でも IPv6 になる。
//! - IPv4(同じサブネット): その IP に 1 パケット送ってから、ARP の表で MAC を引く。
//! - IPv6: 近隣の表(NDP)で MAC を引き、ARP の表でその MAC の IPv4 を探す。
//!   ARP の表に無ければ、サブネットの各アドレスに 1 パケットずつ送って ARP を解決させ、読み直す。
//!
//! どちらも、ARP の表で MAC と IPv4 の対応を確かめたものだけを返す。

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::time::Duration;

use crate::arp::{self, Entry, Entry6};
use crate::nic::Iface;
use crate::tailscale::Peer;
use crate::wol::Mac;

/// サブネットの全アドレスに送るのは、この数までのとき(/22 まで)。
const MAX_SWEEP_HOSTS: u32 = 1024;
/// 送ってから ARP の応答を待つ時間。
const SWEEP_WAIT: Duration = Duration::from_millis(800);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    /// `peers` の中の位置
    pub peer: usize,
    pub ip: Ipv4Addr,
    pub mac: Mac,
}

/// 読んだ表から、オンラインの端末の LAN 上の IPv4 と MAC を求める。
/// 2 つ目の戻り値は、IPv6 で MAC までは分かったが、ARP の表に IPv4 が無かった MAC。
pub fn resolve(peers: &[Peer], nic: &Iface, table: &[Entry], table6: &[Entry6]) -> (Vec<Located>, Vec<Mac>) {
    let on_nic = |e: &&Entry| e.iface.is_none_or(|i| i == nic.ip) && nic.contains(e.ip);
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for (i, peer) in peers.iter().enumerate().filter(|(_, p)| p.online) {
        match peer.cur_addr.map(|a| a.ip()) {
            Some(IpAddr::V4(ip)) if nic.contains(ip) => {
                if let Some(e) = table.iter().filter(on_nic).find(|e| e.ip == ip) {
                    found.push(Located { peer: i, ip, mac: e.mac });
                }
            }
            Some(IpAddr::V6(ip6)) => {
                let Some(mac) = table6.iter().find(|e| e.ip == ip6).map(|e| e.mac) else { continue };
                let before = found.len();
                found.extend(table.iter().filter(on_nic).filter(|e| e.mac == mac).map(|e| Located { peer: i, ip: e.ip, mac }));
                if found.len() == before {
                    missing.push(mac);
                }
            }
            _ => {}
        }
    }
    (found, missing)
}

/// オンラインの端末の LAN 上の IPv4 と MAC を求める。`wanted` が真を返す MAC の IPv4 が
/// ARP の表に無いときだけ、サブネットの各アドレスに送ってから探し直す。
pub fn locate(peers: &[Peer], nic: &Iface, wanted: impl Fn(Mac) -> bool) -> Vec<Located> {
    for ip in peers.iter().filter(|p| p.online).filter_map(|p| p.lan_ip(|a| nic.contains(a))) {
        let _ = arp::poke(ip, nic.ip);
    }
    let uses_v6 = peers.iter().any(|p| p.online && matches!(p.cur_addr, Some(a) if a.is_ipv6()));
    let table6 = if uses_v6 { arp::read_table6().unwrap_or_default() } else { Vec::new() };
    let table = arp::read_table().unwrap_or_default();
    let (found, missing) = resolve(peers, nic, &table, &table6);
    if !missing.into_iter().any(wanted) || !sweep(nic) {
        return found;
    }
    std::thread::sleep(SWEEP_WAIT);
    resolve(peers, nic, &arp::read_table().unwrap_or_default(), &table6).0
}

/// サブネットの各アドレスに 1 パケットずつ送って ARP を解決させる。送ったら真。
fn sweep(nic: &Iface) -> bool {
    let hosts = sweep_targets(nic);
    if hosts.is_empty() {
        return false;
    }
    let Ok(socket) = UdpSocket::bind((nic.ip, 0)) else { return false };
    for ip in hosts {
        // discard ポートへ送る。応答は不要で、ARP の解決だけが目的。
        let _ = socket.send_to(&[0], (ip, 9));
    }
    true
}

/// 送る先(自分・ネットワーク・ブロードキャストを除く)。大きすぎるサブネットなら空。
fn sweep_targets(nic: &Iface) -> Vec<Ipv4Addr> {
    let size = !u32::from(nic.netmask);
    if !(2..=MAX_SWEEP_HOSTS).contains(&size) {
        return Vec::new();
    }
    let network = u32::from(nic.ip) & u32::from(nic.netmask);
    (1..size).map(|h| Ipv4Addr::from(network + h)).filter(|&ip| ip != nic.ip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nic() -> Iface {
        Iface { name: "eth".into(), ip: Ipv4Addr::new(192, 168, 0, 36), netmask: Ipv4Addr::new(255, 255, 255, 0) }
    }

    fn mac(s: &str) -> Mac {
        Mac::parse(s).unwrap()
    }

    fn entry(ip: [u8; 4], m: &str) -> Entry {
        Entry { iface: Some(Ipv4Addr::new(192, 168, 0, 36)), ip: Ipv4Addr::from(ip), mac: mac(m) }
    }

    fn peer(cur_addr: &str, online: bool) -> Peer {
        Peer { host_name: "pc".into(), os: "windows".into(), online, tailscale_ip: None, cur_addr: cur_addr.parse().ok() }
    }

    const V6: &str = "2400:4052:7ba0:3100:8129:30e7:82e2:6e51";

    #[test]
    fn an_ipv6_direct_path_is_resolved_through_the_mac() {
        // IPv6 → (近隣の表) MAC → (ARP の表) IPv4
        let peers = [peer(&format!("[{V6}]:41641"), true)];
        let table6 = [Entry6 { ip: V6.parse().unwrap(), mac: mac("b0:82:e2:37:d4:4d") }];
        let table = [entry([192, 168, 0, 1], "08:36:c9:7a:2c:12"), entry([192, 168, 0, 41], "b0:82:e2:37:d4:4d")];
        let (found, missing) = resolve(&peers, &nic(), &table, &table6);
        assert_eq!(found, [Located { peer: 0, ip: Ipv4Addr::new(192, 168, 0, 41), mac: mac("b0:82:e2:37:d4:4d") }]);
        assert!(missing.is_empty());
    }

    #[test]
    fn an_ipv4_direct_path_still_works() {
        let peers = [peer("192.168.0.41:41641", true)];
        let table = [entry([192, 168, 0, 41], "b0:82:e2:37:d4:4d")];
        let (found, _) = resolve(&peers, &nic(), &table, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].mac, mac("b0:82:e2:37:d4:4d"));
    }

    #[test]
    fn a_mac_without_an_ipv4_is_reported_missing() {
        let peers = [peer(&format!("[{V6}]:41641"), true)];
        let table6 = [Entry6 { ip: V6.parse().unwrap(), mac: mac("b0:82:e2:37:d4:4d") }];
        let (found, missing) = resolve(&peers, &nic(), &[entry([192, 168, 0, 1], "08:36:c9:7a:2c:12")], &table6);
        assert!(found.is_empty());
        assert_eq!(missing, [mac("b0:82:e2:37:d4:4d")]);
    }

    #[test]
    fn skips_offline_peers_other_subnets_and_unknown_neighbors() {
        let peers = [
            peer("192.168.0.41:41641", false),
            peer("203.0.113.5:41641", true),
            peer("[2400:4052::9]:41641", true),
            peer("", true),
        ];
        let mut other_nic = entry([192, 168, 0, 41], "b0:82:e2:37:d4:4d");
        other_nic.iface = Some(Ipv4Addr::new(10, 0, 0, 2));
        let (found, missing) = resolve(&peers, &nic(), &[entry([192, 168, 0, 41], "b0:82:e2:37:d4:4d"), other_nic], &[]);
        assert!(found.is_empty() && missing.is_empty(), "{found:?} {missing:?}");
    }

    #[test]
    fn sweeps_only_small_subnets() {
        let targets = sweep_targets(&nic());
        assert_eq!(targets.len(), 253);
        assert!(!targets.contains(&Ipv4Addr::new(192, 168, 0, 36)));
        assert_eq!((targets[0], targets[252]), (Ipv4Addr::new(192, 168, 0, 1), Ipv4Addr::new(192, 168, 0, 254)));
        let big = Iface { netmask: Ipv4Addr::new(255, 255, 0, 0), ..nic() };
        assert!(sweep_targets(&big).is_empty());
    }
}
