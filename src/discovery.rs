//! tailnet の端末から、同じ LAN にいる機器の候補を作る。
//!
//! 流れ: オンラインの端末に `tailscale ping` を打って直接経路を張らせる →
//! `status` の `CurAddr` から LAN 上の IPv4 と MAC を求める(`lan::locate`。IPv6 の経路にも対応)。

use std::io;
use std::net::Ipv4Addr;
use std::thread;

use serde::Serialize;

use crate::nic::Iface;
use crate::wol::Mac;
use crate::{lan, tailscale};

/// 同時に ping する端末の上限。
const MAX_PINGS: usize = 32;

#[derive(Debug, Serialize)]
pub struct Candidate {
    pub host_name: String,
    pub os: String,
    pub ip: Ipv4Addr,
    pub mac: Mac,
    /// 相手の Tailscale の IP(agent への接続先)
    pub tailnet_ip: Option<Ipv4Addr>,
}

pub fn scan(nic: &Iface) -> io::Result<Vec<Candidate>> {
    let targets: Vec<Ipv4Addr> = tailscale::status()?
        .iter()
        .filter(|p| p.online)
        .filter_map(|p| p.tailscale_ip)
        .take(MAX_PINGS)
        .collect();
    thread::scope(|s| {
        for ip in targets {
            s.spawn(move || {
                let _ = tailscale::warm_up(ip);
            });
        }
    });

    let peers = tailscale::status()?;
    let mut found: Vec<Candidate> = Vec::new();
    for l in lan::locate(&peers, nic, |_| true) {
        // 同じ端末に IPv4 が複数あるとき(ARP の古い項目など)は、最初の 1 つだけを出す
        if found.iter().any(|c| c.mac == l.mac) {
            continue;
        }
        let peer = &peers[l.peer];
        found.push(Candidate { host_name: peer.host_name.clone(), os: peer.os.clone(), ip: l.ip, mac: l.mac, tailnet_ip: peer.tailscale_ip });
    }
    Ok(found)
}
