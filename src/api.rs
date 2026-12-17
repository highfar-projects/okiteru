//! HTTP API。tiny_http には依存せず、リクエストを受けて応答を返す関数として書く(テストしやすくするため)。
//!
//! 守っていること:
//! - 送信元は localhost と Tailscale(100.64.0.0/10)だけ
//! - `Host` は IP・localhost・単一ラベル・`*.ts.net` だけ(DNS リバインディング対策)
//! - `Origin` があれば `Host` と一致すること(他サイトのページからの操作を防ぐ)
//! - 変更系は `Content-Type: application/json` 必須(CORS のプリフライトが必要になり、他サイトから送れない)

use std::collections::HashMap;
use std::path::PathBuf;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::agent_auth;
use crate::config::{ConfigError, Detail, Device, NewDevice, Patch, Store};
use crate::follow;
use crate::auth::AuthState;
use crate::push::PushStore;
use crate::retry::{Retries, Step};
use crate::schedule::ScheduleStore;
use crate::power::Power;
use crate::wol::Mac;
use crate::tracker::{Event, Tracker};
use crate::{agent, discovery, log, nic, wol};

pub const MAX_BODY: usize = 16 * 1024;
const WAKE_COOLDOWN: Duration = Duration::from_secs(2);
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
/// つながらない機器の新しい IP を探す間隔(機器ごと)。眠っている機器のために毎回探さない。
const FOLLOW_INTERVAL: Duration = Duration::from_secs(60);

pub struct Request {
    pub method: String,
    pub target: String,
    pub host: Option<String>,
    pub origin: Option<String>,
    pub content_type: Option<String>,
    /// `Cookie` ヘッダー
    pub cookie: Option<String>,
    pub authorization: Option<String>,
    pub peer: IpAddr,
    pub body: Vec<u8>,
}

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    /// `Set-Cookie` の値
    pub set_cookie: Option<String>,
}

impl Response {
    pub fn with_cookie(mut self, value: String) -> Response {
        self.set_cookie = Some(value);
        self
    }
}

const JSON_TYPE: &str = "application/json; charset=utf-8";

pub fn json_response<T: Serialize>(status: u16, value: &T) -> Response {
    Response {
        status,
        content_type: JSON_TYPE,
        body: serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec()),
        set_cookie: None,
    }
}

/// 画面に使う静的ファイル(バイナリに埋め込む)。
fn asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    Some(match path {
        "/" | "/index.html" => ("text/html; charset=utf-8", include_bytes!("../web/index.html")),
        "/app.js" => ("text/javascript; charset=utf-8", include_bytes!("../web/app.js")),
        "/i18n.js" => ("text/javascript; charset=utf-8", include_bytes!("../web/i18n.js")),
        "/lang/ja.json" => ("application/json; charset=utf-8", include_bytes!("../web/lang/ja.json")),
        "/lang/en.json" => ("application/json; charset=utf-8", include_bytes!("../web/lang/en.json")),
        "/sw.js" => ("text/javascript; charset=utf-8", include_bytes!("../web/sw.js")),
        "/style.css" => ("text/css; charset=utf-8", include_bytes!("../web/style.css")),
        "/manifest.webmanifest" => ("application/manifest+json", include_bytes!("../web/manifest.webmanifest")),
        "/icon.svg" => ("image/svg+xml", include_bytes!("../web/icon.svg")),
        "/icon-192.png" => ("image/png", include_bytes!("../web/icon-192.png")),
        "/icon-512.png" => ("image/png", include_bytes!("../web/icon-512.png")),
        "/icon-maskable-512.png" => ("image/png", include_bytes!("../web/icon-maskable-512.png")),
        "/apple-touch-icon.png" => ("image/png", include_bytes!("../web/apple-touch-icon.png")),
        _ => return None,
    })
}

/// 文だけのエラー(画面では、そのまま表示される)。
pub fn error(status: u16, message: &str) -> Response {
    json_response(status, &json!({ "error": message }))
}

/// 種類を表す `code` と補足の値 `params` つきのエラー。画面は `code` から選んだ言語の文を作り、
/// 知らない `code` のときは `error`(日本語の文)をそのまま表示する。
pub fn coded(status: u16, code: &str, message: &str, params: &[(&str, String)]) -> Response {
    let params: serde_json::Map<String, serde_json::Value> =
        params.iter().map(|(k, v)| ((*k).to_string(), json!(v))).collect();
    json_response(status, &json!({ "error": message, "code": code, "params": params }))
}

pub(crate) fn from_detail(status: u16, d: &Detail) -> Response {
    if d.code.is_empty() {
        return error(status, &d.text);
    }
    let params: Vec<_> = d.params.iter().map(|(k, v)| (*k, v.clone())).collect();
    coded(status, d.code, &d.text, &params)
}

fn peer_allowed(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || nic::is_tailnet(v4),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

/// 外部の DNS 名では通さない。リバインディングで任意のサイトが名前を張り替えても、ここで弾ける。
fn host_allowed(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => return rest.split(']').next().is_some_and(|a| a.parse::<Ipv6Addr>().is_ok()),
        None => host.rsplit_once(':').map_or(host, |(h, _)| h),
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    !name.is_empty()
        && (name.parse::<Ipv4Addr>().is_ok()
            || name == "localhost"
            || !name.contains('.') // MagicDNS の短い名前
            || name.ends_with(".ts.net"))
}

fn origin_matches(origin: &str, host: &str) -> bool {
    origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .is_some_and(|o| o.eq_ignore_ascii_case(host))
}

/// 問題があれば、返すべきエラー応答を返す。
pub fn guard(req: &Request) -> Option<Response> {
    if !peer_allowed(req.peer) {
        return Some(coded(403, "forbidden_peer", "このアドレスからは使えません", &[]));
    }
    let Some(host) = req.host.as_deref().filter(|h| host_allowed(h)) else {
        return Some(coded(403, "forbidden_host", "このホスト名ではアクセスできません", &[]));
    };
    if let Some(origin) = &req.origin
        && !origin_matches(origin, host) {
            return Some(coded(403, "forbidden_origin", "別のサイトからの操作は受け付けません", &[]));
        }
    match req.method.as_str() {
        "GET" => None,
        "POST" | "PATCH" | "DELETE" => {
            let json = req.content_type.as_deref().is_some_and(|c| c.to_ascii_lowercase().starts_with("application/json"));
            (!json).then(|| coded(415, "bad_content_type", "Content-Type は application/json にしてください", &[]))
        }
        _ => Some(coded(405, "bad_method", "このメソッドは使えません", &[])),
    }
}

fn probe(ip: Ipv4Addr, port: u16) -> bool {
    TcpStream::connect_timeout(&SocketAddr::new(ip.into(), port), PROBE_TIMEOUT).is_ok()
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddBody {
    name: String,
    mac: Mac,
    ip: Ipv4Addr,
    check_port: Option<u16>,
    tailnet_ip: Option<Ipv4Addr>,
    power: Option<Power>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchBody {
    name: Option<String>,
    mac: Option<Mac>,
    ip: Option<Ipv4Addr>,
    check_port: Option<u16>,
    /// 空文字で未設定に戻す
    tailnet_ip: Option<String>,
    power: Option<Power>,
}

#[derive(Serialize)]
struct DeviceView<'a> {
    #[serde(flatten)]
    device: &'a Device,
    up: bool,
    /// 起動要求を送っている間の様子。送った回数と、諦めたか
    #[serde(skip_serializing_if = "Option::is_none")]
    wake: Option<WakeView>,
}

#[derive(Serialize)]
struct WakeView {
    sent: u32,
    gave_up: bool,
}

#[derive(Serialize)]
struct CandidateView {
    #[serde(flatten)]
    candidate: discovery::Candidate,
    registered: bool,
}

fn config_error(e: ConfigError) -> Response {
    match e {
        ConfigError::Invalid(m) => from_detail(400, &m),
        ConfigError::Duplicate(m) => from_detail(409, &m),
        ConfigError::NotFound => coded(404, "device_not_found", "機器が見つかりません", &[]),
        ConfigError::Io(_) => error(500, &e.to_string()),
    }
}

pub struct App {
    pub(crate) store: Mutex<Store>,
    pub(crate) schedules: Mutex<ScheduleStore>,
    pub(crate) push: Arc<Mutex<PushStore>>,
    pub(crate) auth: Mutex<AuthState>,
    /// 中継が agent に付けるトークンの置き場(設定していなければ付けない)
    agent_token_path: Option<PathBuf>,
    last_wake: Mutex<HashMap<u32, Instant>>,
    tracker: Mutex<Tracker>,
    retries: Mutex<Retries>,
    /// 機器ごとの、新しい IP を最後に探した時刻
    follow_tried: Mutex<HashMap<u32, Instant>>,
}

impl App {
    pub fn new(store: Store, schedules: ScheduleStore, push: PushStore, auth: AuthState) -> App {
        App {
            store: Mutex::new(store),
            schedules: Mutex::new(schedules),
            push: Arc::new(Mutex::new(push)),
            auth: Mutex::new(auth),
            agent_token_path: None,
            last_wake: Mutex::new(HashMap::new()),
            tracker: Mutex::new(Tracker::default()),
            retries: Mutex::new(Retries::default()),
            follow_tried: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_agent_token_path(mut self, path: PathBuf) -> App {
        self.agent_token_path = Some(path);
        self
    }

    pub fn handle(&self, req: &Request) -> Response {
        if let Some(rejection) = guard(req) {
            return rejection;
        }
        let path = req.target.split('?').next().unwrap_or("");
        if req.method == "GET"
            && let Some((content_type, body)) = asset(path) {
                return Response { status: 200, content_type, body: body.to_vec(), set_cookie: None };
            }
        if let Some(rejection) = self.auth_gate(req, path) {
            return rejection;
        }
        let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
        let id = |s: &str| s.parse::<u32>().ok();
        match (req.method.as_str(), segments.as_slice()) {
            ("GET", ["api", "devices"]) => self.list(),
            ("POST", ["api", "devices"]) => self.add(&req.body, req.peer),
            ("PATCH", ["api", "devices", i]) => id(i).map_or_else(not_found, |i| self.patch(i, &req.body, req.peer)),
            ("DELETE", ["api", "devices", i]) => id(i).map_or_else(not_found, |i| self.remove(i, req.peer)),
            ("POST", ["api", "devices", i, "wake"]) => id(i).map_or_else(not_found, |i| self.wake(i, req.peer)),
            ("POST", ["api", "devices", i, "sleep"]) => id(i).map_or_else(not_found, |i| self.sleep(i, req.peer)),
            ("GET", ["api", "candidates"]) => self.candidates(req.peer),
            ("GET", ["api", "auth", "status"]) => self.auth_status(req),
            ("POST", ["api", "auth", "login"]) => self.login(&req.body, req.peer),
            ("POST", ["api", "auth", "logout"]) => self.logout(req.peer),
            ("GET", ["api", "push", "key"]) => self.push_key(),
            ("POST", ["api", "push", "subscribe"]) => self.subscribe(&req.body, req.peer),
            ("POST", ["api", "push", "unsubscribe"]) => self.unsubscribe(&req.body, req.peer),
            ("GET", ["api", "schedules"]) => self.list_schedules(),
            ("POST", ["api", "schedules"]) => self.add_schedule(&req.body, req.peer),
            ("PATCH", ["api", "schedules", i]) => id(i).map_or_else(not_found, |i| self.patch_schedule(i, &req.body, req.peer)),
            ("DELETE", ["api", "schedules", i]) => id(i).map_or_else(not_found, |i| self.remove_schedule(i, req.peer)),
            _ => not_found(),
        }
    }

    fn list(&self) -> Response {
        let devices = lock(&self.store).devices().to_vec();
        let up = probe_all(&devices);
        // 起動は画面からもすぐ記録する。停止の判定は、IP の追従を済ませてから監視が行う
        // (ここで「つながらない」を数えると、IP が変わっただけで停止と記録しうる)。
        let (awake, yes): (Vec<Device>, Vec<bool>) =
            devices.iter().zip(&up).filter(|(_, up)| **up).map(|(d, _)| (d.clone(), true)).unzip();
        self.observe(&awake, &yes);
        let retries = lock(&self.retries);
        let views: Vec<_> = devices
            .iter()
            .zip(up)
            .map(|(device, up)| DeviceView {
                device,
                up,
                wake: retries.view(device.id).map(|(sent, gave_up)| WakeView { sent, gave_up }),
            })
            .collect();
        json_response(200, &views)
    }

    /// 確認結果から状態の変化を見つけ、ログに残す。
    fn observe(&self, devices: &[Device], up: &[bool]) {
        let now = Instant::now();
        let mut tracker = lock(&self.tracker);
        for (device, &up) in devices.iter().zip(up) {
            if let Some(event) = tracker.observe(device.id, up, now) {
                log::line(&describe(&device.name, &event));
                match event {
                    Event::Started { after: Some(_) } => self.notify("起きました", &format!("「{}」が起きました", device.name)),
                    Event::Stopped { after: Some(_) } => self.notify("お休みしました", &format!("「{}」がお休みしました", device.name)),
                    _ => {}
                }
            }
        }
    }

    /// 画面が開かれていなくても起動・停止を記録できるよう、定期的に呼ぶ。
    pub fn monitor_once(&self) {
        let mut devices = lock(&self.store).devices().to_vec();
        let mut up = probe_all(&devices);
        self.follow_ips(&mut devices, &mut up);
        self.observe(&devices, &up);
        self.resend_wakes(&devices, &up);
    }

    /// 確認ポートにつながらなかった機器の IP が(DHCP で)変わっていないか、MAC を手がかりに探す。
    /// 新しい IP で確認ポートにつながったら、登録を書き換えて「起きている」として扱う。
    /// 状態の変化を見る前に呼ぶので、IP が変わっただけで「停止した」と記録しない。
    fn follow_ips(&self, devices: &mut [Device], up: &mut [bool]) {
        let now = Instant::now();
        let due: Vec<usize> = {
            let mut tried = lock(&self.follow_tried);
            let mut due = Vec::new();
            for (i, (device, &up)) in devices.iter().zip(up.iter()).enumerate() {
                if up {
                    tried.remove(&device.id);
                } else if tried.get(&device.id).is_none_or(|t| now.saturating_duration_since(*t) >= FOLLOW_INTERVAL) {
                    tried.insert(device.id, now);
                    due.push(i);
                }
            }
            due
        };
        if due.is_empty() {
            return;
        }
        let Ok(Some(nic)) = nic::detect() else { return };
        let found = follow::search(&due.iter().map(|&i| &devices[i]).collect::<Vec<_>>(), &nic);
        for (&i, candidates) in due.iter().zip(found) {
            let (id, old, port) = (devices[i].id, devices[i].ip, devices[i].check_port);
            // ARP の古い項目が指す IP に、いまは別の機器がいるかもしれない。つながったあとの
            // (解決し直された)ARP でも同じ MAC であることを確かめる。
            let mac = devices[i].mac;
            let Some(ip) = candidates.into_iter().find(|&ip| probe(ip, port) && follow::still_at(ip, mac, nic.ip)) else { continue };
            let mut store = lock(&self.store);
            // 探している間に画面から IP を変えられていたら、そちらを優先する
            if store.get(id).map(|d| d.ip) != Some(old) {
                continue;
            }
            match store.update(id, Patch { ip: Some(ip), ..Patch::default() }) {
                Ok(updated) => {
                    log::line(&format!("「{}」の IP が変わっていたので、登録を書き換えました: {old} → {ip}", updated.name));
                    devices[i] = updated;
                    up[i] = true;
                }
                Err(e) => log::line(&format!("「{}」の新しい IP({ip})を登録できませんでした: {e}", devices[i].name)),
            }
        }
    }

    /// 起動要求のあと起きていない機器へ、マジックパケットを送り直す(上限まで)。
    fn resend_wakes(&self, devices: &[Device], up: &[bool]) {
        for (device, &up) in devices.iter().zip(up) {
            let step = lock(&self.retries).poll(device.id, up, Instant::now());
            match step {
                Step::Wait => {}
                Step::Resend { attempt } => match send_wake(device) {
                    Ok(nic_name) => log::line(&format!(
                        "起動要求を再送しました: 「{}」({}回目、NIC {nic_name})まだ起動を確認できません",
                        device.name, attempt
                    )),
                    Err((_, message)) => log::line(&format!("起動要求の再送に失敗: 「{}」({}回目): {}", device.name, attempt, message.text)),
                },
                Step::GiveUp { sent } => {
                    log::line(&format!("「{}」は起きませんでした(起動要求を {sent} 回送りました)", device.name));
                    self.notify("起きませんでした", &format!("「{}」は起動要求を {sent} 回送っても起きませんでした", device.name));
                }
            }
        }
    }

    fn add(&self, body: &[u8], peer: IpAddr) -> Response {
        let Ok(b) = serde_json::from_slice::<AddBody>(body) else { return bad_body() };
        let new = NewDevice { name: b.name, mac: b.mac, ip: b.ip, check_port: b.check_port, tailnet_ip: b.tailnet_ip, power: b.power };
        match lock(&self.store).add(new) {
            Ok(device) => {
                log::line(&format!(
                    "機器を追加しました: 「{}」 {} {} ポート{} お休み={}{}(要求元 {peer})",
                    device.name, device.ip, device.mac, device.check_port, device.power.label(), tailnet_note(&device)
                ));
                json_response(201, &device)
            }
            Err(e) => config_error(e),
        }
    }

    fn patch(&self, id: u32, body: &[u8], peer: IpAddr) -> Response {
        let Ok(b) = serde_json::from_slice::<PatchBody>(body) else { return bad_body() };
        let tailnet_ip = match b.tailnet_ip.as_deref().map(str::trim) {
            None => None,
            Some("") => Some(None),
            Some(text) => match text.parse() {
                Ok(ip) => Some(Some(ip)),
                Err(_) => return coded(400, "tailnet_ip_invalid", "Tailscale の IP アドレスが正しくありません", &[]),
            },
        };
        let patch = Patch { name: b.name, mac: b.mac, ip: b.ip, check_port: b.check_port, tailnet_ip, power: b.power };
        match lock(&self.store).update(id, patch) {
            Ok(device) => {
                log::line(&format!(
                    "機器を変更しました: 「{}」 {} {} ポート{} お休み={}{}(要求元 {peer})",
                    device.name, device.ip, device.mac, device.check_port, device.power.label(), tailnet_note(&device)
                ));
                json_response(200, &device)
            }
            Err(e) => config_error(e),
        }
    }

    fn remove(&self, id: u32, peer: IpAddr) -> Response {
        let mut store = lock(&self.store);
        let name = store.get(id).map(|d| d.name.clone());
        match store.remove(id) {
            Ok(()) => {
                lock(&self.last_wake).remove(&id);
                lock(&self.tracker).forget(id);
                lock(&self.retries).stop(id);
                lock(&self.follow_tried).remove(&id);
                if let Err(e) = lock(&self.schedules).remove_for_device(id) {
                    log::line(&format!("機器の予約を消せませんでした: {e}"));
                }
                log::line(&format!("機器を削除しました: 「{}」(要求元 {peer})", name.unwrap_or_default()));
                json_response(200, &json!({ "removed": id }))
            }
            Err(e) => config_error(e),
        }
    }

    fn wake(&self, id: u32, peer: IpAddr) -> Response {
        let Some(device) = lock(&self.store).get(id).cloned() else { return not_found() };
        match self.wake_device(&device, &peer.to_string()) {
            Ok(nic_name) => json_response(200, &json!({ "sent": true, "nic": nic_name })),
            Err((status, detail)) => from_detail(status, &detail),
        }
    }

    /// マジックパケットを送って記録する。手動の要求も予約も、ここを通る。`origin` はログに残す要求元。
    pub(crate) fn wake_device(&self, device: &Device, origin: &str) -> Result<String, (u16, Detail)> {
        {
            let mut last = lock(&self.last_wake);
            if last.get(&device.id).is_some_and(|t| t.elapsed() < WAKE_COOLDOWN) {
                return Err((429, Detail::new("wake_cooldown", "続けて送信できません。少し待ってください")));
            }
            last.insert(device.id, Instant::now());
        }
        match send_wake(device) {
            Ok(nic_name) => {
                lock(&self.tracker).woke(device.id, Instant::now());
                lock(&self.retries).start(device.id, Instant::now());
                log::line(&format!("起動要求: 「{}」({})へ送信しました(NIC {nic_name}、要求元 {origin})", device.name, device.mac));
                Ok(nic_name)
            }
            Err((status, detail)) => {
                log::line(&format!("起動要求に失敗: 「{}」: {}(要求元 {origin})", device.name, detail.text));
                Err((status, detail))
            }
        }
    }

    /// 相手の agent に「お休みなさい」(休止・スリープ・シャットダウン)を頼む。
    fn sleep(&self, id: u32, peer: IpAddr) -> Response {
        let Some(device) = lock(&self.store).get(id).cloned() else { return not_found() };
        let Some(ip) = device.tailnet_ip else {
            return coded(409, "tailnet_ip_unset", "この機器の Tailscale の IP アドレスが未設定です。設定で入力してください", &[]);
        };
        let action = device.power.label();
        let token = match self.agent_token_path.as_deref().map(agent_auth::load_token).transpose() {
            Ok(token) => token.flatten(),
            Err(message) => {
                log::line(&format!("お休み要求を送れません: agent へのトークンを読めません: {message}"));
                return coded(500, "agent_token_unreadable", &format!("agent へのトークンを読めません: {message}"), &[("detail", message)]);
            }
        };
        match agent::request(SocketAddr::new(ip.into(), agent::PORT), device.power, token.as_deref()) {
            Ok(()) => {
                lock(&self.tracker).slept(id, Instant::now());
                lock(&self.retries).stop(id);
                log::line(&format!("お休み要求: 「{}」({ip})に{action}を頼みました(要求元 {peer})", device.name));
                json_response(200, &json!({ "sent": true, "action": device.power }))
            }
            Err(message) => {
                log::line(&format!("お休み要求に失敗: 「{}」({action}): {message}(要求元 {peer})", device.name));
                agent_failure(&message)
            }
        }
    }

    fn candidates(&self, peer: IpAddr) -> Response {
        let nic = match nic::detect() {
            Ok(Some(n)) => n,
            Ok(None) => return coded(503, "nic_missing", "LAN 側の NIC が見つかりません", &[]),
            Err(e) => return coded(500, "nic_failed", &format!("NIC の取得に失敗しました: {e}"), &[("detail", e.to_string())]),
        };
        let found = match discovery::scan(&nic) {
            Ok(f) => f,
            Err(e) => {
                log::line(&format!("候補の検出に失敗: tailscale を実行できませんでした: {e}(要求元 {peer})"));
                return coded(502, "tailscale_failed", &format!("tailscale を実行できませんでした: {e}"), &[("detail", e.to_string())]);
            }
        };
        log::line(&format!("候補の検出: {} 台見つかりました(要求元 {peer})", found.len()));
        let store = lock(&self.store);
        let views: Vec<_> = found
            .into_iter()
            .map(|candidate| {
                let registered = store.devices().iter().any(|d| d.mac == candidate.mac);
                CandidateView { candidate, registered }
            })
            .collect();
        json_response(200, &views)
    }
}

/// マジックパケットを送る。成功したら使った NIC の名前、失敗したら (状態コード, 理由)。
fn send_wake(device: &Device) -> Result<String, (u16, Detail)> {
    let nic = match nic::detect() {
        Ok(Some(n)) => n,
        Ok(None) => return Err((503, Detail::new("nic_missing", "LAN 側の NIC が見つかりません"))),
        Err(e) => return Err((500, Detail::new("nic_failed", format!("NIC の取得に失敗しました: {e}")).with("detail", e))),
    };
    if !nic.contains(device.ip) {
        return Err((409, Detail::new("nic_subnet", format!("この機器は送信元 NIC({})のサブネットにありません", nic.name)).with("nic", &nic.name)));
    }
    wol::send(device.mac, &nic)
        .map_err(|e| (502, Detail::new("wol_failed", format!("マジックパケットを送れませんでした: {e}")).with("detail", e)))?;
    Ok(nic.name)
}

fn probe_all(devices: &[Device]) -> Vec<bool> {
    thread::scope(|s| {
        let handles: Vec<_> = devices.iter().map(|d| s.spawn(move || probe(d.ip, d.check_port))).collect();
        handles.into_iter().map(|h| h.join().unwrap_or(false)).collect()
    })
}

fn describe(name: &str, event: &Event) -> String {
    match event {
        Event::Initial { up: true } => format!("「{name}」の現在の状態: 起動中"),
        Event::Initial { up: false } => format!("「{name}」の現在の状態: 停止中"),
        Event::Started { after: Some(d) } => format!("「{name}」の起動を確認しました(起動要求から {} 秒)", d.as_secs()),
        Event::Started { after: None } => format!("「{name}」が起動しました"),
        Event::Stopped { after: Some(d) } => format!("「{name}」が停止しました(お休み要求から {} 秒)", d.as_secs()),
        Event::Stopped { after: None } => format!("「{name}」が停止しました"),
    }
}

fn tailnet_note(device: &Device) -> String {
    device.tailnet_ip.map_or_else(String::new, |ip| format!(" agent={ip}"))
}

pub(crate) fn not_found() -> Response {
    coded(404, "not_found", "見つかりません", &[])
}

pub(crate) fn bad_body() -> Response {
    coded(400, "bad_request", "リクエストの形式が正しくありません", &[])
}

/// 相手の agent に頼めなかったときの応答。agent が返した種類(`reason`)も画面へ渡す。
fn agent_failure(failure: &agent::Failure) -> Response {
    let mut params = vec![("detail", failure.detail.clone())];
    if let Some(reason) = &failure.reason {
        params.push(("reason", reason.clone()));
    }
    if let Some(action) = &failure.action {
        params.push(("action", action.clone()));
    }
    coded(502, "agent_failed", &failure.to_string(), &params)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(tag: &str) -> App {
        let dir = std::env::temp_dir().join(format!("okiteru-api-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        App::new(Store::load(&dir.join("devices.json")).unwrap(), ScheduleStore::load(&dir.join("schedules.json")).unwrap(), PushStore::load(&dir.join("push.json")).unwrap(), AuthState::new(dir.join("auth.json")))
    }

    fn req(method: &str, target: &str, body: &str) -> Request {
        Request {
            method: method.into(),
            target: target.into(),
            host: Some("localhost:8765".into()),
            origin: None,
            content_type: (method != "GET").then(|| "application/json".to_string()),
            cookie: None,
            authorization: None,
            peer: "127.0.0.1".parse().unwrap(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn body_json(r: &Response) -> serde_json::Value {
        serde_json::from_slice(&r.body).unwrap()
    }

    const ADD: &str = r#"{"name":"メイン","mac":"02:00:00:00:00:01","ip":"192.168.0.46"}"#;

    #[test]
    fn rejects_foreign_peers() {
        let app = app("peer");
        for ip in ["192.168.0.5", "8.8.8.8", "100.63.0.1", "100.128.0.1"] {
            let mut r = req("GET", "/api/devices", "");
            r.peer = ip.parse().unwrap();
            assert_eq!(app.handle(&r).status, 403, "{ip}");
        }
        for ip in ["100.84.187.35", "100.64.0.1", "127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            let mut r = req("GET", "/api/devices", "");
            r.peer = ip.parse().unwrap();
            assert_eq!(app.handle(&r).status, 200, "{ip}");
        }
    }

    #[test]
    fn rejects_rebinding_hosts() {
        let app = app("host");
        for host in ["evil.example.com", "evil.example.com:8765", "attacker.test.", "x.ts.net.evil.com"] {
            let mut r = req("GET", "/api/devices", "");
            r.host = Some(host.into());
            assert_eq!(app.handle(&r).status, 403, "{host}");
        }
        for host in ["localhost:8765", "127.0.0.1:8765", "[::1]:8765", "100.120.177.56:8765", "relay-pc:8765", "relay-pc.example-tailnet.ts.net:8765"] {
            let mut r = req("GET", "/api/devices", "");
            r.host = Some(host.into());
            assert_eq!(app.handle(&r).status, 200, "{host}");
        }
        let mut r = req("GET", "/api/devices", "");
        r.host = None;
        assert_eq!(app.handle(&r).status, 403);
    }

    #[test]
    fn checks_origin_and_content_type() {
        let app = app("origin");
        let mut r = req("POST", "/api/devices", ADD);
        r.origin = Some("https://evil.example.com".into());
        assert_eq!(app.handle(&r).status, 403);
        r.origin = Some("null".into());
        assert_eq!(app.handle(&r).status, 403);
        r.origin = Some("http://localhost:8765".into());
        assert_eq!(app.handle(&r).status, 201);

        let mut r = req("POST", "/api/devices", ADD);
        r.content_type = Some("text/plain".into());
        assert_eq!(app.handle(&r).status, 415);
        r.content_type = None;
        assert_eq!(app.handle(&r).status, 415);
        assert_eq!(app.handle(&req("PUT", "/api/devices", "")).status, 405);
    }

    #[test]
    fn the_list_does_not_count_unreachable_devices() {
        // 停止の判定は IP の追従を済ませた監視に任せる。一覧の「つながらない」は数えない
        let app = app("list-unreachable");
        let add = r#"{"name":"不在","mac":"02:00:00:00:00:09","ip":"10.255.255.1","check_port":1}"#;
        let id = body_json(&app.handle(&req("POST", "/api/devices", add)))["id"].as_u64().unwrap() as u32;
        for _ in 0..3 {
            assert_eq!(body_json(&app.handle(&req("GET", "/api/devices", "")))[0]["up"], false);
        }
        assert_eq!(lock(&app.tracker).observe(id, false, Instant::now()), Some(Event::Initial { up: false }));
    }

    #[test]
    fn crud_flow() {
        let app = app("crud");
        let created = app.handle(&req("POST", "/api/devices", ADD));
        assert_eq!(created.status, 201);
        let id = body_json(&created)["id"].as_u64().unwrap();
        assert_eq!(body_json(&created)["check_port"], 445);

        let list = app.handle(&req("GET", "/api/devices", ""));
        assert_eq!(list.status, 200);
        assert_eq!(body_json(&list)[0]["name"], "メイン");

        let patched = app.handle(&req("PATCH", &format!("/api/devices/{id}"), r#"{"name":"書斎","check_port":3389}"#));
        assert_eq!(patched.status, 200);
        assert_eq!(body_json(&patched)["check_port"], 3389);

        assert_eq!(app.handle(&req("POST", "/api/devices", ADD)).status, 409);
        assert_eq!(app.handle(&req("DELETE", &format!("/api/devices/{id}"), "")).status, 200);
        assert_eq!(app.handle(&req("DELETE", &format!("/api/devices/{id}"), "")).status, 404);
    }

    #[test]
    fn serves_the_web_ui() {
        let app = app("ui");
        for (path, content_type) in [
            ("/", "text/html"),
            ("/app.js", "text/javascript"),
            ("/i18n.js", "text/javascript"),
            ("/lang/ja.json", "application/json"),
            ("/lang/en.json", "application/json"),
            ("/style.css", "text/css"),
            ("/manifest.webmanifest", "application/manifest+json"),
            ("/icon.svg", "image/svg+xml"),
            ("/icon-192.png", "image/png"),
            ("/icon-512.png", "image/png"),
            ("/icon-maskable-512.png", "image/png"),
            ("/apple-touch-icon.png", "image/png"),
        ] {
            let r = app.handle(&req("GET", path, ""));
            assert_eq!(r.status, 200, "{path}");
            assert!(r.content_type.starts_with(content_type), "{path}");
            assert!(!r.body.is_empty());
        }
        // 画面も同じ保護を受ける
        let mut r = req("GET", "/", "");
        r.host = Some("evil.example.com".into());
        assert_eq!(app.handle(&r).status, 403);
    }

    /// ホーム画面に追加(インストール)できる条件。マニフェストが指すものを、実際に配れること。
    #[test]
    fn manifest_is_installable() {
        let app = app("manifest");
        let r = app.handle(&req("GET", "/manifest.webmanifest", ""));
        let m = body_json(&r);
        assert_eq!((m["display"].as_str(), m["start_url"].as_str()), (Some("standalone"), Some("/")));
        let icons = m["icons"].as_array().unwrap();
        let has = |size: &str, purpose: &str| icons.iter().any(|i| i["sizes"] == size && i["type"] == "image/png" && i["purpose"] == purpose);
        assert!(has("192x192", "any") && has("512x512", "any") && has("512x512", "maskable"));
        for icon in icons {
            let src = icon["src"].as_str().unwrap();
            let served = app.handle(&req("GET", src, ""));
            assert_eq!(served.status, 200, "{src}");
            if icon["type"] == "image/png" {
                assert!(served.body.starts_with(b"\x89PNG\r\n\x1a\n"), "{src}");
            }
        }
        let html = include_str!("../web/index.html");
        assert!(html.contains(r#"rel="apple-touch-icon" href="/apple-touch-icon.png""#));
        assert_eq!(app.handle(&req("GET", "/apple-touch-icon.png", "")).status, 200);
    }

    /// 確認はアプリ内の画面で行う。ブラウザ標準の確認ダイアログ(PWA では見た目が貧弱で、機器名が目立たない)に戻さない。
    #[test]
    fn web_ui_uses_its_own_confirmation() {
        let js = include_str!("../web/app.js");
        assert!(!js.contains("confirm("), "標準の confirm() が残っています");
        assert!(js.matches("askConfirm(").count() >= 4, "お休み・機器の削除・予約の削除で askConfirm を使う");
        let html = include_str!("../web/index.html");
        for id in ["confirm-dialog", "confirm-title", "confirm-detail", "confirm-warning", "confirm-yes", "confirm-no"] {
            assert!(html.contains(&format!(r#"id="{id}""#)), "{id}");
        }
    }

    fn dictionary(text: &str) -> std::collections::BTreeMap<String, String> {
        serde_json::from_str(text).expect("辞書は文字列から文字列への JSON")
    }

    /// `{name}` の形の差し込み先の名前を集める。
    fn placeholders(text: &str) -> std::collections::BTreeSet<String> {
        let mut found = std::collections::BTreeSet::new();
        let mut rest = text;
        while let Some(start) = rest.find('{') {
            let Some(end) = rest[start..].find('}') else { break };
            found.insert(rest[start + 1..start + end].to_string());
            rest = &rest[start + end + 1..];
        }
        found
    }

    /// `marker` のあとの "..." を全部拾う(HTML の属性や JS の呼び出しの文字列)。
    fn quoted_after(source: &str, marker: &str) -> Vec<String> {
        source
            .match_indices(marker)
            .filter_map(|(at, _)| {
                let rest = &source[at + marker.len()..];
                let rest = rest.strip_prefix('"')?;
                rest.split('"').next().map(str::to_string)
            })
            .collect()
    }

    /// 言語どうしで、キーと差し込み先がそろっていること(翻訳の抜けを検出する)。
    #[test]
    fn dictionaries_have_the_same_keys() {
        let ja = dictionary(include_str!("../web/lang/ja.json"));
        let en = dictionary(include_str!("../web/lang/en.json"));
        let missing: Vec<_> = ja.keys().filter(|k| !en.contains_key(*k)).collect();
        let extra: Vec<_> = en.keys().filter(|k| !ja.contains_key(*k)).collect();
        assert!(missing.is_empty(), "en にありません: {missing:?}");
        assert!(extra.is_empty(), "ja にありません: {extra:?}");
        for (key, text) in &ja {
            assert!(!text.is_empty() || key == "sched.days_sep", "{key} が空です");
            assert!(!en[key].is_empty() || key == "sched.days_sep", "{key} が空です(en)");
            assert_eq!(placeholders(text), placeholders(&en[key]), "{key} の {{...}} が言語でそろっていません");
        }
    }

    /// 画面が引くキーが、すべて辞書にあること。
    #[test]
    fn every_key_used_by_the_ui_is_defined() {
        let ja = dictionary(include_str!("../web/lang/ja.json"));
        let html = include_str!("../web/index.html");
        let js = include_str!("../web/app.js");
        let mut used = Vec::new();
        for attr in ["data-i18n=", "data-i18n-label=", "data-i18n-placeholder=", "data-i18n-aria="] {
            used.extend(quoted_after(html, attr));
        }
        used.extend(quoted_after(js, " t("));
        used.extend(quoted_after(js, "(t("));
        used.extend(quoted_after(js, "{t("));
        assert!(used.len() > 60, "キーを拾えていません: {}", used.len());
        for key in used {
            assert!(ja.contains_key(&key), "辞書にないキー: {key}");
        }
        for i in 0..7 {
            assert!(ja.contains_key(&format!("day.{i}")));
        }
        for p in ["hibernate", "sleep", "shutdown"] {
            assert!(ja.contains_key(&format!("power.{p}")));
        }
    }

    /// サーバーが返すエラーの種類(code)が、すべて辞書にあること。新しい code を足して辞書を忘れると落ちる。
    #[test]
    fn every_error_code_has_a_translation() {
        let ja = dictionary(include_str!("../web/lang/ja.json"));
        let sources = [
            include_str!("api.rs"),
            include_str!("agent.rs"),
            include_str!("auth_api.rs"),
            include_str!("schedule_api.rs"),
            include_str!("server.rs"),
            include_str!("config.rs"),
            include_str!("schedule.rs"),
            include_str!("push.rs"),
        ];
        let mut codes = std::collections::BTreeSet::new();
        for source in sources {
            let source = source.split("#[cfg(test)]").next().unwrap_or(source); // テスト自身の文字列は数えない
            for (at, _) in source.match_indices("coded(") {
                let rest = &source[at + "coded(".len()..];
                let Some((status, after)) = rest.split_once(',') else { continue };
                if status.len() == 3
                    && status.bytes().all(|b| b.is_ascii_digit())
                    && let Some(code) = after.trim_start().strip_prefix('"').and_then(|r| r.split('"').next())
                {
                    codes.insert(code.to_string());
                }
            }
            codes.extend(quoted_after(source, "Detail::new("));
        }
        assert!(codes.len() > 30, "code を拾えていません: {}", codes.len());
        for code in codes {
            assert!(ja.contains_key(&format!("err.{code}")), "err.{code} が辞書にありません");
        }
    }

    /// エラー応答は、文(error)と一緒に種類(code)と補足(params)を返す。
    #[test]
    fn errors_carry_a_code_and_params() {
        let app = app("codes");
        let r = app.handle(&req("GET", "/api/nothing", ""));
        let v = body_json(&r);
        assert_eq!((r.status, v["code"].as_str()), (404, Some("not_found")));
        assert!(v["error"].as_str().is_some_and(|m| !m.is_empty()));

        let r = app.handle(&req("POST", "/api/devices", r#"{"name":"","mac":"aa:bb:cc:dd:ee:ff","ip":"192.168.0.10"}"#));
        let v = body_json(&r);
        assert_eq!((r.status, v["code"].as_str(), v["params"]["max"].as_str()), (400, Some("name_length"), Some("64")));

        app.handle(&req("POST", "/api/devices", ADD));
        let r = app.handle(&req("POST", "/api/devices", ADD));
        let v = body_json(&r);
        assert_eq!((r.status, v["code"].as_str()), (409, Some("mac_duplicate")));
        assert!(v["params"]["name"].as_str().is_some());
    }

    /// 画面は CSP(インラインのスクリプト・スタイルを禁止)の下で動かすので、それを破る書き方をしていないか見る。
    #[test]
    fn web_ui_is_csp_clean() {
        let html = include_str!("../web/index.html");
        let js = include_str!("../web/app.js").to_string() + include_str!("../web/i18n.js");
        assert!(!html.contains(" style="));
        assert!(!html.contains("<style"));
        assert!(!html.contains("onclick=") && !html.contains("onsubmit="));
        assert!(!html.lines().any(|l| l.contains("<script") && !l.contains("src=")));
        for banned in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval(", "new Function"] {
            assert!(!js.contains(banned), "{banned}");
        }
    }

    #[test]
    fn sleep_needs_a_tailnet_address_and_validates_settings() {
        let app = app("sleep");
        let created = app.handle(&req("POST", "/api/devices", ADD));
        let id = body_json(&created)["id"].as_u64().unwrap();
        assert_eq!(body_json(&created)["power"], "hibernate");
        assert!(body_json(&created).get("tailnet_ip").is_none());

        assert_eq!(app.handle(&req("POST", &format!("/api/devices/{id}/sleep"), "{}")).status, 409);
        assert_eq!(app.handle(&req("POST", "/api/devices/99/sleep", "{}")).status, 404);

        let patch = |body: &str| app.handle(&req("PATCH", &format!("/api/devices/{id}"), body));
        let ok = patch(r#"{"tailnet_ip":"100.84.187.35","power":"sleep"}"#);
        assert_eq!(ok.status, 200);
        assert_eq!((body_json(&ok)["tailnet_ip"].as_str(), body_json(&ok)["power"].as_str()), (Some("100.84.187.35"), Some("sleep")));
        for bad in [r#"{"tailnet_ip":"192.168.0.5"}"#, r#"{"tailnet_ip":"x"}"#, r#"{"power":"reboot"}"#] {
            assert_eq!(patch(bad).status, 400, "{bad}");
        }
        assert_eq!(patch(r#"{"tailnet_ip":""}"#).status, 200);
        assert_eq!(app.handle(&req("POST", &format!("/api/devices/{id}/sleep"), "{}")).status, 409);
    }

    #[test]
    fn rejects_malformed_requests() {
        let app = app("malformed");
        for body in [
            "not json",
            r#"{"name":"a","mac":"zz","ip":"192.168.0.2"}"#,
            r#"{"name":"a","mac":"02:00:00:00:00:01","ip":"192.168.0.2","extra":1}"#,
            r#"{"name":"a","mac":"02:00:00:00:00:01","ip":"not-an-ip"}"#,
            r#"{"name":"a","mac":"02:00:00:00:00:01","ip":"8.8.8.8"}"#,
        ] {
            assert_eq!(app.handle(&req("POST", "/api/devices", body)).status, 400, "{body}");
        }
        assert_eq!(app.handle(&req("PATCH", "/api/devices/abc", "{}")).status, 404);
        assert_eq!(app.handle(&req("POST", "/api/devices/99/wake", "{}")).status, 404);
        assert_eq!(app.handle(&req("GET", "/nope", "")).status, 404);
    }
}
