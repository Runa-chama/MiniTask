//! 見た目・フォーマット系のユーティリティ。

use std::collections::VecDeque;

use egui::{Color32, Pos2, Vec2};
use windows_sys::Win32::Foundation::{FILETIME, HWND, SYSTEMTIME};
use windows_sys::Win32::Graphics::Gdi::{RDW_INTERNALPAINT, RedrawWindow};
use windows_sys::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
use windows_sys::Win32::System::Time::FileTimeToSystemTime;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetWindowLongPtrW, IsZoomed, LWA_ALPHA, SetLayeredWindowAttributes,
    SetWindowLongPtrW, WS_EX_LAYERED,
};

pub const ACCENT: Color32 = Color32::from_rgb(47, 154, 154); // テーマ既定のアクセント #2F9A9A
pub const CPU_COLOR: Color32 = Color32::from_rgb(96, 205, 255);
pub const MEM_COLOR: Color32 = Color32::from_rgb(108, 203, 95);
pub const ROM_COLOR: Color32 = Color32::from_rgb(230, 170, 110);
pub const GPU_COLOR: Color32 = Color32::from_rgb(170, 145, 255);
pub const NPU_COLOR: Color32 = Color32::from_rgb(255, 150, 185);
/// ネットワーク受信 (緑)
pub const NET_RECV_COLOR: Color32 = Color32::from_rgb(108, 203, 95);
/// ネットワーク送信 (黄)
pub const NET_SEND_COLOR: Color32 = Color32::from_rgb(230, 200, 90);
pub const WARN: Color32 = Color32::from_rgb(255, 190, 90);
pub const DANGER: Color32 = Color32::from_rgb(255, 120, 100);

/// ユーザーが設定できる配色 (ダーク/ライトで個別に保持)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub primary: Color32,
    pub secondary: Color32,
    pub cpu: Color32,
    pub mem: Color32,
    pub disk_read: Color32,
    pub disk_write: Color32,
    pub net_recv: Color32,
    pub net_send: Color32,
    pub gpu: Color32,
    pub npu: Color32,
    pub warn: Color32,
    pub danger: Color32,
}

impl Palette {
    pub fn names() -> [&'static str; 12] {
        [
            "プライマリ",
            "セカンダリ",
            "CPU",
            "メモリ",
            "ディスク (読取)",
            "ディスク (書込)",
            "ネットワーク (受信)",
            "ネットワーク (送信)",
            "GPU",
            "NPU",
            "警告",
            "危険",
        ]
    }

    /// レジストリ保存用のキー名 (Dark*/Light* のprefixは呼び出し側が付ける)。
    pub fn keys() -> [&'static str; 12] {
        [
            "Primary", "Secondary", "Cpu", "Mem", "DiskRead", "DiskWrite", "NetRecv",
            "NetSend", "Gpu", "Npu", "Warn", "Danger",
        ]
    }

    pub fn as_array(&self) -> [Color32; 12] {
        [
            self.primary,
            self.secondary,
            self.cpu,
            self.mem,
            self.disk_read,
            self.disk_write,
            self.net_recv,
            self.net_send,
            self.gpu,
            self.npu,
            self.warn,
            self.danger,
        ]
    }

    pub fn set(&mut self, index: usize, color: Color32) {
        match index {
            0 => self.primary = color,
            1 => self.secondary = color,
            2 => self.cpu = color,
            3 => self.mem = color,
            4 => self.disk_read = color,
            5 => self.disk_write = color,
            6 => self.net_recv = color,
            7 => self.net_send = color,
            8 => self.gpu = color,
            9 => self.npu = color,
            10 => self.warn = color,
            11 => self.danger = color,
            _ => {}
        }
    }

    pub fn dark_default() -> Self {
        Self {
            primary: ACCENT,
            secondary: Color32::from_rgb(108, 203, 95),
            cpu: CPU_COLOR,
            mem: MEM_COLOR,
            disk_read: CPU_COLOR,
            disk_write: ROM_COLOR,
            net_recv: NET_RECV_COLOR,
            net_send: NET_SEND_COLOR,
            gpu: GPU_COLOR,
            npu: NPU_COLOR,
            warn: WARN,
            danger: DANGER,
        }
    }

    pub fn light_default() -> Self {
        Self {
            primary: Color32::from_rgb(20, 115, 115),
            secondary: Color32::from_rgb(45, 140, 60),
            cpu: Color32::from_rgb(0, 110, 170),
            mem: Color32::from_rgb(35, 140, 55),
            disk_read: Color32::from_rgb(0, 105, 165),
            disk_write: Color32::from_rgb(180, 105, 30),
            net_recv: Color32::from_rgb(35, 140, 55),
            net_send: Color32::from_rgb(175, 130, 0),
            gpu: Color32::from_rgb(115, 80, 200),
            npu: Color32::from_rgb(195, 70, 125),
            warn: Color32::from_rgb(180, 115, 0),
            danger: Color32::from_rgb(200, 55, 45),
        }
    }

    /// "#RRGGBB" をパースする (不正なら None)。
    pub fn parse_hex(s: &str) -> Option<Color32> {
        let s = s.trim().trim_start_matches('#');
        if s.len() != 6 {
            return None;
        }
        let r = u8::from_str_radix(&s[0..2], 16).ok()?;
        let g = u8::from_str_radix(&s[2..4], 16).ok()?;
        let b = u8::from_str_radix(&s[4..6], 16).ok()?;
        Some(Color32::from_rgb(r, g, b))
    }

    pub fn to_hex(c: Color32) -> String {
        format!("#{:02X}{:02X}{:02X}", c.r(), c.g(), c.b())
    }
}


/// ネイティブのファイル選択ダイアログで画像パスを取得する。
pub fn pick_image() -> Option<String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{GetOpenFileNameW, OPENFILENAMEW};
    unsafe {
        let filter: Vec<u16> = "画像ファイル\0*.png;*.jpg;*.jpeg;*.bmp;*.webp\0すべてのファイル\0*.*\0\0"
            .encode_utf16()
            .collect();
        let title: Vec<u16> = "背景画像を選択\0".encode_utf16().collect();
        let mut file = vec![0u16; 2048];
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.lpstrFile = file.as_mut_ptr();
        ofn.nMaxFile = file.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        if GetOpenFileNameW(&mut ofn) == 0 {
            return None;
        }
        let len = file.iter().position(|&c| c == 0).unwrap_or(file.len());
        let path = String::from_utf16_lossy(&file[..len]);
        if path.is_empty() {
            None
        } else {
            Some(path)
        }
    }
}

/// 背景画像をテクスチャとして読み込む。
pub fn load_background(ctx: &egui::Context, path: &str) -> Option<egui::TextureHandle> {
    let bytes = std::fs::read(path).ok()?;
    let mut decoded = image::load_from_memory(&bytes).ok()?.to_rgba8();
    // compressed bytes と decode 後画像を同時に保持しない。
    drop(bytes);
    let (width, height) = decoded.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    // 背景はオーバーレイで薄く使うため、長辺 1920px に制限して VRAM/ピークメモリを削減する。
    const MAX_DIM: u32 = 1920;
    if width.max(height) > MAX_DIM {
        let scale = MAX_DIM as f32 / width.max(height) as f32;
        let nw = ((width as f32 * scale).round() as u32).max(1);
        let nh = ((height as f32 * scale).round() as u32).max(1);
        decoded = image::imageops::resize(&decoded, nw, nh, image::imageops::FilterType::Triangle);
    }
    let (width, height) = decoded.dimensions();
    let color_image = egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        decoded.as_raw(),
    );
    // GPU アップロード前の二重 RGBA 保持を避ける。
    drop(decoded);
    Some(ctx.load_texture(
        "minitask_background",
        color_image,
        egui::TextureOptions::LINEAR,
    ))
}

const FONTS_REG_PATH: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts";

/// Windows の Fonts レジストリからフォントファイルを解決する。
fn resolve_font_file(family: &str) -> Option<std::path::PathBuf> {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let fonts_dir = std::path::Path::new(&windir).join("Fonts");
    let candidates = [
        family.to_owned(),
        format!("{family} (TrueType)"),
        format!("{family} Regular (TrueType)"),
        format!("{family} (OpenType)"),
        format!("{family} Regular (OpenType)"),
    ];
    let to_path = |file: String| -> Option<std::path::PathBuf> {
        let path = fonts_dir.join(&file);
        if path.is_file() {
            return Some(path);
        }
        let abs = std::path::PathBuf::from(&file);
        if abs.is_file() { Some(abs) } else { None }
    };
    let family_lower = family.to_lowercase();

    for hive in [
        winreg::enums::HKEY_LOCAL_MACHINE,
        winreg::enums::HKEY_CURRENT_USER,
    ] {
        let Ok(key) = winreg::RegKey::predef(hive).open_subkey(FONTS_REG_PATH) else {
            continue;
        };
        for name in &candidates {
            if let Ok(file) = key.get_value::<String, _>(name) {
                if let Some(p) = to_path(file) {
                    return Some(p);
                }
            }
        }
        // 正規化名での完全一致/先頭一致 (例: "BIZ UDGothic" -> "BIZ UDGothic & BIZ UDPGothic")
        for (name, _) in key.enum_values().flatten() {
            let clean = name
                .replace(" (TrueType)", "")
                .replace(" (OpenType)", "")
                .trim()
                .to_owned();
            let head = clean.split('&').next().unwrap_or(&clean).trim().to_lowercase();
            if head == family_lower || clean.to_lowercase() == family_lower {
                if let Ok(file) = key.get_value::<String, _>(&name) {
                    if let Some(p) = to_path(file) {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

/// フォントファミリー名からフォントデータを読み込む。
fn load_font_data(family: &str) -> Option<(Vec<u8>, std::path::PathBuf)> {
    let path = resolve_font_file(family)?;
    let bytes = std::fs::read(&path).ok()?;
    Some((bytes, path))
}

/// sfnt (TTF/OTF/TTC) の cmap を読み、指定文字のグリフがあるか判定する。
/// 日本語フォールバックの二重ロードを避けるためだけに使う軽量パーサ。
fn font_has_glyph(bytes: &[u8], ch: char) -> bool {
    fn u16_at(b: &[u8], off: usize) -> Option<u16> {
        Some(u16::from_be_bytes([*b.get(off)?, *b.get(off + 1)?]))
    }
    fn u32_at(b: &[u8], off: usize) -> Option<u32> {
        Some(u32::from_be_bytes([
            *b.get(off)?,
            *b.get(off + 1)?,
            *b.get(off + 2)?,
            *b.get(off + 3)?,
        ]))
    }
    fn i16_at(b: &[u8], off: usize) -> Option<i16> {
        Some(i16::from_be_bytes([*b.get(off)?, *b.get(off + 1)?]))
    }
    let cp = ch as u32;
    // TTC は先頭フェース (ab_glyph が使用するもの) を対象にする
    let base = if bytes.get(0..4) == Some(b"ttcf") {
        match u32_at(bytes, 12) {
            Some(v) => v as usize,
            None => return false,
        }
    } else {
        0
    };
    let Some(num_tables) = u16_at(bytes, base + 4) else {
        return false;
    };
    let mut cmap = None;
    for i in 0..num_tables as usize {
        let rec = base + 12 + i * 16;
        if bytes.get(rec..rec + 4) == Some(b"cmap") {
            cmap = u32_at(bytes, rec + 8);
            break;
        }
    }
    let Some(cmap) = cmap.map(|v| v as usize) else {
        return false;
    };
    let Some(num_enc) = u16_at(bytes, cmap + 2) else {
        return false;
    };
    let mut fmt12 = None;
    let mut fmt4 = None;
    for i in 0..num_enc as usize {
        let rec = cmap + 4 + i * 8;
        let Some(off) = u32_at(bytes, rec + 4) else {
            break;
        };
        let sub = cmap + off as usize;
        match u16_at(bytes, sub) {
            Some(12) => fmt12 = Some(sub),
            Some(4) => fmt4 = Some(sub),
            _ => {}
        }
    }
    if let Some(sub) = fmt12 {
        let groups = u32_at(bytes, sub + 12).unwrap_or(0) as usize;
        for i in 0..groups {
            let g = sub + 16 + i * 12;
            let (Some(start), Some(end), Some(start_glyph)) =
                (u32_at(bytes, g), u32_at(bytes, g + 4), u32_at(bytes, g + 8))
            else {
                break;
            };
            if cp >= start && cp <= end {
                return start_glyph != 0 || cp > start;
            }
        }
    }
    if let Some(sub) = fmt4 {
        let seg2 = u16_at(bytes, sub + 6).unwrap_or(0) as usize;
        let seg = seg2 / 2;
        let ends = sub + 14;
        let starts = ends + seg2 + 2;
        let deltas = starts + seg2;
        let range_offsets = deltas + seg2;
        for i in 0..seg {
            let (Some(end), Some(start)) =
                (u16_at(bytes, ends + i * 2), u16_at(bytes, starts + i * 2))
            else {
                break;
            };
            if cp > 0xFFFF || cp < start as u32 || cp > end as u32 {
                continue;
            }
            let ro_pos = range_offsets + i * 2;
            let Some(ro) = u16_at(bytes, ro_pos) else {
                return false;
            };
            let delta = i16_at(bytes, deltas + i * 2).unwrap_or(0) as i32;
            let glyph = if ro == 0 {
                (cp as i32 + delta) & 0xFFFF
            } else {
                let idx = ro_pos + ro as usize + 2 * (cp as usize - start as usize);
                match u16_at(bytes, idx) {
                    Some(0) | None => 0,
                    Some(g) => (g as i32 + delta) & 0xFFFF,
                }
            };
            return glyph != 0;
        }
    }
    false
}

/// 指定フォントをシステムフォントから読み込む。
/// egui 同梱フォントには日本語グリフが無いため、日本語フォールバックを積む。
pub fn setup_fonts(ctx: &egui::Context, family: &str) {
    let mut fonts = egui::FontDefinitions::default();
    let mut inserted: Vec<String> = Vec::new();

    // 主フォント
    let mut primary_covers_cjk = false;
    let mut primary_path: Option<std::path::PathBuf> = None;
    if let Some((bytes, path)) = load_font_data(family) {
        primary_covers_cjk = font_has_glyph(&bytes, 'あ');
        primary_path = Some(path);
        fonts
            .font_data
            .insert("primary".to_owned(), egui::FontData::from_owned(bytes).into());
        inserted.push("primary".to_owned());
    }

    // CJK フォールバック (主フォントが日本語を含まない場合の文字化け防止)
    // 主フォントが既に日本語グリフを持つなら読み込まない (メモリ節約)
    if !primary_covers_cjk {
        for fallback in ["Meiryo", "Yu Gothic UI", "Yu Gothic", "MS Gothic", "BIZ UDGothic"] {
            let Some((bytes, path)) = load_font_data(fallback) else {
                continue;
            };
            if primary_path.as_ref().is_some_and(|p| p == &path) {
                continue;
            }
            fonts.font_data.insert(
                "cjk_fallback".to_owned(),
                egui::FontData::from_owned(bytes).into(),
            );
            inserted.push("cjk_fallback".to_owned());
            break;
        }
    }

    // 何も読めなかった場合の最終フォールバック (ファイル直接指定)
    if inserted.is_empty() {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_owned());
        for file in ["meiryo.ttc", "YuGothR.ttc", "msgothic.ttc"] {
            let path = std::path::Path::new(&windir).join("Fonts").join(file);
            if let Ok(bytes) = std::fs::read(&path) {
                fonts.font_data.insert(
                    "cjk_fallback".to_owned(),
                    egui::FontData::from_owned(bytes).into(),
                );
                inserted.push("cjk_fallback".to_owned());
                break;
            }
        }
    }

    for family_key in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        if let Some(f) = fonts.families.get_mut(&family_key) {
            for (i, name) in inserted.iter().enumerate() {
                f.insert(i, name.clone());
            }
        }
    }

    // システムフォントを積めた場合、egui 同梱の未使用フォントを解放する
    // (egui-icons と絵文字フォントはフォールバックとして残す)
    if !inserted.is_empty() {
        for name in ["Hack", "Ubuntu-Light"] {
            fonts.font_data.remove(name);
            for list in fonts.families.values_mut() {
                list.retain(|n| n != name);
            }
        }
    }
    ctx.set_fonts(fonts);
}

/// PC にインストールされているフォントファミリー名を列挙する。
pub fn installed_font_families() -> Vec<String> {
    use std::collections::BTreeSet;
    let mut set: BTreeSet<String> = BTreeSet::new();
    let style_suffixes = [
        " Bold Italic",
        " Bold Oblique",
        " Bold",
        " Italic",
        " Oblique",
        " Light Italic",
        " Light",
        " Semibold Italic",
        " Semibold",
        " Semilight Italic",
        " Semilight",
        " Medium Italic",
        " Medium",
        " Thin Italic",
        " Thin",
        " Black Italic",
        " Black",
        " ExtraBold Italic",
        " ExtraBold",
        " Heavy Italic",
        " Heavy",
        " Condensed",
        " Narrow",
        " Regular",
    ];
    for hive in [
        winreg::enums::HKEY_LOCAL_MACHINE,
        winreg::enums::HKEY_CURRENT_USER,
    ] {
        let Ok(key) = winreg::RegKey::predef(hive).open_subkey(FONTS_REG_PATH) else {
            continue;
        };
        for (name, _) in key.enum_values().flatten() {
            let mut n = name
                .replace(" (TrueType)", "")
                .replace(" (OpenType)", "")
                .trim()
                .to_owned();
            if n.is_empty() || n.starts_with('@') {
                continue;
            }
            // "Arial & Arial Black" のような複合エントリは先頭名を代表にする
            if let Some((head, _)) = n.split_once('&') {
                let head = head.trim();
                if !head.is_empty() {
                    n = head.to_owned();
                }
            }
            for suffix in style_suffixes {
                if n.len() > suffix.len() && n.ends_with(suffix) {
                    n = n[..n.len() - suffix.len()].trim().to_owned();
                    break;
                }
            }
            if !n.is_empty() {
                set.insert(n);
            }
        }
    }
    let mut v: Vec<String> = set.into_iter().collect();
    v.sort_by_key(|s| s.to_lowercase());
    v
}

/// 摂氏の温度を設定された単位の表示文字列に変換する (0=°C, 1=°F)。
pub fn format_temp(celsius: f32, unit: u8) -> String {
    if unit == 1 {
        format!("{:.0} °F", celsius * 9.0 / 5.0 + 32.0)
    } else {
        format!("{celsius:.0} °C")
    }
}

/// 色の不透明度だけを差し替える (RGB はそのまま)。
fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// テーマを適用する (ダーク / ホワイト + ユーザー配色)。
/// `bg_active` が true のときは背景画像が透けるようパネル・行・グラフ・選択色を半透明にする。
pub fn setup_theme(ctx: &egui::Context, dark: bool, pal: &Palette, bg_active: bool) {
    ctx.set_theme(if dark {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });
    let mut style = (*ctx.global_style()).clone();
    let v = &mut style.visuals;
    *v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    if dark {
        v.panel_fill = Color32::from_rgb(25, 27, 33);
        v.window_fill = Color32::from_rgb(32, 34, 42);
        v.extreme_bg_color = Color32::from_rgb(17, 18, 23);
        v.faint_bg_color = Color32::from_rgb(30, 33, 41);
        v.override_text_color = Some(Color32::from_rgb(228, 230, 235));
    } else {
        v.panel_fill = Color32::from_rgb(243, 243, 243);
        v.window_fill = Color32::from_rgb(250, 250, 250);
        v.extreme_bg_color = Color32::from_rgb(255, 255, 255);
        v.faint_bg_color = Color32::from_rgb(236, 236, 236);
        v.override_text_color = Some(Color32::from_rgb(30, 30, 30));
    }
    v.hyperlink_color = pal.primary;
    v.selection.bg_fill = if dark {
        pal.primary.gamma_multiply(0.55)
    } else {
        pal.primary.gamma_multiply(0.28)
    };
    v.selection.stroke = egui::Stroke::new(1.0, pal.primary);
    v.window_corner_radius = egui::CornerRadius::same(10);
    v.menu_corner_radius = egui::CornerRadius::same(8);
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = egui::CornerRadius::same(6);
    }
    v.widgets.noninteractive.bg_fill = if dark {
        Color32::from_rgb(32, 34, 42)
    } else {
        Color32::from_rgb(238, 238, 238)
    };
    v.widgets.inactive.bg_fill = if dark {
        Color32::from_rgb(45, 48, 58)
    } else {
        Color32::from_rgb(225, 225, 225)
    };
    v.widgets.hovered.bg_fill = if dark {
        Color32::from_rgb(58, 62, 74)
    } else {
        Color32::from_rgb(212, 212, 212)
    };
    v.widgets.active.bg_fill = if dark {
        pal.primary.gamma_multiply(0.65)
    } else {
        pal.primary.gamma_multiply(0.35)
    };
    if bg_active {
        // 背景画像を透かすため、パネルは完全透明、行・グラフ・選択色は半透明にする。
        // ダイアログ (window_fill) は文字の可読性を優先してほぼ不透明のまま残す。
        v.panel_fill = Color32::TRANSPARENT;
        v.window_fill = with_alpha(v.window_fill, 248);
        v.extreme_bg_color = with_alpha(v.extreme_bg_color, 150);
        v.faint_bg_color = with_alpha(v.faint_bg_color, if dark { 120 } else { 125 });
        v.selection.bg_fill = with_alpha(v.selection.bg_fill, if dark { 120 } else { 110 });
        v.widgets.noninteractive.bg_fill = with_alpha(v.widgets.noninteractive.bg_fill, 130);
        v.widgets.inactive.bg_fill = with_alpha(v.widgets.inactive.bg_fill, 185);
        v.widgets.hovered.bg_fill = with_alpha(v.widgets.hovered.bg_fill, 210);
        v.widgets.active.bg_fill = with_alpha(v.widgets.active.bg_fill, 215);
    }
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    ctx.set_global_style(style);
}

/// バイト量を見やすい単位に (メモリ量など)。
pub fn fmt_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 転送速度 (bytes/sec) を見やすい単位に。0 は "—"。
/// 「KB/秒」表記。
pub fn fmt_rate(bps: u64) -> String {
    if bps == 0 {
        return "—".to_owned();
    }
    format!("{}/秒", fmt_bytes(bps))
}

/// UNIX 秒をローカル時刻の "YYYY/MM/DD HH:MM" に。
pub fn fmt_time(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "—".to_owned();
    }
    unsafe {
        // UNIX epoch → FILETIME (1601-01-01 からの 100ns 単位)
        let ticks = (unix_secs + 11_644_473_600).saturating_mul(10_000_000);
        let ft = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let mut local: FILETIME = std::mem::zeroed();
        let mut st: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToLocalFileTime(&ft, &mut local) != 0 && FileTimeToSystemTime(&local, &mut st) != 0 {
            format!(
                "{:04}/{:02}/{:02} {:02}:{:02}",
                st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute
            )
        } else {
            "—".to_owned()
        }
    }
}

/// グラフ履歴の最大サンプル数。すべてのグラフで共有する。
pub const HISTORY_LEN: usize = 120;

/// グラフ描画オプション (アニメーション位相と補間方式)。
#[derive(Clone, Copy, Default)]
pub struct GraphStyle {
    /// 更新間隔内の進み具合 (0..1)。折れ線全体を左へずらす
    pub phase: f32,
    /// true = Catmull-Rom スプライン、false = 折れ線
    pub spline: bool,
}

/// 折れ線グラフの共通描画処理 (矩形内に曲線を描く。塗りつぶしなし)。
///
/// 最新サンプルは常に右端にあり、
/// 履歴は左へ流れていく。サンプルが溜まる間は右端から左へ線が伸び、
/// 左端に到達した後は全体が左へスクロールする (全体に引き伸ばさない)。
fn paint_curve(
    painter: &egui::Painter,
    rect: egui::Rect,
    values: &VecDeque<f32>,
    max: f32,
    color: Color32,
    stroke_width: f32,
    style: GraphStyle,
) {
    let n = values.len();
    if n == 0 {
        return;
    }
    // アニメーション中は最新サンプルを「前の値 → 新しい値」へ位相に沿って
    // 補間する。更新の瞬間に線が完成して飛び出すのを防ぐ。
    let eased_last = if style.phase > 0.0 && n >= 2 {
        let prev = values[n - 2];
        let cur = values[n - 1];
        let p = style.phase.clamp(0.0, 1.0);
        let smooth = p * p * (3.0 - 2.0 * p); // smoothstep
        Some(prev + (cur - prev) * smooth)
    } else {
        None
    };
    let inner_h = rect.height() - 4.0;
    // スロット幅は HISTORY_LEN 基準で固定。履歴は HISTORY_LEN+2 まで保持し、
    // 左端のクリップ外で自然に消えるようにして端点のガクつきを防ぐ。
    let slot = (rect.width() - 4.0) / HISTORY_LEN as f32;
    let right_x = rect.right() - 2.0;
    let to_y = |v: f32| rect.bottom() - 2.0 - (v / max).clamp(0.0, 1.0) * inner_h;

    // 右端基準の配置: サンプル i は (n-1-i) + 1 + 位相 スロットだけ左にある。
    // 最古サンプルは左端のクリップ外に残してから破棄するため、左端でも
    // 線分・スプライン制御点が連続する。
    let mut pts: Vec<Pos2> = Vec::with_capacity(n + 1);
    for (i, v) in values.iter().enumerate() {
        let val = if i + 1 == n {
            eased_last.unwrap_or(*v)
        } else {
            *v
        };
        let age = (n - 1 - i) as f32 + 1.0 + style.phase;
        pts.push(Pos2::new(right_x - age * slot, to_y(val)));
    }
    // 先端 (現在 = 右端) まで常に線を延伸する。起動直後も右端の先端から
    // 左へ伸びていくため、左端に到達するまで滑らかに成長する。
    let tip_val = eased_last.unwrap_or(values[n - 1]);
    pts.push(Pos2::new(right_x, to_y(tip_val)));
    let pts = if style.spline && pts.len() >= 3 {
        catmull_rom(&pts, 8)
    } else {
        pts
    };
    let painter = painter.with_clip_rect(rect);
    painter.add(egui::Shape::line(pts, egui::Stroke::new(stroke_width, color)));
}

/// Catmull-Rom 補間でサンプル点間を滑らかな曲線にする。
fn catmull_rom(points: &[Pos2], steps: usize) -> Vec<Pos2> {
    let last = points.len() - 1;
    let mut out = Vec::with_capacity(last * steps + 1);
    out.push(points[0]);
    for i in 0..last {
        let p0 = points[i.saturating_sub(1)];
        let p1 = points[i];
        let p2 = points[i + 1];
        let p3 = points[(i + 2).min(last)];
        for s in 1..=steps {
            let t = s as f32 / steps as f32;
            let t2 = t * t;
            let t3 = t2 * t;
            let interpolate = |a: f32, b: f32, c: f32, d: f32| {
                0.5
                    * (2.0 * b
                        + (-a + c) * t
                        + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2
                        + (-a + 3.0 * b - 3.0 * c + d) * t3)
            };
            out.push(Pos2::new(
                interpolate(p0.x, p1.x, p2.x, p3.x),
                interpolate(p0.y, p1.y, p2.y, p3.y),
            ));
        }
    }
    out
}

/// 2 本の折れ線を同じスケールで重ねて描く (ディスクの読み取り/書き込み)。
pub fn paint_dual_curve(
    painter: &egui::Painter,
    rect: egui::Rect,
    read: &VecDeque<f32>,
    write: &VecDeque<f32>,
    max: f32,
    read_color: Color32,
    write_color: Color32,
    style: GraphStyle,
) {
    paint_curve(painter, rect, read, max, read_color, 1.6, style);
    paint_curve(painter, rect, write, max, write_color, 1.6, style);
}

/// 既に確保済みの矩形内に読み取り/書き込みグラフを描く。
pub fn paint_mini_dual_graph(
    painter: &egui::Painter,
    rect: egui::Rect,
    read: &VecDeque<f32>,
    write: &VecDeque<f32>,
    max: f32,
    read_color: Color32,
    write_color: Color32,
    style: GraphStyle,
) {
    paint_dual_curve(painter, rect, read, write, max, read_color, write_color, style);
}

/// 2 本線の大きなグラフ。25/50/75% のグリッド線付き。
pub fn perf_dual_chart(
    ui: &mut egui::Ui,
    read: &VecDeque<f32>,
    write: &VecDeque<f32>,
    max: f32,
    read_color: Color32,
    write_color: Color32,
    size: Vec2,
    style: GraphStyle,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(rect, 6.0, ui.visuals().extreme_bg_color);
        let grid = ui.visuals().widgets.noninteractive.bg_stroke.color;
        for f in [0.25, 0.5, 0.75] {
            let y = rect.bottom() - 2.0 - f * (rect.height() - 4.0);
            painter.line_segment(
                [Pos2::new(rect.left() + 2.0, y), Pos2::new(rect.right() - 2.0, y)],
                egui::Stroke::new(1.0, grid),
            );
        }
        paint_curve(painter, rect, read, max, read_color, 2.0, style);
        paint_curve(painter, rect, write, max, write_color, 2.0, style);
        let stamp = ui.visuals().weak_text_color();
        let font = egui::FontId::proportional(10.0);
        painter.text(
            egui::pos2(rect.left() + 4.0, rect.bottom() - 2.0),
            egui::Align2::LEFT_BOTTOM,
            "30 秒",
            font.clone(),
            stamp,
        );
        painter.text(
            egui::pos2(rect.right() - 4.0, rect.bottom() - 2.0),
            egui::Align2::RIGHT_BOTTOM,
            "0",
            font,
            stamp,
        );
    }
    resp
}

/// 履歴のピークから読みやすい上限値 (1/2/5 × 10^n) を決める。
pub fn nice_max(a: &VecDeque<f32>, b: &VecDeque<f32>) -> f32 {
    let peak = a.iter().chain(b.iter()).copied().fold(0.0_f32, f32::max);
    if peak <= 0.0 {
        return 1024.0;
    }
    let base = 10f32.powf(peak.log10().floor());
    let m = peak / base;
    let step = if m <= 1.0 {
        1.0
    } else if m <= 2.0 {
        2.0
    } else if m <= 5.0 {
        5.0
    } else {
        10.0
    };
    (step * base).max(1024.0)
}

/// 既に確保済みの矩形内にミニグラフを描く (左ナビ項目・コア別グラフ用)。
pub fn paint_mini_graph(
    painter: &egui::Painter,
    rect: egui::Rect,
    values: &VecDeque<f32>,
    max: f32,
    color: Color32,
    style: GraphStyle,
) {
    paint_curve(painter, rect, values, max, color, 1.2, style);
}

/// 温度の推移を既存グラフに重ねて表示する (右端が現在)。
/// スケールは 0〜100℃ 固定 (50℃ が上下中央)。
pub fn paint_temp_overlay(
    ui: &egui::Ui,
    rect: egui::Rect,
    values: &VecDeque<f32>,
    color: Color32,
    style: GraphStyle,
    label: &str,
) {
    if values.is_empty() {
        return;
    }
    let max = 100.0_f32;
    let painter = ui.painter();
    paint_curve(painter, rect, values, max, color, 1.5, style);
    painter.text(
        egui::pos2(rect.left() + 5.0, rect.top() + 2.0),
        egui::Align2::LEFT_TOP,
        label.to_owned(),
        egui::FontId::proportional(11.0),
        color,
    );
}

/// 大きな使用率グラフ (パフォーマンスタブ用)。25/50/75% のグリッド線付き。
/// 右クリックメニュー用にクリック可能な応答を返す。
pub fn perf_chart(
    ui: &mut egui::Ui,
    values: &VecDeque<f32>,
    max: f32,
    color: Color32,
    size: Vec2,
    style: GraphStyle,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(rect, 6.0, ui.visuals().extreme_bg_color);
        // グリッド線
        let grid = ui.visuals().widgets.noninteractive.bg_stroke.color;
        for f in [0.25, 0.5, 0.75] {
            let y = rect.bottom() - 2.0 - f * (rect.height() - 4.0);
            painter.line_segment(
                [Pos2::new(rect.left() + 2.0, y), Pos2::new(rect.right() - 2.0, y)],
                egui::Stroke::new(1.0, grid),
            );
        }
        paint_curve(painter, rect, values, max, color, 2.0, style);
        // スケール表示 (グラフ右上)
        painter.text(
            egui::pos2(rect.right() - 5.0, rect.top() + 2.0),
            egui::Align2::RIGHT_TOP,
            format!("{max:.0}%"),
            egui::FontId::proportional(11.0),
            ui.visuals().weak_text_color(),
        );
        // 時間目盛り (左 = 30 秒前、右 = 現在)
        let stamp = ui.visuals().weak_text_color();
        let font = egui::FontId::proportional(10.0);
        painter.text(
            egui::pos2(rect.left() + 4.0, rect.bottom() - 2.0),
            egui::Align2::LEFT_BOTTOM,
            "30 秒",
            font.clone(),
            stamp,
        );
        painter.text(
            egui::pos2(rect.right() - 4.0, rect.bottom() - 2.0),
            egui::Align2::RIGHT_BOTTOM,
            "0",
            font,
            stamp,
        );
    }
    resp
}

/// 数値セルを右揃え・等幅で表示。
pub fn num_cell(ui: &mut egui::Ui, text: impl Into<String>, color: Option<Color32>) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let mut rt = egui::RichText::new(text).monospace();
        if let Some(c) = color {
            rt = rt.color(c);
        }
        ui.label(rt);
    });
}

/// CPU 使用率に応じた色。
pub fn cpu_color(pct: f32, palette: &Palette) -> Option<Color32> {
    if pct >= 80.0 {
        Some(palette.danger)
    } else if pct >= 40.0 {
        Some(palette.warn)
    } else {
        None
    }
}

/// ウィンドウが最大化されているか (IsZoomed)。
///
/// 最大化のたびに `WS_MAXIMIZEBOX`/`WS_MINIMIZEBOX` が入れ替わるため、
/// この 2 ビットの有無では判定できない。`IsZoomed` が正解。
pub fn is_window_maximized(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    unsafe { IsZoomed(hwnd as HWND) != 0 }
}

/// 最大化状態が変わった直後に呼び、描画を確実にさせる。
///
/// 最大化/復元で `WM_SIZE` が来ると winit が `Resized` を送り、eframe は
/// そのフレームで同期描画する。ただしトレイ格納との競合でフレームが
/// 1 枚飛ぶと、リサイズ直後のクリア色 (既定はほぼ黒) が残って見える。
/// ここでもう 1 回再描画を要求して取りこぼす。
pub fn request_repaint_after_resize(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        // RDW_INTERNALPAINT: 不可視でも WM_PAINT を発行させる
        RedrawWindow(hwnd as HWND, std::ptr::null(), std::ptr::null_mut(), RDW_INTERNALPAINT);
    }
}

/// `WS_EX_LAYERED` を付与してウィンドウ全体を半透明にする。
///
/// 透明度 100% なら何もしない。既に `WS_EX_LAYERED` が付いていれば
/// 不透明度だけ更新する。
pub fn set_window_opacity(hwnd: isize, percent: u8) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let alpha = (percent as f32 * 2.55).round().clamp(0.0, 255.0) as u8;
        if percent >= 100 {
            // 100% に戻すときは Layered を外して通常描画にする
            let ex = GetWindowLongPtrW(hwnd as HWND, GWL_EXSTYLE);
            if ex & WS_EX_LAYERED as isize != 0 {
                SetWindowLongPtrW(hwnd as HWND, GWL_EXSTYLE, ex & !WS_EX_LAYERED as isize);
            }
            return;
        }
        let ex = GetWindowLongPtrW(hwnd as HWND, GWL_EXSTYLE);
        if ex & WS_EX_LAYERED as isize == 0 {
            SetWindowLongPtrW(hwnd as HWND, GWL_EXSTYLE, ex | WS_EX_LAYERED as isize);
        }
        SetLayeredWindowAttributes(hwnd as HWND, 0, alpha, LWA_ALPHA);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmap_detects_glyph_coverage() {
        // egui 同梱の Hack はラテン文字のみ (日本語グリフは持たない)
        let fonts = egui::FontDefinitions::default();
        let hack = fonts.font_data.get("Hack").expect("Hack font");
        let bytes: &[u8] = (*hack.font).as_ref();
        assert!(font_has_glyph(bytes, 'A'));
        assert!(!font_has_glyph(bytes, 'あ'));
    }
}
