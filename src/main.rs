#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui::{self, Color32, Key};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};

// ───────────────────────── FITS parsing ─────────────────────────

struct Card {
    key: String,
    value: String,
    comment: String,
}

struct Loaded {
    cards: Vec<Card>,
    image: egui::ColorImage,
    #[allow(dead_code)]
    info: String,
}

fn split_value(s: &[u8]) -> (String, String) {
    let text = String::from_utf8_lossy(s);
    let t = text.trim_start();
    if let Some(rest) = t.strip_prefix('\'') {
        let mut val = String::new();
        let mut chars = rest.char_indices().peekable();
        let mut end = rest.len();
        while let Some((i, ch)) = chars.next() {
            if ch == '\'' {
                if let Some(&(_, '\'')) = chars.peek() {
                    val.push('\'');
                    chars.next();
                    continue;
                }
                end = i + 1;
                break;
            }
            val.push(ch);
        }
        let after = &rest[end.min(rest.len())..];
        let cm = after.trim().trim_start_matches('/').trim().to_string();
        (val.trim_end().to_string(), cm)
    } else {
        match t.find('/') {
            Some(i) => (t[..i].trim().to_string(), t[i + 1..].trim().to_string()),
            None => (t.trim().to_string(), String::new()),
        }
    }
}

/// Returns (cards, byte offset where data begins).
fn parse_header(b: &[u8]) -> Result<(Vec<Card>, usize), String> {
    let mut cards = Vec::new();
    let mut pos = 0;
    loop {
        let blk = b.get(pos..pos + 2880).ok_or("truncated header")?;
        pos += 2880;
        let mut end = false;
        for c in blk.chunks_exact(80) {
            let key = String::from_utf8_lossy(&c[..8]).trim().to_string();
            if key == "END" {
                end = true;
                break;
            }
            if key.is_empty() {
                continue;
            }
            if &c[8..10] == b"= " {
                let (value, comment) = split_value(&c[10..]);
                cards.push(Card { key, value, comment });
            } else {
                cards.push(Card {
                    key,
                    value: String::from_utf8_lossy(&c[8..]).trim().to_string(),
                    comment: String::new(),
                });
            }
        }
        if end {
            return Ok((cards, pos));
        }
    }
}

fn mtf(m: f32, x: f32) -> f32 {
    if x <= 0.0 {
        0.0
    } else if x >= 1.0 {
        1.0
    } else {
        (m - 1.0) * x / ((2.0 * m - 1.0) * x - m)
    }
}

/// PixInsight-style auto screen-transfer-function (median/MAD based).
struct Stretch {
    c0: f32,
    m: f32,
}

impl Stretch {
    fn new(p: &[f32], scale: f32) -> Self {
        let step = (p.len() / 100_000).max(1);
        let mut s: Vec<f32> = p.iter().step_by(step).map(|v| v / scale).collect();
        let mid = s.len() / 2;
        let med = *s.select_nth_unstable_by(mid, |a, b| a.total_cmp(b)).1;
        let mut d: Vec<f32> = s.iter().map(|v| (v - med).abs()).collect();
        let mad = (*d.select_nth_unstable_by(mid, |a, b| a.total_cmp(b)).1 * 1.4826).max(1e-5);
        let c0 = (med - 2.8 * mad).clamp(0.0, 0.9);
        let mn = ((med - c0) / (1.0 - c0)).clamp(0.0, 1.0);
        let m = mtf(0.25, mn).clamp(1e-4, 1.0);
        Stretch { c0, m }
    }
    #[inline]
    fn apply(&self, x: f32) -> f32 {
        mtf(self.m, ((x - self.c0) / (1.0 - self.c0)).clamp(0.0, 1.0))
    }
}

/// 2x2 binning debayer: fast, half resolution, no interpolation artifacts.
fn debayer(p: &[f32], w: usize, pat: &[u8], ow: usize, oh: usize, step: usize) -> Vec<Vec<f32>> {
    let ch: Vec<usize> = pat
        .iter()
        .map(|&c| match c.to_ascii_uppercase() {
            b'R' => 0,
            b'B' => 2,
            _ => 1,
        })
        .collect();
    (0..3)
        .map(|k| {
            (0..ow * oh)
                .into_par_iter()
                .map(|i| {
                    let (x, y) = ((i % ow) * step, (i / ow) * step);
                    let (mut acc, mut n) = (0.0f32, 0.0f32);
                    for dy in 0..2 {
                        for dx in 0..2 {
                            if ch[dy * 2 + dx] == k {
                                acc += p[(2 * y + dy) * w + 2 * x + dx];
                                n += 1.0;
                            }
                        }
                    }
                    if n > 0.0 { acc / n } else { 0.0 }
                })
                .collect()
        })
        .collect()
}

fn process(b: &[u8]) -> Result<Loaded, String> {
    process_with(b, 0, &|| false)
}

/// `target` = 0 for full resolution, otherwise the approximate max thumbnail dimension.
fn process_with(b: &[u8], target: usize, cancel: &(dyn Fn() -> bool + Sync)) -> Result<Loaded, String> {
    let (cards, start) = parse_header(b)?;
    let get = |k: &str| cards.iter().find(|c| c.key == k).map(|c| c.value.as_str());
    let num = |k: &str| get(k).and_then(|v| v.parse::<f64>().ok());

    let bitpix = num("BITPIX").ok_or("missing BITPIX")? as i32;
    let naxis = num("NAXIS").ok_or("missing NAXIS")? as usize;
    if naxis < 2 {
        return Err("no 2D image data".into());
    }
    let w = num("NAXIS1").ok_or("missing NAXIS1")? as usize;
    let h = num("NAXIS2").ok_or("missing NAXIS2")? as usize;
    let c = if naxis >= 3 { num("NAXIS3").unwrap_or(1.0) as usize } else { 1 };
    let bs = num("BSCALE").unwrap_or(1.0) as f32;
    let bz = num("BZERO").unwrap_or(0.0) as f32;
    let bps = (bitpix.unsigned_abs() / 8) as usize;
    let n = w * h * c.max(1);
    let raw = b.get(start..start + n * bps).ok_or("truncated data")?;

    if cancel() {
        return Err("cancelled".into());
    }
    let data: Vec<f32> = match bitpix {
        8 => raw.par_iter().map(|&v| v as f32 * bs + bz).collect(),
        16 => raw
            .par_chunks_exact(2)
            .map(|c| i16::from_be_bytes([c[0], c[1]]) as f32 * bs + bz)
            .collect(),
        32 => raw
            .par_chunks_exact(4)
            .map(|c| i32::from_be_bytes([c[0], c[1], c[2], c[3]]) as f32 * bs + bz)
            .collect(),
        -32 => raw
            .par_chunks_exact(4)
            .map(|c| f32::from_be_bytes([c[0], c[1], c[2], c[3]]) * bs + bz)
            .collect(),
        -64 => raw
            .par_chunks_exact(8)
            .map(|c| {
                f64::from_be_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) as f32 * bs + bz
            })
            .collect(),
        _ => return Err(format!("unsupported BITPIX {bitpix}")),
    };

    let scale = match bitpix {
        8 => 255.0,
        16 => 65535.0,
        _ => {
            let m = data.par_iter().cloned().reduce(|| f32::MIN, f32::max);
            if m <= 1.0 { 1.0 } else { m }
        }
    };

    if cancel() {
        return Err("cancelled".into());
    }
    let bayer = get("BAYERPAT").map(|s| s.trim().to_string()).filter(|p| p.len() == 4);
    let (bw, bh) = if bayer.is_some() { (w / 2, h / 2) } else { (w, h) };
    let step = if target == 0 { 1 } else { (bw.max(bh) / target).max(1) };
    let (pw, ph) = (bw / step, bh / step);
    let sample = |k: usize| -> Vec<f32> {
        let plane = &data[k * w * h..(k + 1) * w * h];
        (0..pw * ph)
            .into_par_iter()
            .map(|i| plane[(i / pw * step) * w + (i % pw) * step])
            .collect()
    };
    let (planes, mode): (Vec<Vec<f32>>, String) = if c >= 3 {
        ((0..3).map(sample).collect(), "RGB".to_string())
    } else if let Some(pat) = &bayer {
        (
            debayer(&data[..w * h], w, pat.as_bytes(), pw, ph, step),
            format!("Bayer {pat} (2x2 binned)"),
        )
    } else {
        (vec![sample(0)], "mono".to_string())
    };

    let params: Vec<Stretch> = planes.par_iter().map(|p| Stretch::new(p, scale)).collect();
    let flip = get("ROWORDER").map(|s| !s.contains("TOP")).unwrap_or(true);

    if cancel() {
        return Err("cancelled".into());
    }
    let mut pixels = vec![Color32::BLACK; pw * ph];
    pixels.par_chunks_mut(pw).enumerate().for_each(|(oy, row)| {
        let sy = if flip { ph - 1 - oy } else { oy };
        for (x, px) in row.iter_mut().enumerate() {
            let i = sy * pw + x;
            let g = |k: usize| {
                let kk = if planes.len() == 1 { 0 } else { k };
                (params[kk].apply(planes[kk][i] / scale) * 255.0 + 0.5) as u8
            };
            *px = Color32::from_rgb(g(0), g(1), g(2));
        }
    });

    Ok(Loaded {
        cards,
        image: egui::ColorImage { size: [pw, ph], pixels },
        info: format!("{w}x{h}  BITPIX {bitpix}  {mode}"),
    })
}

// ───────────────────────── UI ─────────────────────────

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

// ───────────── folder tree helpers ─────────────

#[cfg(windows)]
fn list_drives() -> Vec<PathBuf> {
    // bitmask of available drive letters; cheap, never touches the drives themselves
    let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1u32 << i) != 0)
        .map(|i| PathBuf::from(format!("{}:\\", (b'A' + i) as char)))
        .collect()
}

#[cfg(not(windows))]
fn list_drives() -> Vec<PathBuf> {
    vec![PathBuf::from("/")]
}

#[cfg(windows)]
fn is_hidden(e: &std::fs::DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;
    // FILE_ATTRIBUTE_HIDDEN (0x2) | FILE_ATTRIBUTE_SYSTEM (0x4)
    e.metadata().map(|m| m.file_attributes() & 0x6 != 0).unwrap_or(false)
}

#[cfg(not(windows))]
fn is_hidden(e: &std::fs::DirEntry) -> bool {
    e.file_name().to_string_lossy().starts_with('.')
}

/// Move files into `<dir>/rejects`, creating it if needed. Name clashes get a _1, _2… suffix.
fn move_to_rejects(dir: Option<&Path>, paths: &[PathBuf]) -> Result<(), String> {
    let dir = dir.ok_or("no folder is open")?;
    let rej = dir.join("rejects");
    std::fs::create_dir_all(&rej).map_err(|e| format!("cannot create {}: {e}", rej.display()))?;
    move_files(&rej, paths)
}

fn is_rejects_dir(p: &Path) -> bool {
    p.file_name()
        .map(|n| n.to_string_lossy().eq_ignore_ascii_case("rejects"))
        .unwrap_or(false)
}

/// Files a context-menu action applies to: all highlighted rows if the clicked
/// row is part of a multi-selection, otherwise just the clicked file.
fn menu_targets(files: &[PathBuf], highlight: &HashSet<usize>, i: usize) -> Vec<PathBuf> {
    if highlight.contains(&i) && highlight.len() > 1 {
        let mut idx: Vec<usize> = highlight.iter().copied().filter(|&k| k < files.len()).collect();
        idx.sort();
        idx.into_iter().map(|k| files[k].clone()).collect()
    } else {
        vec![files[i].clone()]
    }
}

/// Move files into `dest_dir`; name clashes get a _1, _2… suffix.
fn move_files(dest_dir: &Path, paths: &[PathBuf]) -> Result<(), String> {
    let mut errs = Vec::new();
    for p in paths {
        let name = p.file_name().unwrap_or_default();
        let mut dest = dest_dir.join(name);
        let mut n = 1;
        while dest.exists() {
            let stem = p.file_stem().unwrap_or_default().to_string_lossy();
            let alt = match p.extension() {
                Some(ext) => format!("{stem}_{n}.{}", ext.to_string_lossy()),
                None => format!("{stem}_{n}"),
            };
            dest = dest_dir.join(alt);
            n += 1;
        }
        if std::fs::rename(p, &dest).is_err() {
            // rename can fail across volumes/links: fall back to copy + delete
            if let Err(e) = std::fs::copy(p, &dest).and_then(|_| std::fs::remove_file(p)) {
                errs.push(format!("{}: {e}", p.display()));
            }
        }
    }
    if errs.is_empty() { Ok(()) } else { Err(errs.join("\n")) }
}

/// All .fit / .fits files directly inside `dir`, sorted by path.
fn scan_dir(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case("fit") || e.eq_ignore_ascii_case("fits"))
                        .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

/// A file next to the executable (falls back to the working directory).
fn exe_dir_file(name: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| PathBuf::from(name))
}

/// favorites.txt lives next to the executable (one folder path per line).
fn favorites_path() -> PathBuf {
    exe_dir_file("favorites.txt")
}

fn load_favorites() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(favorites_path()) {
        for line in text.lines() {
            let line = line.trim();
            if !line.is_empty() && !v.iter().any(|p| norm(p) == norm(Path::new(line))) {
                v.push(PathBuf::from(line));
            }
        }
    }
    v
}

fn list_subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter(|e| !is_hidden(e))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    v
}

/// Case-insensitive, separator-normalised path string for comparisons.
fn norm(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

fn is_ancestor(a: &str, b: &str) -> bool {
    b.len() > a.len() && b.starts_with(a) && b.as_bytes()[a.len()] == b'\\'
}

const PANEL_BG: Color32 = Color32::from_gray(40);   // dark gray side-panel background
const PANEL_TEXT: Color32 = Color32::from_gray(210); // light gray side-panel text

/// Frame for the left/right side panels.
fn panel_frame(ctx: &egui::Context) -> egui::Frame {
    egui::Frame::side_top_panel(&ctx.style()).fill(PANEL_BG)
}

/// Dark look for everything inside a side panel (independent of the system theme).
fn style_dark_panel(ui: &mut egui::Ui) {
    let v = ui.visuals_mut();
    *v = egui::Visuals::dark();
    v.panel_fill = PANEL_BG;
    v.widgets.noninteractive.fg_stroke.color = PANEL_TEXT; // labels
    v.widgets.inactive.fg_stroke.color = PANEL_TEXT; // list rows, buttons
}

const STATUS_BAR_HEIGHT: f32 = 27.0;

/// Bottom bar: loading spinner and error text. Fixed height, so it doesn't jump as they come and go.
fn status_bar(ctx: &egui::Context, loading: bool, status: &str) -> egui::Rect {
    egui::TopBottomPanel::bottom("status_bar")
        .resizable(false)
        .exact_height(STATUS_BAR_HEIGHT)
        .frame(panel_frame(ctx))
        .show(ctx, |ui| {
            style_dark_panel(ui);
            ui.horizontal_centered(|ui| {
                if loading {
                    ui.add(egui::Spinner::new().size(18.0));
                }
                if !status.is_empty() {
                    let text = egui::RichText::new(status).color(Color32::from_rgb(255, 110, 110));
                    ui.add(egui::Label::new(text).truncate());
                }
            });
        })
        .response
        .rect
}

#[cfg(test)]
mod status_bar_tests {
    use super::*;

    #[test]
    fn height_is_constant() {
        let ctx = egui::Context::default();
        let long = "Error: something went wrong ".repeat(50);
        for (loading, status) in [(false, ""), (true, ""), (false, "Error"), (true, long.as_str()), (false, "")] {
            for _ in 0..2 {
                let mut h = 0.0;
                let _ = ctx.run(egui::RawInput::default(), |ctx| h = status_bar(ctx, loading, status).height());
                assert_eq!(h, STATUS_BAR_HEIGHT, "loading={loading} status={status:.10}");
            }
        }
    }
}

/// Small circular-arrow "refresh" icon button, drawn with the painter (no font glyph needed).
fn refresh_icon(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
    use std::f32::consts::PI;
    let sense = if enabled { egui::Sense::click() } else { egui::Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), sense);
    let painter = ui.painter();
    if enabled && resp.hovered() {
        painter.rect_filled(rect, 3.0, Color32::from_black_alpha(45));
    }
    let color = if enabled { Color32::BLACK } else { Color32::from_gray(110) };
    let c = rect.center();
    let r = 5.5;
    // clockwise arc with a gap at the top, arrow head at its end
    let (start, sweep) = (-0.4 * PI, 1.6 * PI);
    let pts: Vec<egui::Pos2> = (0..=24)
        .map(|i| {
            let a = start + sweep * i as f32 / 24.0;
            c + egui::vec2(a.cos(), a.sin()) * r
        })
        .collect();
    painter.add(egui::Shape::line(pts, egui::Stroke::new(1.6_f32, color)));
    let a = start + sweep;
    let end = c + egui::vec2(a.cos(), a.sin()) * r;
    let tangent = egui::vec2(-a.sin(), a.cos());
    let radial = egui::vec2(a.cos(), a.sin());
    painter.add(egui::Shape::convex_polygon(
        vec![end + tangent * 4.5, end + radial * 3.5, end - radial * 3.5],
        color,
        egui::Stroke::NONE,
    ));
    resp.on_hover_text("Refresh")
}

/// Panel title: full-width light-blue bar with black bold text; `add_right` adds
/// extra widgets (e.g. a Refresh button) after the label.
fn panel_header(ui: &mut egui::Ui, text: &str, add_right: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none()
        .fill(Color32::from_rgb(190, 190, 190))
        .inner_margin(egui::Margin::symmetric(6.0, 2.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(text).strong().color(Color32::BLACK));
                add_right(ui);
            });
        });
}

/// Make scroll bars always visible with an opaque blue handle.
/// egui paints the handle with the widget `bg_fill` colours, so those are changed on this `ui`;
/// the originals are returned so the scroll area's content can restore them.
fn blue_scrollbar(ui: &mut egui::Ui) -> [Color32; 3] {
    // solid bars: constant width (no thin/expand-on-hover behaviour), always opaque
    let mut sc = egui::style::ScrollStyle::solid();
    sc.bar_width = 12.0;
    sc.bar_inner_margin = 2.0;
    sc.bar_outer_margin = 0.0;
    sc.handle_min_length = 24.0;
    sc.foreground_color = false;
    sc.dormant_background_opacity = 1.0;
    sc.active_background_opacity = 1.0;
    sc.interact_background_opacity = 1.0;
    sc.dormant_handle_opacity = 1.0;
    sc.active_handle_opacity = 1.0;
    sc.interact_handle_opacity = 1.0;
    ui.spacing_mut().scroll = sc;
    // scroll bar track colour: same near-black in every panel, whatever the system theme
    ui.visuals_mut().extreme_bg_color = Color32::from_gray(10);
    let w = &mut ui.visuals_mut().widgets;
    let orig = [w.inactive.bg_fill, w.hovered.bg_fill, w.active.bg_fill];
    w.inactive.bg_fill = Color32::from_rgb(45, 125, 235);
    w.hovered.bg_fill = Color32::from_rgb(80, 155, 255);
    w.active.bg_fill = Color32::from_rgb(110, 175, 255);
    orig
}

fn restore_widget_bg(ui: &mut egui::Ui, o: &[Color32; 3]) {
    let w = &mut ui.visuals_mut().widgets;
    w.inactive.bg_fill = o[0];
    w.hovered.bg_fill = o[1];
    w.active.bg_fill = o[2];
}

/// Zoom Preview levels (percent zoomed in).
const ZOOM_LEVELS: [u32; 5] = [200, 400, 800, 1600, 3200];

const THUMB: usize = 600; // max thumbnail dimension in pixels (matches slider max)

type Msg = (u64, Result<Loaded, String>);
type ThumbMsg = (u64, PathBuf, Option<egui::ColorImage>);

struct App {
    pending_dir: Option<PathBuf>,
    dir: Option<PathBuf>,
    files: Vec<PathBuf>,
    sel: Option<usize>,
    selected: HashSet<PathBuf>, // files checked for recycling
    highlight: HashSet<usize>,  // rows highlighted in the list
    anchor: usize,              // anchor row for shift-click ranges
    tex: Option<egui::TextureHandle>,
    cards: Vec<Card>,
    status: String,
    generation: u64,
    loading: bool,
    scroll_to_sel: bool,
    zoom: f32,        // 1.0 = fit to window
    offset: egui::Vec2, // pan offset in screen pixels
    scale_pct: f32,   // actual on-screen scale, for display
    drives: Vec<PathBuf>,
    favorites: Vec<PathBuf>,
    restore_req: Option<Vec<PathBuf>>, // files to move from a rejects folder back to its parent
    recycle_folder_req: Option<PathBuf>, // folder chosen via tree context menu "Move to Recycle Bin"
    children: HashMap<PathBuf, Vec<PathBuf>>, // cached sub-folders of expanded tree nodes
    reveal: Option<PathBuf>,                  // expand tree down to this folder (and scroll to it)
    open_node: Option<String>,                // force this tree node open (normalised path)
    preview_zoom: u32,          // zoom-in percent for the Zoom Preview panel
    preview_focus: egui::Vec2,  // focus point in image UV (0..1)
    thumb_mode: bool,
    thumb_size: f32, // thumbnail cell width in points (slider)
    cols: usize,
    thumb_page_rows: usize, // visible thumbnail rows (for PageUp/PageDown)
    list_page_rows: usize,  // visible file-list rows
    list_off: f32,          // current scroll offset of the file list
    thumbs: HashMap<PathBuf, egui::TextureHandle>,
    thumb_failed: HashSet<PathBuf>,
    thumb_gen: Arc<AtomicU64>,
    thumbs_started: bool,
    thumb_worker: Option<std::thread::JoinHandle<()>>,
    scroll_thumb: bool,
    thumb_off: f32,
    thumb_tx: Sender<ThumbMsg>,
    thumb_rx: Receiver<ThumbMsg>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

impl App {
    fn new(initial: Option<PathBuf>, preview_zoom: u32) -> Self {
        let (tx, rx) = channel();
        let (thumb_tx, thumb_rx) = channel();
        App {
            pending_dir: initial,
            dir: None,
            files: vec![],
            sel: None,
            selected: HashSet::new(),
            highlight: HashSet::new(),
            anchor: 0,
            tex: None,
            cards: vec![],
            status: String::new(),
            generation: 0,
            loading: false,
            scroll_to_sel: false,
            zoom: 1.0,
            offset: egui::Vec2::ZERO,
            scale_pct: 100.0,
            drives: list_drives(),
            favorites: load_favorites(),
            restore_req: None,
            recycle_folder_req: None,
            children: HashMap::new(),
            reveal: None,
            open_node: None,
            preview_zoom,
            preview_focus: egui::vec2(0.5, 0.5),
            thumb_mode: false,
            thumb_size: 300.0,
            cols: 1,
            thumb_page_rows: 1,
            list_page_rows: 10,
            list_off: 0.0,
            thumbs: HashMap::new(),
            thumb_failed: HashSet::new(),
            thumb_gen: Arc::new(AtomicU64::new(0)),
            thumbs_started: false,
            thumb_worker: None,
            scroll_thumb: false,
            thumb_off: 0.0,
            thumb_tx,
            thumb_rx,
            tx,
            rx,
        }
    }

    fn reset_view(&mut self) {
        self.zoom = 1.0;
        self.offset = egui::Vec2::ZERO;
    }

    fn set_dir(&mut self, dir: PathBuf, ctx: &egui::Context) {
        let files = scan_dir(&dir);
        self.reveal = Some(dir.clone());
        self.dir = Some(dir);
        self.files = files;
        self.sel = None;
        self.selected.clear();
        self.highlight.clear();
        self.preview_focus = egui::vec2(0.5, 0.5);
        self.thumb_gen.fetch_add(1, Ordering::SeqCst); // cancels running thumbnail worker
        self.thumbs.clear();
        self.thumb_failed.clear();
        self.thumbs_started = false;
        self.tex = None;
        self.cards.clear();
        self.reset_view();
        self.status.clear();
        if !self.files.is_empty() {
            self.select_only(0, ctx);
        }
    }

    fn select(&mut self, i: usize, ctx: &egui::Context) {
        self.sel = Some(i);
        self.scroll_to_sel = true; // keep the selected file in view (list)
        self.scroll_thumb = true; // ... and in the thumbnail grid
        ctx.request_repaint();
        self.generation += 1;
        self.loading = true;
        let (gen, path, tx, ctx) = (self.generation, self.files[i].clone(), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|b| process(&b));
            let _ = tx.send((gen, r));
            ctx.request_repaint();
        });
    }

    /// Highlight only row i and view it.
    fn select_only(&mut self, i: usize, ctx: &egui::Context) {
        self.highlight.clear();
        self.highlight.insert(i);
        self.anchor = i;
        self.select(i, ctx);
    }

    /// Shift-select: highlight the range anchor..=i and view i.
    fn extend_to(&mut self, i: usize, ctx: &egui::Context) {
        let (a, b) = (self.anchor.min(i), self.anchor.max(i));
        self.highlight = (a..=b).collect();
        self.select(i, ctx);
    }

    /// Space: check every highlighted file (or uncheck them all if they are all checked).
    fn toggle_highlighted(&mut self) {
        let mut idx: Vec<usize> = self.highlight.iter().copied().filter(|&i| i < self.files.len()).collect();
        if idx.is_empty() {
            if let Some(s) = self.sel {
                idx.push(s);
            }
        }
        let all = idx.iter().all(|&i| self.selected.contains(&self.files[i]));
        for i in idx {
            let p = self.files[i].clone();
            if all {
                self.selected.remove(&p);
            } else {
                self.selected.insert(p);
            }
        }
    }

    /// Decode thumbnails for all files on a background thread (own rayon pool).
    /// A previous worker is cancelled via the generation counter and finished off
    /// before the new one starts, so old and new folders never load at the same time.
    fn start_thumbs(&mut self, ctx: &egui::Context) {
        if self.thumbs_started {
            return;
        }
        self.thumbs_started = true;
        let gen = self.thumb_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let cur = self.thumb_gen.clone();
        let files: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|p| !self.thumbs.contains_key(*p))
            .cloned()
            .collect();
        let tx = self.thumb_tx.clone();
        let ctx = ctx.clone();
        let prev = self.thumb_worker.take();
        self.thumb_worker = Some(std::thread::spawn(move || {
            if let Some(h) = prev {
                let _ = h.join(); // wait for the cancelled worker to stop
            }
            if cur.load(Ordering::Relaxed) != gen {
                return;
            }
            let threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .saturating_sub(1)
                .max(1);
            let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(threads).build() else {
                return;
            };
            pool.install(|| {
                files.par_iter().for_each_with(tx, |tx, p| {
                    let cancelled = || cur.load(Ordering::Relaxed) != gen;
                    if cancelled() {
                        return;
                    }
                    let Ok(bytes) = std::fs::read(p) else {
                        let _ = tx.send((gen, p.clone(), None));
                        return;
                    };
                    match process_with(&bytes, THUMB, &cancelled) {
                        Ok(l) => {
                            let _ = tx.send((gen, p.clone(), Some(l.image)));
                            ctx.request_repaint();
                        }
                        Err(e) if e == "cancelled" => {}
                        Err(_) => {
                            let _ = tx.send((gen, p.clone(), None));
                            ctx.request_repaint();
                        }
                    }
                });
            });
        }));
    }

    fn thumb_grid(
        &mut self,
        ui: &mut egui::Ui,
        clicked: &mut Option<(usize, egui::Modifiers)>,
        toggled: &mut Option<usize>,
        open_full: &mut bool,
    ) {
        use egui::{pos2, vec2, Align2, FontId, Rect, Sense, Stroke};

        let cell_target = self.thumb_size;
        let cell_h = (cell_target * 0.85).round();
        let rect = ui.available_rect_before_wrap();
        ui.painter().rect_filled(rect, 0.0, Color32::from_gray(20));
        let avail_w = rect.width() - 14.0; // leave room for the scrollbar
        let cols = ((avail_w / cell_target).floor() as usize).max(1);
        self.cols = cols;
        self.thumb_page_rows = ((rect.height() / cell_h).floor() as usize).max(1);
        let n = self.files.len();
        let rows = (n + cols - 1) / cols;
        let cell_w = (avail_w / cols as f32).floor();

        let mut sa = egui::ScrollArea::vertical().auto_shrink([false; 2]);
        if self.scroll_thumb {
            if let Some(s) = self.sel {
                let top = (s / cols) as f32 * cell_h;
                let bottom = top + cell_h;
                if top < self.thumb_off {
                    sa = sa.vertical_scroll_offset(top);
                } else if bottom > self.thumb_off + rect.height() {
                    sa = sa.vertical_scroll_offset(bottom - rect.height());
                }
            }
            self.scroll_thumb = false;
        }

        ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
        let in_rejects = self.dir.as_deref().map(is_rejects_dir).unwrap_or(false);
        let mut restore_req: Option<Vec<PathBuf>> = None;
        let orig = blue_scrollbar(ui);
        let out = sa.show_rows(ui, cell_h, rows, |ui, range| {
            restore_widget_bg(ui, &orig);
            for r in range {
                let (row_rect, _) = ui.allocate_exact_size(vec2(avail_w, cell_h), Sense::hover());
                for col in 0..cols {
                    let i = r * cols + col;
                    if i >= n {
                        break;
                    }
                    let path = &self.files[i];
                    let cell = Rect::from_min_size(row_rect.min + vec2(col as f32 * cell_w, 0.0), vec2(cell_w, cell_h))
                        .shrink(3.0);
                    let resp = ui.interact(cell, ui.id().with(("thumb", i)), Sense::click());
                    let cb = Rect::from_min_size(cell.min + vec2(6.0, 6.0), vec2(20.0, 20.0));
                    let cresp = ui.interact(cb, ui.id().with(("chk", i)), Sense::click());

                    let hl = self.highlight.contains(&i) || (self.highlight.is_empty() && self.sel == Some(i));
                    let checked = self.selected.contains(path);
                    let vis = ui.visuals();
                    let painter = ui.painter_at(cell);
                    let bg = if hl {
                        vis.selection.bg_fill
                    } else if resp.hovered() {
                        Color32::from_gray(58)
                    } else {
                        Color32::from_gray(34)
                    };
                    painter.rect_filled(cell, 4.0, bg);
                    if self.sel == Some(i) {
                        painter.rect_stroke(cell, 4.0, Stroke::new(2.0_f32, vis.selection.stroke.color));
                    }

                    // thumbnail
                    let area = Rect::from_min_max(cell.min + vec2(4.0, 4.0), cell.max - vec2(4.0, 22.0));
                    if let Some(t) = self.thumbs.get(path) {
                        let sz = t.size_vec2();
                        let sc = (area.width() / sz.x).min(area.height() / sz.y);
                        painter.image(
                            t.id(),
                            Rect::from_center_size(area.center(), sz * sc),
                            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        let txt = if self.thumb_failed.contains(path) { "!" } else { "…" };
                        painter.text(area.center(), Align2::CENTER_CENTER, txt, FontId::proportional(22.0), Color32::GRAY);
                    }

                    // check box
                    painter.rect_filled(
                        cb,
                        3.0,
                        if checked { Color32::from_rgb(46, 160, 67) } else { Color32::from_black_alpha(150) },
                    );
                    painter.rect_stroke(cb, 3.0, Stroke::new(1.5_f32, Color32::WHITE));
                    if checked {
                        painter.add(egui::Shape::line(
                            vec![cb.min + vec2(4.0, 10.0), cb.min + vec2(8.0, 15.0), cb.min + vec2(16.0, 5.0)],
                            Stroke::new(2.0_f32, Color32::WHITE),
                        ));
                    }

                    // file name (single line, ellipsised)
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let color = vis.text_color();
                    let mut job = egui::text::LayoutJob::simple(
                        name.clone(),
                        FontId::proportional(12.0),
                        color,
                        cell.width() - 8.0,
                    );
                    job.wrap.max_rows = 1;
                    job.wrap.break_anywhere = true;
                    let galley = ui.fonts(|f| f.layout_job(job));
                    painter.galley(pos2(cell.min.x + 4.0, cell.max.y - 19.0), galley, color);

                    if cresp.clicked() {
                        *toggled = Some(i);
                    } else if resp.clicked() {
                        *clicked = Some((i, ui.input(|inp| inp.modifiers)));
                    }
                    if resp.double_clicked() {
                        *open_full = true;
                    }
                    if in_rejects {
                        resp.context_menu(|ui| {
                            let targets = menu_targets(&self.files, &self.highlight, i);
                            let label = if targets.len() > 1 {
                                format!("Move {} files to parent folder", targets.len())
                            } else {
                                "Move to parent folder".to_string()
                            };
                            if ui.button(label).clicked() {
                                restore_req = Some(targets);
                                ui.close_menu();
                            }
                        });
                    }
                    resp.on_hover_text(name);
                }
            }
        });
        self.thumb_off = out.state.offset.y;
        if restore_req.is_some() {
            self.restore_req = restore_req;
        }
    }

    /// Re-scan the current folder, keeping selection, checks and thumbnails where possible.
    fn refresh_files(&mut self, ctx: &egui::Context) {
        let Some(dir) = self.dir.clone() else { return };
        let cur = self.sel.and_then(|i| self.files.get(i).cloned());
        let old_sel = self.sel.unwrap_or(0);
        let hl: Vec<PathBuf> = self.highlight.iter().filter_map(|&i| self.files.get(i).cloned()).collect();

        self.files = scan_dir(&dir);
        let present: HashSet<PathBuf> = self.files.iter().cloned().collect();
        self.selected.retain(|p| present.contains(p));
        self.thumbs.retain(|p, _| present.contains(p));
        self.thumb_failed.retain(|p| present.contains(p));
        self.thumbs_started = false; // lets the worker pick up any new files
        self.highlight = hl
            .iter()
            .filter_map(|p| self.files.iter().position(|f| f == p))
            .collect();

        match cur.as_ref().and_then(|c| self.files.iter().position(|f| f == c)) {
            Some(i) => {
                self.sel = Some(i);
                self.anchor = i;
                if self.highlight.is_empty() {
                    self.highlight.insert(i);
                }
            }
            None if !self.files.is_empty() => {
                let i = old_sel.min(self.files.len() - 1);
                self.select_only(i, ctx);
            }
            None => {
                self.highlight.clear();
                self.sel = None;
                self.tex = None;
                self.cards.clear();
                self.status.clear();
            }
        }
    }

    fn save_favorites(&mut self) {
        let text = self
            .favorites
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        if let Err(e) = std::fs::write(favorites_path(), text) {
            self.status = format!("Could not save favorites.txt: {e}");
        }
    }

    fn add_favorite(&mut self, p: PathBuf) {
        if !self.favorites.iter().any(|f| norm(f) == norm(&p)) {
            self.favorites.push(p);
            self.save_favorites();
        }
    }

    fn remove_favorite(&mut self, p: &Path) {
        let np = norm(p);
        self.favorites.retain(|f| norm(f) != np);
        self.save_favorites();
    }

    /// Move files out of the current "rejects" folder into its parent folder.
    fn restore_files(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let Some(parent) = self.dir.as_deref().and_then(|d| d.parent()).map(|p| p.to_path_buf()) else {
            return;
        };
        if let Err(e) = move_files(&parent, &paths) {
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Move failed")
                .set_description(format!("Some files could not be moved:\n{e}"))
                .show();
        }
        self.refresh_files(ctx); // moved files drop out of the list
    }

    /// Move a whole folder (the "rejects" folder) to the Windows Recycle Bin, after asking.
    fn recycle_folder(&mut self, dir: PathBuf, ctx: &egui::Context) {
        let yes = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Move to Recycle Bin")
            .set_description(format!(
                "Move the folder \"{}\" and everything in it to the Recycle Bin?",
                dir.display()
            ))
            .set_buttons(rfd::MessageButtons::YesNo)
            .show()
            == rfd::MessageDialogResult::Yes;
        if !yes {
            return;
        }
        if let Err(e) = trash::delete(&dir) {
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Move to Recycle Bin failed")
                .set_description(format!("{e}"))
                .show();
            return;
        }
        let nr = norm(&dir);
        let inside = |p: &Path| {
            let n = norm(p);
            n == nr || is_ancestor(&nr, &n)
        };
        // forget cached listings of the folder and of its parent
        self.children.retain(|k, _| !inside(k.as_path()));
        if let Some(parent) = dir.parent() {
            self.children.remove(parent);
        }
        let before = self.favorites.len();
        self.favorites.retain(|f| !inside(f.as_path()));
        if self.favorites.len() != before {
            self.save_favorites();
        }
        // if we were looking at the deleted folder, go up to its parent
        if self.dir.as_deref().map(inside).unwrap_or(false) {
            if let Some(parent) = dir.parent() {
                self.set_dir(parent.to_path_buf(), ctx);
            }
        }
    }

    fn refresh_drives(&mut self) {
        self.drives = list_drives();
        self.children.clear();
    }

    /// One (lazily expanded) folder in the tree.
    fn tree_node(
        &mut self,
        ui: &mut egui::Ui,
        path: &Path,
        label: &str,
        picked: &mut Option<PathBuf>,
        fav_req: &mut Option<(PathBuf, bool)>, // (folder, add?)
    ) {
        let id = ui.make_persistent_id(("tree", path));
        let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false);
        let np = norm(path);
        if let Some(t) = &self.reveal {
            if is_ancestor(&np, &norm(t)) {
                state.set_open(true);
            }
        }
        if self.open_node.as_deref() == Some(np.as_str()) {
            state.set_open(true);
        }
        let is_cur = self.dir.as_ref().map(|d| norm(d) == np).unwrap_or(false);
        let scroll_here = is_cur && self.reveal.is_some();
        let is_fav = self.favorites.iter().any(|f| norm(f) == np);
        let is_rejects = path
            .file_name()
            .map(|n| n.to_string_lossy().eq_ignore_ascii_case("rejects"))
            .unwrap_or(false);

        state
            .show_header(ui, |ui| {
                let r = ui.selectable_label(is_cur, label);
                if r.clicked() {
                    *picked = Some(path.to_path_buf());
                }
                if scroll_here {
                    r.scroll_to_me(Some(egui::Align::Center));
                }
                r.context_menu(|ui| {
                    if is_fav {
                        if ui.button("Remove from favorites").clicked() {
                            *fav_req = Some((path.to_path_buf(), false));
                            ui.close_menu();
                        }
                    } else if ui.button("Add to favorites").clicked() {
                        *fav_req = Some((path.to_path_buf(), true));
                        ui.close_menu();
                    }
                    // a folder named "rejects" can be thrown away from here
                    if is_rejects {
                        ui.separator();
                        if ui.button("Move to Recycle Bin").clicked() {
                            self.recycle_folder_req = Some(path.to_path_buf());
                            ui.close_menu();
                        }
                    }
                });
            })
            .body(|ui| {
                let kids = self
                    .children
                    .entry(path.to_path_buf())
                    .or_insert_with(|| list_subdirs(path))
                    .clone();
                for k in kids {
                    let name = k.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    self.tree_node(ui, &k, &name, picked, fav_req);
                }
            });
    }

    fn toggle(&mut self, i: usize) {
        let p = self.files[i].clone();
        if !self.selected.remove(&p) {
            self.selected.insert(p);
        }
    }

    fn recycle_selected(&mut self, ctx: &egui::Context) {
        let paths: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|p| self.selected.contains(*p))
            .cloned()
            .collect();
        if paths.is_empty() {
            return;
        }
        let yes = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Move to rejects")
            .set_description(format!("Move {} selected file(s) to the \"rejects\" folder?", paths.len()))
            .set_buttons(rfd::MessageButtons::YesNo)
            .show()
            == rfd::MessageDialogResult::Yes;
        if !yes {
            return;
        }

        let result = move_to_rejects(self.dir.as_deref(), &paths);

        let cur = self.sel.map(|i| self.files[i].clone());
        let old = self.sel.unwrap_or(0);
        // keep whatever is still on disk (robust even if some deletes failed)
        self.files.retain(|p| p.exists());
        self.selected.retain(|p| p.exists());
        self.thumbs.retain(|p, _| p.exists());

        if let Err(e) = result {
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Move failed")
                .set_description(format!("Some files could not be moved:\n{e}"))
                .show();
        }

        let new_sel = cur
            .as_ref()
            .and_then(|c| self.files.iter().position(|p| p == c))
            .or(if self.files.is_empty() { None } else { Some(old.min(self.files.len() - 1)) });
        match new_sel {
            Some(i) if cur.as_ref() == Some(&self.files[i]) => {
                // current image still there
                self.sel = Some(i);
                self.highlight.clear();
                self.highlight.insert(i);
                self.anchor = i;
            }
            Some(i) => self.select_only(i, ctx),
            None => {
                self.highlight.clear();
                self.sel = None;
                self.tex = None;
                self.cards.clear();
                self.status.clear();
            }
        }
    }
}

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        // panel/divider sizes and window size are stored by eframe itself (egui memory);
        // this adds the last opened folder
        if let Some(d) = &self.dir {
            storage.set_string("last_dir", d.to_string_lossy().into_owned());
        }
        storage.set_string("preview_zoom", self.preview_zoom.to_string());
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(d) = self.pending_dir.take() {
            self.set_dir(d, ctx);
        }

        // results from the loader thread (ignore stale ones)
        while let Ok((gen, res)) = self.rx.try_recv() {
            if gen != self.generation {
                continue;
            }
            self.loading = false;
            match res {
                Ok(l) => {
                    // nearest-neighbour when magnified so zoomed-in pixels stay crisp
                    let opts = egui::TextureOptions {
                        magnification: egui::TextureFilter::Nearest,
                        minification: egui::TextureFilter::Linear,
                        ..Default::default()
                    };
                    self.tex = Some(ctx.load_texture("img", l.image, opts));
                    self.cards = l.cards;
                    self.status.clear(); // status only reports errors
                }
                Err(e) => {
                    self.tex = None;
                    self.cards.clear();
                    self.status = format!("Error: {e}");
                }
            }
        }

        // thumbnails arriving from the worker (upload a limited batch per frame)
        let mut got = 0;
        while let Ok((gen, p, img)) = self.thumb_rx.try_recv() {
            if gen != self.thumb_gen.load(Ordering::SeqCst) {
                continue;
            }
            match img {
                Some(ci) => {
                    let t = ctx.load_texture("thumb", ci, egui::TextureOptions::LINEAR);
                    self.thumbs.insert(p, t);
                }
                None => {
                    self.thumb_failed.insert(p);
                }
            }
            got += 1;
            if got >= 48 {
                ctx.request_repaint();
                break;
            }
        }
        if self.thumb_mode && !self.thumbs_started && !self.files.is_empty() {
            self.start_thumbs(ctx);
        }

        // keyboard: arrows = navigate, Space = toggle select, Delete = recycle selected
        let (down, up, left, right, space, del, enter) = ctx.input(|i| {
            (
                i.key_pressed(Key::ArrowDown),
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::ArrowRight),
                i.key_pressed(Key::Space),
                i.key_pressed(Key::Delete),
                i.key_pressed(Key::Enter),
            )
        });
        // 1 = full image view, 2 = thumbnail view
        let (key1, key2) = ctx.input(|i| {
            let plain = !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.command;
            (plain && i.key_pressed(Key::Num1), plain && i.key_pressed(Key::Num2))
        });
        if key1 && self.thumb_mode {
            self.thumb_mode = false;
        }
        if key2 && !self.thumb_mode {
            self.thumb_mode = true;
            self.scroll_thumb = true;
        }
        if enter && self.thumb_mode {
            self.thumb_mode = false;
        }
        let shift = ctx.input(|i| i.modifiers.shift);
        let (pgup, pgdn, home, end, ctrl) = ctx.input(|i| {
            (
                i.key_pressed(Key::PageUp),
                i.key_pressed(Key::PageDown),
                i.key_pressed(Key::Home),
                i.key_pressed(Key::End),
                i.modifiers.ctrl || i.modifiers.command,
            )
        });
        if let Some(s) = self.sel {
            // in the thumbnail grid Up/Down move by a row, Left/Right by one image
            let vs = if self.thumb_mode { self.cols.max(1) } else { 1 };
            let last = self.files.len() - 1;
            // PageUp/PageDown: one screenful (rows x columns in the grid, rows in the list)
            let page = if self.thumb_mode {
                self.thumb_page_rows * self.cols.max(1)
            } else {
                self.list_page_rows
            }
                .max(1);
            let target = if ctrl && home {
                Some(0)
            } else if ctrl && end {
                Some(last)
            } else if pgdn {
                Some((s + page).min(last))
            } else if pgup {
                Some(s.saturating_sub(page))
            } else if down && s + vs < self.files.len() {
                Some(s + vs)
            } else if up && s >= vs {
                Some(s - vs)
            } else if self.thumb_mode && right && s + 1 < self.files.len() {
                Some(s + 1)
            } else if self.thumb_mode && left && s > 0 {
                Some(s - 1)
            } else {
                None
            };
            if let Some(t) = target.filter(|&t| t != s) {
                if shift {
                    self.extend_to(t, ctx);
                } else {
                    self.select_only(t, ctx);
                }
                self.scroll_to_sel = true;
                self.scroll_thumb = true;
            }
            if space {
                self.toggle_highlighted();
            }
        }

        let mut open = false;
        let mut recycle = del && !self.selected.is_empty();
        let mut toggle_cur = false;
        let mut set_view: Option<bool> = None; // Some(true) = thumbnails, Some(false) = full image
        let mut open_full = false;

        // full window width, so it must be added before the side panels
        status_bar(ctx, self.loading, &self.status);

        let mut clicked = None;
        let mut toggled = None;
        egui::SidePanel::left("files")
            .resizable(true)
            .default_width(320.0)
            .frame(panel_frame(ctx))
            .show(ctx, |ui| {
                style_dark_panel(ui);
                // ── about (bottom of the left panel, below the Files list) ──
                egui::TopBottomPanel::bottom("about").resizable(false).show_inside(ui, |ui| {
                    panel_header(ui, "About Fitsy", |_| {});
                    ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
                    ui.label("Author: Kevin Umbach");
                    ui.hyperlink_to("https://github.com/kumbach/fitsy", "https://github.com/kumbach/fitsy");
                    ui.add_space(2.0);
                });

                // ── reject handling ──
                egui::TopBottomPanel::bottom("reject").resizable(false).show_inside(ui, |ui| {
                    panel_header(ui, "Reject Handling", |_| {});
                    ui.horizontal(|ui| {
                        let n = self.selected.len();
                        if ui.add_enabled(n > 0, egui::Button::new("Clear All Selections")).clicked() {
                            self.selected.clear();
                        }
                    });
                    // the reject button gets its own line
                    ui.horizontal(|ui| {
                        let n = self.selected.len();
                        if ui
                            .add_enabled(n > 0, egui::Button::new(format!("Move {n} to rejects…")))
                            .clicked()
                        {
                            recycle = true;
                        }
                    });
                    ui.add_space(2.0);
                });

                // ── favorites ──
                let mut fav_pick: Option<PathBuf> = None;
                let mut fav_remove: Option<PathBuf> = None;
                egui::TopBottomPanel::top("favorites")
                    .resizable(true)
                    .default_height(110.0)
                    .min_height(40.0)
                    .show_inside(ui, |ui| {
                        panel_header(ui, "Favorites", |_| {});
                        let orig = blue_scrollbar(ui);
                        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                            restore_widget_bg(ui, &orig);
                            if self.favorites.is_empty() {
                                ui.weak("Right-click a folder below to add it");
                            }
                            for f in self.favorites.clone() {
                                let name = f
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| f.display().to_string());
                                let is_cur = self.dir.as_ref().map(|d| norm(d) == norm(&f)).unwrap_or(false);
                                let r = ui.selectable_label(is_cur, name).on_hover_text(f.display().to_string());
                                if r.clicked() {
                                    fav_pick = Some(f.clone());
                                }
                                r.context_menu(|ui| {
                                    if ui.button("Remove from favorites").clicked() {
                                        fav_remove = Some(f.clone());
                                        ui.close_menu();
                                    }
                                });
                            }
                        });
                    });
                if let Some(d) = fav_remove {
                    self.remove_favorite(&d);
                }
                if let Some(d) = fav_pick {
                    self.set_dir(d, ctx); // tree expands to it (reveal) in the same frame
                }

                // ── folder tree (drives → folders) ──
                let mut picked: Option<PathBuf> = None;
                let mut fav_req: Option<(PathBuf, bool)> = None;
                egui::TopBottomPanel::top("tree")
                    .resizable(true)
                    .default_height(240.0)
                    .min_height(60.0)
                    .show_inside(ui, |ui| {
                        panel_header(ui, "Folders", |ui| {
                            if refresh_icon(ui, true).clicked() {
                                self.refresh_drives();
                            }
                            // right-justified: pick any other directory (same as File > Open folder…)
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .add(egui::Button::new("Other…").small())
                                    .on_hover_text("Open another directory…")
                                    .clicked()
                                {
                                    open = true;
                                }
                            });
                        });
                        let orig = blue_scrollbar(ui);
                        egui::ScrollArea::both().auto_shrink([false; 2]).show(ui, |ui| {
                            restore_widget_bg(ui, &orig);
                            for d in self.drives.clone() {
                                let label = {
                                    let t = d.to_string_lossy();
                                    let t = t.trim_end_matches(['\\', '/']);
                                    if t.is_empty() { "/".to_string() } else { t.to_string() }
                                };
                                self.tree_node(ui, &d, &label, &mut picked, &mut fav_req);
                            }
                        });
                    });
                self.reveal = None;
                self.open_node = None;
                if let Some(d) = self.recycle_folder_req.take() {
                    self.recycle_folder(d, ctx);
                }
                if let Some((d, add)) = fav_req {
                    if add {
                        self.add_favorite(d);
                    } else {
                        self.remove_favorite(&d);
                    }
                }
                if let Some(d) = picked {
                    self.open_node = Some(norm(&d)); // expand it on the next frame
                    self.set_dir(d, ctx);
                    self.reveal = None; // don't scroll the tree when the click came from it
                }

                // ── file list ──
                let mut refresh_files = false;
                let files_title = format!("Files ({})", self.files.len());
                panel_header(ui, &files_title, |ui| {
                    if refresh_icon(ui, self.dir.is_some()).clicked() {
                        refresh_files = true;
                    }
                    // compact copies of the Reject Handling select buttons
                    let cur_sel = self.sel.map(|i| self.selected.contains(&self.files[i])).unwrap_or(false);
                    let sel_label = if cur_sel { "Unselect" } else { "Select" };
                    if ui
                        .add_enabled(self.sel.is_some(), egui::Button::new(sel_label).small())
                        .on_hover_text("Check / uncheck the highlighted image(s) (Space)")
                        .clicked()
                    {
                        toggle_cur = true;
                    }
                    // full image <-> thumbnails toggle, right-justified (keys: 1 = full, 2 = thumbnails)
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // the label shows the CURRENT view; clicking switches to the other one
                        let (label, tip) = if self.thumb_mode {
                            ("Thumbnails", "Thumbnail view. Click to switch to the full image view (1)")
                        } else {
                            ("Full image", "Full image view. Click to switch to the thumbnail view (2)")
                        };
                        if ui.add(egui::Button::new(label).small()).on_hover_text(tip).clicked() {
                            set_view = Some(!self.thumb_mode);
                        }
                    });
                });
                if refresh_files {
                    self.refresh_files(ctx);
                }
                let row_h = ui.spacing().interact_size.y;
                let orig = blue_scrollbar(ui);
                let mut list_rows = 0usize;
                let in_rejects = self.dir.as_deref().map(is_rejects_dir).unwrap_or(false);
                let mut restore_req: Option<Vec<PathBuf>> = None;
                let mut sa = egui::ScrollArea::vertical().auto_shrink([false; 2]);
                if self.scroll_to_sel {
                    if let Some(sel) = self.sel {
                        let stride = row_h + ui.spacing().item_spacing.y;
                        let (top, view_h) = (sel as f32 * stride, ui.available_height());
                        let bottom = top + stride;
                        if top < self.list_off {
                            sa = sa.vertical_scroll_offset(top);
                        } else if bottom > self.list_off + view_h {
                            sa = sa.vertical_scroll_offset(bottom - view_h);
                        }
                    }
                }
                let out = sa.show_rows(
                    ui,
                    row_h,
                    self.files.len(),
                    |ui, range| {
                        restore_widget_bg(ui, &orig);
                        list_rows = range.len();
                        for i in range {
                            let name = self.files[i]
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            ui.horizontal(|ui| {
                                let mut chk = self.selected.contains(&self.files[i]);
                                if ui.checkbox(&mut chk, "").changed() {
                                    toggled = Some(i);
                                }
                                let hl = self.highlight.contains(&i) || (self.highlight.is_empty() && self.sel == Some(i));
                                let r = ui.selectable_label(hl, name);
                                if r.clicked() {
                                    clicked = Some((i, ui.input(|inp| inp.modifiers)));
                                }
                                if in_rejects {
                                    r.context_menu(|ui| {
                                        let targets = menu_targets(&self.files, &self.highlight, i);
                                        let label = if targets.len() > 1 {
                                            format!("Move {} files to parent folder", targets.len())
                                        } else {
                                            "Move to parent folder".to_string()
                                        };
                                        if ui.button(label).clicked() {
                                            restore_req = Some(targets);
                                            ui.close_menu();
                                        }
                                    });
                                }
                            });
                        }
                    },
                );
                self.list_off = out.state.offset.y;
                if restore_req.is_some() {
                    self.restore_req = restore_req;
                }
                self.scroll_to_sel = false;
                self.list_page_rows = list_rows.max(1);
            });

        egui::SidePanel::right("props")
            .resizable(true)
            .default_width(380.0)
            .frame(panel_frame(ctx))
            .show(ctx, |ui| {
                style_dark_panel(ui);
                // ── zoom preview ──
                egui::TopBottomPanel::top("zoom")
                    .resizable(true)
                    .default_height(300.0)
                    .min_height(120.0)
                    .show_inside(ui, |ui| {
                        panel_header(ui, "Zoom Preview", |_| {});
                        ui.horizontal(|ui| {
                            for v in ZOOM_LEVELS {
                                if ui.selectable_label(self.preview_zoom == v, format!("{v}%")).clicked() {
                                    self.preview_zoom = v;
                                }
                            }
                        });
                        let (rect, _) = ui.allocate_exact_size(ui.available_size(), egui::Sense::hover());
                        let painter = ui.painter_at(rect);
                        painter.rect_filled(rect, 0.0, Color32::from_gray(20));
                        if let Some(tex) = &self.tex {
                            let sz = tex.size_vec2();
                            // base = image fitted to the panel; zoom-in N% magnifies that by (1 + N/100)
                            let fit = (rect.width() / sz.x).min(rect.height() / sz.y);
                            let size = sz * fit * (1.0 + self.preview_zoom as f32 / 100.0);
                            let focus = |uv: f32, len: f32, view: f32| {
                                if len > view { (uv * len).clamp(view / 2.0, len - view / 2.0) } else { len / 2.0 }
                            };
                            let fx = focus(self.preview_focus.x, size.x, rect.width());
                            let fy = focus(self.preview_focus.y, size.y, rect.height());
                            let min = rect.center() - egui::vec2(fx, fy);
                            painter.image(
                                tex.id(),
                                egui::Rect::from_min_size(min, size),
                                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        }
                    });

                panel_header(ui, "METADATA", |ui| {
                    // right-justified: copy every header card to the clipboard
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!self.cards.is_empty(), egui::Button::new("Copy").small())
                            .on_hover_text("Copy all metadata to the clipboard")
                            .clicked()
                        {
                            let text: String = self
                                .cards
                                .iter()
                                .map(|c| format!("{} = {}\n", c.key, c.value))
                                .collect();
                            ui.ctx().copy_text(text);
                        }
                    });
                });
                let orig = blue_scrollbar(ui);
                egui::ScrollArea::both().auto_shrink([false; 2]).show(ui, |ui| {
                    restore_widget_bg(ui, &orig);
                    egui::Grid::new("hdr").striped(true).num_columns(2).show(ui, |ui| {
                        for c in &self.cards {
                            ui.label(egui::RichText::new(&c.key).monospace().strong());
                            let r = ui.label(&c.value);
                            if !c.comment.is_empty() {
                                r.on_hover_text(&c.comment);
                            }
                            ui.end_row();
                        }
                    });
                });
            });

        // thumbnail size slider: bar below the thumbnails (between the side panels)
        if self.thumb_mode {
            let total = self.files.len();
            let done = (self.thumbs.len() + self.thumb_failed.len()).min(total);
            egui::TopBottomPanel::bottom("thumb_size")
                .frame(panel_frame(ctx))
                .show(ctx, |ui| {
                    style_dark_panel(ui);
                    ui.horizontal(|ui| {
                        ui.label("Thumbnail size");
                        ui.spacing_mut().slider_width = 220.0;
                        ui.add(egui::Slider::new(&mut self.thumb_size, 200.0..=600.0).show_value(false));
                        // thumbnail loading progress: hidden once everything is loaded
                        if total > 0 && done < total {
                            ui.add_space(16.0);
                            // light track + dark text, readable over the filled and unfilled parts
                            ui.scope(|ui| {
                                ui.visuals_mut().extreme_bg_color = Color32::from_gray(215);
                                ui.add(
                                    egui::ProgressBar::new(done as f32 / total as f32)
                                        .desired_width(ui.available_width())
                                        .fill(Color32::from_rgb(110, 190, 255))
                                        .text(
                                            egui::RichText::new(format!("Thumbnails {done} / {total}"))
                                                .color(Color32::from_gray(20)),
                                        ),
                                );
                            });
                        }
                    });
                });
        }

        egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
            if self.thumb_mode {
                self.thumb_grid(ui, &mut clicked, &mut toggled, &mut open_full);
                return;
            }
            let rect = ui.available_rect_before_wrap();
            let resp = ui.allocate_rect(rect, egui::Sense::click_and_drag());
            ui.painter().rect_filled(rect, 0.0, Color32::from_gray(20));
            if let Some(tex) = &self.tex {
                let sz = tex.size_vec2();
                let fit = (rect.width() / sz.x).min(rect.height() / sz.y);

                // wheel zoom, centred on the mouse pointer
                if resp.hovered() {
                    let scroll = ui.input(|i| i.smooth_scroll_delta.y);
                    if scroll != 0.0 {
                        if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
                            let new = (self.zoom * (scroll * 0.002).exp()).clamp(0.05, 100.0);
                            let ratio = new / self.zoom;
                            let c = rect.center() + self.offset;
                            let nc = p - (p - c) * ratio;
                            self.offset = nc - rect.center();
                            self.zoom = new;
                        }
                    }
                }
                // drag to pan, double-click to reset
                if resp.dragged() {
                    self.offset += resp.drag_delta();
                }
                if resp.double_clicked() {
                    self.zoom = 1.0;
                    self.offset = egui::Vec2::ZERO;
                }

                let scale = fit * self.zoom;
                self.scale_pct = scale * 100.0;
                let img = egui::Rect::from_center_size(rect.center() + self.offset, sz * scale);
                // the zoom preview follows the mouse pointer over the image
                if resp.hovered() {
                    if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
                        if img.contains(p) {
                            self.preview_focus = egui::vec2(
                                (p.x - img.min.x) / img.width(),
                                (p.y - img.min.y) / img.height(),
                            );
                        }
                    }
                }
                ui.painter_at(rect).image(
                    tex.id(),
                    img,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }

            // "Reset view" lives on the image itself (top-left corner)
            let btn = egui::Rect::from_min_size(rect.min + egui::vec2(8.0, 8.0), egui::vec2(86.0, 24.0));
            if ui.put(btn, egui::Button::new("Reset view")).clicked() {
                self.reset_view();
            }
            if self.tex.is_some() {
                let pct = egui::Rect::from_min_size(btn.min + egui::vec2(0.0, 28.0), egui::vec2(btn.width(), 20.0));
                ui.painter().rect_filled(pct, 3.0, Color32::from_black_alpha(150));
                ui.painter().text(
                    pct.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("{:.0}%", self.scale_pct),
                    egui::FontId::proportional(13.0),
                    Color32::WHITE,
                );
            }
        });

        // deferred actions
        if open {
            let mut dlg = rfd::FileDialog::new().set_title("Select folder with .fit files");
            if let Some(d) = &self.dir {
                dlg = dlg.set_directory(d);
            }
            if let Some(d) = dlg.pick_folder() {
                self.set_dir(d, ctx);
            }
        }
        if let Some((i, m)) = clicked {
            if m.shift {
                self.extend_to(i, ctx);
            } else if m.ctrl || m.command {
                if !self.highlight.remove(&i) {
                    self.highlight.insert(i);
                }
                self.anchor = i;
                self.select(i, ctx);
            } else if self.sel != Some(i) || self.highlight.len() != 1 {
                self.select_only(i, ctx);
            }
        }
        if let Some(i) = toggled {
            self.toggle(i);
        }
        if toggle_cur {
            self.toggle_highlighted();
        }
        if open_full {
            self.thumb_mode = false;
        }
        if let Some(thumbs) = set_view {
            if thumbs != self.thumb_mode {
                self.thumb_mode = thumbs;
                if thumbs {
                    self.scroll_thumb = true;
                }
            }
        }
        if recycle {
            self.recycle_selected(ctx);
        }
        if let Some(paths) = self.restore_req.take() {
            self.restore_files(paths, ctx);
        }

    }
}

/// Window/taskbar icon, decoded from the same icon.ico that build.rs embeds in the exe.
fn app_icon() -> egui::IconData {
    let img = image::load_from_memory(include_bytes!("../icon.ico"))
        .expect("icon.ico is a valid icon")
        .into_rgba8();
    egui::IconData { width: img.width(), height: img.height(), rgba: img.into_raw() }
}

#[cfg(test)]
mod icon_tests {
    #[test]
    fn app_icon_decodes() {
        let icon = super::app_icon();
        assert_eq!((icon.width, icon.height), (256, 256));
        assert!(icon.rgba.chunks(4).any(|p| p[3] != 0));
    }
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1400.0, 850.0])
            .with_icon(app_icon()),
        // window position, panel sizes and last folder: settings.cfg next to the exe
        persistence_path: Some(exe_dir_file("settings.cfg")),
        ..Default::default()
    };
    eframe::run_native(
        "Fitsy - FIT Viewer for Astrophotographers",
        opts,
        Box::new(|cc| {
            // reopen the folder from last time (if it still exists)
            let initial = cc
                .storage
                .and_then(|s| s.get_string("last_dir"))
                .map(PathBuf::from)
                .filter(|p| p.is_dir());
            // zoom preview level from last time (default 400%)
            let zoom = cc
                .storage
                .and_then(|s| s.get_string("preview_zoom"))
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|v| ZOOM_LEVELS.contains(v))
                .unwrap_or(400);
            Ok(Box::new(App::new(initial, zoom)))
        }),
    )
}