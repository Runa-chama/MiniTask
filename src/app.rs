//! アプリ本体: 状態管理と UI 描画。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    Arc, Mutex,
    mpsc::{self, Receiver, Sender},
};
use std::time::{Duration, Instant};

use egui::{Color32, RichText, Vec2};
use egui_extras::{Column, TableBuilder};

use crate::icon::{self, IconCache};
use crate::integration;
use crate::net::NetSession;
use crate::process::{self, FastMetrics, ProcCollector, ProcRow, SysLoad};
use crate::remote::{
    HostConfig, HostController, HostShared, LocalAddress, RemoteClient, RemoteInfo, RemotePhase,
    RemoteTarget,
};
use crate::settings::AppSettings;
use crate::startup::{self, StartupEntry};
use crate::util::{self, HISTORY_LEN, Palette};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Processes,
    Performance,
    Startup,
}

/// 更新チェック / ダウンロードの結果を UI スレッドへ渡す。
enum UpdateMsg {
    Check(Option<crate::update::UpdateInfo>),
    Download(Result<std::path::PathBuf, String>),
}

/// パフォーマンスタブで選択中のメトリクス。
/// ディスク / GPU / NPU はデバイス ID を持ち、切断時は自動的に別の項目へ切り替わる。
#[derive(Clone, PartialEq, Eq)]
enum PerfSel {
    Cpu,
    Ram,
    /// 空 ID は「最初のディスク」を表す (起動時フック用)
    Disk(String),
    Gpu(String),
    Npu(String),
    /// ネットワーク アダプター (PDH インスタンス名)
    Net(String),
}

/// CPU グラフの表示モード (グラフ種別の切替)。
#[derive(Clone, Copy, PartialEq, Eq)]
enum CpuGraphMode {
    Overall,
    PerCore,
}

/// デバイス履歴に 1 サンプル追加。alpha < 1 のとき EMA 平滑化を行う。
fn push_device_hist(hists: &mut Vec<(String, VecDeque<f32>)>, id: &str, value: f32, alpha: f32) {
    let hist = match hists.iter_mut().find(|(k, _)| k == id) {
        Some((_, h)) => h,
        None => {
            hists.push((id.to_owned(), VecDeque::new()));
            &mut hists.last_mut().unwrap().1
        }
    };
    let smoothed = smooth_value(hist.back().copied(), value, alpha);
    hist.push_back(smoothed);
    while hist.len() > HISTORY_LEN + 2 {
        hist.pop_front();
    }
}

/// EMA 平滑化 (alpha = 1 なら生値)。更新間隔から時定数で alpha を決める。
fn smooth_value(prev: Option<f32>, value: f32, alpha: f32) -> f32 {
    match prev {
        Some(p) if alpha < 1.0 => p + (value - p) * alpha,
        _ => value,
    }
}

/// デバイス履歴を検索 (見つからなければ空の履歴)。
fn find_hist<'a>(
    hists: &'a [(String, VecDeque<f32>)],
    id: &str,
    empty: &'a VecDeque<f32>,
) -> &'a VecDeque<f32> {
    hists
        .iter()
        .find(|(k, _)| k == id)
        .map(|(_, h)| h)
        .unwrap_or(empty)
}

/// プロセス一覧の列。タブの右クリックメニューで表示/非表示を切り替える。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ColumnKind {
    Name,
    Status,
    Pid,
    Cpu,
    Mem,
    NetRecv,
    NetSent,
    IoRead,
    IoWrite,
    Gpu,
    User,
    Start,
    Exe,
    Cmd,
}

impl ColumnKind {
    const ALL: [Self; 14] = [
        Self::Name,
        Self::Status,
        Self::Pid,
        Self::Cpu,
        Self::Mem,
        Self::NetRecv,
        Self::NetSent,
        Self::IoRead,
        Self::IoWrite,
        Self::Gpu,
        Self::User,
        Self::Start,
        Self::Exe,
        Self::Cmd,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Name => "名前",
            Self::Status => "状態",
            Self::Pid => "PID",
            Self::Cpu => "CPU",
            Self::Mem => "メモリ",
            Self::NetRecv => "ネット受信",
            Self::NetSent => "ネット送信",
            Self::IoRead => "I/O 読取",
            Self::IoWrite => "I/O 書込",
            Self::Gpu => "GPU",
            Self::User => "ユーザー",
            Self::Start => "開始時刻",
            Self::Exe => "パス",
            Self::Cmd => "コマンドライン",
        }
    }

    fn is_numeric(self) -> bool {
        !matches!(
            self,
            Self::Name | Self::Status | Self::User | Self::Exe | Self::Cmd
        )
    }

    fn spec(self) -> Column {
        match self {
            Self::Name => Column::auto().at_least(180.0).clip(true),
            Self::Status => Column::initial(80.0).clip(true),
            Self::Pid => Column::initial(60.0).clip(true),
            Self::Cpu => Column::initial(64.0).clip(true),
            Self::Mem => Column::initial(88.0).clip(true),
            Self::NetRecv => Column::initial(92.0).clip(true),
            Self::NetSent => Column::initial(92.0).clip(true),
            Self::IoRead => Column::initial(88.0).clip(true),
            Self::IoWrite => Column::initial(88.0).clip(true),
            Self::Gpu => Column::initial(64.0).clip(true),
            Self::User => Column::initial(110.0).clip(true),
            Self::Start => Column::initial(126.0).clip(true),
            Self::Exe => Column::auto().at_least(220.0).clip(true),
            Self::Cmd => Column::auto().at_least(260.0).clip(true),
        }
    }

    fn render(self, ui: &mut egui::Ui, row: &ProcRow, pal: &Palette) {
        match self {
            Self::Name => {
                ui.label(&row.name);
            }
            Self::Status => {
                let color = if row.status == "実行中" {
                    ui.visuals().weak_text_color()
                } else {
                    pal.warn
                };
                ui.label(RichText::new(&row.status).size(12.0).color(color));
            }
            Self::Pid => util::num_cell(ui, row.pid.to_string(), None),
            Self::Cpu => util::num_cell(
                ui,
                format!("{:.1}%", row.cpu),
                util::cpu_color(row.cpu, pal),
            ),
            Self::Mem => util::num_cell(ui, util::fmt_bytes(row.mem), None),
            Self::NetRecv => util::num_cell(
                ui,
                util::fmt_rate(row.net_recv),
                (row.net_recv > 0).then_some(pal.net_recv),
            ),
            Self::NetSent => util::num_cell(
                ui,
                util::fmt_rate(row.net_sent),
                (row.net_sent > 0).then_some(pal.net_send),
            ),
            Self::IoRead => util::num_cell(ui, util::fmt_rate(row.io_read), None),
            Self::IoWrite => util::num_cell(ui, util::fmt_rate(row.io_write), None),
            Self::Gpu => util::num_cell(
                ui,
                if row.gpu > 0.0 {
                    format!("{:.1}%", row.gpu)
                } else {
                    "—".to_owned()
                },
                util::cpu_color(row.gpu, pal),
            ),
            Self::User => {
                ui.label(&row.user);
            }
            Self::Start => {
                ui.label(
                    RichText::new(util::fmt_time(row.start_time))
                        .monospace()
                        .size(12.0),
                );
            }
            Self::Exe => {
                ui.label(RichText::new(&row.exe).size(12.0));
            }
            Self::Cmd => {
                ui.label(RichText::new(&row.cmd).size(12.0));
            }
        }
    }
}

enum CollectorCmd {
    SetInterval(f32),
    SetPaused(bool),
    SetAnimating(bool),
    RefreshNow,
    RefreshSmart(String),
}

enum CollectorMsg {
    Refresh { rows: Vec<ProcRow>, load: SysLoad },
    Fast(FastMetrics),
}

struct CollectorSmartMsg {
    id: String,
    info: Arc<crate::smart::SmartInfo>,
}

struct CollectorWorker {
    cmd_tx: Sender<CollectorCmd>,
    /// 最新1件だけを保持する単一スロット。UI の消費が遅れても古い結果は積み重ならない。
    snapshot: Arc<Mutex<Option<CollectorMsg>>>,
    smart_rx: Receiver<CollectorSmartMsg>,
}

fn publish_snapshot(slot: &Mutex<Option<CollectorMsg>>, msg: CollectorMsg) {
    let old = {
        let mut current = slot.lock().unwrap();
        current.replace(msg)
    };
    // 古い大型スナップショットの破棄はロックを解放した後で行う。
    drop(old);
}

fn spawn_collector_worker(
    ctx: egui::Context,
    interval: f32,
    paused: bool,
    animating: bool,
    host_shared: Arc<HostShared>,
) -> CollectorWorker {
    let (cmd_tx, cmd_rx) = mpsc::channel::<CollectorCmd>();
    let snapshot = Arc::new(Mutex::new(None::<CollectorMsg>));
    let worker_snapshot = Arc::clone(&snapshot);
    let (smart_tx, smart_rx) = mpsc::channel::<CollectorSmartMsg>();
    std::thread::Builder::new()
        .name("minitask-collector".to_owned())
        .stack_size(1024 * 1024)
        .spawn(move || {
            collector_worker_loop(
                ctx,
                cmd_rx,
                worker_snapshot,
                smart_tx,
                interval,
                paused,
                animating,
                host_shared,
            )
        })
        .expect("collector thread");
    CollectorWorker {
        cmd_tx,
        snapshot,
        smart_rx,
    }
}

fn collector_worker_loop(
    ctx: egui::Context,
    cmd_rx: Receiver<CollectorCmd>,
    snapshot: Arc<Mutex<Option<CollectorMsg>>>,
    smart_tx: Sender<CollectorSmartMsg>,
    mut interval: f32,
    mut paused: bool,
    mut animating: bool,
    host_shared: Arc<HostShared>,
) {
    let mut collector = match ProcCollector::new() {
        Ok(c) => c,
        Err(_) => {
            while cmd_rx.recv().is_ok() {}
            return;
        }
    };

    let (rows, load) = collector.refresh();
    host_shared.publish(&load, interval);
    publish_snapshot(&snapshot, CollectorMsg::Refresh { rows, load });
    ctx.request_repaint();

    let mut last_refresh = Instant::now();
    let mut last_hist_tick = Instant::now();

    loop {
        let timeout = if paused {
            Duration::from_secs(3600)
        } else {
            let refresh_due =
                Duration::from_secs_f32(interval.max(0.2)).saturating_sub(last_refresh.elapsed());
            if animating {
                let fast_due = Duration::from_millis(250).saturating_sub(last_hist_tick.elapsed());
                refresh_due.min(fast_due)
            } else {
                refresh_due
            }
        };

        match cmd_rx.recv_timeout(timeout) {
            Ok(cmd) => {
                let mut pending = vec![cmd];
                while let Ok(c) = cmd_rx.try_recv() {
                    pending.push(c);
                }
                let mut do_refresh = false;
                for c in pending {
                    match c {
                        CollectorCmd::SetInterval(v) => interval = v.max(0.2),
                        CollectorCmd::SetPaused(p) => paused = p,
                        CollectorCmd::SetAnimating(a) => {
                            if a && !animating {
                                last_hist_tick = Instant::now();
                            }
                            animating = a;
                        }
                        CollectorCmd::RefreshNow => do_refresh = true,
                        CollectorCmd::RefreshSmart(id) => {
                            if let Some(info) = collector.refresh_smart(&id) {
                                if smart_tx.send(CollectorSmartMsg { id, info }).is_err() {
                                    return;
                                }
                                ctx.request_repaint();
                            }
                        }
                    }
                }
                if do_refresh {
                    let (rows, load) = collector.refresh();
                    last_refresh = Instant::now();
                    host_shared.publish(&load, interval);
                    publish_snapshot(&snapshot, CollectorMsg::Refresh { rows, load });
                    ctx.request_repaint();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if paused {
            continue;
        }

        let interval_dur = Duration::from_secs_f32(interval.max(0.2));
        if last_refresh.elapsed() >= interval_dur {
            let (rows, load) = collector.refresh();
            last_refresh = Instant::now();
            host_shared.publish(&load, interval);
            publish_snapshot(&snapshot, CollectorMsg::Refresh { rows, load });
            ctx.request_repaint();
        }
        if animating && last_hist_tick.elapsed() >= Duration::from_millis(250) {
            let metrics = collector.refresh_fast();
            last_hist_tick = Instant::now();
            publish_snapshot(&snapshot, CollectorMsg::Fast(metrics));
            ctx.request_repaint();
        }
    }
}

/// 設定画面の「接続先を追加」フォームの入力状態。
#[derive(Clone, Default)]
struct RemoteDraft {
    /// 編集中の接続先インデックス (None = 新規追加)
    edit: Option<usize>,
    name: String,
    host: String,
    port: String,
    token: String,
}

enum RemoteTaskMsg {
    Test(String, Result<(RemoteInfo, u64), String>),
    Firewall(Result<(), String>),
}

pub struct MiniTaskApp {
    collector: CollectorWorker,
    collector_sent_interval: f32,
    collector_sent_paused: bool,
    collector_sent_animating: bool,
    rows: Vec<ProcRow>,
    load: SysLoad,
    /// ローカル PC の最新値 (トレイ表示・リモートから戻ったとき用)
    local_load: SysLoad,
    cpu_hist: VecDeque<f32>,
    /// CPU 温度の推移 (摂氏)
    cpu_temp_hist: VecDeque<f32>,
    mem_hist: VecDeque<f32>,
    /// 物理ディスクごとの読み取り/書き込み履歴 (切断時に自動で破棄)
    disk_active_hist: Vec<(String, VecDeque<f32>)>,
    disk_read_hist: Vec<(String, VecDeque<f32>)>,
    disk_write_hist: Vec<(String, VecDeque<f32>)>,
    gpu_hist: Vec<(String, VecDeque<f32>)>,
    /// GPU 温度の推移 (ID ごと・摂氏)
    gpu_temp_hist: Vec<(String, VecDeque<f32>)>,
    npu_hist: Vec<(String, VecDeque<f32>)>,
    /// ネットワークアダプターごとの受信/送信履歴
    net_recv_hist: Vec<(String, VecDeque<f32>)>,
    net_sent_hist: Vec<(String, VecDeque<f32>)>,
    /// GPU/NPU 専用メモリの履歴 (第2グラフ用)
    gpu_mem_hist: VecDeque<f32>,
    npu_mem_hist: VecDeque<f32>,
    net: Option<NetSession>,
    net_err: Option<String>,

    tab: Tab,
    perf_sel: PerfSel,
    cpu_graph_mode: CpuGraphMode,
    core_hist: Vec<VecDeque<f32>>,
    /// GPU エンジン種別ごとの履歴 (キーは engtype の小文字)
    gpu_engine_hist: Vec<(String, VecDeque<f32>)>,
    /// NPU エンジン種別ごとの履歴
    npu_engine_hist: Vec<(String, VecDeque<f32>)>,
    /// GPU 大グラフに表示する種別 (None = 全体的な使用率)
    gpu_sel: Option<String>,
    /// NPU 大グラフに表示する種別
    npu_sel: Option<String>,
    search: String,
    sort_col: ColumnKind,
    sort_desc: bool,
    selected: Option<u32>,
    columns: [bool; 14],
    interval: f32,
    /// 「更新の速度」メニューによる一時停止中
    paused: bool,
    /// グラフのなめらかなアニメーション補間 (更新の速度メニューから切替)
    graph_animation: bool,
    /// 折れ線(false) / スプライン補間(true)
    graph_spline: bool,
    /// 高速サンプリング (アニメーション補間用) の最終実行時刻
    last_hist_tick: Instant,
    /// パフォーマンス右側の詳細・余白の実測高さ (毎フレーム自動補正)
    perf_overhead: f32,
    last_refresh: Instant,

    confirm_kill: Option<(u32, String)>,
    confirm_kill_tree: Option<(u32, String)>,
    toast: Option<(String, Instant)>,

    startup_entries: Vec<StartupEntry>,
    confirm_delete: Option<StartupEntry>,
    /// 最後に保存した設定 (差分検出用)
    saved_settings: AppSettings,

    // --- 外観・動作 ---
    palette: Palette,
    dark_mode: bool,
    theme_dirty: bool,
    /// ワーキングセットを縮小する予定時刻 (起動直後 / フォント変更後)
    trim_at: Option<Instant>,
    always_on_top: bool,
    startup_tab_mode: u8,
    confirm_kill_setting: bool,
    settings_open: bool,
    settings_page: u8,

    // --- システム統合 ---
    replace_taskmgr: bool,
    tray_icon: bool,
    close_to_tray: bool,
    minimize_to_tray: bool,
    minimize_flag: Arc<AtomicBool>,
    tray_usage_tip: bool,
    autostart: bool,
    start_in_tray: bool,
    start_in_tray_pending: bool,
    /// トレイメニュー「終了」など明示的な終了要求
    exit_requested: bool,
    /// トレイ復帰直後、1フレーム描画してから DWM クロークを解除する
    pending_uncloak: bool,
    last_tray_tip: String,
    last_tray_check: Instant,
    tray_handle: Option<crate::tray::TrayHandle>,
    tray_rx: Option<Receiver<crate::tray::TrayMsg>>,
    ifeo_restore: Option<(String, Instant)>,
    taskmgr_icon: Option<egui::TextureHandle>,

    // --- アップデート ---
    update_rx: Receiver<UpdateMsg>,
    update_tx: Sender<UpdateMsg>,
    update_info: Option<crate::update::UpdateInfo>,
    update_busy: bool,
    update_msg: Option<String>,
    last_update_check: u64,

    // --- 表示設定 / モード ---
    temp_unit: u8,
    font_family: String,
    font_families: Vec<String>,
    font_picker_open: bool,
    font_picker_search: String,
    font_picker_preview: String,
    font_picker_original: String,
    bg_image_path: String,
    bg_fit: u8,
    bg_overlay_alpha: u8,
    bg_texture: Option<egui::TextureHandle>,
    /// 読み込んだ背景画像の元サイズ (縦横比とタイル計算に使う)
    bg_image_size: Vec2,
    window_opacity: u8,
    graph_solo: bool,
    fullscreen: bool,
    /// 直前に検出した最大化状態 (最大化/復元の遷移で再描画取りこぼし対策)
    last_maximized: bool,

    // --- アイコン / SMART ---
    icon_cache: IconCache,
    smart_dialog_disk: Option<String>,

    // --- リモート閲覧 ---
    host: HostController,
    remote_enabled: bool,
    remote_lan: bool,
    remote_port: u16,
    remote_token: String,
    remote_targets: Vec<RemoteTarget>,
    /// 設定画面で変更された公開設定を、閉じたあとに反映する
    remote_host_dirty: bool,
    /// リモート同期を実行してよいか (ウィンドウ表示中 かつ パフォーマンスタブ)
    remote_active: Arc<AtomicBool>,
    /// ウィンドウが最小化/トレイ格納されていないか
    window_open: bool,
    last_window_check: Instant,
    /// 表示中の接続先名 (空 = この PC)
    remote_source: String,
    remote_client: Option<RemoteClient>,
    remote_last_seq: u64,
    remote_sent_interval: f32,
    remote_sent_paused: bool,
    remote_draft: RemoteDraft,
    remote_local_ip: Option<String>,
    remote_local_addresses: Vec<LocalAddress>,
    remote_test: Option<(String, Result<(RemoteInfo, u64), String>)>,
    remote_test_busy: bool,
    remote_fw_msg: Option<String>,
    remote_form_msg: Option<String>,
    remote_qr_cache: Option<(String, egui::TextureHandle)>,
    remote_task_tx: Sender<RemoteTaskMsg>,
    remote_task_rx: Receiver<RemoteTaskMsg>,
}

/// グラフ履歴へのサンプル反映に必要な値のまとまり。
/// 通常リフレッシュ (アニメーションOFF) と高速ティック (ON) の両方で使う。
struct PerfSample {
    cpu: f32,
    core_usage: Vec<f32>,
    mem_pct: f32,
    disks: Vec<(String, f32, f64, f64)>,
    gpus: Vec<(String, f32)>,
    npus: Vec<(String, f32)>,
    gpu_engines: Vec<(String, f32)>,
    /// (NPU LUID, エンジン別使用率)
    npu_by_luid: Vec<(String, Vec<(String, f32)>)>,
    adapters: Vec<(String, f64, f64)>,
    gpu_dedicated: u64,
    npu_dedicated: u64,
    cpu_temp_c: Option<f32>,
    /// (GPU ID, 温度摂氏)
    gpu_temps: Vec<(String, f32)>,
}

impl PerfSample {
    fn from_load(load: &SysLoad) -> Self {
        Self {
            cpu: load.cpu,
            core_usage: load.core_usage.clone(),
            mem_pct: if load.mem_total > 0 {
                load.mem_used as f32 / load.mem_total as f32 * 100.0
            } else {
                0.0
            },
            disks: load
                .disks
                .iter()
                .map(|d| {
                    (
                        d.id.clone(),
                        d.active_pct,
                        d.read_bps as f64,
                        d.write_bps as f64,
                    )
                })
                .collect(),
            gpus: load.gpus.iter().map(|g| (g.id.clone(), g.usage)).collect(),
            npus: load.npus.iter().map(|n| (n.id.clone(), n.usage)).collect(),
            gpu_engines: load.gpu_engines.clone(),
            npu_by_luid: load
                .npus
                .iter()
                .map(|n| (n.id.clone(), n.engines.clone()))
                .collect(),
            adapters: load
                .adapters
                .iter()
                .map(|a| (a.id.clone(), a.recv_bps as f64, a.sent_bps as f64))
                .collect(),
            gpu_dedicated: load.gpu_dedicated,
            npu_dedicated: load.npu_dedicated,
            cpu_temp_c: load.cpu_temp_c,
            gpu_temps: load
                .gpus
                .iter()
                .enumerate()
                .filter_map(|(index, g)| {
                    load.gpu_temps
                        .get(index)
                        .copied()
                        .flatten()
                        .map(|t| (g.id.clone(), t))
                })
                .collect(),
        }
    }

    fn from_fast(m: &FastMetrics) -> Self {
        Self {
            cpu: m.cpu,
            core_usage: m.core_usage.clone(),
            mem_pct: m.mem_pct,
            disks: m.disks.clone(),
            gpus: m.gpus.clone(),
            npus: m.npus.clone(),
            gpu_engines: m.gpu_engines.clone(),
            npu_by_luid: m.npu_by_luid.clone(),
            adapters: m.adapters.clone(),
            gpu_dedicated: m.gpu_dedicated,
            npu_dedicated: m.npu_dedicated,
            cpu_temp_c: m.cpu_temp_c,
            gpu_temps: m.gpu_temps.clone(),
        }
    }
}

/// QR コードを `egui::ColorImage` に変換する。白背景・黒モジュール、QUIET ZONE 付き。
fn qr_color_image(content: &str, module_scale: usize, quiet_zone: usize) -> Option<egui::ColorImage> {
    let code = qrcode::QrCode::new(content.as_bytes()).ok()?;
    let module_scale = module_scale.max(1);
    let width = code.width();
    let total = (width + quiet_zone * 2) * module_scale;
    let mut pixels = vec![egui::Color32::WHITE; total * total];

    for y in 0..width {
        for x in 0..width {
            if code[(x, y)] != qrcode::Color::Dark {
                continue;
            }
            let start_x = (x + quiet_zone) * module_scale;
            let start_y = (y + quiet_zone) * module_scale;
            for dy in 0..module_scale {
                for dx in 0..module_scale {
                    pixels[(start_y + dy) * total + start_x + dx] = egui::Color32::BLACK;
                }
            }
        }
    }

    Some(egui::ColorImage::new([total, total], pixels))
}

impl MiniTaskApp {
    pub fn new(ctx: &egui::Context) -> Self {
        let mut settings = AppSettings::load();
        // 公開用トークンが無ければ生成して保存対象に含める
        if settings.remote_token.is_empty() {
            settings.remote_token = crate::remote::generate_token().unwrap_or_default();
        }
        // 最小化中は egui の update が止まるため、別スレッドで最小化を監視して
        // トレイへ格納する (フラグは設定画面から即時に反映される)。
        let minimize_flag = Arc::new(AtomicBool::new(
            settings.minimize_to_tray && settings.tray_icon,
        ));
        let remote_active = Arc::new(AtomicBool::new(false));
        {
            let flag = Arc::clone(&minimize_flag);
            let active = Arc::clone(&remote_active);
            std::thread::Builder::new()
                .name("minitask-minimize-watch".to_owned())
                .stack_size(512 * 1024)
                .spawn(move || {
                    loop {
                        std::thread::sleep(Duration::from_millis(250));
                        // 最小化・トレイ格納中はリモート同期を止める
                        // (egui の update が止まっても検知できるようにここで行う)。
                        if !integration::is_main_window_open() {
                            active.store(false, Ordering::Relaxed);
                        }
                        if flag.load(Ordering::Relaxed) && integration::try_hide_minimized_window()
                        {
                            // トレイ格納中はワーキングセットを縮小しておく
                            integration::trim_working_set();
                        }
                    }
                })
                .expect("minimize watch thread");
        }
        // GitHub Releases を 1 日 1 回チェック (結果はチャネルで受け取る)
        let (update_tx, update_rx) = mpsc::channel::<UpdateMsg>();
        if crate::update::now_secs().saturating_sub(settings.last_update_check)
            >= crate::update::CHECK_INTERVAL_SECS
        {
            let tx = update_tx.clone();
            std::thread::Builder::new()
                .name("minitask-update-check".to_owned())
                .stack_size(512 * 1024)
                .spawn(move || {
                    let _ = tx.send(UpdateMsg::Check(crate::update::check_latest()));
                })
                .expect("update check thread");
        }
        let env_tab = std::env::var("MINITASK_TAB").ok();
        let initial_interval = settings.interval_ms as f32 / 1000.0;
        let initial_graph_animation = if std::env::var("MINITASK_ANIMATION").is_ok() {
            true
        } else {
            settings.graph_animation
        };
        let initial_tab_is_perf = match env_tab.as_deref() {
            Some("processes") => false,
            Some(_) => true,
            None => settings.initial_tab() == 1,
        };
        let host_shared = Arc::new(HostShared::new());
        let mut host = HostController::new(Arc::clone(&host_shared));
        host.apply(HostConfig {
            enabled: settings.remote_enabled,
            lan: settings.remote_lan,
            port: settings.remote_port,
            token: settings.remote_token.clone(),
        });
        let collector = spawn_collector_worker(
            ctx.clone(),
            initial_interval,
            false,
            initial_graph_animation && initial_tab_is_perf,
            Arc::clone(&host_shared),
        );

        // システム統合の適用 (権限不足で失敗しても起動は続ける)
        if let Ok(exe) = std::env::current_exe() {
            let exe = exe.to_string_lossy().to_string();
            if settings.replace_taskmgr {
                let _ = integration::set_replace_taskmgr(true, &exe);
            }
            if settings.tray_icon {
                let _ = integration::set_shell_menu(true, &exe);
            }
            let _ = integration::set_autostart(settings.autostart, &exe);
        }
        let (tray_handle, tray_rx) = if settings.tray_icon {
            let (h, rx) = crate::tray::start();
            (Some(h), Some(rx))
        } else {
            (None, None)
        };
        let taskmgr_icon = {
            let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_owned());
            icon::extract_icon(&format!("{windir}\\System32\\taskmgr.exe"), true).map(
                |(w, h, rgba)| {
                    ctx.load_texture(
                        "taskmgr_icon",
                        egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba),
                        egui::TextureOptions::LINEAR,
                    )
                },
            )
        };
        let (net, net_err) = if std::env::var("MINITASK_NO_ETW").is_ok() {
            (None, Some("MINITASK_NO_ETW により無効化".to_owned()))
        } else {
            match NetSession::start() {
                Ok(session) => (Some(session), None),
                Err(e) => (None, Some(e)),
            }
        };
        let bg_texture = if settings.bg_image_path.is_empty() {
            None
        } else {
            util::load_background(ctx, &settings.bg_image_path)
        };
        let bg_image_size = bg_texture
            .as_ref()
            .map(|t| t.size_vec2())
            .unwrap_or(Vec2::ZERO);
        let (remote_task_tx, remote_task_rx) = mpsc::channel();
        let remote_local_addresses = crate::remote::local_ipv4_addresses();
        let remote_local_ip = match crate::remote::local_ipv4() {
            Some(ip) if remote_local_addresses.iter().any(|value| value.address == ip) => {
                Some(ip)
            }
            Some(ip) if remote_local_addresses.is_empty() => Some(ip),
            _ => remote_local_addresses
                .first()
                .map(|value| value.address.clone()),
        };
        let mut app = Self {
            collector,
            collector_sent_interval: initial_interval,
            collector_sent_paused: false,
            collector_sent_animating: initial_graph_animation && initial_tab_is_perf,
            rows: Vec::new(),
            load: SysLoad::default(),
            local_load: SysLoad::default(),
            cpu_hist: VecDeque::new(),
            cpu_temp_hist: VecDeque::new(),
            mem_hist: VecDeque::new(),
            disk_active_hist: Vec::new(),
            disk_read_hist: Vec::new(),
            disk_write_hist: Vec::new(),
            gpu_hist: Vec::new(),
            gpu_temp_hist: Vec::new(),
            npu_hist: Vec::new(),
            net_recv_hist: Vec::new(),
            net_sent_hist: Vec::new(),
            gpu_mem_hist: VecDeque::new(),
            npu_mem_hist: VecDeque::new(),
            net,
            net_err,
            // 環境変数 (検証用フック) は保存済み設定より優先する
            tab: match env_tab.as_deref() {
                Some("processes") => Tab::Processes,
                Some(_) => Tab::Performance,
                None => match settings.initial_tab() {
                    1 => Tab::Performance,
                    2 => Tab::Startup,
                    _ => Tab::Processes,
                },
            },
            perf_sel: match env_tab.as_deref() {
                Some("ram") | Some("memory") => PerfSel::Ram,
                Some("rom") | Some("disk") => PerfSel::Disk(String::new()),
                Some("gpu") => PerfSel::Gpu(String::new()),
                Some("npu") => PerfSel::Npu(String::new()),
                Some("net") | Some("network") => PerfSel::Net(String::new()),
                Some(_) => PerfSel::Cpu,
                None => match settings.perf_kind {
                    1 => PerfSel::Ram,
                    2 => PerfSel::Disk(settings.perf_id.clone()),
                    3 => PerfSel::Gpu(settings.perf_id.clone()),
                    4 => PerfSel::Npu(settings.perf_id.clone()),
                    5 => PerfSel::Net(settings.perf_id.clone()),
                    _ => PerfSel::Cpu,
                },
            },
            cpu_graph_mode: match env_tab.as_deref() {
                Some("percore") | Some("logical") => CpuGraphMode::PerCore,
                Some(_) => CpuGraphMode::Overall,
                None => {
                    if settings.cpu_graph_mode {
                        CpuGraphMode::PerCore
                    } else {
                        CpuGraphMode::Overall
                    }
                }
            },
            core_hist: Vec::new(),
            gpu_engine_hist: Vec::new(),
            npu_engine_hist: Vec::new(),
            gpu_sel: None,
            npu_sel: None,
            search: String::new(),
            sort_col: ColumnKind::ALL
                .get(settings.sort_col as usize)
                .copied()
                .unwrap_or(ColumnKind::Cpu),
            sort_desc: settings.sort_desc,
            selected: None,
            // 列表示は保存済みビットマスクから復元 (既定はよく使う7列)
            columns: {
                let mut cols = [false; 14];
                for (i, on) in cols.iter_mut().enumerate() {
                    *on = settings.columns_mask & (1 << i) != 0;
                }
                cols[0] = true; // 名前列は常に表示
                cols
            },
            interval: settings.interval_ms as f32 / 1000.0,
            paused: false,
            graph_animation: if std::env::var("MINITASK_ANIMATION").is_ok() {
                true
            } else {
                settings.graph_animation
            },
            graph_spline: if std::env::var("MINITASK_SPLINE").is_ok() {
                true
            } else {
                settings.graph_spline
            },
            last_hist_tick: Instant::now() - Duration::from_secs(10),
            perf_overhead: 360.0,
            last_refresh: Instant::now() - Duration::from_secs(10),
            confirm_kill: None,
            confirm_kill_tree: None,
            toast: None,
            startup_entries: startup::list(),
            confirm_delete: None,
            saved_settings: settings.snapshot(),
            palette: settings.active_palette(),
            dark_mode: settings.dark_mode,
            theme_dirty: true,
            trim_at: Some(Instant::now() + Duration::from_secs(20)),
            always_on_top: settings.always_on_top,
            startup_tab_mode: settings.startup_tab_mode,
            confirm_kill_setting: settings.confirm_kill,
            settings_open: false,
            settings_page: 0,
            replace_taskmgr: settings.replace_taskmgr,
            tray_icon: settings.tray_icon,
            close_to_tray: settings.close_to_tray,
            minimize_to_tray: settings.minimize_to_tray,
            minimize_flag,
            tray_usage_tip: settings.tray_usage_tip,
            autostart: settings.autostart,
            start_in_tray: settings.start_in_tray,
            start_in_tray_pending: settings.start_in_tray && settings.tray_icon,
            exit_requested: false,
            pending_uncloak: false,
            last_tray_tip: String::new(),
            last_tray_check: Instant::now() - Duration::from_secs(1),
            tray_handle,
            tray_rx,
            ifeo_restore: None,
            taskmgr_icon,
            update_rx,
            update_tx,
            update_info: None,
            update_busy: false,
            update_msg: None,
            last_update_check: settings.last_update_check,
            temp_unit: settings.temp_unit,
            font_family: settings.font_family.clone(),
            font_families: util::installed_font_families(),
            font_picker_open: false,
            font_picker_search: String::new(),
            font_picker_preview: "MiniTask 0123 あいう漢字".to_owned(),
            font_picker_original: String::new(),
            bg_texture,
            bg_image_path: settings.bg_image_path,
            bg_fit: settings.bg_fit,
            bg_overlay_alpha: settings.bg_overlay_alpha,
            bg_image_size,
            window_opacity: settings.window_opacity,
            graph_solo: false,
            fullscreen: false,
            last_maximized: false,
            icon_cache: IconCache::default(),
            smart_dialog_disk: None,
            host,
            remote_enabled: settings.remote_enabled,
            remote_lan: settings.remote_lan,
            remote_port: settings.remote_port,
            remote_token: settings.remote_token.clone(),
            remote_targets: settings.remote_targets.clone(),
            remote_host_dirty: false,
            remote_active: Arc::clone(&remote_active),
            window_open: !(settings.start_in_tray && settings.tray_icon),
            last_window_check: Instant::now() - Duration::from_secs(1),
            remote_source: String::new(),
            remote_client: None,
            remote_last_seq: 0,
            remote_sent_interval: initial_interval,
            remote_sent_paused: false,
            remote_draft: RemoteDraft::default(),
            remote_local_ip,
            remote_local_addresses,
            remote_test: None,
            remote_test_busy: false,
            remote_fw_msg: None,
            remote_form_msg: None,
            remote_qr_cache: None,
            remote_task_tx,
            remote_task_rx,
        };
        // 起動時に表示されているパフォーマンスタブなら同期を許可する。
        app.remote_active
            .store(app.window_open && app.tab == Tab::Performance, Ordering::Relaxed);
        // 前回の表示先が残っていれば自動接続する。
        if !settings.remote_last_target.is_empty()
            && app
                .remote_targets
                .iter()
                .any(|t| t.name == settings.remote_last_target)
        {
            app.select_remote_source(ctx, settings.remote_last_target.clone());
        }
        app
    }

    /// 指定ディスクの SMART をキャッシュ無視で再取得し、表示データに反映する。
    fn refresh_smart(&mut self, id: &str) {
        // リモート表示中は相手の SMART をスナップショットで受け取り、
        // 最新スナップショットを要求するだけにする。
        if !self.remote_source.is_empty() {
            if let Some(client) = &self.remote_client {
                client.refresh_now();
            }
            return;
        }
        let _ = self
            .collector
            .cmd_tx
            .send(CollectorCmd::RefreshSmart(id.to_owned()));
    }

    fn refresh(&mut self) {
        let _ = self.collector.cmd_tx.send(CollectorCmd::RefreshNow);
    }

    /// 表示先を切り替える。履歴は混ざらないよう全消去する。
    fn select_remote_source(&mut self, ctx: &egui::Context, name: String) {
        if self.remote_source == name {
            return;
        }
        self.remote_source = name.clone();
        self.remote_client = None;
        self.remote_last_seq = 0;
        self.smart_dialog_disk = None;
        self.clear_history();
        self.gpu_sel = None;
        self.npu_sel = None;
        if name.is_empty() {
            self.load = self.local_load.clone();
            self.normalize_selection();
        } else if let Some(target) = self.remote_targets.iter().find(|t| t.name == name).cloned() {
            let client = RemoteClient::start(
                ctx.clone(),
                target,
                self.interval,
                self.paused,
                Arc::clone(&self.remote_active),
            );
            self.remote_sent_interval = self.interval;
            self.remote_sent_paused = self.paused;
            self.remote_client = Some(client);
            self.load = SysLoad::default();
            self.perf_sel = PerfSel::Cpu;
        } else {
            self.remote_source.clear();
            self.load = self.local_load.clone();
            self.normalize_selection();
        }
        self.remote_test = None;
    }

    /// ソース切替時に履歴をすべて破棄する。
    fn clear_history(&mut self) {
        self.cpu_hist.clear();
        self.cpu_temp_hist.clear();
        self.mem_hist.clear();
        self.disk_active_hist.clear();
        self.disk_read_hist.clear();
        self.disk_write_hist.clear();
        self.gpu_hist.clear();
        self.gpu_temp_hist.clear();
        self.npu_hist.clear();
        self.net_recv_hist.clear();
        self.net_sent_hist.clear();
        self.gpu_mem_hist.clear();
        self.npu_mem_hist.clear();
        self.core_hist.clear();
        self.gpu_engine_hist.clear();
        self.npu_engine_hist.clear();
        self.last_hist_tick = Instant::now() - Duration::from_secs(10);
    }

    /// リモートから受け取ったスナップショットを表示用に反映する。
    fn apply_remote_load(&mut self, load: &SysLoad) {
        self.load = load.clone();
        let sample = PerfSample::from_load(load);
        self.push_history_samples(&sample, 1.0);
        self.normalize_selection();
    }

    fn start_remote_test(&mut self, target: RemoteTarget) {
        if self.remote_test_busy {
            return;
        }
        self.remote_test_busy = true;
        self.remote_test = None;
        let tx = self.remote_task_tx.clone();
        let name = target.name.clone();
        std::thread::Builder::new()
            .name("minitask-remote-test".to_owned())
            .stack_size(256 * 1024)
            .spawn(move || {
                let result = crate::remote::ping(&target);
                let _ = tx.send(RemoteTaskMsg::Test(name, result));
            })
            .expect("remote test thread");
    }

    fn start_firewall_rule(&mut self, port: u16) {
        self.remote_fw_msg = Some("ファイアウォール規則を追加しています...".to_owned());
        let tx = self.remote_task_tx.clone();
        std::thread::Builder::new()
            .name("minitask-remote-firewall".to_owned())
            .stack_size(256 * 1024)
            .spawn(move || {
                let result = crate::remote::ensure_firewall_rule(port);
                let _ = tx.send(RemoteTaskMsg::Firewall(result));
            })
            .expect("firewall thread");
    }

    fn apply_refresh(&mut self, rows: Vec<ProcRow>, load: SysLoad) {
        self.last_refresh = Instant::now();
        self.rows = rows;
        // リモート表示中もローカル値は常に更新しておく (トレイ表示・切替用)。
        if self.remote_source.is_empty() {
            // アニメーションOFF時のみここで履歴へ反映。
            // ON時は fast_tick() が 250ms ごとにシームレスに反映する。
            if !self.graph_animation {
                let sample = PerfSample::from_load(&load);
                self.push_history_samples(&sample, 1.0);
            }
            self.load = load.clone();
            self.normalize_selection();
        }
        self.local_load = load;
        if let Some(pid) = self.selected {
            if !self.rows.iter().any(|r| r.pid == pid) {
                self.selected = None;
            }
        }
        if let Some((_, t)) = &self.toast {
            if t.elapsed() > Duration::from_secs(5) {
                self.toast = None;
            }
        }
    }

    fn apply_fast(&mut self, metrics: FastMetrics) {
        self.last_hist_tick = Instant::now();
        let sample = PerfSample::from_fast(&metrics);
        // 時定数 2.5 秒、サンプリング間隔 250ms の EMA 平滑化
        let alpha = (1.0 - (-0.25_f32 / 2.5).exp()).clamp(0.01, 1.0);
        self.push_history_samples(&sample, alpha);
    }

    /// 全履歴系列へ 1 サンプル反映し、切断されたデバイスの履歴を破棄する。
    fn push_history_samples(&mut self, s: &PerfSample, alpha: f32) {
        self.cpu_hist
            .push_back(smooth_value(self.cpu_hist.back().copied(), s.cpu, alpha));
        self.mem_hist.push_back(smooth_value(
            self.mem_hist.back().copied(),
            s.mem_pct,
            alpha,
        ));
        if let Some(t) = s.cpu_temp_c {
            let v = smooth_value(self.cpu_temp_hist.back().copied(), t, alpha);
            self.cpu_temp_hist.push_back(v);
        } else if let Some(&last) = self.cpu_temp_hist.back() {
            self.cpu_temp_hist.push_back(last);
        }
        while self.cpu_temp_hist.len() > HISTORY_LEN + 2 {
            self.cpu_temp_hist.pop_front();
        }
        let gpu_temp_map: HashMap<&str, f32> = s
            .gpu_temps
            .iter()
            .map(|(id, t)| (id.as_str(), *t))
            .collect();
        for (id, _) in &s.gpus {
            if let Some(t) = gpu_temp_map.get(id.as_str()) {
                push_device_hist(&mut self.gpu_temp_hist, id, *t, alpha);
            } else if let Some((_, hist)) = self.gpu_temp_hist.iter_mut().find(|(hid, _)| hid == id)
            {
                if let Some(&last) = hist.back() {
                    hist.push_back(last);
                    while hist.len() > HISTORY_LEN + 2 {
                        hist.pop_front();
                    }
                }
            }
        }
        let gpu_ids: HashSet<&str> = s.gpus.iter().map(|(id, _)| id.as_str()).collect();
        self.gpu_temp_hist
            .retain(|(id, _)| gpu_ids.contains(id.as_str()));

        // 接続中のデバイスごとに履歴を更新
        for (id, active, read, write) in &s.disks {
            push_device_hist(&mut self.disk_active_hist, id, *active, alpha);
            push_device_hist(&mut self.disk_read_hist, id, *read as f32, alpha);
            push_device_hist(&mut self.disk_write_hist, id, *write as f32, alpha);
        }
        for (id, usage) in &s.gpus {
            push_device_hist(&mut self.gpu_hist, id, *usage, alpha);
        }
        for (id, usage) in &s.npus {
            push_device_hist(&mut self.npu_hist, id, *usage, alpha);
        }
        for (id, recv, sent) in &s.adapters {
            push_device_hist(&mut self.net_recv_hist, id, *recv as f32, alpha);
            push_device_hist(&mut self.net_sent_hist, id, *sent as f32, alpha);
        }
        // GPU/NPU の専用メモリ履歴 (第2グラフ)
        let v = smooth_value(
            self.gpu_mem_hist.back().copied(),
            s.gpu_dedicated as f32,
            alpha,
        );
        self.gpu_mem_hist.push_back(v);
        while self.gpu_mem_hist.len() > HISTORY_LEN + 2 {
            self.gpu_mem_hist.pop_front();
        }
        let v = smooth_value(
            self.npu_mem_hist.back().copied(),
            s.npu_dedicated as f32,
            alpha,
        );
        self.npu_mem_hist.push_back(v);
        while self.npu_mem_hist.len() > HISTORY_LEN + 2 {
            self.npu_mem_hist.pop_front();
        }
        // 切断されたデバイスの履歴を破棄 (再接続時は新しい履歴から開始)
        let disk_ids: HashSet<&str> = s.disks.iter().map(|d| d.0.as_str()).collect();
        let gpu_ids: HashSet<&str> = s.gpus.iter().map(|g| g.0.as_str()).collect();
        let npu_ids: HashSet<&str> = s.npus.iter().map(|n| n.0.as_str()).collect();
        let adapter_ids: HashSet<&str> = s.adapters.iter().map(|a| a.0.as_str()).collect();
        self.net_recv_hist
            .retain(|(id, _)| adapter_ids.contains(id.as_str()));
        self.net_sent_hist
            .retain(|(id, _)| adapter_ids.contains(id.as_str()));
        self.disk_active_hist
            .retain(|(id, _)| disk_ids.contains(id.as_str()));
        self.disk_read_hist
            .retain(|(id, _)| disk_ids.contains(id.as_str()));
        self.disk_write_hist
            .retain(|(id, _)| disk_ids.contains(id.as_str()));
        self.gpu_hist
            .retain(|(id, _)| gpu_ids.contains(id.as_str()));
        self.npu_hist
            .retain(|(id, _)| npu_ids.contains(id.as_str()));

        // エンジン種別ごとの履歴 (GPU/NPU の「グラフの変更」用)
        for (key, val) in s.gpu_engines.iter() {
            push_device_hist(&mut self.gpu_engine_hist, key, *val, alpha);
        }
        let gpu_engine_keys: HashSet<&str> =
            s.gpu_engines.iter().map(|(k, _)| k.as_str()).collect();
        self.gpu_engine_hist
            .retain(|(k, _)| gpu_engine_keys.contains(k.as_str()));
        // NPU はデバイス (LUID) ごとにエンジン履歴を分ける: キーは "LUID|engtype"
        for (luid, engines) in &s.npu_by_luid {
            for (key, val) in engines {
                let hist_key = format!("{luid}|{key}");
                push_device_hist(&mut self.npu_engine_hist, &hist_key, *val, alpha);
            }
        }
        let npu_engine_keys: HashSet<String> = s
            .npu_by_luid
            .iter()
            .flat_map(|(luid, engines)| {
                let luid = luid.clone();
                engines.iter().map(move |(k, _)| format!("{luid}|{k}"))
            })
            .collect();
        self.npu_engine_hist
            .retain(|(k, _)| npu_engine_keys.contains(k));

        // コア別履歴
        if self.core_hist.len() != s.core_usage.len() {
            self.core_hist = vec![VecDeque::new(); s.core_usage.len()];
        }
        for (hist, val) in self.core_hist.iter_mut().zip(s.core_usage.iter()) {
            let smoothed = smooth_value(hist.back().copied(), *val, alpha);
            hist.push_back(smoothed);
            while hist.len() > HISTORY_LEN + 2 {
                hist.pop_front();
            }
        }
        for hist in [&mut self.cpu_hist, &mut self.mem_hist] {
            while hist.len() > HISTORY_LEN + 2 {
                hist.pop_front();
            }
        }
    }

    /// デバイスの増減に合わせて選択中項目を調整する。
    /// 切断されたデバイスが選択中なら別のデバイス (無ければ CPU) に切り替える。
    fn normalize_selection(&mut self) {
        let valid = match &self.perf_sel {
            PerfSel::Cpu | PerfSel::Ram => true,
            PerfSel::Disk(id) => id.is_empty() || self.load.disks.iter().any(|d| &d.id == id),
            PerfSel::Gpu(id) => id.is_empty() || self.load.gpus.iter().any(|g| &g.id == id),
            PerfSel::Npu(id) => id.is_empty() || self.load.npus.iter().any(|n| &n.id == id),
            PerfSel::Net(id) => id.is_empty() || self.load.adapters.iter().any(|a| &a.id == id),
        };
        if !valid {
            self.perf_sel = if let Some(d) = self.load.disks.first() {
                PerfSel::Disk(d.id.clone())
            } else if let Some(g) = self.load.gpus.first() {
                PerfSel::Gpu(g.id.clone())
            } else if let Some(n) = self.load.npus.first() {
                PerfSel::Npu(n.id.clone())
            } else if let Some(a) = self.load.adapters.first() {
                PerfSel::Net(a.id.clone())
            } else {
                PerfSel::Cpu
            };
            self.gpu_sel = None;
            self.npu_sel = None;
        }
        // 起動時フックの空 ID を実 ID に解決
        match &mut self.perf_sel {
            PerfSel::Disk(id) if id.is_empty() => {
                if let Some(d) = self.load.disks.first() {
                    *id = d.id.clone();
                }
            }
            PerfSel::Gpu(id) if id.is_empty() => {
                if let Some(g) = self.load.gpus.first() {
                    *id = g.id.clone();
                }
            }
            PerfSel::Npu(id) if id.is_empty() => {
                if let Some(n) = self.load.npus.first() {
                    *id = n.id.clone();
                }
            }
            PerfSel::Net(id) if id.is_empty() => {
                if let Some(a) = self.load.adapters.first() {
                    *id = a.id.clone();
                }
            }
            _ => {}
        }
        // 選択中のエンジンが現在のデバイスに無ければ解除
        if let Some(key) = &self.gpu_sel {
            if !self.load.gpu_engines.iter().any(|(k, _)| k == key) {
                self.gpu_sel = None;
            }
        }
        if let PerfSel::Npu(id) = &self.perf_sel {
            let has = self
                .load
                .npus
                .iter()
                .find(|n| &n.id == id)
                .map(|n| {
                    n.engines
                        .iter()
                        .any(|(k, _)| k == self.npu_sel.as_deref().unwrap_or(""))
                })
                .unwrap_or(false);
            if !has {
                self.npu_sel = None;
            }
        }
    }

    fn notify(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn ask_kill(&mut self, pid: u32) {
        if let Some(row) = self.rows.iter().find(|r| r.pid == pid) {
            if !self.confirm_kill_setting {
                match process::kill(pid) {
                    Ok(()) => self.notify(format!("PID {pid} を終了しました")),
                    Err(e) => self.notify(e),
                }
                self.selected = None;
                self.refresh();
            } else {
                self.confirm_kill = Some((pid, row.name.clone()));
            }
        }
    }

    fn sorted_view(&self) -> Vec<ProcRow> {
        let q = self.search.trim().to_lowercase();
        let mut view: Vec<ProcRow> = self
            .rows
            .iter()
            .filter(|r| {
                q.is_empty()
                    || r.name.to_lowercase().contains(&q)
                    || r.pid.to_string().contains(&q)
                    || r.exe.to_lowercase().contains(&q)
                    || r.user.to_lowercase().contains(&q)
            })
            .cloned()
            .collect();
        let col = self.sort_col;
        view.sort_by(|a, b| {
            let ord = match col {
                ColumnKind::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                ColumnKind::Status => a.status.cmp(&b.status),
                ColumnKind::Pid => a.pid.cmp(&b.pid),
                ColumnKind::Cpu => a.cpu.total_cmp(&b.cpu),
                ColumnKind::Mem => a.mem.cmp(&b.mem),
                ColumnKind::NetRecv => a.net_recv.cmp(&b.net_recv),
                ColumnKind::NetSent => a.net_sent.cmp(&b.net_sent),
                ColumnKind::IoRead => a.io_read.cmp(&b.io_read),
                ColumnKind::IoWrite => a.io_write.cmp(&b.io_write),
                ColumnKind::Gpu => a.gpu.total_cmp(&b.gpu),
                ColumnKind::User => a.user.to_lowercase().cmp(&b.user.to_lowercase()),
                ColumnKind::Start => a.start_time.cmp(&b.start_time),
                ColumnKind::Exe => a.exe.to_lowercase().cmp(&b.exe.to_lowercase()),
                ColumnKind::Cmd => a.cmd.to_lowercase().cmp(&b.cmd.to_lowercase()),
            };
            if self.sort_desc { ord.reverse() } else { ord }
        });
        view
    }

    fn sort_header(&mut self, ui: &mut egui::Ui, col: ColumnKind) {
        let arrow = if self.sort_col == col {
            if self.sort_desc { " ▼" } else { " ▲" }
        } else {
            ""
        };
        let text = RichText::new(format!("{}{arrow}", col.label())).strong();
        let resp = ui.button(text);
        if resp.clicked() {
            if self.sort_col == col {
                self.sort_desc = !self.sort_desc;
            } else {
                self.sort_col = col;
                self.sort_desc = col.is_numeric();
            }
        }
        // 列見出しの右クリックでも列選択メニューを開く
        resp.context_menu(|ui| self.column_menu(ui));
    }
}

impl eframe::App for MiniTaskApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let hwnd = integration::main_window_hwnd();
        // ウィンドウ透明度は winit がスタイルを初期化し直すことがあるため毎フレーム維持する
        util::set_window_opacity(hwnd, self.window_opacity);
        if self.theme_dirty {
            util::setup_fonts(ctx, &self.font_family);
            util::setup_theme(
                ctx,
                self.dark_mode,
                &self.palette,
                self.bg_texture.is_some(),
            );
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if self.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
            self.theme_dirty = false;
        }
        // 起動直後 / フォント変更後はワーキングセットを縮小する
        if self.trim_at.is_some_and(|at| Instant::now() >= at) {
            integration::trim_working_set();
            self.trim_at = None;
        }
        // Esc 等で設定画面を閉じた場合も、保留中の公開設定を反映する
        if !self.settings_open && self.remote_host_dirty {
            if self.remote_token.is_empty() {
                self.remote_token = crate::remote::generate_token().unwrap_or_default();
            }
            self.host.apply(HostConfig {
                enabled: self.remote_enabled,
                lan: self.remote_lan,
                port: self.remote_port,
                token: self.remote_token.clone(),
            });
            self.remote_host_dirty = false;
        }
        // トレイ復帰: 1フレーム描画したらクローク解除して画面に出す
        if self.pending_uncloak {
            integration::cloak_main_window(false);
            self.pending_uncloak = false;
        }
        // F11 でフルスクリーン切替
        if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
            self.fullscreen = !self.fullscreen;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        }
        // 最大化/復元の遷移を検知して再描画を取りこぼし防ぐ。
        // 最大化で GL サーフェイスがリサイズされると、競合で 1 フレーム飛ぶと
        // クリア色 (ほぼ黒) が残って見えるため、遷移ごとに追加要求する。
        let now_maximized = util::is_window_maximized(hwnd);
        if now_maximized != self.last_maximized {
            self.last_maximized = now_maximized;
            ctx.request_repaint();
            // WM_SIZE の同期描画を取りこぼしても WM_PAINT を再発行させる
            util::request_repaint_after_resize(hwnd);
        }
        // トレイアイコンからのメッセージ
        if let Some(rx) = &self.tray_rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    crate::tray::TrayMsg::Open => {
                        // 表示に戻ったらリモート同期を再開する。
                        self.window_open = true;
                        self.last_window_check = Instant::now();
                        if integration::is_main_window_visible() {
                            // 既に可視ならクローク復帰を行わず前面化だけ行う (1フレームちらつき防止)
                            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                            integration::focus_window();
                            ctx.request_repaint();
                        } else {
                            // 白フラッシュ防止: クロークしたまま表示→描画→次フレームでクローク解除
                            integration::cloak_main_window(true);
                            integration::show_main_window();
                            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                            ctx.request_repaint();
                            self.pending_uncloak = true;
                        }
                    }
                    crate::tray::TrayMsg::Exit => {
                        // トレイ格納中でも確実に終了させる
                        self.exit_requested = true;
                        self.start_in_tray_pending = false;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }
        // GitHub Releases の更新チェック / ダウンロード結果
        while let Ok(msg) = self.update_rx.try_recv() {
            match msg {
                UpdateMsg::Check(info) => {
                    self.update_busy = false;
                    self.last_update_check = crate::update::now_secs();
                    match info {
                        Some(i)
                            if crate::update::is_newer(&i.version, env!("CARGO_PKG_VERSION")) =>
                        {
                            self.update_msg = Some(format!("{} が利用可能", i.version));
                            self.toast = Some((
                                format!("MiniTask {} が利用可能", i.version),
                                Instant::now(),
                            ));
                            self.update_info = Some(i);
                        }
                        Some(_) => {
                            self.update_info = None;
                            self.update_msg = Some("最新バージョンです".to_owned());
                        }
                        None => {
                            self.update_msg = Some("更新情報を取得できませんでした".to_owned());
                        }
                    }
                }
                UpdateMsg::Download(Ok(path)) => {
                    self.update_busy = false;
                    if crate::update::apply_update(&path).is_ok() {
                        // デタッチしたヘルパーがインストール→再起動を行う。
                        // アプリは設定を保存してから正常終了する。
                        self.exit_requested = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    } else {
                        self.update_msg = Some("更新の適用に失敗しました".to_owned());
                    }
                }
                UpdateMsg::Download(Err(e)) => {
                    self.update_busy = false;
                    self.update_msg = Some(format!("ダウンロード失敗: {e}"));
                }
            }
        }
        // 起動時にトレイへ格納 (一度だけ)
        if self.start_in_tray_pending && self.tray_icon && self.tray_handle.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.start_in_tray_pending = false;
            self.window_open = false;
            self.remote_active.store(false, Ordering::Relaxed);
            integration::trim_working_set();
        }
        // 閉じるボタンでトレイに格納 (明示的な終了要求時は通す)
        if self.tray_icon
            && self.close_to_tray
            && !self.exit_requested
            && ctx.input(|i| i.viewport().close_requested())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            // winit の内部可視状態と OS 実状態がズレると Visible(false) が no-op になる。
            // 生Win32 でも隠して確実にトレイ格納する。
            integration::hide_main_window();
            integration::trim_working_set();
            self.window_open = false;
            self.remote_active.store(false, Ordering::Relaxed);
        }
        if self.exit_requested {
            // 非表示中の Close が無視されるケースに備えて再送する
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        // トレイのツールチップ更新と、最小化→トレイ格納 (0.5 秒ごとに判定)
        if self.tray_icon && self.last_tray_check.elapsed() >= Duration::from_millis(500) {
            self.last_tray_check = Instant::now();
            if let Some(handle) = self.tray_handle.as_ref() {
                let tip = if self.tray_usage_tip {
                    let mem_pct = if self.local_load.mem_total > 0 {
                        self.local_load.mem_used as f32 / self.local_load.mem_total as f32 * 100.0
                    } else {
                        0.0
                    };
                    format!(
                        "MiniTask\nCPU {:.0}%   メモリ {:.0}%",
                        self.local_load.cpu, mem_pct
                    )
                } else {
                    "MiniTask".to_owned()
                };
                if tip != self.last_tray_tip {
                    crate::tray::set_tip(handle.hwnd(), &tip);
                    self.last_tray_tip = tip;
                }
            }
        }
        // 起動置換の一時解除後の IFEO 復元
        if let Some((_, at)) = &self.ifeo_restore {
            if at.elapsed() >= Duration::from_millis(500) {
                if let Some((old, _)) = self.ifeo_restore.take() {
                    integration::restore_ifeo(Some(old));
                }
            }
        }
        // バックグラウンド収集スレッドからの最新結果を反映 (古い結果は上書き破棄)
        let snapshot = self.collector.snapshot.lock().unwrap().take();
        if let Some(msg) = snapshot {
            match msg {
                CollectorMsg::Refresh { rows, load } => self.apply_refresh(rows, load),
                CollectorMsg::Fast(metrics) => self.apply_fast(metrics),
            }
        }
        while let Ok(msg) = self.collector.smart_rx.try_recv() {
            // リモート表示中は相手の SMART を受け取るため、ローカル値だけ更新する。
            if self.remote_source.is_empty() {
                if let Some(disk) = self.load.disks.iter_mut().find(|d| d.id == msg.id) {
                    disk.smart = Some(msg.info);
                }
            }
        }
        // ウィンドウが表示中 かつ パフォーマンスタブのときだけリモート同期を行う。
        if self.last_window_check.elapsed() >= Duration::from_millis(500) {
            self.last_window_check = Instant::now();
            self.window_open = integration::is_main_window_open();
        }
        let should_sync = self.window_open && self.tab == Tab::Performance;
        if self.remote_active.swap(should_sync, Ordering::Relaxed) != should_sync && should_sync {
            if let Some(client) = &self.remote_client {
                client.refresh_now();
            }
        }
        // リモートの受信結果を反映 (seq が進んだときだけ)
        let remote_state = self.remote_client.as_ref().map(|c| c.state());
        if let Some(state) = remote_state {
            if state.seq != self.remote_last_seq {
                self.remote_last_seq = state.seq;
                if let Some(load) = state.load.as_deref() {
                    self.apply_remote_load(load);
                }
            }
        }
        // 接続テスト / ファイアウォール追加の結果
        while let Ok(msg) = self.remote_task_rx.try_recv() {
            match msg {
                RemoteTaskMsg::Test(name, result) => {
                    self.remote_test_busy = false;
                    self.remote_test = Some((name, result));
                }
                RemoteTaskMsg::Firewall(Ok(())) => {
                    self.remote_fw_msg = Some("ファイアウォール規則を追加しました。".to_owned());
                }
                RemoteTaskMsg::Firewall(Err(e)) => {
                    self.remote_fw_msg = Some(format!("規則を追加できませんでした: {e}"));
                }
            }
        }
        let animating = self.graph_animation
            && !self.paused
            && self.tab == Tab::Performance
            && self.remote_source.is_empty();
        if (self.collector_sent_interval - self.interval).abs() > f32::EPSILON {
            self.collector_sent_interval = self.interval;
            let _ = self
                .collector
                .cmd_tx
                .send(CollectorCmd::SetInterval(self.interval));
        }
        if self.collector_sent_paused != self.paused {
            self.collector_sent_paused = self.paused;
            let _ = self
                .collector
                .cmd_tx
                .send(CollectorCmd::SetPaused(self.paused));
        }
        if self.collector_sent_animating != animating {
            self.collector_sent_animating = animating;
            let _ = self
                .collector
                .cmd_tx
                .send(CollectorCmd::SetAnimating(animating));
        }
        // リモート取得間隔・一時停止をクライアントへ反映
        if let Some(client) = &self.remote_client {
            if (self.remote_sent_interval - self.interval).abs() > f32::EPSILON {
                self.remote_sent_interval = self.interval;
                client.set_interval(self.interval);
            }
            if self.remote_sent_paused != self.paused {
                self.remote_sent_paused = self.paused;
                client.set_paused(self.paused);
            }
        }
        if animating {
            ctx.request_repaint_after(Duration::from_millis(33));
        } else {
            let interval = Duration::from_secs_f32(self.interval.max(0.2));
            let elapsed = self.last_refresh.elapsed();
            ctx.request_repaint_after(interval.saturating_sub(elapsed));
        }
        // 設定が変わっていれば保存 (差分検出なので各操作側の変更は不要)
        let current = self.current_settings();
        if !current.same(&self.saved_settings) {
            current.save();
            self.saved_settings = current;
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // テクスチャは最初の描画フレームで読み込む (レンダラー初期化後)
        if self.bg_texture.is_none() && !self.bg_image_path.is_empty() {
            self.bg_texture = util::load_background(ui.ctx(), &self.bg_image_path);
            if let Some(tex) = &self.bg_texture {
                self.bg_image_size = tex.size_vec2();
                // パネルを半透明にするテーマを適用し直す
                self.theme_dirty = true;
            }
        }
        // 背景画像はルート Ui の最背面へ描画し、全パネルの背後に回す
        if let Some(tex) = &self.bg_texture {
            let rect = ui.max_rect();
            let painter = ui.painter();
            let base = if self.dark_mode {
                egui::Color32::from_rgb(20, 22, 27)
            } else {
                egui::Color32::from_rgb(246, 246, 246)
            };
            // 画像が届かない余白 (全体を収める / タイル) を背景色で埋める
            painter.rect_filled(rect, egui::CornerRadius::ZERO, base);
            Self::paint_background_image(&painter, tex, rect, self.bg_fit, self.bg_image_size);
            // 画像の上にテーマ色を重ねて文字を読みやすくする
            let alpha = (self.bg_overlay_alpha as f32 * 2.55)
                .round()
                .clamp(0.0, 255.0) as u8;
            painter.rect_filled(
                rect,
                egui::CornerRadius::ZERO,
                egui::Color32::from_rgba_unmultiplied(base.r(), base.g(), base.b(), alpha),
            );
        }
        // モーダル表示中は背面をグレー化して操作できないようにする
        let modal = self.any_modal();
        ui.scope(|ui| {
            if modal {
                ui.disable();
            }
            egui::Panel::bottom("status_bar")
                .exact_size(30.0)
                .show(ui, |ui| {
                    ui.add_space(2.0);
                    self.status_bar(ui);
                });

            // 背景画像があるときはテーマ側でパネルが透明になるため既定のパネルでよい
            egui::CentralPanel::default().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.tab, Tab::Processes, "  プロセス  ");
                    ui.selectable_value(&mut self.tab, Tab::Performance, "  パフォーマンス  ");
                    ui.selectable_value(&mut self.tab, Tab::Startup, "  スタートアップ  ");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(info) = &self.update_info {
                            let label = format!("更新あり ({})", info.version);
                            if ui
                                .button(RichText::new(label).color(self.palette.warn))
                                .on_hover_text("クリックして設定から更新できます")
                                .clicked()
                            {
                                self.settings_open = true;
                                self.settings_page = 3;
                            }
                        }
                        if ui.button("設定").clicked() {
                            self.settings_open = true;
                        }
                        if self.replace_taskmgr {
                            let button = if let Some(tex) = &self.taskmgr_icon {
                                egui::Button::image(
                                    egui::Image::from_texture(tex)
                                        .fit_to_exact_size(Vec2::splat(18.0)),
                                )
                            } else {
                                egui::Button::new("TM")
                            };
                            if ui
                                .add(button)
                                .on_hover_text("タスクマネージャーを開く")
                                .clicked()
                            {
                                match integration::pause_ifeo_for_taskmgr() {
                                    Ok(old) => {
                                        if let Some(v) = old {
                                            self.ifeo_restore = Some((v, Instant::now()));
                                        }
                                    }
                                    Err(e) => self.notify(e),
                                }
                            }
                        }
                    });
                });
                ui.separator();
                match self.tab {
                    Tab::Processes => self.processes_tab(ui),
                    Tab::Performance => self.performance_tab(ui),
                    Tab::Startup => self.startup_tab(ui),
                }
            });
        });

        self.dialogs(ui.ctx());
    }

    /// クリア色をテーマの背景に合わせる。
    ///
    /// eframe は各フレームの先頭 (egui パス前) にバックバッファをこの色で
    /// 埋める。既定値は (12,12,12,180) のほぼ黒なので、最大化などのリサイズ
    /// でサーフェイスが作り直された直後など、パネルがまだ全面を覆えていない
    /// フレームで黒い地が残って見える。ダーク/ライト・背景画像の有無に応じた
    /// パネル背景色を不透明で返し、地とパネルの段差なくす。
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        let base = if self.bg_texture.is_some() {
            // 背景画像あり: ui() で余白を埋める基本色に合わせる
            if self.dark_mode {
                egui::Color32::from_rgb(20, 22, 27)
            } else {
                egui::Color32::from_rgb(246, 246, 246)
            }
        } else if self.dark_mode {
            egui::Color32::from_rgb(25, 27, 33)
        } else {
            egui::Color32::from_rgb(243, 243, 243)
        };
        base.to_normalized_gamma_f32()
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.current_settings().save();
        if let Some(mut tray) = self.tray_handle.take() {
            tray.stop();
        }
        if let Some((old, _)) = self.ifeo_restore.take() {
            integration::restore_ifeo(Some(old));
        }
        if let Some(mut session) = self.net.take() {
            session.stop();
        }
    }
}

impl MiniTaskApp {
    /// 現在の設定を保存用の形にまとめる。
    fn current_settings(&self) -> AppSettings {
        let (perf_kind, perf_id) = match &self.perf_sel {
            PerfSel::Cpu => (0, String::new()),
            PerfSel::Ram => (1, String::new()),
            PerfSel::Disk(id) => (2, id.clone()),
            PerfSel::Gpu(id) => (3, id.clone()),
            PerfSel::Npu(id) => (4, id.clone()),
            PerfSel::Net(id) => (5, id.clone()),
        };
        let mut columns_mask = 0u32;
        for (i, on) in self.columns.iter().enumerate() {
            if *on {
                columns_mask |= 1 << i;
            }
        }
        let sort_col = ColumnKind::ALL
            .iter()
            .position(|c| *c == self.sort_col)
            .unwrap_or(3) as u8;
        AppSettings {
            interval_ms: (self.interval * 1000.0) as u32,
            graph_animation: self.graph_animation,
            graph_spline: self.graph_spline,
            columns_mask,
            sort_col,
            sort_desc: self.sort_desc,
            tab: match self.tab {
                Tab::Processes => 0,
                Tab::Performance => 1,
                Tab::Startup => 2,
            },
            perf_kind,
            perf_id,
            cpu_graph_mode: self.cpu_graph_mode == CpuGraphMode::PerCore,
            dark_mode: self.dark_mode,
            dark_colors: if self.dark_mode {
                self.palette
            } else {
                self.saved_settings.dark_colors
            },
            light_colors: if self.dark_mode {
                self.saved_settings.light_colors
            } else {
                self.palette
            },
            always_on_top: self.always_on_top,
            startup_tab_mode: self.startup_tab_mode,
            confirm_kill: self.confirm_kill_setting,
            replace_taskmgr: self.replace_taskmgr,
            tray_icon: self.tray_icon,
            close_to_tray: self.close_to_tray,
            minimize_to_tray: self.minimize_to_tray,
            tray_usage_tip: self.tray_usage_tip,
            autostart: self.autostart,
            start_in_tray: self.start_in_tray,
            temp_unit: self.temp_unit,
            font_family: self.font_family.clone(),
            bg_image_path: self.bg_image_path.clone(),
            bg_fit: self.bg_fit,
            bg_overlay_alpha: self.bg_overlay_alpha,
            window_opacity: self.window_opacity,
            last_update_check: self.last_update_check,
            remote_enabled: self.remote_enabled,
            remote_lan: self.remote_lan,
            remote_port: self.remote_port,
            remote_token: self.remote_token.clone(),
            remote_targets: self.remote_targets.clone(),
            remote_last_target: self.remote_source.clone(),
        }
    }

    /// プロセスタブの右クリックメニュー: 表示する列を選ぶ。
    fn column_menu(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(180.0);
        ui.label(RichText::new("表示する列").strong());
        ui.separator();
        for (i, c) in ColumnKind::ALL.into_iter().enumerate() {
            if ui.checkbox(&mut self.columns[i], c.label()).clicked() {
                // 何も表示されなくならないよう、名前列は常に表示する
                self.columns[0] = true;
            }
        }
    }

    fn processes_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("検索:");
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("名前 / PID / パス / ユーザー")
                    .desired_width(230.0),
            );
            if ui.button("✕").on_hover_text("検索をクリア").clicked() {
                self.search.clear();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(self.selected.is_some(), egui::Button::new("タスクの終了"))
                    .clicked()
                {
                    if let Some(pid) = self.selected {
                        self.ask_kill(pid);
                    }
                }
                if ui.button("更新").clicked() {
                    self.refresh();
                }
            });
        });
        ui.add_space(2.0);

        let view = self.sorted_view();
        self.icon_cache.reset_frame();
        let pal = self.palette;
        // 名前列のアイコンを先に取得 (テーブル描画中の借用を避ける)
        let mut icons: HashMap<u32, Option<egui::TextureHandle>> = HashMap::new();
        for r in view.iter().take(60) {
            let key = if r.exe.is_empty() {
                r.name.clone()
            } else {
                r.exe.clone()
            };
            icons.insert(r.pid, self.icon_cache.get(ui.ctx(), &key, &key));
        }
        // タブの右クリックメニューで選んだ列だけを表示 (名前は常に表示)
        let visible: Vec<ColumnKind> = ColumnKind::ALL
            .into_iter()
            .zip(self.columns)
            .filter_map(|(c, on)| on.then_some(c))
            .collect();

        let mut table = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center));
        for &c in &visible {
            table = table.column(c.spec());
        }

        table
            .header(24.0, |mut header| {
                for &c in &visible {
                    header.col(|ui| {
                        self.sort_header(ui, c);
                    });
                }
            })
            .body(|mut body| {
                for row in view {
                    body.row(20.0, |mut table_row| {
                        table_row.set_selected(self.selected == Some(row.pid));
                        for &c in &visible {
                            table_row.col(|ui| {
                                if c == ColumnKind::Name {
                                    if let Some(tex) = icons.get(&row.pid).and_then(|t| t.as_ref())
                                    {
                                        icon::paint(ui, tex);
                                    }
                                }
                                c.render(ui, &row, &pal);
                            });
                        }
                        let resp = table_row.response();
                        if resp.clicked() {
                            self.selected = Some(row.pid);
                        }
                        if resp.double_clicked() && !row.exe.is_empty() {
                            open_location(&row.exe);
                        }
                        resp.context_menu(|ui| {
                            if ui.button("タスクの終了").clicked() {
                                self.ask_kill(row.pid);
                                ui.close();
                            }
                            if ui.button("プロセス ツリーの終了").clicked() {
                                self.confirm_kill_tree = Some((row.pid, row.name.clone()));
                                ui.close();
                            }
                            if ui
                                .add_enabled(
                                    !row.exe.is_empty(),
                                    egui::Button::new("ファイルの場所を開く"),
                                )
                                .clicked()
                            {
                                open_location(&row.exe);
                                ui.close();
                            }
                            if ui
                                .add_enabled(
                                    !row.cmd.is_empty(),
                                    egui::Button::new("コマンドラインをコピー"),
                                )
                                .clicked()
                            {
                                ui.ctx().copy_text(row.cmd.clone());
                                ui.close();
                            }
                        });
                    });
                }
            });
    }

    /// パフォーマンスタブの左ナビ 1 項目 (ミニグラフ付き:
    /// 左にミニグラフ、右に名前・補足・値の 3 行)。
    fn perf_nav_item(
        ui: &mut egui::Ui,
        label: &str,
        detail: &str,
        value: &str,
        hist: &VecDeque<f32>,
        color: Color32,
        selected: bool,
        style: util::GraphStyle,
        pal: &Palette,
    ) -> egui::Response {
        let width = ui.available_width().clamp(80.0, 300.0);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 84.0), egui::Sense::click());
        Self::paint_nav_background(ui, rect, resp.hovered(), selected, color, 84.0, pal);
        let graph_rect = Self::nav_graph_rect(rect);
        util::paint_mini_graph(ui.painter(), graph_rect, hist, 100.0, color, style);
        Self::paint_nav_text(ui, rect, label, detail, value, color);
        resp
    }

    /// ディスク用ナビ項目 (読み取り/書き込みの 2 本線ミニグラフ)。
    #[allow(clippy::too_many_arguments)]
    fn perf_nav_item_dual(
        ui: &mut egui::Ui,
        label: &str,
        detail: &str,
        value: &str,
        read: &VecDeque<f32>,
        write: &VecDeque<f32>,
        max: f32,
        color: Color32,
        read_color: Color32,
        write_color: Color32,
        selected: bool,
        style: util::GraphStyle,
        pal: &Palette,
    ) -> egui::Response {
        let width = ui.available_width().clamp(80.0, 300.0);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 84.0), egui::Sense::click());
        Self::paint_nav_background(ui, rect, resp.hovered(), selected, color, 84.0, pal);
        let graph_rect = Self::nav_graph_rect(rect);
        util::paint_mini_dual_graph(
            ui.painter(),
            graph_rect,
            read,
            write,
            max,
            read_color,
            write_color,
            style,
        );
        Self::paint_nav_text(ui, rect, label, detail, value, color);
        resp
    }

    fn nav_graph_rect(rect: egui::Rect) -> egui::Rect {
        egui::Rect::from_min_max(
            egui::pos2(rect.left() + 8.0, rect.top() + 10.0),
            egui::pos2(rect.left() + 96.0, rect.bottom() - 10.0),
        )
    }

    fn paint_nav_background(
        ui: &mut egui::Ui,
        rect: egui::Rect,
        hovered: bool,
        selected: bool,
        color: Color32,
        height: f32,
        pal: &Palette,
    ) {
        let painter = ui.painter();
        if selected {
            painter.rect_filled(rect, 4.0, ui.visuals().faint_bg_color);
            // 選択枠
            painter.rect_stroke(
                rect.shrink(1.0),
                3.0,
                egui::Stroke::new(1.0, color),
                egui::StrokeKind::Inside,
            );
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(rect.left(), rect.top() + 10.0),
                    egui::pos2(rect.left() + 3.5, rect.top() + height - 10.0),
                ),
                1.5,
                color,
            );
        } else if hovered {
            painter.rect_filled(rect, 4.0, ui.visuals().widgets.hovered.bg_fill);
        }
        // グラフ枠
        let g = Self::nav_graph_rect(rect);
        painter.rect_filled(g, 2.0, ui.visuals().extreme_bg_color);
        painter.rect_stroke(
            g,
            2.0,
            egui::Stroke::new(1.0, pal.primary.gamma_multiply(0.35)),
            egui::StrokeKind::Inside,
        );
    }

    fn paint_nav_text(
        ui: &mut egui::Ui,
        rect: egui::Rect,
        label: &str,
        detail: &str,
        value: &str,
        color: Color32,
    ) {
        let painter = ui.painter();
        let x = rect.left() + 106.0;
        let wrap_width = (rect.right() - x - 8.0).max(40.0);
        let mut label_job = egui::text::LayoutJob::simple(
            label.to_owned(),
            egui::FontId::proportional(14.0),
            ui.visuals().text_color(),
            wrap_width,
        );
        label_job.wrap = egui::text::TextWrapping {
            max_width: wrap_width,
            max_rows: 1,
            overflow_character: Some('…'),
            ..Default::default()
        };
        let label_galley = painter.layout_job(label_job);
        painter.galley(
            egui::pos2(x, rect.top() + 8.0),
            label_galley,
            ui.visuals().text_color(),
        );
        let mut value_y = rect.top() + 50.0;
        if !detail.is_empty() {
            // 長い GPU / NPU 名は最大 2 行で折り返し、それ以上は「…」で省略
            let mut job = egui::text::LayoutJob::simple(
                detail.to_owned(),
                egui::FontId::proportional(11.0),
                ui.visuals().weak_text_color(),
                wrap_width,
            );
            job.wrap = egui::text::TextWrapping {
                max_width: wrap_width,
                max_rows: 2,
                overflow_character: Some('…'),
                ..Default::default()
            };
            let galley = painter.layout_job(job);
            let detail_y = rect.top() + 27.0;
            painter.galley(
                egui::pos2(x, detail_y),
                galley.clone(),
                ui.visuals().weak_text_color(),
            );
            value_y = (detail_y + galley.size().y + 3.0).max(value_y);
        }
        if !value.is_empty() {
            let mut val_job = egui::text::LayoutJob::simple(
                value.to_owned(),
                egui::FontId::proportional(13.0),
                color,
                wrap_width,
            );
            val_job.wrap = egui::text::TextWrapping {
                max_width: wrap_width,
                max_rows: 1,
                overflow_character: Some('…'),
                ..Default::default()
            };
            let val_galley = painter.layout_job(val_job);
            painter.galley(
                egui::pos2(x, value_y.min(rect.bottom() - 15.0)),
                val_galley,
                color,
            );
        }
    }

    /// 詳細情報の 1 行 (ラベル左・値右、列幅に収まるよう自動調整)。
    fn detail_row(ui: &mut egui::Ui, label: &str, value: impl Into<String>) {
        Self::detail_row_impl(ui, label, &value.into(), None, 160.0);
    }

    /// ラベル幅の目安を指定した詳細行。
    fn detail_row_w(ui: &mut egui::Ui, label: &str, value: impl Into<String>, label_w: f32) {
        Self::detail_row_impl(ui, label, &value.into(), None, label_w);
    }

    /// 色付き・ラベル幅指定の詳細行。
    fn detail_row_colored_w(
        ui: &mut egui::Ui,
        label: &str,
        value: impl Into<String>,
        color: egui::Color32,
        label_w: f32,
    ) {
        Self::detail_row_impl(ui, label, &value.into(), Some(color), label_w);
    }

    /// 詳細行の共通実装。列幅に応じてラベル幅を上限 45% に抑え、
    /// 隣接列への侵食や値の 1 文字折り返しを防ぐ。
    fn detail_row_impl(
        ui: &mut egui::Ui,
        label: &str,
        value: &str,
        color: Option<egui::Color32>,
        preferred_label_w: f32,
    ) {
        let col_w = ui.available_width();
        let (label_w, gap, value_w) = detail_row_widths(col_w, preferred_label_w);

        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.allocate_ui_with_layout(
                Vec2::new(label_w, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_max_width(label_w);
                    ui.add(
                        egui::Label::new(
                            RichText::new(label)
                                .size(12.0)
                                .color(ui.visuals().weak_text_color()),
                        )
                        .wrap(),
                    );
                },
            );
            ui.add_space(gap);
            ui.allocate_ui_with_layout(
                Vec2::new(value_w, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_max_width(value_w);
                    let mut rt = RichText::new(value).size(13.0).monospace();
                    if let Some(c) = color {
                        rt = rt.color(c);
                    }
                    ui.add(egui::Label::new(rt).wrap());
                },
            );
        });
    }

    /// いずれかのモーダルダイアログが開いているか。
    fn any_modal(&self) -> bool {
        self.settings_open
            || self.smart_dialog_disk.is_some()
            || self.confirm_kill.is_some()
            || self.confirm_kill_tree.is_some()
            || self.confirm_delete.is_some()
    }

    /// モーダルダイアログ表示中用の背景オーバーレイ。
    /// 画面全体をグレーに塗り、背面のウィジェットへのクリックを遮断する。
    fn modal_backdrop(ctx: &egui::Context) {
        let screen = ctx.content_rect();
        egui::Area::new(egui::Id::unique("minitask_modal_backdrop"))
            .order(egui::Order::Foreground)
            // 非インタラクティブにしないとクリックで move_to_top され、
            // backdrop がダイアログより上に来て操作不能になる
            .interactable(false)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let _ = ui.allocate_rect(screen, egui::Sense::hover());
                ui.painter().rect_filled(
                    screen,
                    egui::CornerRadius::ZERO,
                    egui::Color32::from_black_alpha(100),
                );
            });
    }

    /// CPU グラフの右クリックメニュー (グラフ種別の切替)。
    fn cpu_graph_menu(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("グラフの変更").strong());
        ui.separator();
        let modes = [
            (CpuGraphMode::Overall, "全体的な使用率"),
            (CpuGraphMode::PerCore, "論理プロセッサ"),
        ];
        for (mode, label) in modes {
            let mark = if self.cpu_graph_mode == mode {
                "✓ "
            } else {
                "   "
            };
            if ui.button(format!("{mark}{label}")).clicked() {
                self.cpu_graph_mode = mode;
                ui.close();
            }
        }
        Self::update_speed_menu(
            ui,
            &mut self.interval,
            &mut self.paused,
            &mut self.graph_animation,
            &mut self.graph_spline,
        );
    }

    /// 「更新の速度」メニュー (高/通常/低/一時停止)。
    fn update_speed_menu(
        ui: &mut egui::Ui,
        interval: &mut f32,
        paused: &mut bool,
        animation: &mut bool,
        spline: &mut bool,
    ) {
        ui.separator();
        ui.label(RichText::new("更新の速度").strong());
        for (label, value) in [
            ("0.5 秒", 0.5_f32),
            ("1 秒 (通常)", 1.0),
            ("5 秒 (低)", 5.0),
        ] {
            let mark = if !*paused && (*interval - value).abs() < 0.01 {
                "✓ "
            } else {
                "   "
            };
            if ui.button(format!("{mark}{label}")).clicked() {
                *interval = value;
                *paused = false;
                ui.close();
            }
        }
        let mark = if *paused { "✓ " } else { "   " };
        if ui.button(format!("{mark}一時停止と再開")).clicked() {
            *paused = !*paused;
            ui.close();
        }
        ui.separator();
        ui.checkbox(animation, "なめらかなアニメーション補間");
        ui.checkbox(spline, "スプライン補間 (滑らかな曲線)");
    }

    /// GPU / NPU グラフの右クリックメニュー (種別グラフへの切替:
    /// 全体的な使用率 + エンジン種別ごとのグラフ)。
    fn engine_graph_menu(
        ui: &mut egui::Ui,
        sel: &mut Option<String>,
        engines: &[(String, f32)],
        npu: bool,
        interval: &mut f32,
        paused: &mut bool,
        animation: &mut bool,
        spline: &mut bool,
    ) {
        ui.label(RichText::new("グラフの変更").strong());
        ui.separator();
        let mark = if sel.is_none() { "✓ " } else { "   " };
        if ui.button(format!("{mark}全体的な使用率")).clicked() {
            *sel = None;
            ui.close();
        }
        for (key, _) in engines {
            let name = if npu {
                crate::perf::npu_engine_display_name(key)
            } else {
                crate::perf::engine_display_name(key)
            };
            let mark = if sel.as_deref() == Some(key.as_str()) {
                "✓ "
            } else {
                "   "
            };
            if ui.button(format!("{mark}{name}")).clicked() {
                *sel = Some(key.clone());
                ui.close();
            }
        }
        Self::update_speed_menu(ui, interval, paused, animation, spline);
    }

    fn performance_tab(&mut self, ui: &mut egui::Ui) {
        let mut chosen_source: Option<String> = None;
        // 狭い・縦長ウィンドウでリモート状態行が右へはみ出して CentralPanel 全体の
        // available_width を拡張してしまわないよう、折り返しレイアウトにする。
        ui.horizontal_wrapped(|ui| {
            ui.label("表示先:");
            let current = if self.remote_source.is_empty() {
                "この PC".to_owned()
            } else {
                self.remote_source.clone()
            };
            let combo_w = 220.0_f32.min((ui.available_width() - 60.0).max(120.0));
            egui::ComboBox::from_id_salt("perf_source")
                .width(combo_w)
                .selected_text(current)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(self.remote_source.is_empty(), "この PC")
                        .clicked()
                    {
                        chosen_source = Some(String::new());
                    }
                    for target in &self.remote_targets {
                        let selected = self.remote_source == target.name;
                        let label = format!("{} ({}:{})", target.name, target.host, target.port);
                        if ui.selectable_label(selected, label).clicked() {
                            chosen_source = Some(target.name.clone());
                        }
                    }
                    ui.separator();
                    if ui.button("接続先を追加...").clicked() {
                        self.settings_open = true;
                        self.settings_page = 4;
                    }
                });

            let state = self.remote_client.as_ref().map(|c| c.state());
            if let Some(state) = state {
                let (color, text) = match state.phase {
                    RemotePhase::Connecting => (self.palette.warn, "接続中...".to_owned()),
                    RemotePhase::Connected => {
                        (self.palette.mem, format!("接続中 ({} ms)", state.rtt_ms))
                    }
                    RemotePhase::Error => (self.palette.danger, "切断 (再試行中)".to_owned()),
                };
                ui.label(RichText::new("|").color(ui.visuals().weak_text_color()));
                ui.label(RichText::new(format!("● {} — {}", state.host, text)).color(color));
                if state.phase == RemotePhase::Connected {
                    let age = state.effective_age_ms();
                    let stale = state.interval_ms > 0 && age > state.interval_ms as u64 * 3 + 1500;
                    ui.label(
                        RichText::new(format!("最終受信 {:.1} 秒前", age as f32 / 1000.0))
                            .small()
                            .color(if stale {
                                self.palette.warn
                            } else {
                                ui.visuals().weak_text_color()
                            }),
                    );
                    if stale {
                        ui.label(
                            RichText::new("相手側の更新が止まっています")
                                .small()
                                .color(self.palette.warn),
                        );
                    }
                    ui.label(
                        RichText::new(format!(
                            "相手 v{} / 遅延 {} ms",
                            state.app_version, state.rtt_ms
                        ))
                        .small()
                        .color(ui.visuals().weak_text_color()),
                    );
                } else if let Some(err) = &state.error {
                    ui.label(RichText::new(err).small().color(self.palette.danger));
                }
                if ui.button("再接続").clicked() {
                    if let Some(client) = &self.remote_client {
                        client.refresh_now();
                    }
                }
            }
        });
        if let Some(name) = chosen_source {
            self.select_remote_source(ui.ctx(), name);
        }
        ui.separator();
        let mem_pct = if self.load.mem_total > 0 {
            self.load.mem_used as f32 / self.load.mem_total as f32 * 100.0
        } else {
            0.0
        };
        // なめらか補間の位相 (0..1): 高速サンプリング (250ms) の進み具合
        let phase = if self.graph_animation && !self.paused && self.remote_source.is_empty() {
            (self.last_hist_tick.elapsed().as_secs_f32() / 0.25).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let style = util::GraphStyle {
            phase,
            spline: self.graph_spline,
        };

        // --- 左ナビ: 接続中のデバイスのみ表示 (切断時は自動的に消える) ---
        let empty_hist = VecDeque::new();
        // ディスクは読み取り/書き込み 2 本線グラフを使う
        let disk_dual = match &self.perf_sel {
            PerfSel::Disk(id) => {
                let ah = find_hist(&self.disk_active_hist, id, &empty_hist).clone();
                let rh = find_hist(&self.disk_read_hist, id, &empty_hist).clone();
                let wh = find_hist(&self.disk_write_hist, id, &empty_hist).clone();
                let max = util::nice_max(&rh, &wh);
                Some((ah, rh, wh, max))
            }
            _ => None,
        };
        // ネットワークは受信/送信 2 本線グラフを使う
        let net_dual = match &self.perf_sel {
            PerfSel::Net(id) => {
                let rh = find_hist(&self.net_recv_hist, id, &empty_hist).clone();
                let sh = find_hist(&self.net_sent_hist, id, &empty_hist).clone();
                let max = util::nice_max(&rh, &sh);
                Some((rh, sh, max))
            }
            _ => None,
        };
        // (選択項目, 名前, 補足, 値, 履歴, 色)
        type NavItem<'a> = (PerfSel, String, String, String, &'a VecDeque<f32>, Color32);
        let top_items: Vec<NavItem<'_>> = vec![
            (
                PerfSel::Cpu,
                "CPU".to_owned(),
                format!("{:.2} GHz", self.load.cpu_freq_mhz as f64 / 1000.0),
                format!("{:.0}%", self.load.cpu),
                &self.cpu_hist,
                self.palette.cpu,
            ),
            (
                PerfSel::Ram,
                "メモリ".to_owned(),
                format!(
                    "{}/{} ({}%)",
                    util::fmt_bytes(self.load.mem_used),
                    util::fmt_bytes(self.load.mem_total),
                    mem_pct as u32
                ),
                String::new(),
                &self.mem_hist,
                self.palette.mem,
            ),
        ];
        let mut bottom_items: Vec<NavItem<'_>> = Vec::new();
        for g in &self.load.gpus {
            let h = find_hist(&self.gpu_hist, &g.id, &empty_hist);
            bottom_items.push((
                PerfSel::Gpu(g.id.clone()),
                g.label.clone(),
                g.model.clone(),
                format!("{:.0}%", g.usage),
                h,
                self.palette.gpu,
            ));
        }
        for n in &self.load.npus {
            let h = find_hist(&self.npu_hist, &n.id, &empty_hist);
            bottom_items.push((
                PerfSel::Npu(n.id.clone()),
                n.label.clone(),
                n.name.clone(),
                format!("{:.0}%", n.usage),
                h,
                self.palette.npu,
            ));
        }
        let mut clicked_sel: Option<PerfSel> = None;
        // グラフ単独表示モードでは左ナビを隠す
        if !self.graph_solo {
            let nav_w = (ui.available_width() * 0.36).clamp(200.0, 280.0);
            egui::Panel::left("perf_nav")
                .exact_size(nav_w)
                .resizable(false)
                .drag_to_open(false)
                .show(ui, |ui| {
                    // デバイスが増えても左ナビからアクセスできるようスクロール可能に
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add_space(4.0);
                            for (sel, label, detail, value, hist, color) in top_items {
                                let resp = Self::perf_nav_item(
                                    ui,
                                    &label,
                                    &detail,
                                    &value,
                                    hist,
                                    color,
                                    self.perf_sel == sel,
                                    style,
                                    &self.palette,
                                );
                                if resp.clicked() {
                                    clicked_sel = Some(sel);
                                }
                            }
                            // ディスク: 物理ディスク単位、読み取り/書き込みの 2 本線グラフ
                            for d in &self.load.disks {
                                let rh = find_hist(&self.disk_read_hist, &d.id, &empty_hist);
                                let wh = find_hist(&self.disk_write_hist, &d.id, &empty_hist);
                                let max = util::nice_max(rh, wh);
                                let val = util::fmt_rate(d.read_bps.max(d.write_bps));
                                let sel = PerfSel::Disk(d.id.clone());
                                let resp = Self::perf_nav_item_dual(
                                    ui,
                                    &d.label,
                                    &d.type_label,
                                    &val,
                                    rh,
                                    wh,
                                    max,
                                    self.palette.disk_write,
                                    self.palette.cpu,
                                    self.palette.disk_write,
                                    self.perf_sel == sel,
                                    style,
                                    &self.palette,
                                );
                                if resp.clicked() {
                                    clicked_sel = Some(sel);
                                }
                            }
                            // ネットワーク: アダプターごと、受信(緑)/送信(黄) の 2 本線
                            for a in &self.load.adapters {
                                let rh = find_hist(&self.net_recv_hist, &a.id, &empty_hist);
                                let sh = find_hist(&self.net_sent_hist, &a.id, &empty_hist);
                                let max = util::nice_max(rh, sh);
                                let val = util::fmt_rate(a.recv_bps.max(a.sent_bps));
                                let sel = PerfSel::Net(a.id.clone());
                                let detail = if a.is_wifi {
                                    "Wi-Fi"
                                } else {
                                    "イーサネット"
                                };
                                let resp = Self::perf_nav_item_dual(
                                    ui,
                                    &a.label,
                                    detail,
                                    &val,
                                    rh,
                                    sh,
                                    max,
                                    self.palette.net_recv,
                                    self.palette.net_recv,
                                    self.palette.net_send,
                                    self.perf_sel == sel,
                                    style,
                                    &self.palette,
                                );
                                if resp.clicked() {
                                    clicked_sel = Some(sel);
                                }
                            }
                            for (sel, label, detail, value, hist, color) in bottom_items {
                                let resp = Self::perf_nav_item(
                                    ui,
                                    &label,
                                    &detail,
                                    &value,
                                    hist,
                                    color,
                                    self.perf_sel == sel,
                                    style,
                                    &self.palette,
                                );
                                if resp.clicked() {
                                    clicked_sel = Some(sel);
                                }
                            }
                        });
                });
        }
        if let Some(sel) = clicked_sel {
            self.perf_sel = sel;
            self.gpu_sel = None;
            self.npu_sel = None;
        }

        // ScrollArea の内側では available_height() が実質無限大になるため、
        // 入る前に実ビューポートサイズを記録する。詳細行・余白の実測高さは
        // 毎フレーム自動補正し、収まるときはスクロールバーを出さない。
        let viewport_w = ui.available_width().clamp(0.0, 4000.0);
        let viewport_h = ui.available_height().clamp(0.0, 4000.0);
        let overhead = self.perf_overhead;
        let mut content_h = 0.0_f32;
        // 右側の内容は四周に余白を取り、縦にはみ出したらスクロールできるようにする
        egui::Frame::default()
            .inner_margin(egui::Margin {
                left: 16,
                right: 16,
                top: 12,
                bottom: 12,
            })
            .show(ui, |ui| {
                let inner_max_w = (viewport_w - 32.0).max(120.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let pane_w = ui.available_width().min(inner_max_w).clamp(60.0, 4000.0);
                        ui.set_max_width(pane_w);
                        // --- 中央: 選択中メトリクスの大きなグラフと詳細 ---
                        // GPU/NPU はエンジン種別が選択されていればそのグラフを表示する
                        let (title, subtitle, value, hist, color) = match &self.perf_sel {
                            PerfSel::Cpu => (
                                "CPU".to_owned(),
                                if self.load.cpu_brand.is_empty() {
                                    "プロセッサ".to_owned()
                                } else {
                                    self.load.cpu_brand.clone()
                                },
                                format!("{:.0}%", self.load.cpu),
                                &self.cpu_hist,
                                self.palette.cpu,
                            ),
                            PerfSel::Ram => (
                                "メモリ".to_owned(),
                                "物理メモリ (RAM)".to_owned(),
                                format!("{mem_pct:.0}%"),
                                &self.mem_hist,
                                self.palette.mem,
                            ),
                            PerfSel::Disk(id) => {
                                let d = self.load.disks.iter().find(|d| &d.id == id);
                                let title = d
                                    .map(|d| d.label.clone())
                                    .unwrap_or_else(|| "ディスク".to_owned());
                                let value = d
                                    .map(|d| format!("{:.0}%", d.active_pct))
                                    .unwrap_or_else(|| "0%".to_owned());
                                let subtitle = d
                                    .map(|d| d.type_label.clone())
                                    .unwrap_or_else(|| "ストレージ".to_owned());
                                let h = find_hist(&self.disk_active_hist, id, &empty_hist);
                                (title, subtitle, value, h, self.palette.mem)
                            }
                            PerfSel::Gpu(id) => {
                                let g = self.load.gpus.iter().find(|g| &g.id == id);
                                let model = g
                                    .map(|g| g.model.clone())
                                    .unwrap_or_else(|| "GPU".to_owned());
                                let label = g
                                    .map(|g| g.label.clone())
                                    .unwrap_or_else(|| "GPU".to_owned());
                                let usage = g.map(|g| g.usage).unwrap_or(0.0);
                                let overall = (
                                    label.clone(),
                                    model.clone(),
                                    format!("{usage:.0}%"),
                                    find_hist(&self.gpu_hist, id, &empty_hist),
                                    self.palette.gpu,
                                );
                                if let (Some(g), Some(key)) = (g, self.gpu_sel.clone()) {
                                    if let Some((_, v)) = g.engines.iter().find(|(k, _)| *k == key)
                                    {
                                        let name = crate::perf::engine_display_name(&key);
                                        let h = find_hist(&self.gpu_engine_hist, &key, &empty_hist);
                                        (
                                            format!("{label} — {name}"),
                                            model,
                                            format!("{v:.0}%"),
                                            h,
                                            self.palette.gpu,
                                        )
                                    } else {
                                        overall
                                    }
                                } else {
                                    overall
                                }
                            }
                            PerfSel::Npu(id) => {
                                let n = self.load.npus.iter().find(|n| &n.id == id);
                                let label = n
                                    .map(|n| n.label.clone())
                                    .unwrap_or_else(|| "NPU".to_owned());
                                let name = n.map(|n| n.name.clone()).unwrap_or_default();
                                let usage = n.map(|n| n.usage).unwrap_or(0.0);
                                let npu_sub = if self.load.npu_available {
                                    "NPU エンジン".to_owned()
                                } else {
                                    name
                                };
                                let overall = (
                                    label.clone(),
                                    npu_sub.clone(),
                                    format!("{usage:.0}%"),
                                    find_hist(&self.npu_hist, id, &empty_hist),
                                    self.palette.npu,
                                );
                                if let Some(key) = self.npu_sel.clone() {
                                    let cur =
                                        n.and_then(|n| n.engines.iter().find(|(k, _)| *k == key));
                                    if let Some((_, v)) = cur {
                                        let dname = crate::perf::npu_engine_display_name(&key);
                                        let hist_key = format!("{id}|{key}");
                                        let h = find_hist(
                                            &self.npu_engine_hist,
                                            &hist_key,
                                            &empty_hist,
                                        );
                                        (
                                            format!("{label} — {dname}"),
                                            npu_sub,
                                            format!("{v:.0}%"),
                                            h,
                                            self.palette.npu,
                                        )
                                    } else {
                                        overall
                                    }
                                } else {
                                    overall
                                }
                            }
                            PerfSel::Net(id) => {
                                let a = self.load.adapters.iter().find(|x| &x.id == id);
                                let title = a
                                    .map(|a| a.label.clone())
                                    .unwrap_or_else(|| "ネットワーク".to_owned());
                                let subtitle = a
                                    .map(|a| a.description.clone())
                                    .unwrap_or_else(|| "ネットワーク アダプター".to_owned());
                                let value = a
                                    .map(|a| util::fmt_rate(a.recv_bps.max(a.sent_bps)))
                                    .unwrap_or_else(|| "0 KB/秒".to_owned());
                                let h = find_hist(&self.net_recv_hist, id, &empty_hist);
                                (title, subtitle, value, h, self.palette.net_recv)
                            }
                        };

                        ui.add_space(2.0);
                        {
                            // 右端の大きな現在値が狭い画面でも切れず、長いタイトル/サブタイトルと
                            // 衝突しないよう左右の領域幅を明示的に配分する。
                            let val_galley = ui.painter().layout_no_wrap(
                                value.clone(),
                                egui::FontId::monospace(32.0),
                                color,
                            );
                            let right_w = (val_galley.size().x + 14.0).min(pane_w * 0.45);
                            let gap = 8.0_f32;
                            let left_w = (pane_w - right_w - gap).max(80.0);
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                ui.allocate_ui_with_layout(
                                    Vec2::new(left_w, 0.0),
                                    egui::Layout::top_down(egui::Align::LEFT),
                                    |ui| {
                                        ui.set_max_width(left_w);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(title)
                                                    .size(22.0)
                                                    .strong()
                                                    .color(color),
                                            )
                                            .wrap(),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(subtitle)
                                                    .size(12.0)
                                                    .color(ui.visuals().weak_text_color()),
                                            )
                                            .wrap(),
                                        );
                                    },
                                );
                                ui.add_space(gap);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(right_w, 0.0),
                                    egui::Layout::right_to_left(egui::Align::TOP),
                                    |ui| {
                                        ui.label(
                                            RichText::new(value)
                                                .size(32.0)
                                                .strong()
                                                .monospace()
                                                .color(color),
                                        );
                                    },
                                );
                            });
                        }
                        ui.add_space(10.0);
                        // ヘッダー・ラベル・詳細情報 (最大 6 行)・区切り線・余白の予約分 ~320px
                        let avail_h = viewport_h;
                        let gh = if self.graph_solo {
                            (avail_h - 60.0).clamp(120.0, 2000.0)
                        } else {
                            (avail_h * 0.52).min(avail_h - overhead).clamp(80.0, 340.0)
                        };
                        let gw = pane_w;
                        // グラフのダブルクリックで単独表示を切り替える
                        let mut graph_double_clicked = false;

                        if self.perf_sel == PerfSel::Cpu
                            && self.cpu_graph_mode == CpuGraphMode::PerCore
                        {
                            // 論理プロセッサごとのグラフ: 幅に応じて列数を折り返し、
                            // セル内の「CPU 15」と「100%」が重ならない最小幅を維持する。
                            const CELL_GAP: f32 = 6.0;
                            let n = self.core_hist.len().max(1);
                            let (rows, cols) = per_core_grid_dims(n, gw);
                            // 行間には egui が item_spacing.y を挿入するので考慮する
                            let row_gap = ui.spacing().item_spacing.y;
                            let ch = ((gh - (rows as f32 - 1.0) * row_gap) / rows as f32).max(42.0);
                            for row in 0..rows {
                                // 1 行分の領域をまとめて確保し、セルは内側に手動配置する。
                                // (セルごとに allocate_exact_size すると item_spacing.x が
                                //  自動挿入され、右端がはみ出すため)
                                let w = gw;
                                let (row_rect, row_resp) =
                                    ui.allocate_exact_size(Vec2::new(w, ch), egui::Sense::click());
                                graph_double_clicked |= row_resp.double_clicked();
                                let cw =
                                    ((w - (cols as f32 - 1.0) * CELL_GAP) / cols as f32).max(24.0);
                                let text_pad = if cw < 96.0 { 5.0 } else { 8.0 };
                                for col in 0..cols {
                                    let idx = row * cols + col;
                                    if idx >= self.core_hist.len() {
                                        break;
                                    }
                                    let left = row_rect.left() + col as f32 * (cw + CELL_GAP);
                                    let rect = egui::Rect::from_min_size(
                                        egui::pos2(left, row_rect.top()),
                                        Vec2::new(cw, ch),
                                    );
                                    if rect.right() > row_rect.right() + 1.0 {
                                        break;
                                    }
                                    let painter = ui.painter();
                                    painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
                                    let cur = self.load.core_usage.get(idx).copied().unwrap_or(0.0);
                                    painter.text(
                                        rect.left_top() + egui::vec2(text_pad, 4.0),
                                        egui::Align2::LEFT_TOP,
                                        format!("CPU {idx}"),
                                        egui::FontId::proportional(11.0),
                                        ui.visuals().weak_text_color(),
                                    );
                                    painter.text(
                                        egui::pos2(rect.right() - text_pad, rect.top() + 4.0),
                                        egui::Align2::RIGHT_TOP,
                                        format!("{cur:.0}%"),
                                        egui::FontId::proportional(11.0),
                                        self.palette.cpu,
                                    );
                                    let graph_rect = egui::Rect::from_min_max(
                                        egui::pos2(rect.left() + 6.0, rect.top() + 20.0),
                                        egui::pos2(rect.right() - 6.0, rect.bottom() - 4.0),
                                    );
                                    util::paint_mini_graph(
                                        painter,
                                        graph_rect,
                                        &self.core_hist[idx],
                                        100.0,
                                        self.palette.cpu,
                                        style,
                                    );
                                }
                                // 論理プロセッサ表示でも右クリックで「全体的な使用率」に戻せる
                                row_resp.context_menu(|ui| self.cpu_graph_menu(ui));
                            }
                        } else if let Some((ah, rh, wh, max)) = disk_dual {
                            // 2 段構成:
                            // 上 = アクティブな時間 (%)、下 = ディスクの転送速度 (読み取り/書き込み)
                            let main_h = (gh * 0.62).max(80.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("アクティブな時間")
                                        .size(12.0)
                                        .color(ui.visuals().weak_text_color()),
                                );
                            });
                            let resp = util::perf_chart(
                                ui,
                                &ah,
                                100.0,
                                self.palette.mem,
                                Vec2::new(gw, main_h),
                                style,
                            );
                            graph_double_clicked |= resp.double_clicked();
                            resp.context_menu(|ui| {
                                Self::update_speed_menu(
                                    ui,
                                    &mut self.interval,
                                    &mut self.paused,
                                    &mut self.graph_animation,
                                    &mut self.graph_spline,
                                )
                            });
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("ディスクの転送速度")
                                        .size(12.0)
                                        .color(ui.visuals().weak_text_color()),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{}/秒",
                                                util::fmt_bytes(max as u64)
                                            ))
                                            .size(11.0)
                                            .color(ui.visuals().weak_text_color()),
                                        );
                                    },
                                );
                            });
                            let r = util::perf_dual_chart(
                                ui,
                                &rh,
                                &wh,
                                max,
                                self.palette.cpu,
                                self.palette.disk_write,
                                Vec2::new(gw, (gh - main_h - 12.0).max(60.0)),
                                style,
                            );
                            graph_double_clicked |= r.double_clicked();
                        } else if let Some((rh, sh, max)) = net_dual {
                            // ネットワーク: 送信(黄) / 受信(緑) の 2 本線 (凡例付き)
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("送信 / 受信")
                                        .size(12.0)
                                        .color(ui.visuals().weak_text_color()),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{}/秒",
                                                util::fmt_bytes(max as u64)
                                            ))
                                            .size(11.0)
                                            .color(ui.visuals().weak_text_color()),
                                        );
                                    },
                                );
                            });
                            let r = util::perf_dual_chart(
                                ui,
                                &rh,
                                &sh,
                                max,
                                self.palette.net_recv,
                                self.palette.net_send,
                                Vec2::new(gw, gh),
                                style,
                            );
                            graph_double_clicked |= r.double_clicked();
                            r.context_menu(|ui| {
                                Self::update_speed_menu(
                                    ui,
                                    &mut self.interval,
                                    &mut self.paused,
                                    &mut self.graph_animation,
                                    &mut self.graph_spline,
                                )
                            });
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("■ 送信")
                                        .size(11.0)
                                        .color(self.palette.net_send),
                                );
                                ui.label(
                                    RichText::new("■ 受信")
                                        .size(11.0)
                                        .color(self.palette.net_recv),
                                );
                            });
                        } else {
                            let resp =
                                util::perf_chart(ui, hist, 100.0, color, Vec2::new(gw, gh), style);
                            graph_double_clicked |= resp.double_clicked();
                            if self.perf_sel == PerfSel::Cpu {
                                let label = self
                                    .load
                                    .cpu_temp_c
                                    .map(|t| util::format_temp(t, self.temp_unit))
                                    .unwrap_or_else(|| "温度 —".to_owned());
                                util::paint_temp_overlay(
                                    ui,
                                    resp.rect,
                                    &self.cpu_temp_hist,
                                    self.palette.warn,
                                    style,
                                    &label,
                                );
                            } else if let PerfSel::Gpu(id) = &self.perf_sel {
                                let label = self
                                    .load
                                    .gpus
                                    .iter()
                                    .position(|g| &g.id == id)
                                    .and_then(|index| {
                                        self.load.gpu_temps.get(index).copied().flatten()
                                    })
                                    .map(|t| util::format_temp(t, self.temp_unit))
                                    .unwrap_or_else(|| "温度 —".to_owned());
                                let hist = find_hist(&self.gpu_temp_hist, id, &empty_hist);
                                util::paint_temp_overlay(
                                    ui,
                                    resp.rect,
                                    hist,
                                    self.palette.warn,
                                    style,
                                    &label,
                                );
                            }
                            match &self.perf_sel {
                                PerfSel::Cpu => {
                                    resp.on_hover_text("右クリックでグラフの変更")
                                        .context_menu(|ui| self.cpu_graph_menu(ui));
                                }
                                PerfSel::Gpu(id) => {
                                    let engines = self
                                        .load
                                        .gpus
                                        .iter()
                                        .find(|g| &g.id == id)
                                        .map(|g| g.engines.clone())
                                        .unwrap_or_default();
                                    let sel = &mut self.gpu_sel;
                                    let interval = &mut self.interval;
                                    let paused = &mut self.paused;
                                    let animation = &mut self.graph_animation;
                                    let spline = &mut self.graph_spline;
                                    resp.on_hover_text("右クリックでグラフの変更 (エンジン種別)")
                                        .context_menu(move |ui| {
                                            Self::engine_graph_menu(
                                                ui, sel, &engines, false, interval, paused,
                                                animation, spline,
                                            )
                                        });
                                    // 「専用 GPU メモリ」の第2グラフ
                                    let mem_hist = self.gpu_mem_hist.clone();
                                    let mem_max = util::nice_max(&mem_hist, &mem_hist);
                                    ui.add_space(6.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("専用 GPU メモリ")
                                                .size(12.0)
                                                .color(ui.visuals().weak_text_color()),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(util::fmt_bytes(mem_max as u64))
                                                        .size(11.0)
                                                        .color(ui.visuals().weak_text_color()),
                                                );
                                            },
                                        );
                                    });
                                    let r = util::perf_dual_chart(
                                        ui,
                                        &mem_hist,
                                        &mem_hist,
                                        mem_max,
                                        self.palette.gpu,
                                        self.palette.gpu,
                                        Vec2::new(gw, (gh * 0.3).max(50.0)),
                                        style,
                                    );
                                    graph_double_clicked |= r.double_clicked();
                                }
                                PerfSel::Npu(id) => {
                                    let engines = self
                                        .load
                                        .npus
                                        .iter()
                                        .find(|n| &n.id == id)
                                        .map(|n| n.engines.clone())
                                        .unwrap_or_default();
                                    if !engines.is_empty() {
                                        let sel = &mut self.npu_sel;
                                        let interval = &mut self.interval;
                                        let paused = &mut self.paused;
                                        let animation = &mut self.graph_animation;
                                        let spline = &mut self.graph_spline;
                                        resp.on_hover_text(
                                            "右クリックでグラフの変更 (エンジン種別)",
                                        )
                                        .context_menu(
                                            move |ui| {
                                                Self::engine_graph_menu(
                                                    ui, sel, &engines, true, interval, paused,
                                                    animation, spline,
                                                )
                                            },
                                        );
                                    }
                                    // NPU 専用メモリの第2グラフ
                                    let mem_hist = self.npu_mem_hist.clone();
                                    let mem_max = util::nice_max(&mem_hist, &mem_hist);
                                    ui.add_space(6.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("専用 NPU メモリ")
                                                .size(12.0)
                                                .color(ui.visuals().weak_text_color()),
                                        );
                                    });
                                    let r = util::perf_dual_chart(
                                        ui,
                                        &mem_hist,
                                        &mem_hist,
                                        mem_max,
                                        self.palette.npu,
                                        self.palette.npu,
                                        Vec2::new(gw, (gh * 0.3).max(50.0)),
                                        style,
                                    );
                                    graph_double_clicked |= r.double_clicked();
                                }
                                _ => {
                                    resp.context_menu(|ui| {
                                        Self::update_speed_menu(
                                            ui,
                                            &mut self.interval,
                                            &mut self.paused,
                                            &mut self.graph_animation,
                                            &mut self.graph_spline,
                                        )
                                    });
                                }
                            }
                        }
                        ui.add_space(10.0);
                        ui.separator();

                        // 詳細情報 (幅に応じて 1〜3 列へ自動切替)
                        let d = &self.load;
                        if graph_double_clicked {
                            self.graph_solo = !self.graph_solo;
                        }
                        let mut smart_open: Option<String> = None;
                        if !self.graph_solo {
                            let pal = self.palette;
                            let is_cpu = self.perf_sel == PerfSel::Cpu;
                            let num_cols = detail_column_count(is_cpu, pane_w);
                            if is_cpu {
                                match num_cols {
                                    3 => {
                                        ui.scope(|ui| {
                                            ui.spacing_mut().item_spacing.x = 16.0;
                                            ui.columns(3, |cols| {
                                                cols[0].vertical(|ui| {
                                                    Self::render_cpu_details_col1(
                                                        ui,
                                                        d,
                                                        self.temp_unit,
                                                        108.0,
                                                    );
                                                });
                                                cols[1].vertical(|ui| {
                                                    Self::render_cpu_details_col2(ui, d, 78.0);
                                                });
                                                cols[2].vertical(|ui| {
                                                    Self::render_cpu_details_col3(ui, d, 82.0);
                                                });
                                            });
                                        });
                                    }
                                    2 => {
                                        ui.scope(|ui| {
                                            ui.spacing_mut().item_spacing.x = 16.0;
                                            ui.columns(2, |cols| {
                                                cols[0].vertical(|ui| {
                                                    Self::render_cpu_details_col1(
                                                        ui,
                                                        d,
                                                        self.temp_unit,
                                                        112.0,
                                                    );
                                                });
                                                cols[1].vertical(|ui| {
                                                    Self::render_cpu_details_col2(ui, d, 84.0);
                                                    Self::render_cpu_details_col3(ui, d, 84.0);
                                                });
                                            });
                                        });
                                    }
                                    _ => {
                                        ui.vertical(|ui| {
                                            Self::render_cpu_details_col1(
                                                ui,
                                                d,
                                                self.temp_unit,
                                                124.0,
                                            );
                                            Self::render_cpu_details_col2(ui, d, 124.0);
                                            Self::render_cpu_details_col3(ui, d, 124.0);
                                        });
                                    }
                                }
                            } else {
                                let is_gpu = matches!(self.perf_sel, PerfSel::Gpu(_));
                                if num_cols >= 2 {
                                    let right_label_w = if is_gpu { 165.0 } else { 135.0 };
                                    ui.scope(|ui| {
                                        ui.spacing_mut().item_spacing.x = 16.0;
                                        ui.columns(2, |cols| {
                                            cols[0].vertical(|ui| {
                                                Self::render_perf_details_left(
                                                    ui,
                                                    &self.perf_sel,
                                                    d,
                                                    self.temp_unit,
                                                    pal,
                                                    135.0,
                                                    &mut smart_open,
                                                );
                                            });
                                            cols[1].vertical(|ui| {
                                                Self::render_perf_details_right(
                                                    ui,
                                                    &self.perf_sel,
                                                    d,
                                                    right_label_w,
                                                );
                                            });
                                        });
                                    });
                                } else {
                                    let label_w = if is_gpu { 165.0 } else { 145.0 };
                                    ui.vertical(|ui| {
                                        Self::render_perf_details_left(
                                            ui,
                                            &self.perf_sel,
                                            d,
                                            self.temp_unit,
                                            pal,
                                            label_w,
                                            &mut smart_open,
                                        );
                                        Self::render_perf_details_right(
                                            ui,
                                            &self.perf_sel,
                                            d,
                                            label_w,
                                        );
                                    });
                                }
                            }
                        }
                        if let Some(id) = smart_open {
                            // 開いた瞬間の最新 SMART を取得してから表示する
                            self.refresh_smart(&id);
                            self.smart_dialog_disk = Some(id);
                        }
                        content_h = ui.min_rect().height();
                    });
            });
        // 実測に基づき予約高さを補正 (数フレームで収まりに収束する)
        if !self.graph_solo && content_h > 0.0 {
            // フレーム上下の余白 24px を含めて判定する
            let diff = content_h + 24.0 - viewport_h;
            if diff > 0.5 {
                self.perf_overhead =
                    (self.perf_overhead + diff.min(48.0)).min((viewport_h - 80.0).max(80.0));
            } else if diff < -60.0 {
                self.perf_overhead = (self.perf_overhead - 8.0).max(260.0);
            }
        }
    }

    fn render_cpu_details_col1(ui: &mut egui::Ui, d: &SysLoad, temp_unit: u8, label_w: f32) {
        Self::detail_row_w(ui, "利用率", format!("{:.1}%", d.cpu), label_w);
        Self::detail_row_w(
            ui,
            "速度",
            format!("{:.2} GHz", d.cpu_freq_mhz as f64 / 1000.0),
            label_w,
        );
        if let Some(mhz) = d.cpu_base_mhz {
            Self::detail_row_w(
                ui,
                "基本速度",
                format!("{:.2} GHz", mhz as f64 / 1000.0),
                label_w,
            );
        }
        Self::detail_row_w(
            ui,
            "温度",
            d.cpu_temp_c
                .map(|t| util::format_temp(t, temp_unit))
                .unwrap_or_else(|| "—".to_owned()),
            label_w,
        );
        if let Some(cores) = d.cpu_physical_cores {
            Self::detail_row_w(ui, "コア数", cores.to_string(), label_w);
        }
        Self::detail_row_w(
            ui,
            "論理プロセッサ数",
            d.logical_cores.to_string(),
            label_w,
        );
    }

    fn render_cpu_details_col2(ui: &mut egui::Ui, d: &SysLoad, label_w: f32) {
        if let Some(v) = d.cpu_virtualization {
            Self::detail_row_w(ui, "仮想化", if v { "有効" } else { "無効" }, label_w);
        }
        for (label, bytes) in &d.cpu_caches {
            Self::detail_row_w(ui, label, util::fmt_bytes(*bytes), label_w);
        }
    }

    fn render_cpu_details_col3(ui: &mut egui::Ui, d: &SysLoad, label_w: f32) {
        Self::detail_row_w(ui, "プロセス数", d.processes.to_string(), label_w);
        Self::detail_row_w(ui, "スレッド数", d.threads.to_string(), label_w);
        Self::detail_row_w(ui, "ハンドル数", d.handles.to_string(), label_w);
        let s = d.uptime_secs;
        Self::detail_row_w(
            ui,
            "稼働時間",
            format!(
                "{}:{:02}:{:02}:{:02}",
                s / 86400,
                s / 3600 % 24,
                s / 60 % 60,
                s % 60
            ),
            label_w,
        );
    }

    fn render_perf_details_left(
        ui: &mut egui::Ui,
        sel: &PerfSel,
        d: &SysLoad,
        temp_unit: u8,
        pal: Palette,
        label_w: f32,
        smart_open: &mut Option<String>,
    ) {
        let gb = util::fmt_bytes;
        match sel {
            PerfSel::Cpu => {}
            PerfSel::Ram => {
                Self::detail_row_w(ui, "使用中", gb(d.mem_used), label_w);
                Self::detail_row_w(ui, "利用可能", gb(d.mem_available), label_w);
                if let Some(factor) = &d.mem_form_factor {
                    Self::detail_row_w(ui, "フォームファクタ", factor.clone(), label_w);
                }
                if let (Some(used), Some(total)) = (d.mem_slots_used, d.mem_slots_total) {
                    Self::detail_row_w(ui, "スロット", format!("{used}/{total}"), label_w);
                }
                Self::detail_row_w(
                    ui,
                    "コミット済み",
                    format!("{} / {}", gb(d.commit_used), gb(d.commit_limit)),
                    label_w,
                );
                Self::detail_row_w(ui, "キャッシュ済み", gb(d.cached), label_w);
                Self::detail_row_w(ui, "ページ プール", gb(d.kernel_paged), label_w);
                Self::detail_row_w(ui, "非ページ プール", gb(d.kernel_nonpaged), label_w);
            }
            PerfSel::Disk(id) => {
                if let Some(disk) = d.disks.iter().find(|x| &x.id == id) {
                    Self::detail_row_w(
                        ui,
                        "アクティブな時間",
                        format!("{:.0}%", disk.active_pct),
                        label_w,
                    );
                    Self::detail_row_w(
                        ui,
                        "平均応答時間",
                        format!("{:.1} ミリ秒", disk.response_ms),
                        label_w,
                    );
                    Self::detail_row_w(
                        ui,
                        "読み取り速度",
                        util::fmt_rate(disk.read_bps),
                        label_w,
                    );
                    Self::detail_row_w(
                        ui,
                        "書き込み速度",
                        util::fmt_rate(disk.write_bps),
                        label_w,
                    );
                    if let Some(smart) = &disk.smart {
                        use crate::smart::SmartStatus;
                        let health_color = match smart.status {
                            SmartStatus::Good => pal.mem,
                            SmartStatus::Caution => pal.warn,
                            SmartStatus::Bad => pal.danger,
                            SmartStatus::Unknown => ui.visuals().weak_text_color(),
                        };
                        Self::detail_row_colored_w(
                            ui,
                            "健康状態",
                            smart.status_text(),
                            health_color,
                            label_w,
                        );
                        if let Some(temp) = smart.temperature_c {
                            let temp_color = if temp >= 70 {
                                pal.danger
                            } else if temp >= 60 {
                                pal.warn
                            } else {
                                pal.cpu
                            };
                            Self::detail_row_colored_w(
                                ui,
                                "温度",
                                util::format_temp(temp as f32, temp_unit),
                                temp_color,
                                label_w,
                            );
                        }
                        if ui.add(egui::Button::new("SMART 詳細...")).clicked() {
                            *smart_open = Some(id.clone());
                        }
                    }
                }
            }
            PerfSel::Gpu(id) => {
                if let Some(g) = d.gpus.iter().find(|x| &x.id == id) {
                    Self::detail_row_w(ui, "使用率", format!("{:.1}%", g.usage), label_w);
                    let gpu_temp = d
                        .gpus
                        .iter()
                        .position(|x| &x.id == id)
                        .and_then(|index| d.gpu_temps.get(index).copied().flatten());
                    Self::detail_row_w(
                        ui,
                        "温度",
                        gpu_temp
                            .map(|t| util::format_temp(t, temp_unit))
                            .unwrap_or_else(|| "—".to_owned()),
                        label_w,
                    );
                    Self::detail_row_w(
                        ui,
                        "専用 GPU メモリ",
                        format!("{} / {}", gb(g.mem_used), gb(g.mem_total)),
                        label_w,
                    );
                    Self::detail_row_w(
                        ui,
                        "共有 GPU メモリ",
                        format!("{} / {}", gb(d.gpu_shared), gb(d.mem_total)),
                        label_w,
                    );
                    Self::detail_row_w(ui, "専用メモリ使用", gb(d.gpu_dedicated), label_w);
                }
            }
            PerfSel::Npu(id) => {
                let n = d.npus.iter().find(|x| &x.id == id);
                Self::detail_row_w(
                    ui,
                    "使用率",
                    format!("{:.1}%", n.map(|n| n.usage).unwrap_or(0.0)),
                    label_w,
                );
                Self::detail_row_w(ui, "専用 NPU メモリ", gb(d.npu_dedicated), label_w);
                Self::detail_row_w(ui, "共有 NPU メモリ", gb(d.npu_shared), label_w);
                Self::detail_row_w(
                    ui,
                    "状態",
                    if d.npu_available {
                        "計測中"
                    } else if d.npu_device_present {
                        "搭載済み・使用率取得不可"
                    } else {
                        "非搭載"
                    },
                    label_w,
                );
            }
            PerfSel::Net(id) => {
                if let Some(a) = d.adapters.iter().find(|x| &x.id == id) {
                    Self::detail_row_w(ui, "アダプター名", a.label.clone(), label_w);
                    Self::detail_row_w(ui, "説明", a.description.clone(), label_w);
                    let speed = a.link_speed_bps as f64 / 1_000_000.0;
                    Self::detail_row_w(
                        ui,
                        "帯域幅",
                        if speed >= 1000.0 {
                            format!("{:.1} Gbps", speed / 1000.0)
                        } else {
                            format!("{speed:.1} Mbps")
                        },
                        label_w,
                    );
                    if a.is_wifi {
                        Self::detail_row_w(
                            ui,
                            "SSID",
                            if a.ssid.is_empty() {
                                "—".to_owned()
                            } else {
                                a.ssid.clone()
                            },
                            label_w,
                        );
                        Self::detail_row_w(
                            ui,
                            "規格",
                            a.wifi_standard.clone().unwrap_or_else(|| "—".to_owned()),
                            label_w,
                        );
                        Self::detail_row_w(
                            ui,
                            "信号強度",
                            match a.signal_dbm {
                                Some(dbm) => format!("約 {dbm} dBm"),
                                None => "—".to_owned(),
                            },
                            label_w,
                        );
                        Self::detail_row_w(ui, "信号品質", format!("{}%", a.signal_pct), label_w);
                    } else {
                        Self::detail_row_w(ui, "状態", a.status.clone(), label_w);
                    }
                }
            }
        }
    }

    fn render_perf_details_right(ui: &mut egui::Ui, sel: &PerfSel, d: &SysLoad, label_w: f32) {
        let gb = util::fmt_bytes;
        match sel {
            PerfSel::Cpu => {}
            PerfSel::Ram => {
                Self::detail_row_w(ui, "合計 (物理)", gb(d.mem_total), label_w);
                Self::detail_row_w(ui, "プロセス数", d.processes.to_string(), label_w);
            }
            PerfSel::Disk(id) => {
                if let Some(disk) = d.disks.iter().find(|x| &x.id == id) {
                    Self::detail_row_w(ui, "容量", gb(disk.total), label_w);
                    Self::detail_row_w(ui, "フォーマット済み", gb(disk.total), label_w);
                    let system = disk.letters.iter().any(|l| l == "C");
                    Self::detail_row_w(
                        ui,
                        "システム ディスク",
                        if system { "はい" } else { "いいえ" },
                        label_w,
                    );
                    Self::detail_row_w(
                        ui,
                        "ページ ファイル",
                        if system { "はい" } else { "いいえ" },
                        label_w,
                    );
                    Self::detail_row_w(ui, "種類", disk.type_label.clone(), label_w);
                    Self::detail_row_w(ui, "空き容量", gb(disk.free), label_w);
                }
            }
            PerfSel::Gpu(id) => {
                if let Some(g) = d.gpus.iter().find(|x| &x.id == id) {
                    Self::detail_row_w(ui, "モデル", g.model.clone(), label_w);
                    let top = g.engines.first();
                    Self::detail_row_w(
                        ui,
                        "最も使用された GPU エンジン",
                        match top {
                            Some((k, v)) => {
                                format!("{} ({v:.1}%)", crate::perf::engine_display_name(k))
                            }
                            None => "—".to_owned(),
                        },
                        label_w,
                    );
                }
            }
            PerfSel::Npu(id) => {
                let has_counter = d
                    .npus
                    .iter()
                    .find(|x| &x.id == id)
                    .map(|n| !n.engines.is_empty())
                    .unwrap_or(false);
                Self::detail_row_w(
                    ui,
                    "カウンタ",
                    if has_counter {
                        "NPU Engine"
                    } else if d.npu_device_present {
                        "未提供 (デバイスは搭載済み)"
                    } else {
                        "—"
                    },
                    label_w,
                );
            }
            PerfSel::Net(id) => {
                if let Some(a) = d.adapters.iter().find(|x| &x.id == id) {
                    Self::detail_row_w(ui, "送信", util::fmt_rate(a.sent_bps), label_w);
                    Self::detail_row_w(ui, "受信", util::fmt_rate(a.recv_bps), label_w);
                    Self::detail_row_w(ui, "状態", a.status.clone(), label_w);
                    Self::detail_row_w(
                        ui,
                        "ローカル IPv4",
                        if a.ipv4_local.is_empty() {
                            "—".to_owned()
                        } else {
                            a.ipv4_local.join(", ")
                        },
                        label_w,
                    );
                    Self::detail_row_w(
                        ui,
                        "グローバル IPv4",
                        if a.ipv4_global.is_empty() {
                            "—".to_owned()
                        } else {
                            a.ipv4_global.join(", ")
                        },
                        label_w,
                    );
                    Self::detail_row_w(
                        ui,
                        "ローカル IPv6",
                        if a.ipv6_local.is_empty() {
                            "—".to_owned()
                        } else {
                            a.ipv6_local.join(", ")
                        },
                        label_w,
                    );
                    Self::detail_row_w(
                        ui,
                        "グローバル IPv6",
                        if a.ipv6_global.is_empty() {
                            "—".to_owned()
                        } else {
                            a.ipv6_global.join(", ")
                        },
                        label_w,
                    );
                }
            }
        }
    }

    /// 背景画像を指定の表示方法で描画する。
    /// 0=引き伸ばす, 1=縦横比を保って切り抜く, 2=縦横比を保って収める, 3=タイル
    fn paint_background_image(
        painter: &egui::Painter,
        tex: &egui::TextureHandle,
        rect: egui::Rect,
        fit: u8,
        image_size: Vec2,
    ) {
        if image_size.x <= 0.0 || image_size.y <= 0.0 || rect.width() <= 0.0 || rect.height() <= 0.0
        {
            return;
        }
        let uv_full = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        match fit {
            1 => {
                // 画面を覆うように拡大し、はみ出した部分を切り抜く
                let ar_screen = rect.width() / rect.height();
                let ar_image = image_size.x / image_size.y;
                let uv = if ar_image > ar_screen {
                    let frac = ar_screen / ar_image;
                    let x = (1.0 - frac) * 0.5;
                    egui::Rect::from_min_max(egui::pos2(x, 0.0), egui::pos2(1.0 - x, 1.0))
                } else {
                    let frac = ar_image / ar_screen;
                    let y = (1.0 - frac) * 0.5;
                    egui::Rect::from_min_max(egui::pos2(0.0, y), egui::pos2(1.0, 1.0 - y))
                };
                painter.image(tex.id(), rect, uv, Color32::WHITE);
            }
            2 => {
                // 縦横比を保ったまま全体を収める (余白は背景色)
                let scale = (rect.width() / image_size.x).min(rect.height() / image_size.y);
                let target = egui::Rect::from_center_size(rect.center(), image_size * scale);
                painter.image(tex.id(), target, uv_full, Color32::WHITE);
            }
            3 => {
                // 元サイズでタイル状に繰り返す
                let mut y = rect.top();
                while y < rect.bottom() {
                    let mut x = rect.left();
                    while x < rect.right() {
                        let tile = egui::Rect::from_min_size(egui::pos2(x, y), image_size);
                        painter.image(tex.id(), tile, uv_full, Color32::WHITE);
                        x += image_size.x;
                    }
                    y += image_size.y;
                }
            }
            _ => {
                // 全体に引き伸ばす
                painter.image(tex.id(), rect, uv_full, Color32::WHITE);
            }
        }
    }

    fn startup_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("ログイン時に自動起動するアプリ:");
            if ui.button("再読み込み").clicked() {
                self.startup_entries = startup::list();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new("右クリックで削除 / スイッチで有効・無効切替")
                        .size(12.0)
                        .color(ui.visuals().weak_text_color()),
                );
            });
        });
        ui.add_space(2.0);

        let entries = self.startup_entries.clone();
        self.icon_cache.reset_frame();
        let mut entry_icons: HashMap<String, Option<egui::TextureHandle>> = HashMap::new();
        for entry in entries.iter().take(60) {
            let path = icon::exe_path_from_command(&entry.command);
            let key = if path.is_empty() {
                entry.name.clone()
            } else {
                path.clone()
            };
            entry_icons.insert(
                entry.name.clone(),
                self.icon_cache.get(ui.ctx(), &key, &path),
            );
        }
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::auto().at_least(180.0).clip(true)) // 名前
            .column(Column::initial(104.0)) // 状態
            .column(Column::initial(170.0).clip(true)) // 種類
            .column(Column::auto().at_least(320.0).clip(true)) // コマンド
            .header(24.0, |mut header| {
                header.col(|ui| {
                    ui.strong("名前");
                });
                header.col(|ui| {
                    ui.strong("状態");
                });
                header.col(|ui| {
                    ui.strong("種類");
                });
                header.col(|ui| {
                    ui.strong("コマンド / パス");
                });
            })
            .body(|mut body| {
                for entry in entries {
                    body.row(26.0, |mut row| {
                        row.col(|ui| {
                            if let Some(tex) = entry_icons.get(&entry.name).and_then(|t| t.as_ref())
                            {
                                icon::paint(ui, tex);
                            }
                            ui.label(&entry.name);
                        });
                        row.col(|ui| {
                            let mut on = entry.enabled;
                            ui.horizontal(|ui| {
                                let response = toggle_switch(ui, &mut on, self.palette.secondary);
                                if response.changed() {
                                    match startup::set_enabled(&entry, on) {
                                        Ok(()) => {
                                            self.startup_entries = startup::list();
                                            self.notify(format!(
                                                "「{}」を{}にしました",
                                                entry.name,
                                                if on { "有効" } else { "無効" }
                                            ));
                                        }
                                        Err(e) => self.notify(format!("切替失敗: {e}")),
                                    }
                                }
                                ui.label(RichText::new(if on { "有効" } else { "無効" }).color(
                                    if on {
                                        self.palette.secondary
                                    } else {
                                        ui.visuals().weak_text_color()
                                    },
                                ));
                            });
                        });
                        row.col(|ui| {
                            ui.label(entry.kind.label());
                        });
                        row.col(|ui| {
                            ui.label(RichText::new(&entry.command).size(12.0));
                        });
                        row.response().context_menu(|ui| {
                            if ui.button("削除").clicked() {
                                self.confirm_delete = Some(entry.clone());
                                ui.close();
                            }
                        });
                    });
                }
            });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("プロセス: {}", self.rows.len())).size(12.0));
            ui.separator();
            match &self.net {
                Some(session) if session.is_alive() => {
                    ui.label(
                        RichText::new("ネットワーク計測: 有効 (ETW)")
                            .size(12.0)
                            .color(self.palette.mem),
                    );
                }
                Some(_) => {
                    ui.label(
                        RichText::new("ネットワーク計測: セッション停止")
                            .size(12.0)
                            .color(self.palette.warn),
                    );
                }
                None => {
                    if let Some(err) = &self.net_err {
                        ui.label(
                            RichText::new(format!("ネットワーク計測: 無効 — {err}"))
                                .size(12.0)
                                .color(self.palette.warn),
                        );
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt("refresh_interval")
                    .selected_text(format!("{} 秒", self.interval))
                    .width(70.0)
                    .show_ui(ui, |ui| {
                        for v in [0.5_f32, 1.0, 2.0, 5.0] {
                            ui.selectable_value(&mut self.interval, v, format!("{v} 秒"));
                        }
                    });
                ui.label(RichText::new("更新間隔:").size(12.0));
                if let Some((msg, _)) = &self.toast {
                    ui.separator();
                    ui.label(RichText::new(msg).size(12.0).color(self.palette.primary));
                }
            });
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        // すべてのダイアログをモーダル化: 背景をグレーアウトし、Esc で閉じる
        if self.any_modal() {
            Self::modal_backdrop(ctx);
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.settings_open = false;
                self.smart_dialog_disk = None;
                self.confirm_kill = None;
                self.confirm_kill_tree = None;
                self.confirm_delete = None;
            }
        }
        if let Some((pid, name)) = self.confirm_kill.clone() {
            egui::Window::new("タスクの終了")
                .collapsible(false)
                .resizable(false)
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_min_width(320.0);
                    ui.label(format!("「{name}」(PID {pid}) を強制終了しますか？"));
                    ui.label(
                        RichText::new("保存されていないデータは失われます。")
                            .small()
                            .color(self.palette.warn),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button(RichText::new("終了する").color(self.palette.danger))
                            .clicked()
                        {
                            match process::kill(pid) {
                                Ok(()) => self.notify(format!("PID {pid} を終了しました")),
                                Err(e) => self.notify(e),
                            }
                            self.confirm_kill = None;
                            self.selected = None;
                            self.refresh();
                        }
                        if ui.button("キャンセル").clicked() {
                            self.confirm_kill = None;
                        }
                    });
                });
        }

        if let Some((pid, name)) = self.confirm_kill_tree.clone() {
            egui::Window::new("プロセス ツリーの終了")
                .collapsible(false)
                .resizable(false)
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_min_width(340.0);
                    ui.label(format!(
                        "「{name}」(PID {pid}) とその子孫プロセスすべてを強制終了しますか？"
                    ));
                    ui.label(
                        RichText::new("対象プロセスが起動したすべての子プロセスも終了します。")
                            .small()
                            .color(self.palette.warn),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button(RichText::new("終了する").color(self.palette.danger))
                            .clicked()
                        {
                            let rows = self.rows.clone();
                            match process::kill_tree(pid, &rows) {
                                Ok(()) => self.notify(format!("PID {pid} のツリーを終了しました")),
                                Err(e) => self.notify(e),
                            }
                            self.confirm_kill_tree = None;
                            self.selected = None;
                            self.refresh();
                        }
                        if ui.button("キャンセル").clicked() {
                            self.confirm_kill_tree = None;
                        }
                    });
                });
        }

        if let Some(entry) = self.confirm_delete.clone() {
            egui::Window::new("スタートアップから削除")
                .collapsible(false)
                .resizable(false)
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_min_width(340.0);
                    ui.label(format!(
                        "「{}」をスタートアップから削除しますか？",
                        entry.name
                    ));
                    ui.label(
                        RichText::new("レジストリ値またはファイルが削除されます。")
                            .small()
                            .color(self.palette.warn),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button(RichText::new("削除する").color(self.palette.danger))
                            .clicked()
                        {
                            match startup::delete(&entry) {
                                Ok(()) => {
                                    self.notify(format!("「{}」を削除しました", entry.name));
                                    self.startup_entries = startup::list();
                                }
                                Err(e) => self.notify(format!("削除失敗: {e}")),
                            }
                            self.confirm_delete = None;
                        }
                        if ui.button("キャンセル").clicked() {
                            self.confirm_delete = None;
                        }
                    });
                });
        }

        // ==================== 設定ダイアログ ====================
        if self.settings_open {
            let mut open = true;
            let mut dark = self.dark_mode;
            let mut top = self.always_on_top;
            let mut tab_mode = self.startup_tab_mode;
            let mut confirm = self.confirm_kill_setting;
            let mut replace = self.replace_taskmgr;
            let mut tray_icon = self.tray_icon;
            let mut close_to_tray = self.close_to_tray;
            let mut minimize_to_tray = self.minimize_to_tray;
            let mut tray_usage_tip = self.tray_usage_tip;
            let mut autostart = self.autostart;
            let mut start_in_tray = self.start_in_tray;
            let mut temp_unit = self.temp_unit;
            let mut font_family = self.font_family.clone();
            let mut bg_image_path = self.bg_image_path.clone();
            let mut bg_fit = self.bg_fit;
            let mut bg_overlay_alpha = self.bg_overlay_alpha;
            let mut window_opacity = self.window_opacity;
            let mut interval = self.interval;
            let mut anim = self.graph_animation;
            let mut spline = self.graph_spline;
            let mut page = self.settings_page;
            let mut dark_colors = self.saved_settings.dark_colors;
            let mut light_colors = self.saved_settings.light_colors;
            let mut remote_enabled = self.remote_enabled;
            let mut remote_lan = self.remote_lan;
            let mut remote_port = self.remote_port;
            let mut remote_token = self.remote_token.clone();
            let mut remote_targets = self.remote_targets.clone();
            let mut remote_draft = self.remote_draft.clone();
            let mut remote_local_ip = self.remote_local_ip.clone();
            let remote_local_addresses = self.remote_local_addresses.clone();
            let ifeo_active = integration::is_replace_active();

            egui::Window::new("設定")
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .order(egui::Order::Foreground)
                .default_size([620.0, 560.0])
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut page, 0, "外観");
                        ui.selectable_value(&mut page, 1, "グラフと更新間隔");
                        ui.selectable_value(&mut page, 2, "動作");
                        ui.selectable_value(&mut page, 3, "システム統合");
                        ui.selectable_value(&mut page, 4, "リモート");
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .min_scrolled_height(440.0)
                        .max_height(440.0)
                        .show(ui, |ui| match page {
                        0 => {
                            ui.label(RichText::new("テーマ").strong());
                            ui.horizontal(|ui| {
                                ui.radio_value(&mut dark, true, "ダークモード");
                                ui.radio_value(&mut dark, false, "ホワイトモード");
                            });
                            ui.add_space(8.0);
                            ui.label(RichText::new("配色").strong());
                            let defaults = if dark {
                                Palette::dark_default()
                            } else {
                                Palette::light_default()
                            };
                            egui::Grid::new("palette_grid")
                                .num_columns(3)
                                .spacing([16.0, 4.0])
                                .show(ui, |ui| {
                                    for i in 0..12 {
                                        let mut color = if dark {
                                            dark_colors.as_array()[i]
                                        } else {
                                            light_colors.as_array()[i]
                                        };
                                        ui.horizontal(|ui| {
                                            if ui.color_edit_button_srgba(&mut color).changed() {
                                                if dark {
                                                    dark_colors.set(i, color);
                                                } else {
                                                    light_colors.set(i, color);
                                                }
                                            }
                                            ui.add_sized(
                                                [128.0, ui.spacing().interact_size.y],
                                                egui::Label::new(Palette::names()[i]).truncate(),
                                            );
                                            if ui.small_button("既定").clicked() {
                                                let c = defaults.as_array()[i];
                                                if dark {
                                                    dark_colors.set(i, c);
                                                } else {
                                                    light_colors.set(i, c);
                                                }
                                            }
                                        });
                                        if (i + 1) % 3 == 0 {
                                            ui.end_row();
                                        }
                                    }
                                });
                            if ui.button("すべて既定に戻す").clicked() {
                                dark_colors = Palette::dark_default();
                                light_colors = Palette::light_default();
                            }
                            ui.separator();
                            ui.label(RichText::new("フォント").strong());
                            ui.horizontal(|ui| {
                                ui.label(&font_family);
                                if ui.button("選択...").clicked() {
                                    self.font_picker_open = true;
                                    self.font_picker_original = font_family.clone();
                                    self.font_picker_search.clear();
                                }
                            });
                            ui.separator();
                            ui.label(RichText::new("背景画像").strong());
                            ui.horizontal(|ui| {
                                if ui.button("参照...").clicked() {
                                    if let Some(path) = util::pick_image() {
                                        bg_image_path = path;
                                    }
                                }
                                if ui.button("解除").clicked() {
                                    bg_image_path.clear();
                                }
                                ui.label(
                                    if bg_image_path.is_empty() {
                                        "未設定".to_owned()
                                    } else {
                                        std::path::Path::new(&bg_image_path)
                                            .file_name()
                                            .map(|n| n.to_string_lossy().to_string())
                                            .unwrap_or_else(|| bg_image_path.clone())
                                    },
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label("表示方法:");
                                let labels = [
                                    "引き伸ばす",
                                    "切り抜く (はみ出しをカット)",
                                    "全体を収める",
                                    "タイル",
                                ];
                                egui::ComboBox::from_id_salt("settings_bg_fit")
                                    .selected_text(labels[bg_fit.min(3) as usize])
                                    .show_ui(ui, |ui| {
                                        for (i, label) in labels.iter().enumerate() {
                                            ui.selectable_value(&mut bg_fit, i as u8, *label);
                                        }
                                    });
                            });
                            ui.add(
                                egui::Slider::new(&mut bg_overlay_alpha, 0..=100)
                                    .text("背景色の不透明度 (%)"),
                            );
                            ui.label(RichText::new("ウィンドウ").strong());
                            ui.add(
                                egui::Slider::new(&mut window_opacity, 10..=100)
                                    .text("全体の不透明度 (%)"),
                            );
                        }
                        1 => {
                            ui.label(RichText::new("更新の速度").strong());
                            for (label, value) in [
                                ("0.5 秒", 0.5_f32),
                                ("1 秒 (通常)", 1.0),
                                ("2 秒", 2.0),
                                ("5 秒 (低)", 5.0),
                            ] {
                                ui.radio_value(&mut interval, value, label);
                            }
                            ui.add_space(8.0);
                            ui.checkbox(&mut anim, "なめらかなアニメーション補間");
                            ui.checkbox(&mut spline, "スプライン補間 (滑らかな曲線)");
                        }
                        2 => {
                            ui.checkbox(&mut top, "常に手前に表示");
                            ui.add_space(8.0);
                            ui.label(RichText::new("起動時に開くタブ").strong());
                            ui.radio_value(&mut tab_mode, 0, "前回のタブを復元");
                            ui.radio_value(&mut tab_mode, 1, "常にプロセス");
                            ui.radio_value(&mut tab_mode, 2, "常にパフォーマンス");
                            ui.add_space(8.0);
                            ui.checkbox(&mut confirm, "タスク終了時に確認ダイアログを表示");
                            ui.add_space(8.0);
                            ui.label(RichText::new("温度の単位").strong());
                            ui.horizontal(|ui| {
                                ui.radio_value(&mut temp_unit, 0, "摂氏 (°C)");
                                ui.radio_value(&mut temp_unit, 1, "華氏 (°F)");
                            });
                        }
                        3 => {
                            ui.label(RichText::new("タスクトレイ").strong());
                            ui.checkbox(&mut tray_icon, "タスクトレイにアイコンを常駐する");
                            ui.checkbox(&mut close_to_tray, "閉じるボタンでトレイに格納する")
                                .on_hover_text(
                                    "有効時、×ボタンは終了せずトレイへ格納します。完全終了はトレイアイコンの右クリックメニューから行います。",
                                );
                            ui.checkbox(&mut minimize_to_tray, "最小化ボタンでもトレイに格納する")
                                .on_hover_text("タスクトレイアイコンが有効な場合に限ります");
                            ui.checkbox(
                                &mut tray_usage_tip,
                                "トレイアイコンのツールチップに CPU/メモリ使用率を表示",
                            );
                            ui.label(
                                RichText::new(format!(
                                    "トレイアイコン: {}",
                                    if self.tray_handle.is_some() { "有効" } else { "無効" }
                                ))
                                .small()
                                .color(ui.visuals().weak_text_color()),
                            );

                            ui.add_space(8.0);
                            ui.separator();
                            ui.label(RichText::new("起動").strong());
                            ui.checkbox(&mut autostart, "Windows サインイン時に MiniTask を起動する");
                            ui.add_enabled_ui(tray_icon, |ui| {
                                ui.checkbox(&mut start_in_tray, "タスクトレイに入った状態で起動する")
                                    .on_disabled_hover_text("タスクトレイアイコンを有効にしてください");
                            });
                            if !tray_icon {
                                start_in_tray = false;
                            }

                            ui.add_space(8.0);
                            ui.separator();
                            ui.label(RichText::new("タスクマネージャー置換").strong());
                            ui.checkbox(&mut replace, "タスクマネージャーの代わりにMiniTaskを起動")
                                .on_hover_text(
                                    "Ctrl+Shift+Esc やタスクバーからタスクマネージャーを開くと MiniTask が起動します",
                                );
                            ui.label(
                                RichText::new(format!(
                                    "現在の状態: {}",
                                    if ifeo_active { "有効" } else { "無効" }
                                ))
                                .small()
                                .color(ui.visuals().weak_text_color()),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("システム統合の切替には管理者権限が必要です。")
                                    .small()
                                    .color(self.palette.warn),
                            );

                            ui.add_space(8.0);
                            ui.separator();
                            ui.label(RichText::new("アップデート").strong());
                            ui.label(
                                RichText::new(format!(
                                    "現在のバージョン: {}",
                                    env!("CARGO_PKG_VERSION")
                                ))
                                .small()
                                .color(ui.visuals().weak_text_color()),
                            );
                            if self.update_busy {
                                ui.label("確認中 / ダウンロード中...");
                            } else if let Some(info) = self.update_info.clone() {
                                ui.label(
                                    RichText::new(format!("{} が利用可能", info.version))
                                        .color(self.palette.warn),
                                );
                                if ui.button("更新してインストール").clicked() {
                                    self.update_busy = true;
                                    let tx = self.update_tx.clone();
                                    std::thread::Builder::new()
                                        .name("minitask-update-download".to_owned())
                                        .stack_size(512 * 1024)
                                        .spawn(move || {
                                            let _ = tx.send(UpdateMsg::Download(
                                                crate::update::download(&info),
                                            ));
                                        })
                                        .expect("update download thread");
                                }
                            } else if ui.button("今すぐ更新を確認").clicked() {
                                self.update_busy = true;
                                let tx = self.update_tx.clone();
                                std::thread::Builder::new()
                                    .name("minitask-update-check".to_owned())
                                    .stack_size(512 * 1024)
                                    .spawn(move || {
                                        let _ = tx.send(UpdateMsg::Check(crate::update::check_latest()));
                                    })
                                    .expect("update check thread");
                            }
                            if let Some(msg) = &self.update_msg {
                                ui.label(
                                    RichText::new(msg)
                                        .small()
                                        .color(ui.visuals().weak_text_color()),
                                );
                            }
                        }
                        _ => {
                            ui.label(RichText::new("この PC を公開").strong());
                            ui.checkbox(
                                &mut remote_enabled,
                                "パフォーマンス情報を公開する（読み取り専用）",
                            )
                            .on_hover_text(
                                "相手 PC の MiniTask から、この PC のパフォーマンスタブを表示できます",
                            );
                            ui.add_enabled_ui(remote_enabled, |ui| {
                                ui.checkbox(&mut remote_lan, "LAN からの接続を許可する")
                                    .on_hover_text(
                                        "OFF の場合はこの PC (127.0.0.1) からのみ接続できます",
                                    );
                                ui.horizontal(|ui| {
                                    ui.label("ポート:");
                                    let mut port_value = remote_port as u32;
                                    if ui
                                        .add(
                                            egui::DragValue::new(&mut port_value)
                                                .range(1024..=65535)
                                                .speed(1.0),
                                        )
                                        .changed()
                                    {
                                        remote_port = port_value as u16;
                                    }
                                });
                                ui.horizontal(|ui| {
                                    ui.label("トークン:");
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(&mut remote_token)
                                                .desired_width(300.0),
                                        )
                                        .changed()
                                    {
                                        remote_token.retain(|c| c.is_ascii_graphic());
                                    }
                                    if ui.button("コピー").clicked() {
                                        ui.ctx().copy_text(remote_token.clone());
                                    }
                                    if ui.button("再生成").clicked() {
                                        match crate::remote::generate_token() {
                                            Ok(token) => remote_token = token,
                                            Err(e) => self.remote_form_msg = Some(e),
                                        }
                                    }
                                });
                                ui.label(
                                    RichText::new(
                                        "接続先の MiniTask に同じトークンを入力してください。",
                                    )
                                    .small()
                                    .color(ui.visuals().weak_text_color()),
                                );
                            });
                            let status = self.host.status();
                            let (status_color, status_text) = match &status {
                                crate::remote::HostStatus::Listening(_) => {
                                    (self.palette.mem, status.label())
                                }
                                crate::remote::HostStatus::Error(_) => {
                                    (self.palette.danger, status.label())
                                }
                                crate::remote::HostStatus::Stopped => {
                                    (ui.visuals().weak_text_color(), status.label())
                                }
                            };
                            ui.label(
                                RichText::new(format!("待受: {status_text}")).color(status_color),
                            );
                            if remote_lan {
                                if remote_local_addresses.is_empty() {
                                    if let Some(ip) = &remote_local_ip {
                                        ui.label(format!("この PC のアドレス: {ip}:{remote_port}"));
                                    } else {
                                        ui.label(
                                            RichText::new("IPv4 アドレスを取得できませんでした")
                                                .color(self.palette.warn),
                                        );
                                    }
                                } else {
                                    ui.horizontal(|ui| {
                                        ui.label("ローカル アドレス:");
                                        let selected_text = remote_local_ip
                                            .as_deref()
                                            .map(|selected| {
                                                match remote_local_addresses
                                                    .iter()
                                                    .find(|value| value.address == selected)
                                                {
                                                    Some(value) => {
                                                        format!("{selected} — {}", value.interface)
                                                    }
                                                    None => selected.to_owned(),
                                                }
                                            })
                                            .unwrap_or_else(|| {
                                                "IPv4 アドレスを取得できませんでした".to_owned()
                                            });
                                        egui::ComboBox::from_id_salt("remote_local_address")
                                            .width(360.0)
                                            .selected_text(selected_text)
                                            .show_ui(ui, |ui| {
                                                for value in &remote_local_addresses {
                                                    let selected = remote_local_ip.as_deref()
                                                        == Some(value.address.as_str());
                                                    let label = format!(
                                                        "{} — {}",
                                                        value.address, value.interface
                                                    );
                                                    if ui.selectable_label(selected, label).clicked()
                                                    {
                                                        remote_local_ip =
                                                            Some(value.address.clone());
                                                    }
                                                }
                                            });
                                    });
                                    if let Some(ip) = &remote_local_ip {
                                        ui.label(format!(
                                            "この PC のアドレス: {ip}:{remote_port}"
                                        ));
                                    }
                                }
                            }

                            // QR コードペアリング (Android などのクライアント向け)
                            if remote_token.is_empty() {
                                self.remote_qr_cache = None;
                                ui.label(
                                    RichText::new("トークンを入力してください")
                                        .small()
                                        .color(ui.visuals().weak_text_color()),
                                );
                            } else if remote_lan && remote_local_ip.is_none() {
                                // LAN 公開だが IPv4 が取れないときは QR を出せない
                            } else {
                                let qr_host = if remote_lan {
                                    remote_local_ip.clone().unwrap_or_default()
                                } else {
                                    "127.0.0.1".to_owned()
                                };
                                let content =
                                    format!("minitask://{qr_host}:{remote_port}?token={remote_token}");

                                let cache_matches = self
                                    .remote_qr_cache
                                    .as_ref()
                                    .is_some_and(|(cached, _)| cached == &content);
                                if !cache_matches {
                                    match qr_color_image(&content, 4, 4) {
                                        Some(image) => {
                                            let handle = ui.ctx().load_texture(
                                                "minitask_remote_qr",
                                                image,
                                                egui::TextureOptions::NEAREST,
                                            );
                                            self.remote_qr_cache = Some((content.clone(), handle));
                                        }
                                        None => self.remote_qr_cache = None,
                                    }
                                }

                                if let Some((_, texture)) = &self.remote_qr_cache {
                                    let tex = egui::load::SizedTexture::from_handle(texture);
                                    ui.add(
                                        egui::Image::from_texture(tex)
                                            .fit_to_exact_size(egui::Vec2::splat(220.0)),
                                    );
                                    if ui.button("QR をコピー").clicked() {
                                        ui.ctx().copy_text(content.clone());
                                    }
                                    ui.label(
                                        RichText::new(content.clone())
                                            .small()
                                            .color(ui.visuals().weak_text_color()),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("QR コードを生成できませんでした")
                                            .small()
                                            .color(self.palette.danger),
                                    );
                                }
                            }

                            ui.horizontal(|ui| {
                                if ui
                                    .button("Windows ファイアウォールに規則を追加")
                                    .clicked()
                                {
                                    self.start_firewall_rule(remote_port);
                                }
                                if let Some(msg) = &self.remote_fw_msg {
                                    ui.label(
                                        RichText::new(msg)
                                            .small()
                                            .color(ui.visuals().weak_text_color()),
                                    );
                                }
                            });
                            ui.label(
                                RichText::new("公開設定は設定画面を閉じたときに反映されます。")
                                    .small()
                                    .color(ui.visuals().weak_text_color()),
                            );
                            ui.label(
                                RichText::new(
                                    "平文 HTTP です。信頼できる LAN または VPN 内でのみ使用してください。",
                                )
                                .small()
                                .color(self.palette.warn),
                            );

                            ui.add_space(8.0);
                            ui.separator();
                            ui.label(RichText::new("接続先").strong());
                            if remote_targets.is_empty() {
                                ui.label(
                                    RichText::new("接続先がまだありません。")
                                        .small()
                                        .color(ui.visuals().weak_text_color()),
                                );
                            }
                            let mut remove = None;
                            let mut edit = None;
                            let mut test = None;
                            for (index, target) in remote_targets.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.label(format!(
                                        "{} — {}:{}",
                                        target.name, target.host, target.port
                                    ));
                                    if ui.button("テスト").clicked() {
                                        test = Some(target.clone());
                                    }
                                    if ui.button("編集").clicked() {
                                        edit = Some(index);
                                    }
                                    if ui.button("削除").clicked() {
                                        remove = Some(index);
                                    }
                                });
                            }
                            if let Some(index) = remove {
                                if index < remote_targets.len() {
                                    remote_targets.remove(index);
                                }
                            }
                            if let Some(index) = edit {
                                if let Some(target) = remote_targets.get(index) {
                                    remote_draft = RemoteDraft {
                                        edit: Some(index),
                                        name: target.name.clone(),
                                        host: target.host.clone(),
                                        port: target.port.to_string(),
                                        token: target.token.clone(),
                                    };
                                }
                            }
                            if let Some(target) = test {
                                self.start_remote_test(target);
                            }
                            if self.remote_test_busy {
                                ui.label("接続を確認しています...");
                            }
                            if let Some((name, result)) = &self.remote_test {
                                match result {
                                    Ok((info, rtt)) => {
                                        ui.label(
                                            RichText::new(format!(
                                                "{name}: 接続 OK — {} (v{}, {} ms)",
                                                info.host, info.app_version, rtt
                                            ))
                                            .color(self.palette.mem),
                                        );
                                    }
                                    Err(e) => {
                                        ui.label(
                                            RichText::new(format!("{name}: {e}"))
                                                .color(self.palette.danger),
                                        );
                                    }
                                }
                            }

                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(if remote_draft.edit.is_some() {
                                    "接続先を編集"
                                } else {
                                    "接続先を追加"
                                })
                                .strong(),
                            );
                            egui::Grid::new("remote_target_form")
                                .num_columns(2)
                                .spacing([8.0, 4.0])
                                .show(ui, |ui| {
                                    ui.label("名前");
                                    ui.text_edit_singleline(&mut remote_draft.name);
                                    ui.end_row();
                                    ui.label("ホスト名 / IP");
                                    ui.text_edit_singleline(&mut remote_draft.host);
                                    ui.end_row();
                                    ui.label("ポート");
                                    ui.text_edit_singleline(&mut remote_draft.port);
                                    ui.end_row();
                                    ui.label("トークン");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut remote_draft.token)
                                            .desired_width(280.0),
                                    );
                                    ui.end_row();
                                });
                            ui.horizontal(|ui| {
                                let save_label = if remote_draft.edit.is_some() {
                                    "保存"
                                } else {
                                    "追加"
                                };
                                if ui.button(save_label).clicked() {
                                    let port = remote_draft
                                        .port
                                        .trim()
                                        .parse::<u16>()
                                        .unwrap_or(0);
                                    let target = RemoteTarget {
                                        name: remote_draft.name.trim().to_owned(),
                                        host: remote_draft.host.trim().to_owned(),
                                        port,
                                        token: remote_draft.token.trim().to_owned(),
                                    };
                                    match target.validate() {
                                        Ok(()) => {
                                            self.remote_form_msg = None;
                                            if let Some(index) = remote_draft.edit {
                                                if index < remote_targets.len() {
                                                    remote_targets[index] = target;
                                                }
                                            } else if remote_targets
                                                .iter()
                                                .any(|t| t.name == target.name)
                                            {
                                                self.remote_form_msg = Some(format!(
                                                    "同じ名前の接続先があります: {}",
                                                    target.name
                                                ));
                                            } else {
                                                remote_targets.push(target);
                                            }
                                            remote_draft = RemoteDraft::default();
                                        }
                                        Err(e) => self.remote_form_msg = Some(e),
                                    }
                                }
                                if remote_draft.edit.is_some() && ui.button("キャンセル").clicked()
                                {
                                    remote_draft = RemoteDraft::default();
                                }
                            });
                            if let Some(msg) = &self.remote_form_msg {
                                ui.label(
                                    RichText::new(msg).small().color(self.palette.danger),
                                );
                            }
                        }
                    });
                });

            // フォント選択ダイアログ
            if self.font_picker_open {
                let mut picker_open = true;
                let mut confirmed = false;
                let mut canceled = false;
                egui::Window::new("フォントの選択")
                    .open(&mut picker_open)
                    .collapsible(false)
                    .resizable(true)
                    .default_size([520.0, 420.0])
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        ui.label("フォント名で検索");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.font_picker_search)
                                .hint_text("例: Meiryo, Segoe ...")
                                .desired_width(f32::INFINITY),
                        );
                        ui.add_space(4.0);
                        ui.label("プレビュー文字列");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.font_picker_preview)
                                .desired_width(f32::INFINITY),
                        );
                        ui.add_space(4.0);
                        ui.group(|ui| {
                            ui.label(RichText::new(&self.font_picker_preview).size(18.0));
                        });
                        ui.add_space(6.0);
                        ui.separator();
                        let query = self.font_picker_search.to_lowercase();
                        let families = if self.font_families.is_empty() {
                            vec![
                                "Meiryo".to_owned(),
                                "Yu Gothic".to_owned(),
                                "MS Gothic".to_owned(),
                                "BIZ UDGothic".to_owned(),
                                "Segoe UI".to_owned(),
                            ]
                        } else {
                            self.font_families.clone()
                        };
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .max_height(220.0)
                            .show(ui, |ui| {
                                for name in families {
                                    if !query.is_empty() && !name.to_lowercase().contains(&query) {
                                        continue;
                                    }
                                    let selected = font_family == name;
                                    if ui.selectable_label(selected, &name).clicked() {
                                        if font_family != name {
                                            font_family = name.clone();
                                            self.theme_dirty = true;
                                        }
                                    }
                                }
                            });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("OK").clicked() {
                                confirmed = true;
                            }
                            if ui.button("キャンセル").clicked() {
                                canceled = true;
                            }
                        });
                    });
                if confirmed || !picker_open || canceled {
                    if canceled || (!confirmed && !picker_open) {
                        // × 閉じ / キャンセルは元のフォントへ戻す
                        if font_family != self.font_picker_original {
                            font_family = self.font_picker_original.clone();
                            self.theme_dirty = true;
                        }
                    }
                    self.font_picker_open = false;
                }
            }

            // 設定ウィンドウを閉じるときはフォント選択もキャンセル扱いにする
            if !open && self.font_picker_open {
                if font_family != self.font_picker_original {
                    font_family = self.font_picker_original.clone();
                    self.theme_dirty = true;
                }
                self.font_picker_open = false;
            }

            self.settings_open = open;
            self.settings_page = page;
            if dark != self.dark_mode
                || dark_colors != self.saved_settings.dark_colors
                || light_colors != self.saved_settings.light_colors
            {
                self.theme_dirty = true;
            }
            self.dark_mode = dark;
            self.saved_settings.dark_colors = dark_colors;
            self.saved_settings.light_colors = light_colors;
            self.palette = if dark { dark_colors } else { light_colors };
            let host_changed = remote_enabled != self.remote_enabled
                || remote_lan != self.remote_lan
                || remote_port != self.remote_port
                || remote_token != self.remote_token;
            self.remote_enabled = remote_enabled;
            self.remote_lan = remote_lan;
            self.remote_port = remote_port;
            self.remote_token = remote_token;
            self.remote_targets = remote_targets;
            self.remote_draft = remote_draft;
            self.remote_local_ip = remote_local_ip;
            // ポート入力中に何度も再バインドしないよう、ページを離れたか閉じたときだけ反映する
            if host_changed {
                self.remote_host_dirty = true;
            }
            if self.remote_host_dirty && (!open || page != 4) {
                if self.remote_token.is_empty() {
                    self.remote_token = crate::remote::generate_token().unwrap_or_default();
                }
                self.host.apply(HostConfig {
                    enabled: self.remote_enabled,
                    lan: self.remote_lan,
                    port: self.remote_port,
                    token: self.remote_token.clone(),
                });
                self.remote_host_dirty = false;
            }
            // 表示中の接続先が削除・変更されていたら追従する
            if !self.remote_source.is_empty() {
                match self
                    .remote_targets
                    .iter()
                    .find(|t| t.name == self.remote_source)
                    .cloned()
                {
                    None => self.select_remote_source(ctx, String::new()),
                    Some(target) => {
                        let changed = self
                            .remote_client
                            .as_ref()
                            .map(|c| c.target() != &target)
                            .unwrap_or(true);
                        if changed {
                            self.remote_client = None;
                            self.remote_last_seq = 0;
                            self.clear_history();
                            let client = RemoteClient::start(
                                ctx.clone(),
                                target,
                                self.interval,
                                self.paused,
                                Arc::clone(&self.remote_active),
                            );
                            self.remote_sent_interval = self.interval;
                            self.remote_sent_paused = self.paused;
                            self.remote_client = Some(client);
                            self.load = SysLoad::default();
                        }
                    }
                }
            }
            self.interval = interval;
            self.graph_animation = anim;
            self.graph_spline = spline;
            self.always_on_top = top;
            self.startup_tab_mode = tab_mode;
            self.confirm_kill_setting = confirm;
            if top && self.theme_dirty == false {
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                    egui::WindowLevel::AlwaysOnTop,
                ));
            } else if !top {
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                    egui::WindowLevel::Normal,
                ));
            }
            if replace != self.replace_taskmgr {
                match std::env::current_exe() {
                    Ok(exe) => {
                        match integration::set_replace_taskmgr(replace, &exe.to_string_lossy()) {
                            Ok(()) => {
                                self.replace_taskmgr = replace;
                                self.notify(if replace {
                                    "タスクマネージャーの代わりに MiniTask を起動します"
                                } else {
                                    "タスクマネージャーの置換を解除しました"
                                });
                            }
                            Err(e) => self.notify(format!("置換の切替に失敗: {e}")),
                        }
                    }
                    Err(e) => self.notify(e.to_string()),
                }
            }
            self.close_to_tray = close_to_tray;
            self.minimize_to_tray = minimize_to_tray;
            self.minimize_flag
                .store(minimize_to_tray && tray_icon, Ordering::Relaxed);
            if tray_usage_tip != self.tray_usage_tip {
                // 次回のツールチップ更新で即時に反映されるようにする
                self.last_tray_tip.clear();
            }
            self.tray_usage_tip = tray_usage_tip;
            if autostart != self.autostart {
                match std::env::current_exe() {
                    Ok(exe) => {
                        match integration::set_autostart(autostart, &exe.to_string_lossy()) {
                            Ok(()) => {
                                self.autostart = autostart;
                            }
                            Err(e) => {
                                self.notify(format!("自動起動の設定に失敗: {e}"));
                            }
                        }
                    }
                    Err(e) => self.notify(e.to_string()),
                }
            }
            if !tray_icon {
                self.start_in_tray = false;
            } else {
                self.start_in_tray = start_in_tray;
            }
            self.temp_unit = temp_unit;
            if font_family != self.font_family {
                self.theme_dirty = true;
                // 旧フォントの解放後に縮小する
                self.trim_at = Some(Instant::now() + Duration::from_millis(800));
            }
            self.font_family = font_family;
            if bg_image_path != self.bg_image_path {
                self.bg_image_path = bg_image_path.clone();
                self.bg_texture = if bg_image_path.is_empty() {
                    None
                } else {
                    util::load_background(ctx, &bg_image_path)
                };
                // 背景画像の有無でパネルの透過を切り替える
                self.theme_dirty = true;
                self.bg_image_size = self
                    .bg_texture
                    .as_ref()
                    .map(|t| t.size_vec2())
                    .unwrap_or(Vec2::ZERO);
            }
            self.bg_fit = bg_fit;
            self.bg_overlay_alpha = bg_overlay_alpha;
            self.window_opacity = window_opacity;
            if tray_icon != self.tray_icon {
                let exe = std::env::current_exe()
                    .map(|e| e.to_string_lossy().to_string())
                    .unwrap_or_default();
                if tray_icon {
                    let _ = integration::set_shell_menu(true, &exe);
                    let (h, rx) = crate::tray::start();
                    self.tray_handle = Some(h);
                    self.tray_rx = Some(rx);
                    self.notify("タスクトレイアイコンを有効にしました");
                } else {
                    if let Some(mut h) = self.tray_handle.take() {
                        h.stop();
                    }
                    self.tray_rx = None;
                    let _ = integration::set_shell_menu(false, &exe);
                    self.notify("タスクトレイアイコンを無効にしました");
                }
                self.tray_icon = tray_icon;
            }
        }

        // ==================== SMART 詳細ダイアログ ====================
        if let Some(id) = self.smart_dialog_disk.clone() {
            let disks = self.load.disks.clone();
            let smart = disks
                .iter()
                .find(|d| d.id == id)
                .and_then(|d| d.smart.clone());
            let mut open = true;
            let mut selected = Some(id.clone());
            let title = format!(
                "SMART 詳細 — {}",
                disks
                    .iter()
                    .find(|d| d.id == id)
                    .map(|d| d.label.as_str())
                    .unwrap_or("ディスク")
            );
            egui::Window::new(title)
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .order(egui::Order::Foreground)
                .default_size([640.0, 520.0])
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    // 項目が多い場合もはみ出さないようスクロール可能にする
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        // ダイアログ内で別ディスクへ切り替え
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("ディスク").strong());
                            let current = selected
                                .as_ref()
                                .and_then(|id| disks.iter().find(|d| &d.id == id))
                                .map(|d| d.label.clone())
                                .unwrap_or_else(|| "—".to_owned());
                            egui::ComboBox::from_id_salt("smart_disk_select")
                                .selected_text(current)
                                .show_ui(ui, |ui| {
                                    for d in &disks {
                                        ui.selectable_value(
                                            &mut selected,
                                            Some(d.id.clone()),
                                            d.label.as_str(),
                                        );
                                    }
                                });
                        });
                        ui.separator();
                        if let Some(smart) = &smart {
                            // 健康状態・温度を大きく強調
                            let health_color = match smart.status {
                                crate::smart::SmartStatus::Good => self.palette.mem,
                                crate::smart::SmartStatus::Caution => self.palette.warn,
                                crate::smart::SmartStatus::Bad => self.palette.danger,
                                crate::smart::SmartStatus::Unknown => {
                                    ui.visuals().weak_text_color()
                                }
                            };
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("健康状態").strong());
                                ui.label(
                                    RichText::new(smart.status_text())
                                        .size(22.0)
                                        .strong()
                                        .color(health_color),
                                );
                                ui.add_space(24.0);
                                ui.label(RichText::new("温度").strong());
                                if let Some(t) = smart.temperature_c {
                                    let temp_color = if t >= 70 {
                                        self.palette.danger
                                    } else if t >= 60 {
                                        self.palette.warn
                                    } else {
                                        self.palette.cpu
                                    };
                                    ui.label(
                                        RichText::new(util::format_temp(t as f32, self.temp_unit))
                                            .size(22.0)
                                            .strong()
                                            .color(temp_color),
                                    );
                                } else {
                                    ui.label(RichText::new("—").size(22.0).strong());
                                }
                            });
                            ui.separator();
                            let temp_text = smart
                                .temperature_c
                                .map(|t| util::format_temp(t as f32, self.temp_unit))
                                .unwrap_or_else(|| "—".to_owned());
                            for (label, value) in [
                                ("モデル", smart.model.as_str()),
                                ("シリアル番号", smart.serial.as_str()),
                                ("ファームウェア", smart.firmware.as_str()),
                                ("インターフェース", smart.interface.as_str()),
                                ("温度", temp_text.as_str()),
                                (
                                    "電源投入時間",
                                    smart
                                        .power_on_hours
                                        .map(|h| format!("{h} 時間"))
                                        .as_deref()
                                        .unwrap_or("—"),
                                ),
                                (
                                    "電源投入回数",
                                    smart
                                        .power_cycles
                                        .map(|c| c.to_string())
                                        .as_deref()
                                        .unwrap_or("—"),
                                ),
                            ] {
                                Self::detail_row(ui, label, value.to_owned());
                            }
                            if !smart.extra.is_empty() {
                                ui.add_space(8.0);
                                ui.label(RichText::new("追加情報").strong());
                                for (k, v) in &smart.extra {
                                    Self::detail_row(ui, k, v.clone());
                                }
                            }
                            if !smart.attributes.is_empty() {
                                ui.add_space(8.0);
                                ui.label(RichText::new("SMART 属性").strong());
                                egui_extras::TableBuilder::new(ui)
                                    .striped(true)
                                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                                    .column(Column::initial(50.0))
                                    .column(Column::initial(150.0))
                                    .column(Column::initial(60.0))
                                    .column(Column::initial(60.0))
                                    .column(Column::initial(60.0))
                                    .column(Column::remainder())
                                    .header(22.0, |mut h| {
                                        for name in [
                                            "ID",
                                            "属性名",
                                            "現在値",
                                            "最悪値",
                                            "しきい値",
                                            "生の値",
                                        ] {
                                            h.col(|ui| {
                                                ui.strong(name);
                                            });
                                        }
                                    })
                                    .body(|mut body| {
                                        for a in &smart.attributes {
                                            body.row(20.0, |mut row| {
                                                let bad =
                                                    a.threshold > 0 && a.current <= a.threshold;
                                                let color = if bad {
                                                    Some(self.palette.danger)
                                                } else {
                                                    None
                                                };
                                                let cells = [
                                                    format!("{:02X}", a.id),
                                                    a.name.clone(),
                                                    a.current.to_string(),
                                                    a.worst.to_string(),
                                                    a.threshold.to_string(),
                                                    a.raw_text.clone(),
                                                ];
                                                for cell in cells {
                                                    row.col(|ui| {
                                                        let mut rt =
                                                            RichText::new(cell.clone()).size(12.0);
                                                        if let Some(c) = color {
                                                            rt = rt.color(c);
                                                        }
                                                        ui.label(rt);
                                                    });
                                                }
                                            });
                                        }
                                    });
                            }
                        } else {
                            ui.label("このディスクの SMART 情報を取得できませんでした。");
                        }
                    });
                });
            // ディスクが切断された場合もダイアログを閉じる
            let valid = selected
                .as_ref()
                .map(|id| disks.iter().any(|d| &d.id == id))
                .unwrap_or(false);
            let next = if open && valid { selected } else { None };
            if let Some(sid) = &next {
                if sid != &id {
                    // ダイアログ内でディスクを切り替えたら即時再取得
                    self.refresh_smart(sid);
                }
            }
            self.smart_dialog_disk = next;
        }
    }
}

/// エクスプローラーでファイルの場所を開く。
fn open_location(exe: &str) {
    use std::os::windows::process::CommandExt;
    if exe.is_empty() {
        return;
    }
    let _ = std::process::Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{exe}\""))
        .spawn();
}

/// ON のときに指定色で塗るトグルスイッチ。
fn toggle_switch(ui: &mut egui::Ui, on: &mut bool, on_color: Color32) -> egui::Response {
    let (rect, mut response) = ui.allocate_exact_size(egui::vec2(38.0, 20.0), egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_responsive(response.id, *on);
        let radius = rect.height() * 0.5;
        let corner = egui::CornerRadius::same(radius as u8);
        let off = ui.visuals().widgets.inactive.bg_fill;
        // OFF 色から ON 色へ補間する
        let lerp_u8 = |a: u8, b: u8| -> u8 {
            (a as f32 + (b as f32 - a as f32) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        let mut track = Color32::from_rgba_unmultiplied(
            lerp_u8(off.r(), on_color.r()),
            lerp_u8(off.g(), on_color.g()),
            lerp_u8(off.b(), on_color.b()),
            lerp_u8(off.a(), on_color.a()),
        );
        if response.hovered() {
            track = track.gamma_multiply(1.08);
        }
        let painter = ui.painter();
        painter.rect_filled(rect, corner, track);
        painter.rect_stroke(
            rect,
            corner,
            egui::Stroke::new(1.0, ui.visuals().widgets.inactive.bg_stroke.color),
            egui::StrokeKind::Inside,
        );
        // つまみ
        let knob_radius = radius - 3.0;
        let center_x = egui::lerp(rect.left() + radius..=rect.right() - radius, t);
        painter.circle_filled(
            egui::pos2(center_x, rect.center().y),
            knob_radius,
            Color32::WHITE,
        );
    }
    response
}

/// 論理プロセッサ数と利用可能幅から (rows, cols) を決める。
/// 各セルで「CPU 15」と「100%」が重ならない最小幅を確保しつつ、
/// 広い画面では従来の 1〜2 行レイアウトを維持する。
fn per_core_grid_dims(cores: usize, avail_width: f32) -> (usize, usize) {
    const CELL_GAP: f32 = 6.0;
    const MIN_CELL_W: f32 = 86.0;
    let n = cores.max(1);
    let max_cols = ((avail_width.max(MIN_CELL_W) + CELL_GAP) / (MIN_CELL_W + CELL_GAP))
        .floor()
        .max(1.0) as usize;
    let min_rows = if n <= 4 { 1 } else { 2 };
    let rows = min_rows.max(n.div_ceil(max_cols));
    let cols = n.div_ceil(rows);
    (rows, cols)
}

/// 詳細表示の利用可能幅に応じて列数を決める。
/// CPU は 3 グループ (最大 3 列)、その他は 2 グループ (最大 2 列)。
fn detail_column_count(is_cpu: bool, avail_width: f32) -> usize {
    if is_cpu {
        if avail_width >= 660.0 {
            3
        } else if avail_width >= 450.0 {
            2
        } else {
            1
        }
    } else if avail_width >= 560.0 {
        2
    } else {
        1
    }
}

/// 詳細行の (ラベル幅, 余白, 値幅) を列幅から計算する。
/// 合計が col_w を超えないようにし、ラベル幅を上限 45% に抑えて
/// 隣接列への侵食や値の極端な折り返しを防ぐ。
fn detail_row_widths(col_w: f32, preferred_label_w: f32) -> (f32, f32, f32) {
    let w = col_w.max(120.0);
    let gap = 10.0_f32;
    let max_label_w = ((w - gap) * 0.45).max(48.0);
    let label_w = preferred_label_w.min(max_label_w);
    let value_w = (w - label_w - gap).max(48.0);
    (label_w, gap, value_w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_color_image_has_dark_modules_and_quiet_zone() {
        let content = "minitask://192.168.1.10:47777?token=0123456789abcdef0123456789abcdef";
        let image = qr_color_image(content, 4, 4).expect("QR code");
        let width = image.size[0];

        assert_eq!(image.size, [width, width]);
        assert_eq!(image.pixels[0], egui::Color32::WHITE);
        assert!(image.pixels.iter().any(|p| *p == egui::Color32::BLACK));
        assert!(image.pixels.iter().any(|p| *p == egui::Color32::WHITE));

        // 上側の QUIET ZONE (4 モジュール × scale) はすべて白。
        for pixel in image.pixels.iter().take(width * 16) {
            assert_eq!(*pixel, egui::Color32::WHITE);
        }
    }

    #[test]
    fn detail_column_count_adapts_to_pane_width() {
        // 縦長・最小幅ウィンドウ (右ペイン ~420px) では 1 列
        assert_eq!(detail_column_count(true, 420.0), 1);
        assert_eq!(detail_column_count(false, 420.0), 1);
        // 中間幅では CPU 2 列、その他は 560px 以上で 2 列
        assert_eq!(detail_column_count(true, 500.0), 2);
        assert_eq!(detail_column_count(false, 500.0), 1);
        assert_eq!(detail_column_count(false, 600.0), 2);
        // 標準〜横長ウィンドウ (1020px 窓で右ペイン ~680px) では CPU 3 列
        assert_eq!(detail_column_count(true, 680.0), 3);
        assert_eq!(detail_column_count(false, 680.0), 2);
    }

    #[test]
    fn detail_row_widths_never_overflow_column() {
        for col_w in [140.0_f32, 210.0, 320.0, 424.0, 680.0] {
            for pref in [78.0_f32, 110.0, 165.0] {
                let (lw, gap, vw) = detail_row_widths(col_w, pref);
                assert!(
                    (lw + gap + vw - col_w).abs() < 0.01,
                    "col_w={col_w}, pref={pref}: {lw}+{gap}+{vw} != {col_w}"
                );
                assert!(vw >= col_w * 0.45, "value width too narrow: {vw} / {col_w}");
            }
        }
    }

    #[test]
    fn per_core_grid_dims_wraps_on_narrow_width_and_preserves_wide() {
        // 16 コア・狭い右ペイン (~424px): 4x4 でセル幅 ~101px
        assert_eq!(per_core_grid_dims(16, 424.0), (4, 4));
        // 16 コア・広い右ペイン (~1000px): 従来の 2x8 を維持
        assert_eq!(per_core_grid_dims(16, 1000.0), (2, 8));
        // 4 コア・狭い右ペイン: 1x4
        assert_eq!(per_core_grid_dims(4, 424.0), (1, 4));
        // 常に rows * cols >= cores かつ 各セル幅 >= 86px (avail_width >= 86 のとき)
        for cores in [1, 2, 4, 8, 12, 16, 24, 32] {
            for w in [240.0_f32, 424.0, 684.0, 1000.0] {
                let (r, c) = per_core_grid_dims(cores, w);
                assert!(r * c >= cores);
                let cell_w = (w - (c as f32 - 1.0) * 6.0) / c as f32;
                assert!(
                    cell_w >= 85.9,
                    "cores={cores} w={w} -> ({r}x{c}) cell_w={cell_w}"
                );
            }
        }
    }

    fn collect_text_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(t) => {
                    let text = t.galley.job.text.clone();
                    let rect = t.galley.rect.translate(t.pos.to_vec2());
                    out.push((text, rect));
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    fn sample_load_for_layout_test() -> SysLoad {
        SysLoad {
            cpu: 7.9,
            cpu_brand: "Intel(R) Core(TM) i7-10700 CPU @ 2.90GHz".to_owned(),
            cpu_freq_mhz: 2900,
            cpu_base_mhz: Some(2900),
            cpu_temp_c: Some(30.0),
            cpu_physical_cores: Some(8),
            logical_cores: 16,
            cpu_virtualization: Some(true),
            cpu_caches: vec![
                ("L1 データ".to_owned(), 256 * 1024),
                ("L1 命令".to_owned(), 256 * 1024),
                ("L2".to_owned(), 2 * 1024 * 1024),
                ("L3".to_owned(), 16 * 1024 * 1024),
            ],
            processes: 339,
            threads: 4521,
            handles: 123_456,
            uptime_secs: 90_061,
            mem_used: 43_720_000_000,
            mem_total: 63_790_000_000,
            mem_available: 20_070_000_000,
            commit_used: 51_230_000_000,
            commit_limit: 73_790_000_000,
            cached: 18_450_000_000,
            kernel_paged: 1_230_000_000,
            kernel_nonpaged: 512_000_000,
            mem_form_factor: Some("DIMM".to_owned()),
            mem_slots_used: Some(2),
            mem_slots_total: Some(4),
            core_usage: vec![2.0; 16],
            ..Default::default()
        }
    }

    #[test]
    fn egui_cpu_details_have_no_overlap_or_overflow_in_portrait_and_landscape() {
        let load = sample_load_for_layout_test();
        let pal = Palette::dark_default();
        for (win_w, win_h) in [
            (760.0_f32, 960.0),
            (760.0, 440.0),
            (860.0, 900.0),
            (1020.0, 660.0),
        ] {
            let ctx = egui::Context::default();
            util::setup_fonts(&ctx, "");
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(win_w, win_h),
                )),
                ..Default::default()
            };
            let mut last_shapes = Vec::new();
            for _ in 0..3 {
                let mut out = ctx.run_ui(raw.clone(), |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        // リモート接続中の上部バー (折り返し)
                        ui.horizontal_wrapped(|ui| {
                            ui.label("表示先:");
                            let combo_w =
                                220.0_f32.min((ui.available_width() - 60.0).max(120.0));
                            egui::ComboBox::from_id_salt("perf_source_test")
                                .width(combo_w)
                                .selected_text("KenWin")
                                .show_ui(ui, |_| {});
                            ui.label("|");
                            ui.label("● DESKTOP-OUQSUCH — 接続中 (38 ms)");
                            ui.label("最終受信 1.0 秒前");
                            ui.label("相手 v0.3.24 / 遅延 38 ms");
                            let _ = ui.button("再接続");
                        });
                        ui.separator();

                        let nav_w = (ui.available_width() * 0.36).clamp(200.0, 280.0);
                        egui::Panel::left("perf_nav_test")
                            .exact_size(nav_w)
                            .resizable(false)
                            .show(ui, |ui| {
                                ui.label("CPU");
                            });

                        let viewport_w = ui.available_width().clamp(0.0, 4000.0);
                        egui::Frame::default()
                            .inner_margin(egui::Margin {
                                left: 16,
                                right: 16,
                                top: 12,
                                bottom: 12,
                            })
                            .show(ui, |ui| {
                                let inner_max_w = (viewport_w - 32.0).max(120.0);
                                egui::ScrollArea::vertical()
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        let pane_w = ui
                                            .available_width()
                                            .min(inner_max_w)
                                            .clamp(60.0, 4000.0);
                                        ui.set_max_width(pane_w);

                                        // ヘッダー (左タイトル+サブタイトル、右に大きな現在値)
                                        let val_galley = ui.painter().layout_no_wrap(
                                            "8%".to_owned(),
                                            egui::FontId::monospace(32.0),
                                            pal.cpu,
                                        );
                                        let right_w =
                                            (val_galley.size().x + 14.0).min(pane_w * 0.45);
                                        let left_w = (pane_w - right_w - 8.0).max(80.0);
                                        ui.horizontal_top(|ui| {
                                            ui.spacing_mut().item_spacing.x = 0.0;
                                            ui.allocate_ui_with_layout(
                                                Vec2::new(left_w, 0.0),
                                                egui::Layout::top_down(egui::Align::LEFT),
                                                |ui| {
                                                    ui.set_max_width(left_w);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new("CPU")
                                                                .size(22.0)
                                                                .strong()
                                                                .color(pal.cpu),
                                                        )
                                                        .wrap(),
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(&load.cpu_brand)
                                                                .size(12.0),
                                                        )
                                                        .wrap(),
                                                    );
                                                },
                                            );
                                            ui.add_space(8.0);
                                            ui.allocate_ui_with_layout(
                                                Vec2::new(right_w, 0.0),
                                                egui::Layout::right_to_left(egui::Align::TOP),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new("8%")
                                                            .size(32.0)
                                                            .strong()
                                                            .monospace()
                                                            .color(pal.cpu),
                                                    );
                                                },
                                            );
                                        });
                                        ui.add_space(10.0);

                                        // 論理プロセッサ 16 コア グリッド
                                        const CELL_GAP: f32 = 6.0;
                                        let (rows, cols) = per_core_grid_dims(16, pane_w);
                                        let ch = 48.0_f32;
                                        for row in 0..rows {
                                            let (row_rect, _) = ui.allocate_exact_size(
                                                Vec2::new(pane_w, ch),
                                                egui::Sense::hover(),
                                            );
                                            let cw = ((pane_w - (cols as f32 - 1.0) * CELL_GAP)
                                                / cols as f32)
                                                .max(24.0);
                                            let text_pad = if cw < 96.0 { 5.0 } else { 8.0 };
                                            for col in 0..cols {
                                                let idx = row * cols + col;
                                                if idx >= 16 {
                                                    break;
                                                }
                                                let left =
                                                    row_rect.left() + col as f32 * (cw + CELL_GAP);
                                                let rect = egui::Rect::from_min_size(
                                                    egui::pos2(left, row_rect.top()),
                                                    Vec2::new(cw, ch),
                                                );
                                                let painter = ui.painter();
                                                painter.text(
                                                    rect.left_top() + egui::vec2(text_pad, 4.0),
                                                    egui::Align2::LEFT_TOP,
                                                    format!("CPU {idx}"),
                                                    egui::FontId::proportional(11.0),
                                                    ui.visuals().weak_text_color(),
                                                );
                                                painter.text(
                                                    egui::pos2(
                                                        rect.right() - text_pad,
                                                        rect.top() + 4.0,
                                                    ),
                                                    egui::Align2::RIGHT_TOP,
                                                    "10%",
                                                    egui::FontId::proportional(11.0),
                                                    pal.cpu,
                                                );
                                            }
                                        }
                                        ui.add_space(10.0);
                                        ui.separator();

                                        // CPU 詳細レンダリング (本番と同一ロジック)
                                        let num_cols = detail_column_count(true, pane_w);
                                        match num_cols {
                                            3 => {
                                                ui.scope(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 16.0;
                                                    ui.columns(3, |cols| {
                                                        cols[0].vertical(|ui| {
                                                            MiniTaskApp::render_cpu_details_col1(
                                                                ui, &load, 0, 108.0,
                                                            );
                                                        });
                                                        cols[1].vertical(|ui| {
                                                            MiniTaskApp::render_cpu_details_col2(
                                                                ui, &load, 78.0,
                                                            );
                                                        });
                                                        cols[2].vertical(|ui| {
                                                            MiniTaskApp::render_cpu_details_col3(
                                                                ui, &load, 82.0,
                                                            );
                                                        });
                                                    });
                                                });
                                            }
                                            2 => {
                                                ui.scope(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 16.0;
                                                    ui.columns(2, |cols| {
                                                        cols[0].vertical(|ui| {
                                                            MiniTaskApp::render_cpu_details_col1(
                                                                ui, &load, 0, 112.0,
                                                            );
                                                        });
                                                        cols[1].vertical(|ui| {
                                                            MiniTaskApp::render_cpu_details_col2(
                                                                ui, &load, 84.0,
                                                            );
                                                            MiniTaskApp::render_cpu_details_col3(
                                                                ui, &load, 84.0,
                                                            );
                                                        });
                                                    });
                                                });
                                            }
                                            _ => {
                                                ui.vertical(|ui| {
                                                    MiniTaskApp::render_cpu_details_col1(
                                                        ui, &load, 0, 124.0,
                                                    );
                                                    MiniTaskApp::render_cpu_details_col2(
                                                        ui, &load, 124.0,
                                                    );
                                                    MiniTaskApp::render_cpu_details_col3(
                                                        ui, &load, 124.0,
                                                    );
                                                });
                                            }
                                        }
                                    });
                            });
                    });
                });
                out.textures_delta.clear();
                last_shapes = out.shapes;
            }
            let texts = collect_text_rects(&last_shapes);
            // 1. すべてのテキストがウィンドウ右端内に収まっていること
            for (txt, rect) in &texts {
                assert!(
                    rect.right() <= win_w + 1.0,
                    "win={win_w}x{win_h}: text '{txt}' overflowed right edge: rect={rect:?}"
                );
            }
            // 2. 右端の大きな現在値 ("8%") と全 16 コアラベルが描画されていること
            assert!(
                texts.iter().any(|(t, _)| t == "8%"),
                "win={win_w}x{win_h}: missing right-aligned '8%'"
            );
            for idx in 0..16 {
                let name = format!("CPU {idx}");
                assert!(
                    texts.iter().any(|(t, _)| t == &name),
                    "win={win_w}x{win_h}: missing core '{name}'"
                );
            }
            // 3. 詳細値 ("7.9%", "2.90 GHz", 十分な高さがあれば "1:01:01:01" も) が
            //    縦に 1 文字折り返しされていないこと
            let mut expected_vals = vec!["7.9%", "2.90 GHz"];
            if win_h >= 660.0 {
                expected_vals.push("1:01:01:01");
            }
            for expected in expected_vals {
                let (_, rect) = texts
                    .iter()
                    .find(|(t, _)| t == expected)
                    .unwrap_or_else(|| panic!("win={win_w}x{win_h}: missing '{expected}'"));
                assert!(
                    rect.height() < 32.0,
                    "win={win_w}x{win_h}: '{expected}' wrapped vertically: rect={rect:?}"
                );
            }
            // 4. 右ペイン内のテキスト同士が重ならないこと (ヘッダー・全コア・全詳細行)
            let right_texts: Vec<&(String, egui::Rect)> = texts
                .iter()
                .filter(|(_, r)| r.left() > 260.0 && r.top() > 50.0)
                .collect();
            for i in 0..right_texts.len() {
                for j in (i + 1)..right_texts.len() {
                    let (t1, r1) = right_texts[i];
                    let (t2, r2) = right_texts[j];
                    let overlap = r1.shrink(0.5).intersects(r2.shrink(0.5));
                    assert!(
                        !overlap,
                        "win={win_w}x{win_h}: overlap between '{t1}' ({r1:?}) and '{t2}' ({r2:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn egui_non_cpu_details_have_no_overlap_or_overflow() {
        let mut load = sample_load_for_layout_test();
        load.gpus.push(crate::process::GpuInfo {
            id: "gpu0".to_owned(),
            label: "GPU 0".to_owned(),
            model: "NVIDIA GeForce RTX 4070 Ti SUPER".to_owned(),
            usage: 24.5,
            mem_used: 3_200_000_000,
            mem_total: 16_000_000_000,
            engines: vec![("3d".to_owned(), 24.5)],
        });
        load.adapters.push(crate::netadapter::AdapterSample {
            id: "net0".to_owned(),
            label: "Wi-Fi".to_owned(),
            description: "Intel(R) Wi-Fi 6 AX201 160MHz".to_owned(),
            is_wifi: true,
            status: "接続済み".to_owned(),
            link_speed_bps: 1_200_000_000,
            recv_bps: 256_000,
            sent_bps: 64_000,
            ssid: "Office-5G".to_owned(),
            wifi_standard: Some("Wi-Fi 6 (802.11ax)".to_owned()),
            signal_pct: 92,
            signal_dbm: Some(-48),
            ipv4: vec!["192.168.1.42".to_owned()],
            ipv6: vec!["fe80::1234:5678:9abc:def0".to_owned()],
            ipv4_local: vec!["192.168.1.42".to_owned()],
            ipv4_global: vec![],
            ipv6_local: vec!["fe80::1234:5678:9abc:def0".to_owned()],
            ipv6_global: vec!["2001:db8:85a3::8a2e:370:7334".to_owned()],
        });
        let pal = Palette::dark_default();
        let sels = [
            PerfSel::Ram,
            PerfSel::Gpu("gpu0".to_owned()),
            PerfSel::Net("net0".to_owned()),
        ];
        for sel in &sels {
            for (win_w, win_h) in [(760.0_f32, 960.0), (1020.0, 660.0)] {
                let ctx = egui::Context::default();
                util::setup_fonts(&ctx, "");
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(win_w, win_h),
                    )),
                    ..Default::default()
                };
                let mut last_shapes = Vec::new();
                for _ in 0..3 {
                    let mut out = ctx.run_ui(raw.clone(), |ui| {
                        egui::CentralPanel::default().show(ui, |ui| {
                            let nav_w = (ui.available_width() * 0.36).clamp(200.0, 280.0);
                            egui::Panel::left("perf_nav_noncpu")
                                .exact_size(nav_w)
                                .resizable(false)
                                .show(ui, |ui| {
                                    ui.label("Nav");
                                });
                            let viewport_w = ui.available_width().clamp(0.0, 4000.0);
                            egui::Frame::default()
                                .inner_margin(egui::Margin {
                                    left: 16,
                                    right: 16,
                                    top: 12,
                                    bottom: 12,
                                })
                                .show(ui, |ui| {
                                    let inner_max_w = (viewport_w - 32.0).max(120.0);
                                    egui::ScrollArea::vertical()
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            let pane_w = ui
                                                .available_width()
                                                .min(inner_max_w)
                                                .clamp(60.0, 4000.0);
                                            ui.set_max_width(pane_w);
                                            let is_gpu = matches!(sel, PerfSel::Gpu(_));
                                            let mut smart_open = None;
                                            if detail_column_count(false, pane_w) >= 2 {
                                                let right_lw = if is_gpu { 165.0 } else { 135.0 };
                                                ui.scope(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 16.0;
                                                    ui.columns(2, |cols| {
                                                        cols[0].vertical(|ui| {
                                                            MiniTaskApp::render_perf_details_left(
                                                                ui,
                                                                sel,
                                                                &load,
                                                                0,
                                                                pal,
                                                                135.0,
                                                                &mut smart_open,
                                                            );
                                                        });
                                                        cols[1].vertical(|ui| {
                                                            MiniTaskApp::render_perf_details_right(
                                                                ui, sel, &load, right_lw,
                                                            );
                                                        });
                                                    });
                                                });
                                            } else {
                                                let lw = if is_gpu { 165.0 } else { 145.0 };
                                                ui.vertical(|ui| {
                                                    MiniTaskApp::render_perf_details_left(
                                                        ui,
                                                        sel,
                                                        &load,
                                                        0,
                                                        pal,
                                                        lw,
                                                        &mut smart_open,
                                                    );
                                                    MiniTaskApp::render_perf_details_right(
                                                        ui, sel, &load, lw,
                                                    );
                                                });
                                            }
                                        });
                                });
                        });
                    });
                    out.textures_delta.clear();
                    last_shapes = out.shapes;
                }
                let texts = collect_text_rects(&last_shapes);
                for (txt, rect) in &texts {
                    assert!(
                        rect.right() <= win_w + 1.0,
                        "win={win_w}x{win_h}: text '{txt}' overflowed right edge: rect={rect:?}"
                    );
                }
                let right_texts: Vec<&(String, egui::Rect)> =
                    texts.iter().filter(|(_, r)| r.left() > 260.0).collect();
                for i in 0..right_texts.len() {
                    for j in (i + 1)..right_texts.len() {
                        let (t1, r1) = right_texts[i];
                        let (t2, r2) = right_texts[j];
                        let overlap = r1.shrink(0.5).intersects(r2.shrink(0.5));
                        assert!(
                            !overlap,
                            "win={win_w}x{win_h}: overlap between '{t1}' ({r1:?}) and '{t2}' ({r2:?})"
                        );
                    }
                }
            }
        }
    }
}
