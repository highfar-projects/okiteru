//! DHCP で機器の IP が変わったとき、MAC を手がかりに新しい IP を見つける。
//!
//! 流れ: tailnet の端末の LAN 上の IPv4 と MAC を求めて(`lan::locate`。ARP を解決させる)→
//! ARP テーブルを読む → 登録した MAC を持つ、登録と違う IP を候補にする。
//! ARP テーブルには古い項目も残るので、確認ポートにつながり、解決し直した ARP でも
//! 同じ MAC だった候補だけを採る(呼び出し側)。

use std::net::Ipv4Addr;

use crate::arp::{self, Entry};
use crate::lan::{self, Located};
use crate::config::Device;
use crate::nic::Iface;
use crate::tailscale::{self, Peer};

/// 登録した MAC を持つ、登録と違う IP を返す(同じ NIC のサブネットのものだけ)。
/// agent の Tailscale の IP が分かっている機器は、その端末の LAN 上の IP を先に並べる。
pub fn candidates(device: &Device, table: &[Entry], located: &[Located], peers: &[Peer], nic: &Iface) -> Vec<Ipv4Addr> {
    let preferred = device.tailnet_ip.and_then(|t| {
        located.iter().find(|l| l.mac == device.mac && peers[l.peer].tailscale_ip == Some(t)).map(|l| l.ip)
    });
    let mut found: Vec<Ipv4Addr> = table
        .iter()
        .filter(|e| e.mac == device.mac && e.iface.is_none_or(|i| i == nic.ip))
        .map(|e| e.ip)
        .filter(|&ip| ip != device.ip && nic.contains(ip))
        .collect();
    found.sort_by_key(|&ip| Some(ip) != preferred);
    found.dedup();
    found
}

/// `devices`(確認ポートにつながらなかった機器)の新しい IP の候補を探す。
/// 戻り値は `devices` と同じ並びで、それぞれの候補(確かめる前のもの)。
pub fn search(devices: &[&Device], nic: &Iface) -> Vec<Vec<Ipv4Addr>> {
    let mut peers = tailscale::status().unwrap_or_default();
    // agent が起きているのに直接経路が無ければ、張らせてから読み直す(LAN の IP を知るため)
    let cold: Vec<Ipv4Addr> = devices
        .iter()
        .filter_map(|d| d.tailnet_ip)
        .filter(|&t| peers.iter().any(|p| p.online && p.tailscale_ip == Some(t) && p.cur_addr.is_none()))
        .collect();
    if !cold.is_empty() {
        std::thread::scope(|s| {
            for ip in cold {
                s.spawn(move || {
                    let _ = tailscale::warm_up(ip);
                });
            }
        });
        peers = tailscale::status().unwrap_or(peers);
    }
    let located = lan::locate(&peers, nic, |mac| devices.iter().any(|d| d.mac == mac));
    let table = arp::read_table().unwrap_or_default();
    devices.iter().map(|d| candidates(d, &table, &located, &peers, nic)).collect()
}

/// `ip` の MAC が、いまも `mac` か(ARP を解決し直してから読む)。
pub fn still_at(ip: Ipv4Addr, mac: crate::wol::Mac, nic_ip: Ipv4Addr) -> bool {
    matches!(arp::lookup(ip, nic_ip), Ok(Some(m)) if m == mac)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wol::Mac;

    fn nic() -> Iface {
        Iface { name: "eth".into(), ip: Ipv4Addr::new(192, 168, 0, 36), netmask: Ipv4Addr::new(255, 255, 255, 0) }
    }

    fn device(ip: [u8; 4], tailnet_ip: Option<Ipv4Addr>) -> Device {
        Device {
            id: 1,
            name: "PC".into(),
            mac: Mac::parse("b0:82:e2:37:d4:4d").unwrap(),
            ip: Ipv4Addr::from(ip),
            check_port: 445,
            tailnet_ip,
            power: Default::default(),
        }
    }

    fn entry(ip: [u8; 4], mac: &str) -> Entry {
        Entry { iface: Some(Ipv4Addr::new(192, 168, 0, 36)), ip: Ipv4Addr::from(ip), mac: Mac::parse(mac).unwrap() }
    }

    fn peer(tailscale_ip: Ipv4Addr, cur_addr: &str) -> Peer {
        Peer {
            host_name: "pc".into(),
            os: "windows".into(),
            online: true,
            tailscale_ip: Some(tailscale_ip),
            cur_addr: cur_addr.parse().ok(),
        }
    }

    #[test]
    fn finds_the_new_ip_by_mac() {
        let table = [
            entry([192, 168, 0, 1], "00:11:22:33:44:55"),
            entry([192, 168, 0, 46], "b0:82:e2:37:d4:4d"), // 登録どおりの古い項目
            entry([192, 168, 0, 41], "b0:82:e2:37:d4:4d"),
        ];
        let got = candidates(&device([192, 168, 0, 46], None), &table, &[], &[], &nic());
        assert_eq!(got, [Ipv4Addr::new(192, 168, 0, 41)]);
    }

    #[test]
    fn ignores_other_subnets_and_other_nics() {
        let mut other_nic = entry([192, 168, 0, 50], "b0:82:e2:37:d4:4d");
        other_nic.iface = Some(Ipv4Addr::new(10, 0, 0, 2));
        let table = [entry([192, 168, 1, 41], "b0:82:e2:37:d4:4d"), other_nic];
        assert!(candidates(&device([192, 168, 0, 46], None), &table, &[], &[], &nic()).is_empty());
    }

    #[test]
    fn prefers_the_address_of_the_agent() {
        // agent の端末の直接経路が IPv6 でも、MAC を通して求めた IPv4 を先に試す
        let t = Ipv4Addr::new(100, 73, 36, 79);
        let table = [entry([192, 168, 0, 40], "b0:82:e2:37:d4:4d"), entry([192, 168, 0, 41], "b0:82:e2:37:d4:4d")];
        let peers = [peer(t, "[2400:4052::5]:41641")];
        let located = [Located { peer: 0, ip: Ipv4Addr::new(192, 168, 0, 41), mac: Mac::parse("b0:82:e2:37:d4:4d").unwrap() }];
        let got = candidates(&device([192, 168, 0, 46], Some(t)), &table, &located, &peers, &nic());
        assert_eq!(got, [Ipv4Addr::new(192, 168, 0, 41), Ipv4Addr::new(192, 168, 0, 40)]);
    }

    #[test]
    fn a_located_address_with_another_mac_is_not_preferred() {
        let t = Ipv4Addr::new(100, 73, 36, 79);
        let table = [entry([192, 168, 0, 40], "b0:82:e2:37:d4:4d")];
        let peers = [peer(t, "192.168.0.41:41641")];
        let located = [Located { peer: 0, ip: Ipv4Addr::new(192, 168, 0, 41), mac: Mac::parse("02:00:00:00:00:41").unwrap() }];
        let got = candidates(&device([192, 168, 0, 46], Some(t)), &table, &located, &peers, &nic());
        assert_eq!(got, [Ipv4Addr::new(192, 168, 0, 40)]);
    }
}
