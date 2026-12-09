//! リモート・パフォーマンス閲覧。
//!
//! 同一 LAN 内の MiniTask 同士で、パフォーマンスタブのスナップショットを
//! 読み取り専用で共有する。HTTP/1.1 + JSON、Bearer トークン認証。
//!
//! - 公開側: 既存の collector が更新する `SysLoad` を最新 1 件だけ保持し、
//!   `GET /api/v1/perf` で返す。
//! - 閲覧側: `/api/v1/perf` を一定間隔で取得し、`seq` が進んだときだけ UI に渡す。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::process::SysLoad;

pub const PROTOCOL: u32 = 1;
pub const DEFAULT_PORT: u16 = 47777;

const MAX_REQUEST_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 16;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const SERVER_STACK: usize = 1024 * 1024;
const CLIENT_STACK: usize = 512 * 1024;

/// ローカルの IPv4 アドレス 1 件。`interface` はインターフェイス名。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalAddress {
    pub interface: String,
    pub address: String,
}

/// 設定に保存する接続先。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteTarget {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub token: String,
}

impl RemoteTarget {
    pub fn validate(&self) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("名前を入力してください".to_owned());
        }
        if name.chars().any(|c| c == '\t' || c == '\r' || c == '\n') {
            return Err("名前にタブ・改行は使用できません".to_owned());
        }
        let host = self.host.trim();
        if host.is_empty() {
            return Err("ホスト名または IP アドレスを入力してください".to_owned());
        }
        if host.chars().any(|c| c.is_whitespace() || c == ':') {
            return Err("ホスト名に空白や ':' は使用できません".to_owned());
        }
        if self.port < 1024 {
            return Err("ポートは 1024 以上にしてください".to_owned());
        }
        if self.token.is_empty() {
            return Err("トークンを入力してください".to_owned());
        }
        if self.token.chars().any(|c| !c.is_ascii_graphic()) {
            return Err("トークンは半角英数字・記号で入力してください".to_owned());
        }
        Ok(())
    }

    fn host_header(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// 公開側の設定。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostConfig {
    pub enabled: bool,
    pub lan: bool,
    pub port: u16,
    pub token: String,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            lan: false,
            port: DEFAULT_PORT,
            token: String::new(),
        }
    }
}

/// 公開側の待受状態。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostStatus {
    Stopped,
    Listening(String),
    Error(String),
}

impl HostStatus {
    pub fn label(&self) -> String {
        match self {
            Self::Stopped => "停止中".to_owned(),
            Self::Listening(addr) => format!("待機中: {addr}"),
            Self::Error(e) => format!("エラー: {e}"),
        }
    }
}

/// collector ワーカーと HTTP サーバーが共有する最新スナップショット。
pub struct HostShared {
    enabled: AtomicBool,
    token: Mutex<String>,
    latest: Mutex<Option<HostedSnapshot>>,
    seq: AtomicU64,
    hostname: String,
}

struct HostedSnapshot {
    seq: u64,
    captured: Instant,
    interval_ms: u32,
    load: Arc<SysLoad>,
}

impl HostShared {
    pub fn new() -> Self {
        let hostname = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".to_owned());
        Self {
            enabled: AtomicBool::new(false),
            token: Mutex::new(String::new()),
            latest: Mutex::new(None),
            seq: AtomicU64::new(0),
            hostname,
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            *self.latest.lock().unwrap() = None;
        }
    }

    pub fn set_token(&self, token: String) {
        *self.token.lock().unwrap() = token;
    }

    fn token(&self) -> String {
        self.token.lock().unwrap().clone()
    }

    fn hostname(&self) -> &str {
        &self.hostname
    }

    /// collector の更新を公開用にコピーする。共有が無効なら何もしない。
    pub fn publish(&self, load: &SysLoad, interval: f32) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let mut sanitized = load.clone();
        sanitize_load(&mut sanitized);
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let snapshot = HostedSnapshot {
            seq,
            captured: Instant::now(),
            interval_ms: (interval.max(0.2) * 1000.0).round().min(u32::MAX as f32) as u32,
            load: Arc::new(sanitized),
        };
        *self.latest.lock().unwrap() = Some(snapshot);
    }

    fn snapshot(&self) -> Option<(u64, Instant, u32, Arc<SysLoad>)> {
        let latest = self.latest.lock().unwrap();
        latest
            .as_ref()
            .map(|s| (s.seq, s.captured, s.interval_ms, Arc::clone(&s.load)))
    }
}

impl Default for HostShared {
    fn default() -> Self {
        Self::new()
    }
}

/// 公開サーバーのライフサイクル管理。
pub struct HostController {
    shared: Arc<HostShared>,
    config: Option<HostConfig>,
    status: Arc<Mutex<HostStatus>>,
    shutdown: Option<Arc<AtomicBool>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl HostController {
    pub fn new(shared: Arc<HostShared>) -> Self {
        Self {
            shared,
            config: None,
            status: Arc::new(Mutex::new(HostStatus::Stopped)),
            shutdown: None,
            join: None,
        }
    }

    pub fn status(&self) -> HostStatus {
        self.status.lock().unwrap().clone()
    }

    /// 設定を反映する。ポートまたは LAN 公開の変更時だけ待受を作り直す。
    pub fn apply(&mut self, config: HostConfig) {
        let same = self.config.as_ref() == Some(&config);
        let running = self.join.as_ref().is_some_and(|join| !join.is_finished());
        if same && (!config.enabled || running) {
            // トークンだけの変更は待受を作り直さずに反映する。
            self.shared.set_token(config.token);
            return;
        }

        let rebind = self
            .config
            .as_ref()
            .map(|old| {
                old.enabled != config.enabled || old.lan != config.lan || old.port != config.port
            })
            .unwrap_or(true);
        self.config = Some(config.clone());
        self.shared.set_enabled(config.enabled);
        self.shared.set_token(config.token.clone());

        if !config.enabled {
            self.stop();
            *self.status.lock().unwrap() = HostStatus::Stopped;
            return;
        }
        if rebind || !running {
            self.stop();
            self.start(config);
        }
    }

    fn start(&mut self, config: HostConfig) {
        let addr = if config.lan {
            format!("0.0.0.0:{}", config.port)
        } else {
            format!("127.0.0.1:{}", config.port)
        };
        let listener = match TcpListener::bind(&addr) {
            Ok(listener) => listener,
            Err(e) => {
                *self.status.lock().unwrap() =
                    HostStatus::Error(format!("{addr} を待ち受けできません: {e}"));
                return;
            }
        };
        let _ = listener.set_nonblocking(true);
        let local = listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| addr.clone());
        *self.status.lock().unwrap() = HostStatus::Listening(local);

        let shared = Arc::clone(&self.shared);
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let status = Arc::clone(&self.status);
        let connections = Arc::new(AtomicUsize::new(0));

        let join = std::thread::Builder::new()
            .name("minitask-remote-server".to_owned())
            .stack_size(SERVER_STACK)
            .spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                                connections.fetch_sub(1, Ordering::SeqCst);
                                let mut stream = stream;
                                write_response(
                                    &mut stream,
                                    "503 Service Unavailable",
                                    b"{\"error\":\"busy\"}",
                                    "application/json",
                                );
                                continue;
                            }
                            let conns = Arc::clone(&connections);
                            let shared = Arc::clone(&shared);
                            let _ = std::thread::Builder::new()
                                .name("minitask-remote-conn".to_owned())
                                .stack_size(SERVER_STACK)
                                .spawn(move || {
                                    let _guard = ConnectionGuard(conns);
                                    handle_connection(stream, shared);
                                });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        Err(_) => break,
                    }
                }
                *status.lock().unwrap() = HostStatus::Stopped;
            })
            .expect("remote server thread");

        self.shutdown = Some(shutdown);
        self.join = Some(join);
    }

    fn stop(&mut self) {
        if let Some(flag) = self.shutdown.take() {
            flag.store(true, Ordering::Relaxed);
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for HostController {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ConnectionGuard(Arc<AtomicUsize>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Serialize)]
struct PerfResponse<'a> {
    protocol: u32,
    app_version: &'a str,
    host: &'a str,
    seq: u64,
    age_ms: u64,
    interval_ms: u32,
    load: &'a SysLoad,
}

/// 閲覧側が受け取るスナップショット。
#[derive(Clone, Debug, Deserialize)]
pub struct PerfEnvelope {
    #[serde(default)]
    pub protocol: u32,
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub age_ms: u64,
    #[serde(default)]
    pub interval_ms: u32,
    #[serde(default)]
    pub load: SysLoad,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteInfo {
    #[serde(default)]
    pub protocol: u32,
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub interval_ms: u32,
}

fn handle_connection(mut stream: TcpStream, shared: Arc<HostShared>) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_nodelay(true);

    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if buf.len() > MAX_REQUEST_BYTES {
            write_response(
                &mut stream,
                "413 Payload Too Large",
                b"{\"error\":\"too_large\"}",
                "application/json",
            );
            return;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if find_bytes(&buf, b"\r\n\r\n").is_some() {
                    break;
                }
            }
            Err(_) => return,
        }
    }

    let Some(head_end) = find_bytes(&buf, b"\r\n\r\n") else {
        write_response(
            &mut stream,
            "400 Bad Request",
            b"{\"error\":\"bad_request\"}",
            "application/json",
        );
        return;
    };
    let Ok(head) = std::str::from_utf8(&buf[..head_end]) else {
        write_response(
            &mut stream,
            "400 Bad Request",
            b"{\"error\":\"bad_encoding\"}",
            "application/json",
        );
        return;
    };

    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/").split('?').next().unwrap_or("/");

    let mut auth = "";
    let mut if_none_match = "";
    let mut accept_encoding = "";
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            let value = value.trim();
            if key.eq_ignore_ascii_case("authorization") {
                auth = value;
            } else if key.eq_ignore_ascii_case("if-none-match") {
                if_none_match = value;
            } else if key.eq_ignore_ascii_case("accept-encoding") {
                accept_encoding = value;
            }
        }
    }
    // 閲覧側が対応している場合だけ deflate で圧縮する。
    let accept_deflate = accept_encoding.split(',').any(|value| {
        value
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .eq_ignore_ascii_case("deflate")
    });

    if method != "GET" {
        write_response(
            &mut stream,
            "405 Method Not Allowed",
            b"{\"error\":\"method\"}",
            "application/json",
        );
        return;
    }

    let token = shared.token();
    if token.is_empty() {
        write_response(
            &mut stream,
            "503 Service Unavailable",
            b"{\"error\":\"no_token\"}",
            "application/json",
        );
        return;
    }
    let supplied = auth
        .split_once(' ')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
        .map(|(_, value)| value.trim())
        .unwrap_or("");
    if !constant_time_eq(supplied.as_bytes(), token.as_bytes()) {
        write_response(
            &mut stream,
            "401 Unauthorized",
            b"{\"error\":\"unauthorized\"}",
            "application/json",
        );
        return;
    }

    match path {
        "/api/v1/ping" => {
            let interval_ms = shared.snapshot().map(|(_, _, i, _)| i).unwrap_or(0);
            let info = RemoteInfo {
                protocol: PROTOCOL,
                app_version: env!("CARGO_PKG_VERSION").to_owned(),
                host: shared.hostname().to_owned(),
                interval_ms,
            };
            send_json(&mut stream, "200 OK", &info, false, "");
        }
        "/api/v1/perf" => {
            let Some((seq, captured, interval_ms, load)) = shared.snapshot() else {
                write_response(
                    &mut stream,
                    "503 Service Unavailable",
                    b"{\"error\":\"not_ready\"}",
                    "application/json",
                );
                return;
            };
            // 同じ seq なら本文を送らず 304 を返す (通信量の削減)。
            let etag = format!("\"{seq}\"");
            if !if_none_match.is_empty()
                && (if_none_match == etag
                    || if_none_match == format!("W/{etag}")
                    || if_none_match == seq.to_string())
            {
                write_response_with(
                    &mut stream,
                    "304 Not Modified",
                    b"",
                    "application/json",
                    &format!("ETag: {etag}\r\n"),
                );
                return;
            }
            let age_ms = captured.elapsed().as_millis().min(u64::MAX as u128) as u64;
            let response = PerfResponse {
                protocol: PROTOCOL,
                app_version: env!("CARGO_PKG_VERSION"),
                host: shared.hostname(),
                seq,
                age_ms,
                interval_ms,
                load: load.as_ref(),
            };
            send_json(
                &mut stream,
                "200 OK",
                &response,
                accept_deflate,
                &format!("ETag: {etag}\r\n"),
            );
        }
        _ => {
            write_response(
                &mut stream,
                "404 Not Found",
                b"{\"error\":\"not_found\"}",
                "application/json",
            );
        }
    }
}

fn send_json<T: Serialize>(
    stream: &mut TcpStream,
    status: &str,
    value: &T,
    compress: bool,
    extra: &str,
) {
    match serde_json::to_vec(value) {
        Ok(body) => {
            if compress {
                let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&body, 6);
                // 圧縮して小さくなる場合だけ使う。
                if compressed.len() < body.len() {
                    write_response_with(
                        stream,
                        status,
                        &compressed,
                        "application/json; charset=utf-8",
                        &format!("{extra}Content-Encoding: deflate\r\n"),
                    );
                    return;
                }
            }
            write_response_with(stream, status, &body, "application/json; charset=utf-8", extra);
        }
        Err(_) => write_response(
            stream,
            "500 Internal Server Error",
            b"{\"error\":\"encode\"}",
            "application/json",
        ),
    }
}

fn write_response(stream: &mut TcpStream, status: &str, body: &[u8], content_type: &str) {
    write_response_with(stream, status, body, content_type, "");
}

fn write_response_with(
    stream: &mut TcpStream,
    status: &str,
    body: &[u8],
    content_type: &str,
    extra: &str,
) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra}Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn finite(value: &mut f32) {
    if !value.is_finite() {
        *value = 0.0;
    }
}

fn finite64(value: &mut f64) {
    if !value.is_finite() {
        *value = 0.0;
    }
}

/// serde_json は NaN / 無限大を往復できないため、公開前に 0 へ丸める。
fn sanitize_load(load: &mut SysLoad) {
    finite(&mut load.cpu);
    finite(&mut load.rom);
    finite(&mut load.gpu);
    finite(&mut load.npu);
    for value in &mut load.core_usage {
        finite(value);
    }
    for (_, value) in &mut load.gpu_engines {
        finite(value);
    }
    for (_, value) in &mut load.npu_engines {
        finite(value);
    }
    for disk in &mut load.disks {
        finite(&mut disk.active_pct);
        finite(&mut disk.response_ms);
        if let Some(smart) = disk.smart.as_mut() {
            let smart = std::sync::Arc::make_mut(smart);
            if let Some(value) = &mut smart.total_reads_gb {
                finite64(value);
            }
            if let Some(value) = &mut smart.total_writes_gb {
                finite64(value);
            }
        }
    }
    for gpu in &mut load.gpus {
        finite(&mut gpu.usage);
        for (_, value) in &mut gpu.engines {
            finite(value);
        }
    }
    for npu in &mut load.npus {
        finite(&mut npu.usage);
        for (_, value) in &mut npu.engines {
            finite(value);
        }
    }
    if let Some(temp) = &mut load.cpu_temp_c {
        finite(temp);
    }
    for temp in load.gpu_temps.iter_mut().flatten() {
        finite(temp);
    }
}

/// 16 バイトの乱数を 32 文字の 16 進トークンにする。
pub fn generate_token() -> Result<String, String> {
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    let mut bytes = [0u8; 16];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(format!("乱数生成に失敗しました (NTSTATUS 0x{status:08X})"));
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// インターフェイスごとのローカル IPv4 アドレスを列挙する。
pub fn local_ipv4_addresses() -> Vec<LocalAddress> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 0u32;
    let status = unsafe {
        GetAdaptersAddresses(
            AF_INET as u32,
            flags,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status != ERROR_BUFFER_OVERFLOW || size == 0 {
        return Vec::new();
    }

    let mut buffer = vec![0u8; size as usize];
    let status = unsafe {
        GetAdaptersAddresses(
            AF_INET as u32,
            flags,
            std::ptr::null(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return Vec::new();
    }

    let mut result = Vec::new();
    let mut current = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !current.is_null() {
        let adapter = unsafe { &*current };
        let mut interface = unsafe { crate::perf::wide_ptr_to_string(adapter.FriendlyName) };
        if interface.is_empty() {
            interface = unsafe { crate::perf::wide_ptr_to_string(adapter.Description) };
        }
        let mut address = adapter.FirstUnicastAddress;
        while !address.is_null() {
            let unicast = unsafe { &*address };
            if !unicast.Address.lpSockaddr.is_null() {
                let sockaddr_in = unsafe { &*unicast.Address.lpSockaddr.cast::<SOCKADDR_IN>() };
                if sockaddr_in.sin_family == AF_INET {
                    let ip = crate::netadapter::inet_ntop(
                        AF_INET,
                        &sockaddr_in.sin_addr as *const _ as *const std::ffi::c_void,
                    );
                    let valid = !ip.is_empty()
                        && ip != "0.0.0.0"
                        && !ip.starts_with("127.")
                        && !result.iter().any(|value: &LocalAddress| {
                            value.address == ip && value.interface == interface
                        });
                    if valid {
                        result.push(LocalAddress {
                            interface: if interface.is_empty() {
                                "インターフェイス".to_owned()
                            } else {
                                interface.clone()
                            },
                            address: ip,
                        });
                    }
                }
            }
            address = unicast.Next;
        }
        current = adapter.Next;
    }
    result
}

/// ルーティング用に、実際に通信へ使われそうな IPv4 アドレスを返す。
/// UDP の connect はパケットを送らないため、外部への通信は発生しない。
pub fn local_ipv4() -> Option<String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    if socket.connect("8.8.8.8:80").is_err() && socket.connect("1.1.1.1:80").is_err() {
        return None;
    }
    socket
        .local_addr()
        .ok()
        .map(|addr| addr.ip().to_string())
        .filter(|ip| ip != "0.0.0.0")
}

/// プライベートネットワーク向けの受信規則を追加する。管理者権限が必要。
pub fn ensure_firewall_rule(port: u16) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const RULE: &str = "MiniTask Remote";

    let exe = std::env::current_exe()
        .map_err(|e| format!("実行ファイルのパスを取得できません: {e}"))?
        .to_string_lossy()
        .to_string();

    // ポート変更に追従できるよう、同名の既存規則を消してから追加する。
    let _ = std::process::Command::new("netsh")
        .args([
            "advfirewall",
            "firewall",
            "delete",
            "rule",
            &format!("name={RULE}"),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .status();

    let status = std::process::Command::new("netsh")
        .args([
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &format!("name={RULE}"),
            "dir=in",
            "action=allow",
            "protocol=TCP",
            &format!("localport={port}"),
            &format!("program={exe}"),
            "profile=private",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("netsh を実行できません: {e}"))?;

    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "netsh が失敗しました (終了コード {:?})。管理者権限を確認してください。",
            status.code()
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemotePhase {
    Connecting,
    Connected,
    Error,
}

/// UI スレッドが参照する閲覧状態。
#[derive(Clone, Debug)]
pub struct ClientState {
    pub phase: RemotePhase,
    pub host: String,
    pub app_version: String,
    pub interval_ms: u32,
    pub server_age_ms: u64,
    pub rtt_ms: u64,
    pub seq: u64,
    pub load: Option<Arc<SysLoad>>,
    pub received_at: Option<Instant>,
    pub error: Option<String>,
}

impl ClientState {
    fn connecting(target: &RemoteTarget) -> Self {
        Self {
            phase: RemotePhase::Connecting,
            host: target.host.clone(),
            app_version: String::new(),
            interval_ms: 0,
            server_age_ms: 0,
            rtt_ms: 0,
            seq: 0,
            load: None,
            received_at: None,
            error: None,
        }
    }

    fn with_error(&self, message: String) -> Self {
        let mut next = self.clone();
        next.phase = RemotePhase::Error;
        next.error = Some(message);
        next
    }

    /// 304 (内容に変更なし) を受けたときの状態。受信済みデータはそのまま保持する。
    fn with_not_modified(&self, rtt_ms: u64) -> Self {
        let mut next = self.clone();
        next.phase = RemotePhase::Connected;
        next.rtt_ms = rtt_ms;
        next.error = None;
        next
    }

    /// 相手側で更新が止まっていると推定できる経過時間 (ミリ秒)。
    pub fn effective_age_ms(&self) -> u64 {
        self.server_age_ms
            + self
                .received_at
                .map(|at| at.elapsed().as_millis().min(u64::MAX as u128) as u64)
                .unwrap_or(0)
    }
}

enum ClientCmd {
    SetInterval(f32),
    SetPaused(bool),
    RefreshNow,
    Stop,
}

/// 閲覧用クライアント。切断は Drop で行う。
pub struct RemoteClient {
    cmd_tx: Sender<ClientCmd>,
    state: Arc<Mutex<Arc<ClientState>>>,
    target: RemoteTarget,
}

impl RemoteClient {
    pub fn start(
        ctx: egui::Context,
        target: RemoteTarget,
        interval: f32,
        paused: bool,
        active: Arc<AtomicBool>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(Arc::new(ClientState::connecting(&target))));
        let shared = Arc::clone(&state);
        let worker_target = target.clone();
        std::thread::Builder::new()
            .name("minitask-remote-client".to_owned())
            .stack_size(CLIENT_STACK)
            .spawn(move || {
                run_client(ctx, worker_target, cmd_rx, shared, interval, paused, active);
            })
            .expect("remote client thread");
        Self {
            cmd_tx,
            state,
            target,
        }
    }

    pub fn state(&self) -> Arc<ClientState> {
        self.state.lock().unwrap().clone()
    }

    pub fn target(&self) -> &RemoteTarget {
        &self.target
    }

    pub fn set_interval(&self, interval: f32) {
        let _ = self.cmd_tx.send(ClientCmd::SetInterval(interval));
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.cmd_tx.send(ClientCmd::SetPaused(paused));
    }

    pub fn refresh_now(&self) {
        let _ = self.cmd_tx.send(ClientCmd::RefreshNow);
    }
}

impl Drop for RemoteClient {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(ClientCmd::Stop);
    }
}

fn backoff(failures: u32) -> Duration {
    match failures {
        0 | 1 => Duration::from_secs(1),
        2 => Duration::from_secs(2),
        _ => Duration::from_secs(5),
    }
}

fn publish_state(slot: &Mutex<Arc<ClientState>>, state: &ClientState) {
    *slot.lock().unwrap() = Arc::new(state.clone());
}

fn poll_delay(local: Duration, host_interval_ms: u32) -> Duration {
    // 相手は interval_ms ごとにしか更新しないため、それより細かく問い合わせない。
    if host_interval_ms >= 200 {
        local.max(Duration::from_millis(host_interval_ms as u64))
    } else {
        local
    }
}

fn run_client(
    ctx: egui::Context,
    target: RemoteTarget,
    cmd_rx: Receiver<ClientCmd>,
    state: Arc<Mutex<Arc<ClientState>>>,
    mut interval: f32,
    mut paused: bool,
    active: Arc<AtomicBool>,
) {
    let mut interval_dur = Duration::from_secs_f32(interval.max(0.2));
    let mut next_fetch = Instant::now();
    let mut failures = 0u32;
    let mut current = ClientState::connecting(&target);
    let mut was_active = false;
    publish_state(&state, &current);

    loop {
        let active_now = active.load(Ordering::Relaxed);
        if active_now && !was_active {
            // ウィンドウ/パフォーマンスタブに戻ったら待たずに取得する。
            next_fetch = Instant::now();
            failures = 0;
        }
        was_active = active_now;

        if active_now && !paused && Instant::now() >= next_fetch {
            let started = Instant::now();
            match fetch_perf(&target, current.seq) {
                Ok(PerfFetch::Modified(envelope)) => {
                    if envelope.protocol != PROTOCOL {
                        current = current.with_error(format!(
                            "プロトコルが一致しません（相手 {} / 自分 {}）。お互いの MiniTask を更新してください。",
                            envelope.protocol, PROTOCOL
                        ));
                        failures = failures.saturating_add(1);
                        next_fetch = Instant::now() + backoff(failures);
                    } else {
                        let rtt_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                        let host_interval = envelope.interval_ms;
                        current = ClientState {
                            phase: RemotePhase::Connected,
                            host: if envelope.host.is_empty() {
                                target.host.clone()
                            } else {
                                envelope.host
                            },
                            app_version: envelope.app_version,
                            interval_ms: envelope.interval_ms,
                            server_age_ms: envelope.age_ms,
                            rtt_ms,
                            seq: envelope.seq,
                            load: Some(Arc::new(envelope.load)),
                            received_at: Some(Instant::now()),
                            error: None,
                        };
                        failures = 0;
                        next_fetch = Instant::now() + poll_delay(interval_dur, host_interval);
                    }
                }
                Ok(PerfFetch::NotModified) => {
                    let rtt_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    let host_interval = current.interval_ms;
                    current = current.with_not_modified(rtt_ms);
                    failures = 0;
                    next_fetch = Instant::now() + poll_delay(interval_dur, host_interval);
                }
                Err(e) => {
                    current = current.with_error(e);
                    failures = failures.saturating_add(1);
                    next_fetch = Instant::now() + backoff(failures);
                }
            }
            publish_state(&state, &current);
            ctx.request_repaint();
        }

        let wait = if !active_now {
            // ウィンドウが閉じている/見えていない間は同期しない。
            Duration::from_millis(500)
        } else if paused {
            Duration::from_secs(3600)
        } else {
            next_fetch
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(20))
        };
        match cmd_rx.recv_timeout(wait) {
            Ok(ClientCmd::SetInterval(value)) => {
                interval = value.max(0.2);
                interval_dur = Duration::from_secs_f32(interval);
            }
            Ok(ClientCmd::SetPaused(value)) => {
                if paused && !value {
                    next_fetch = Instant::now();
                }
                paused = value;
            }
            Ok(ClientCmd::RefreshNow) => {
                failures = 0;
                next_fetch = Instant::now();
            }
            Ok(ClientCmd::Stop) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[derive(Debug)]
enum PerfFetch {
    Modified(PerfEnvelope),
    NotModified,
}

fn fetch_perf(target: &RemoteTarget, last_seq: u64) -> Result<PerfFetch, String> {
    let etag = (last_seq > 0).then_some(last_seq);
    let response = http_get(target, "/api/v1/perf", etag)?;
    match response.status {
        200 => serde_json::from_slice::<PerfEnvelope>(&response.body)
            .map(PerfFetch::Modified)
            .map_err(|e| format!("相手の応答を解析できません: {e}")),
        304 => Ok(PerfFetch::NotModified),
        401 => Err("トークンが違います。相手 PC のトークンを確認してください。".to_owned()),
        404 => {
            Err("相手がリモート閲覧に対応していません（MiniTask の更新が必要です）。".to_owned())
        }
        503 => Err("相手側のデータがまだ準備できていません。".to_owned()),
        code => Err(format!("相手が HTTP {code} を返しました。")),
    }
}

/// 接続テスト用。成功時は情報と往復時間 (ms) を返す。
pub fn ping(target: &RemoteTarget) -> Result<(RemoteInfo, u64), String> {
    let started = Instant::now();
    let response = http_get(target, "/api/v1/ping", None)?;
    match response.status {
        200 => {
            let info = serde_json::from_slice::<RemoteInfo>(&response.body)
                .map_err(|e| format!("相手の応答を解析できません: {e}"))?;
            let rtt_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            Ok((info, rtt_ms))
        }
        401 => Err("トークンが違います。".to_owned()),
        404 => Err("相手がリモート閲覧に対応していません。".to_owned()),
        503 => Err("相手側の準備ができていません。".to_owned()),
        code => Err(format!("相手が HTTP {code} を返しました。")),
    }
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
    #[allow(dead_code)]
    compressed: bool,
}

fn http_get(
    target: &RemoteTarget,
    path: &str,
    etag: Option<u64>,
) -> Result<HttpResponse, String> {
    let addrs = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| format!("ホスト名を解決できません: {e}"))?;

    let mut last_error = None;
    let mut stream = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(value) => {
                stream = Some(value);
                break;
            }
            Err(e) => last_error = Some(e),
        }
    }
    let Some(mut stream) = stream else {
        return Err(match last_error {
            Some(e) => format!("接続できません: {e}"),
            None => "接続先が見つかりません".to_owned(),
        });
    };

    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_nodelay(true);

    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nAccept-Encoding: deflate\r\nConnection: close\r\n",
        target.host_header(),
        target.token
    );
    if let Some(seq) = etag {
        request.push_str(&format!("If-None-Match: \"{seq}\"\r\n"));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("送信できません: {e}"))?;
    let _ = stream.flush();

    let mut response = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                response.extend_from_slice(&chunk[..n]);
                if response.len() > MAX_RESPONSE_BYTES {
                    return Err("相手の応答が大きすぎます".to_owned());
                }
            }
            Err(e) => return Err(format!("受信できません: {e}")),
        }
    }

    let Some(head_end) = find_bytes(&response, b"\r\n\r\n") else {
        return Err("相手の応答が不正です".to_owned());
    };
    let head = std::str::from_utf8(&response[..head_end])
        .map_err(|_| "相手の応答が不正です".to_owned())?;
    let status_line = head.split("\r\n").next().unwrap_or("");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| "相手の応答が不正です".to_owned())?;
    let mut encoding = "";
    for line in head.split("\r\n").skip(1) {
        if let Some((key, value)) = line.split_once(':') {
            if key.trim().eq_ignore_ascii_case("content-encoding") {
                encoding = value.trim();
            }
        }
    }
    let raw = &response[head_end + 4..];
    let compressed = encoding.eq_ignore_ascii_case("deflate");
    let body = if compressed {
        miniz_oxide::inflate::decompress_to_vec_zlib(raw)
            .map_err(|e| format!("応答を展開できません: {e}"))?
    } else {
        raw.to_vec()
    };
    if body.len() > MAX_RESPONSE_BYTES {
        return Err("相手の応答が大きすぎます".to_owned());
    }
    Ok(HttpResponse {
        status: code,
        body,
        compressed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{DiskInfo, GpuInfo};

    fn sample_load() -> SysLoad {
        let mut load = SysLoad {
            cpu: 12.5,
            mem_total: 16 * 1024 * 1024 * 1024,
            mem_used: 8 * 1024 * 1024 * 1024,
            core_usage: vec![10.0, 20.0],
            cpu_brand: "Test CPU".to_owned(),
            logical_cores: 2,
            ..SysLoad::default()
        };
        let mut disk = DiskInfo::default();
        disk.id = "0".to_owned();
        disk.label = "ディスク 0".to_owned();
        disk.active_pct = 42.0;
        disk.read_bps = 1024;
        load.disks.push(disk);
        let mut gpu = GpuInfo::default();
        gpu.id = "0".to_owned();
        gpu.usage = 25.0;
        load.gpus.push(gpu);
        load
    }

    fn listening_port(host: &HostController) -> u16 {
        match host.status() {
            HostStatus::Listening(addr) => addr
                .rsplit(':')
                .next()
                .and_then(|value| value.parse::<u16>().ok())
                .expect("port"),
            other => panic!("not listening: {other:?}"),
        }
    }

    fn start_host(token: &str) -> (HostController, RemoteTarget) {
        let shared = Arc::new(HostShared::new());
        shared.set_enabled(true);
        shared.set_token(token.to_owned());
        shared.publish(&sample_load(), 1.0);

        let mut host = HostController::new(Arc::clone(&shared));
        host.apply(HostConfig {
            enabled: true,
            lan: false,
            port: 0,
            token: token.to_owned(),
        });
        let port = listening_port(&host);
        let target = RemoteTarget {
            name: "test".to_owned(),
            host: "127.0.0.1".to_owned(),
            port,
            token: token.to_owned(),
        };
        (host, target)
    }

    #[test]
    fn token_is_32_hex() {
        let token = generate_token().expect("token");
        assert_eq!(token.len(), 32);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn server_rejects_unknown_path() {
        let (_host, target) = start_host("test-token");
        let response = http_get(&target, "/api/v1/nope", None).expect("request");
        assert_eq!(response.status, 404);
    }

    #[test]
    fn poll_delay_respects_host_interval() {
        let local = Duration::from_millis(500);
        assert_eq!(poll_delay(local, 0), local);
        assert_eq!(poll_delay(local, 1000), Duration::from_millis(1000));
        assert_eq!(
            poll_delay(Duration::from_millis(2000), 1000),
            Duration::from_millis(2000)
        );
    }

    #[test]
    fn sanitize_replaces_non_finite() {
        let mut load = sample_load();
        load.cpu = f32::NAN;
        load.core_usage[0] = f32::INFINITY;
        load.gpu_temps.push(Some(f32::NEG_INFINITY));
        sanitize_load(&mut load);
        assert_eq!(load.cpu, 0.0);
        assert_eq!(load.core_usage[0], 0.0);
        assert_eq!(load.gpu_temps[0], Some(0.0));
    }

    #[test]
    fn json_roundtrip() {
        let load = sample_load();
        let response = PerfResponse {
            protocol: PROTOCOL,
            app_version: "0.0.0",
            host: "TEST-PC",
            seq: 7,
            age_ms: 3,
            interval_ms: 1000,
            load: &load,
        };
        let bytes = serde_json::to_vec(&response).expect("encode");
        let envelope: PerfEnvelope = serde_json::from_slice(&bytes).expect("decode");
        assert_eq!(envelope.protocol, PROTOCOL);
        assert_eq!(envelope.seq, 7);
        assert_eq!(envelope.load.cpu, 12.5);
        assert_eq!(envelope.load.disks.len(), 1);
        assert_eq!(envelope.load.disks[0].label, "ディスク 0");
        assert!(envelope.load.disks[0].smart.is_none());
    }

    #[test]
    fn smart_roundtrip() {
        use crate::smart::{SmartAttribute, SmartInfo, SmartStatus};

        let mut load = sample_load();
        load.disks[0].smart = Some(Arc::new(SmartInfo {
            available: true,
            model: "SAMSUNG SSD".to_owned(),
            serial: "S12345".to_owned(),
            firmware: "1.0".to_owned(),
            interface: "NVMe".to_owned(),
            health_pct: Some(97),
            temperature_c: Some(42),
            status: SmartStatus::Good,
            power_on_hours: Some(1234),
            power_cycles: Some(56),
            total_reads_gb: Some(1234.5),
            total_writes_gb: Some(6789.0),
            attributes: vec![SmartAttribute {
                id: 5,
                name: "Reallocated".to_owned(),
                current: 100,
                worst: 100,
                threshold: 10,
                raw: 0,
                raw_text: "0".to_owned(),
            }],
            extra: vec![("Media".to_owned(), "SSD".to_owned())],
        }));
        let response = PerfResponse {
            protocol: PROTOCOL,
            app_version: "0.0.0",
            host: "TEST-PC",
            seq: 1,
            age_ms: 0,
            interval_ms: 1000,
            load: &load,
        };
        let bytes = serde_json::to_vec(&response).expect("encode");
        let envelope: PerfEnvelope = serde_json::from_slice(&bytes).expect("decode");
        let smart = envelope.load.disks[0].smart.as_ref().expect("smart");
        assert!(smart.available);
        assert_eq!(smart.model, "SAMSUNG SSD");
        assert_eq!(smart.serial, "S12345");
        assert_eq!(smart.health_pct, Some(97));
        assert_eq!(smart.temperature_c, Some(42));
        assert_eq!(smart.status, SmartStatus::Good);
        assert_eq!(smart.power_on_hours, Some(1234));
        assert_eq!(smart.total_writes_gb, Some(6789.0));
        assert_eq!(smart.attributes.len(), 1);
        assert_eq!(smart.attributes[0].id, 5);
        assert_eq!(smart.extra[0].0, "Media");
    }

    #[test]
    fn server_auth_and_fetch() {
        let token = "test-token";
        let (_host, target) = start_host(token);

        let envelope = match fetch_perf(&target, 0).expect("fetch") {
            PerfFetch::Modified(envelope) => envelope,
            PerfFetch::NotModified => panic!("first fetch must return data"),
        };
        assert_eq!(envelope.load.cpu, 12.5);
        assert!(!envelope.host.is_empty());

        // 同じ seq を送ると本文なしの 304 が返る。
        let cached = http_get(&target, "/api/v1/perf", Some(envelope.seq)).expect("304");
        assert_eq!(cached.status, 304);
        assert!(cached.body.is_empty());
        assert!(matches!(
            fetch_perf(&target, envelope.seq),
            Ok(PerfFetch::NotModified)
        ));

        // 圧縮された応答でも JSON として読める。
        let fresh = http_get(&target, "/api/v1/perf", None).expect("fresh");
        let parsed: PerfEnvelope = serde_json::from_slice(&fresh.body).expect("parse");
        assert_eq!(parsed.seq, envelope.seq);

        let (info, _) = ping(&target).expect("ping");
        assert_eq!(info.protocol, PROTOCOL);
        assert!(!info.host.is_empty());

        let wrong = RemoteTarget {
            token: "wrong-token".to_owned(),
            ..target.clone()
        };
        assert!(fetch_perf(&wrong, 0).unwrap_err().contains("トークン"));
    }
}
