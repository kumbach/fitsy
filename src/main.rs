#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui::{self, Color32, Key};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};

mod browse;
mod import;
mod move_to;
mod network;
mod settings;
mod tip;

use tip::Tip;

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
fn debayer(
    p: impl Fn(usize) -> f32 + Sync,
    w: usize,
    pat: &[u8],
    ow: usize,
    oh: usize,
    step: usize,
    min_len: usize, // of the parts done by different threads
) -> Vec<Vec<f32>> {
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
                .with_min_len(min_len)
                .map(|i| {
                    let (x, y) = ((i % ow) * step, (i / ow) * step);
                    let (mut acc, mut n) = (0.0f32, 0.0f32);
                    for dy in 0..2 {
                        for dx in 0..2 {
                            if ch[dy * 2 + dx] == k {
                                acc += p((2 * y + dy) * w + 2 * x + dx);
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

/// Stack of the threads that process images. One that waits for a part of its image may do parts of
/// other images meanwhile, nested in each other; the usual 2 MB have been too little for that.
const WORKER_STACK: usize = 8 << 20;

/// `target` = 0 for full resolution, otherwise the approximate max thumbnail dimension.
/// Only full images are divided between threads: many thumbnails are made at the same time anyway.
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
    if !matches!(bitpix, 8 | 16 | 32 | -32 | -64) {
        return Err(format!("unsupported BITPIX {bitpix}"));
    }
    // decoded on demand: a thumbnail only needs a small fraction of the pixels
    let value = |i: usize| -> f32 {
        let c = &raw[i * bps..(i + 1) * bps];
        let v = match bitpix {
            8 => c[0] as f32,
            16 => i16::from_be_bytes([c[0], c[1]]) as f32,
            32 => i32::from_be_bytes([c[0], c[1], c[2], c[3]]) as f32,
            -32 => f32::from_be_bytes([c[0], c[1], c[2], c[3]]),
            _ => f64::from_be_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) as f32,
        };
        v * bs + bz
    };

    let min_len = if target == 0 { 1 } else { usize::MAX };
    let scale = match bitpix {
        8 => 255.0,
        16 => 65535.0,
        _ => {
            let m = (0..n).into_par_iter().with_min_len(min_len).map(value).reduce(|| f32::MIN, f32::max);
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
        let plane = k * w * h;
        (0..pw * ph)
            .into_par_iter()
            .with_min_len(min_len)
            .map(|i| value(plane + (i / pw * step) * w + (i % pw) * step))
            .collect()
    };
    let (planes, mode): (Vec<Vec<f32>>, String) = if c >= 3 {
        ((0..3).map(sample).collect(), "RGB".to_string())
    } else if let Some(pat) = &bayer {
        (
            debayer(value, w, pat.as_bytes(), pw, ph, step, min_len),
            format!("Bayer {pat} (2x2 binned)"),
        )
    } else {
        (vec![sample(0)], "mono".to_string())
    };

    let params: Vec<Stretch> = planes.par_iter().with_min_len(min_len).map(|p| Stretch::new(p, scale)).collect();
    let flip = get("ROWORDER").map(|s| !s.contains("TOP")).unwrap_or(true);

    if cancel() {
        return Err("cancelled".into());
    }
    let mut pixels = vec![Color32::BLACK; pw * ph];
    pixels.par_chunks_mut(pw).with_min_len(min_len).enumerate().for_each(|(oy, row)| {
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

/// Load a full image once it is its `turn`. None if it is `outdated` by then, because the user has
/// gone on to another one: scrolling fast must not leave a pile of images to load.
fn load_if_wanted(
    path: &Path,
    turn: &std::sync::Mutex<()>,
    outdated: &(dyn Fn() -> bool + Sync),
) -> Option<Result<Loaded, String>> {
    let _turn = turn.lock().unwrap_or_else(|e| e.into_inner()); // even if a broken file caused a panic
    if outdated() {
        return None;
    }
    let result = std::fs::read(path).map_err(|e| e.to_string()).and_then(|b| process_with(&b, 0, outdated));
    Some(result).filter(|_| !outdated())
}

// ───────────────────────── UI ─────────────────────────

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// ───────────── folder tree helpers ─────────────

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

/// Rename a folder. A file in it may still be open for a moment, so try for up to a second.
fn rename_retrying(old: &Path, new: &Path) -> std::io::Result<()> {
    for _ in 0..20 {
        match std::fs::rename(old, new) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {}
            result => return result,
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::fs::rename(old, new)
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

fn is_fit_name(name: &Path) -> bool {
    let ext = name.extension().and_then(|e| e.to_str());
    ext.is_some_and(|e| e.eq_ignore_ascii_case("fit") || e.eq_ignore_ascii_case("fits"))
}

/// Number of FIT files directly in a folder.
fn count_fits(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).filter(|e| is_fit_name(Path::new(&e.file_name()))).count())
        .unwrap_or(0)
}

/// Files in a folder that Fitsy doesn't show, because they are not FIT files.
#[derive(Debug, Default, PartialEq)]
struct OtherFiles {
    names: Vec<String>, // relative to the folder; only the first ones
    count: usize,
    unreadable: usize, // sub-folders
}

impl OtherFiles {
    const MAX_NAMES: usize = 10;

    /// Everything in `root`, also in its sub-folders and if it is hidden. Links are not followed.
    fn find(root: &Path) -> Self {
        let mut found = OtherFiles::default();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                found.unreadable += 1;
                continue;
            };
            for path in entries.filter_map(|e| e.ok()) {
                let (is_dir, path) = (path.file_type().is_ok_and(|t| t.is_dir()), path.path());
                if is_dir {
                    dirs.push(path);
                } else if !is_fit_name(&path) {
                    found.count += 1;
                    if found.names.len() < Self::MAX_NAMES {
                        found.names.push(path.strip_prefix(root).unwrap_or(&path).display().to_string());
                    }
                }
            }
        }
        found
    }

    fn warning(&self) -> Option<String> {
        let mut parts = vec![];
        if self.count > 0 {
            let what = if self.count == 1 {
                "1 file that is not a FIT file. Fitsy doesn't show it, but it will be recycled too:".to_string()
            } else {
                format!("{} files that are not FIT files. Fitsy doesn't show them, but they will be recycled too:", self.count)
            };
            let mut text = format!("Warning: the folder contains {what}\n{}", self.names.join("\n"));
            if self.count > self.names.len() {
                text += &format!("\n…and {} more", self.count - self.names.len());
            }
            parts.push(text);
        }
        if self.unreadable > 0 {
            parts.push("Warning: not every folder in it could be read, so it may contain other files.".into());
        }
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }
}

/// Year, month, day, hour, minute, second in local time.
type DateTime = [u16; 6];

fn local_time(time: std::time::SystemTime) -> Option<DateTime> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{Foundation::FILETIME, System::Time::*};
        const UNIX_EPOCH: u64 = 116_444_736_000_000_000; // in 100 ns since 1601
        let ticks = UNIX_EPOCH + (time.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos() / 100) as u64;
        let file_time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
        unsafe {
            let (mut utc, mut t) = (std::mem::zeroed(), std::mem::zeroed());
            let ok = FileTimeToSystemTime(&file_time, &mut utc) != 0
                && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut t) != 0;
            ok.then_some([t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond])
        }
    }
    #[cfg(not(windows))]
    {
        let _ = time;
        None
    }
}

/// All .fit / .fits files directly inside `dir`, oldest first. The time is the one in the file name,
/// or else when the file was last changed (reading every header would be slow on a hard disk).
fn scan_dir(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<(Option<DateTime>, PathBuf)> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| is_fit_name(&e.path()))
                .map(|e| {
                    let changed = || local_time(e.metadata().ok()?.modified().ok()?);
                    (capture_time(&e.file_name().to_string_lossy()).or_else(changed), e.path())
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files.into_iter().map(|f| f.1).collect()
}

/// A file next to the executable (falls back to the working directory).
fn exe_dir_file(name: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| PathBuf::from(name))
}

/// A file in the user's `AppData\Local\Fitsy` (next to the executable if there is no such place).
fn config_file(name: &str) -> PathBuf {
    match std::env::var_os("LOCALAPPDATA").map(PathBuf::from).filter(|d| d.is_absolute()) {
        Some(local) => local.join("Fitsy").join(name),
        None => exe_dir_file(name),
    }
}

/// Up to version 0.3 the files were next to the executable: start with a copy of the old file.
fn adopt_old_file(old: &Path, new: &Path) -> std::io::Result<()> {
    if let Some(dir) = new.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if !new.exists() && old.is_file() {
        std::fs::copy(old, new)?;
    }
    Ok(())
}

fn list_subdirs(dir: &Path) -> Vec<PathBuf> {
    if network::is_server(dir) {
        return network::list_shares(dir).unwrap_or_default();
    }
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

/// Is this usable as a folder name on Windows?
fn check_folder_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Enter a name".into());
    }
    if name.contains(|c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c)) {
        return Err(r#"A name can't contain any of these: < > : " / \ | ? *"#.into());
    }
    if name.ends_with('.') {
        return Err("A name can't end with a dot".into());
    }
    Ok(())
}

/// Where `p` is after the folder `old` was renamed to `new`; None if it isn't in there.
fn moved_path(p: &Path, old: &Path, new: &Path) -> Option<PathBuf> {
    let rest: PathBuf = p.components().skip(old.components().count()).collect();
    contains(old, p).then(|| if rest.as_os_str().is_empty() { new.to_path_buf() } else { new.join(rest) })
}

/// Show a folder in Windows File Explorer (or the platform's file manager).
fn open_in_file_manager(dir: &Path) -> std::io::Result<()> {
    if !network::is_server(dir) {
        std::fs::read_dir(dir)?; // Explorer would silently show another folder if this one is gone
    }
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let mut cmd = std::process::Command::new(Path::new(&windows).join("explorer.exe"));
        // always quoted: Explorer treats commas in an unquoted path as separators
        cmd.raw_arg(format!("\"{}\"", dir.display()));
        cmd
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut cmd = std::process::Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" });
        cmd.arg(dir);
        cmd
    };
    cmd.spawn().map(|_| ())
}

/// Case-insensitive, separator-normalised path string for comparisons.
fn norm(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// Is `p` the folder `dir` itself or somewhere inside it?
fn contains(dir: &Path, p: &Path) -> bool {
    let (dir, p) = (norm(dir), norm(p));
    dir == p || is_ancestor(&dir, &p)
}

/// A drive, network share or network computer: not a folder that can be renamed or recycled.
fn is_top(p: &Path) -> bool {
    p.file_name().is_none() || network::is_server(p)
}

/// Folder name for display; drives have none, so they show as "D:".
fn folder_label(p: &Path) -> String {
    match p.file_name().filter(|_| !is_top(p)) {
        Some(name) => name.to_string_lossy().into_owned(),
        None => p.to_string_lossy().trim_end_matches(['\\', '/']).to_string(),
    }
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

/// Colour theme, chosen in the title bar menu.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Theme {
    #[default]
    Scopsy, // the normal colours
    Red,
    Green,
}

impl Theme {
    const ALL: [Theme; 3] = [Theme::Scopsy, Theme::Red, Theme::Green];

    fn name(self) -> &'static str {
        match self {
            Theme::Scopsy => "Scopsy",
            Theme::Red => "Red",
            Theme::Green => "Green",
        }
    }

    fn from_name(name: &str) -> Option<Theme> {
        Theme::ALL.into_iter().find(|t| t.name() == name)
    }

    /// Colour that replaces white; None = leave the colours alone.
    fn tint(self) -> Option<[f32; 3]> {
        match self {
            Theme::Scopsy => None,
            Theme::Red => Some([1.0, 0.0, 0.0]),
            Theme::Green => Some([0.0, 1.0, 0.0]),
        }
    }
}

/// OpenGL objects that recolour the finished frame. Works on the whole window at once,
/// so images, menus and dialogs are included.
struct TintFilter {
    program: eframe::glow::Program,
    vao: eframe::glow::VertexArray,
    frame: eframe::glow::Texture,
}

impl TintFilter {
    fn new(gl: &eframe::glow::Context) -> Result<Self, String> {
        use eframe::glow::{self, HasContext as _};
        let version = eframe::egui_glow::ShaderVersion::get(gl);
        if !version.is_new_shader_interface() {
            return Err("OpenGL is too old".into());
        }
        // one triangle that covers the window
        let vertex = "void main() {
            vec2 p = vec2(float((gl_VertexID & 1) * 4 - 1), float((gl_VertexID & 2) * 2 - 1));
            gl_Position = vec4(p, 0.0, 1.0);
        }";
        let fragment = "precision highp float;
            uniform sampler2D u_frame;
            uniform vec3 u_tint;
            out vec4 color;
            void main() {
                vec3 c = texelFetch(u_frame, ivec2(gl_FragCoord.xy), 0).rgb;
                color = vec4(u_tint * dot(c, vec3(0.299, 0.587, 0.114)), 1.0);
            }";
        unsafe {
            let program = gl.create_program()?;
            for (kind, source) in [(glow::VERTEX_SHADER, vertex), (glow::FRAGMENT_SHADER, fragment)] {
                let shader = gl.create_shader(kind)?;
                gl.shader_source(shader, &format!("{}\n{source}", version.version_declaration()));
                gl.compile_shader(shader);
                if !gl.get_shader_compile_status(shader) {
                    return Err(gl.get_shader_info_log(shader));
                }
                gl.attach_shader(program, shader);
                gl.delete_shader(shader); // freed together with the program
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                return Err(gl.get_program_info_log(program));
            }
            let vao = gl.create_vertex_array()?;
            let frame = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(frame));
            for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::NEAREST as i32);
            }
            Ok(TintFilter { program, vao, frame })
        }
    }

    fn paint(&self, gl: &eframe::glow::Context, [w, h]: [u32; 2], tint: [f32; 3]) {
        use eframe::glow::{self, HasContext as _};
        // egui restores its own OpenGL state after a paint callback
        unsafe {
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.frame));
            gl.copy_tex_image_2d(glow::TEXTURE_2D, 0, glow::RGB, 0, 0, w as i32, h as i32, 0);
            gl.disable(glow::BLEND);
            gl.use_program(Some(self.program));
            gl.uniform_1_i32(gl.get_uniform_location(self.program, "u_frame").as_ref(), 0);
            gl.uniform_3_f32_slice(gl.get_uniform_location(self.program, "u_tint").as_ref(), &tint);
            gl.bind_vertex_array(Some(self.vao));
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.bind_vertex_array(None);
        }
    }
}

/// Filter shared with the paint callback; created on first use.
type SharedTintFilter = Arc<Mutex<Option<Result<TintFilter, String>>>>;

/// Recolour everything painted this frame. Call it last.
fn paint_theme(ctx: &egui::Context, theme: Theme, filter: &SharedTintFilter) {
    let Some(tint) = theme.tint() else { return };
    let filter = filter.clone();
    let callback = eframe::egui_glow::CallbackFn::new(move |info, painter| {
        let mut filter = filter.lock().unwrap();
        let filter = filter.get_or_insert_with(|| {
            let created = TintFilter::new(painter.gl());
            if let Err(e) = &created {
                eprintln!("Colour themes are not available: {e}");
            }
            created
        });
        if let Ok(filter) = filter {
            filter.paint(painter.gl(), info.screen_size_px, tint);
        }
    });
    // the topmost layer, above menus and tooltips
    ctx.layer_painter(egui::LayerId::new(egui::Order::Debug, egui::Id::new("theme")))
        .add(egui::PaintCallback { rect: ctx.screen_rect(), callback: Arc::new(callback) });
}

const TITLE_BAR_HEIGHT: f32 = 38.0;
/// The app name in the title bar: the same quiet blue as in Scopsy.
const TITLE: Color32 = Color32::from_rgb(110, 160, 215);

#[derive(Clone, Copy, PartialEq)]
enum WindowButton {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// Flat minimize / maximize / close button of the title bar.
fn window_button(ui: &mut egui::Ui, kind: WindowButton) -> egui::Response {
    use egui::{pos2, vec2, Rect};
    let (rect, resp) = ui.allocate_exact_size(vec2(46.0, TITLE_BAR_HEIGHT), egui::Sense::click());
    let painter = ui.painter();
    if resp.hovered() {
        let bg = if kind == WindowButton::Close { Color32::from_rgb(196, 43, 28) } else { Color32::from_gray(62) };
        painter.rect_filled(rect, 0.0, bg);
    }
    let stroke = egui::Stroke::new(1.4_f32, Color32::from_gray(230));
    let c = rect.center();
    let r = 5.5;
    match kind {
        WindowButton::Minimize => {
            painter.line_segment([c - vec2(r, 0.0), c + vec2(r, 0.0)], stroke);
        }
        WindowButton::Maximize => {
            painter.rect_stroke(Rect::from_center_size(c, egui::Vec2::splat(2.0 * r)), 2.0, stroke);
        }
        WindowButton::Restore => {
            let front = Rect::from_min_max(c + vec2(-r, -r + 3.0), c + vec2(r - 3.0, r));
            painter.rect_stroke(front, 1.5, stroke);
            // visible part of the window behind it
            let (left, top, right, bottom) = (front.left() + 3.0, c.y - r, c.x + r, front.bottom() - 3.0);
            painter.add(egui::Shape::line(vec![pos2(left, top), pos2(right, top), pos2(right, bottom)], stroke));
        }
        WindowButton::Close => {
            painter.line_segment([c - vec2(r, r), c + vec2(r, r)], stroke);
            painter.line_segment([c + vec2(-r, r), c + vec2(r, -r)], stroke);
        }
    }
    resp
}

const PROJECT_URL: &str = "https://github.com/kumbach/fitsy";
const GUIDE_URL: &str = "https://github.com/kumbach/fitsy/wiki";
/// Web pages at the top of the Help menu.
const HELP_LINKS: [(&str, &str); 2] = [("Fitsy User Guide", GUIDE_URL), ("Fitsy Project Home", PROJECT_URL)];

/// Replaces the Windows title bar: menu, app name and window buttons. Drag it to move the
/// window, double-click it to maximize. The menu sets `theme` and `about`.
fn title_bar(ctx: &egui::Context, theme: &mut Theme, about: &mut bool) {
    use egui::ViewportCommand as Cmd;
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    egui::TopBottomPanel::top("title_bar")
        .resizable(false)
        .exact_height(TITLE_BAR_HEIGHT)
        .frame(egui::Frame::none().fill(PANEL_BG))
        .show(ctx, |ui| {
            style_dark_panel(ui);
            // added first, so the buttons on top of it take precedence
            let bar = ui.interact(ui.max_rect(), ui.id().with("drag"), egui::Sense::click_and_drag());
            if bar.double_clicked() {
                ctx.send_viewport_cmd(Cmd::Maximized(!maximized));
            } else if bar.drag_started_by(egui::PointerButton::Primary) {
                ctx.send_viewport_cmd(Cmd::StartDrag);
            }

            ui.spacing_mut().item_spacing.x = 0.0;
            ui.horizontal_centered(|ui| {
                ui.scope(|ui| {
                    // flat menu button: only visible as a button while hovered or open
                    let w = &mut ui.visuals_mut().widgets;
                    w.inactive.weak_bg_fill = Color32::TRANSPARENT;
                    for state in [&mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
                        state.rounding = egui::Rounding::ZERO;
                        state.bg_stroke = egui::Stroke::NONE;
                        state.expansion = 0.0;
                    }
                    let button = egui::Button::new("").min_size(egui::vec2(43.0, TITLE_BAR_HEIGHT));
                    let menu = egui::menu::menu_custom_button(ui, button, |ui| {
                        ui.set_min_width(130.0);
                        ui.menu_button("Theme", |ui| {
                            for t in Theme::ALL {
                                if ui.radio_value(theme, t, t.name()).clicked() {
                                    ui.close_menu();
                                }
                            }
                        });
                        ui.menu_button("Help", |ui| {
                            for (name, url) in HELP_LINKS {
                                if ui.button(name).clicked() {
                                    ctx.open_url(egui::OpenUrl::new_tab(url)); // in the default browser
                                    ui.close_menu();
                                }
                            }
                            ui.separator();
                            if ui.button("About Fitsy").clicked() {
                                *about = true;
                                ui.close_menu();
                            }
                        });
                        ui.separator();
                        if ui.button("Exit").clicked() {
                            ctx.send_viewport_cmd(Cmd::Close);
                            ui.close_menu();
                        }
                    });
                    let c = menu.response.rect.center();
                    for dy in [-5.0, 0.0, 5.0] {
                        let y = egui::vec2(0.0, dy);
                        let half = egui::vec2(8.0, 0.0);
                        let stroke = egui::Stroke::new(1.6_f32, Color32::from_gray(230));
                        ui.painter().line_segment([c + y - half, c + y + half], stroke);
                    }
                });
                let x = ui.cursor().left();
                ui.painter().vline(x, ui.max_rect().y_range(), egui::Stroke::new(1.0_f32, Color32::from_gray(62)));

                // the app name, in the middle of the window
                let p = ui.painter();
                let name = p.layout_no_wrap("Fitsy".into(), egui::FontId::proportional(17.0), TITLE);
                let middle = egui::pos2(ctx.screen_rect().center().x, ui.max_rect().center().y);
                let at = middle - name.size() / 2.0;
                // there is no bold font: drawn twice, a little apart, it looks like one
                p.galley(at, name.clone(), TITLE);
                p.galley(at + egui::vec2(0.8, 0.0), name, TITLE);

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if window_button(ui, WindowButton::Close).clicked() {
                        ctx.send_viewport_cmd(Cmd::Close);
                    }
                    let kind = if maximized { WindowButton::Restore } else { WindowButton::Maximize };
                    if window_button(ui, kind).clicked() {
                        ctx.send_viewport_cmd(Cmd::Maximized(!maximized));
                    }
                    if window_button(ui, WindowButton::Minimize).clicked() {
                        ctx.send_viewport_cmd(Cmd::Minimized(true));
                    }
                });
            });
        });
}

/// Without the Windows frame the window edges must be made draggable by hand.
fn resize_edges(ctx: &egui::Context) {
    use egui::{pos2, CursorIcon, Rect, ResizeDirection as Dir};
    if ctx.input(|i| i.viewport().maximized.unwrap_or(false)) {
        return;
    }
    let s = ctx.screen_rect();
    let (edge, corner) = (4.0, 10.0);
    let (l, r, t, b) = (s.left(), s.right(), s.top(), s.bottom());
    let zone = |x0, y0, x1, y1| Rect::from_min_max(pos2(x0, y0), pos2(x1, y1));
    let zones = [
        (Dir::North, CursorIcon::ResizeVertical, zone(l + corner, t, r - corner, t + edge)),
        (Dir::South, CursorIcon::ResizeVertical, zone(l + corner, b - edge, r - corner, b)),
        (Dir::West, CursorIcon::ResizeHorizontal, zone(l, t + corner, l + edge, b - corner)),
        (Dir::East, CursorIcon::ResizeHorizontal, zone(r - edge, t + corner, r, b - corner)),
        (Dir::NorthWest, CursorIcon::ResizeNwSe, zone(l, t, l + corner, t + edge)),
        (Dir::NorthEast, CursorIcon::ResizeNeSw, zone(r - corner, t, r, t + edge)),
        (Dir::SouthWest, CursorIcon::ResizeNeSw, zone(l, b - corner, l + corner, b)),
        (Dir::SouthEast, CursorIcon::ResizeNwSe, zone(r - corner, b - corner, r, b)),
    ];
    for (i, (dir, cursor, rect)) in zones.into_iter().enumerate() {
        let resp = egui::Area::new(egui::Id::new(("resize_edge", i)))
            .order(egui::Order::Foreground)
            .fixed_pos(rect.min)
            .constrain(false)
            .show(ctx, |ui| ui.allocate_exact_size(rect.size(), egui::Sense::drag()).1)
            .inner
            .on_hover_cursor(cursor);
        if resp.is_pointer_button_down_on() && ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
        }
    }
}

#[cfg(test)]
mod title_bar_tests {
    use super::*;
    use egui::{pos2, Pos2, ViewportCommand as Cmd};

    struct Window {
        ctx: egui::Context,
        about: bool,
        theme: Theme,
        time: f64,
        url: Option<String>, // opened in the browser
    }

    impl Window {
        fn new() -> Self {
            let mut w = Window { url: None, ctx: egui::Context::default(), about: false, theme: Theme::Scopsy, time: 0.0 };
            w.frame(vec![]);
            w
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> Vec<Cmd> {
            self.time += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let (theme, about) = (&mut self.theme, &mut self.about);
            let out = self.ctx.run(input, |ctx| {
                title_bar(ctx, theme, about);
                resize_edges(ctx);
            });
            if let Some(open) = out.platform_output.open_url {
                self.url = Some(open.url);
            }
            out.viewport_output.into_values().flat_map(|v| v.commands).collect()
        }

        fn button(pos: Pos2, pressed: bool) -> egui::Event {
            let button = egui::PointerButton::Primary;
            egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() }
        }

        fn click(&mut self, pos: Pos2) -> Vec<Cmd> {
            let mut cmds = self.frame(vec![egui::Event::PointerMoved(pos)]);
            cmds.extend(self.frame(vec![Self::button(pos, true)]));
            cmds.extend(self.frame(vec![Self::button(pos, false)]));
            self.time += 1.0; // not a double click
            cmds.extend(self.frame(vec![]));
            cmds
        }
    }

    #[test]
    fn window_buttons() {
        let mut w = Window::new();
        assert_eq!(w.click(pos2(777.0, 19.0)), [Cmd::Close]);
        assert_eq!(w.click(pos2(731.0, 19.0)), [Cmd::Maximized(true)]);
        assert_eq!(w.click(pos2(685.0, 19.0)), [Cmd::Minimized(true)]);
    }

    #[test]
    fn menu_opens_help_and_exits() {
        let mut w = Window::new();
        w.click(pos2(21.0, 19.0));
        w.click(pos2(40.0, 75.0));
        assert_eq!(w.click(pos2(180.0, 126.0)), []);
        assert!(w.about && w.url.is_none());
        w.about = false;
        for (y, (_, url)) in [75.0, 96.0].into_iter().zip(HELP_LINKS) {
            w.click(pos2(21.0, 19.0));
            w.click(pos2(40.0, 75.0));
            w.click(pos2(180.0, y));
            assert!(!w.about && w.url.as_deref() == Some(url));
        }
        w.click(pos2(21.0, 19.0));
        assert_eq!(w.click(pos2(40.0, 105.0)), [Cmd::Close]);
    }

    #[test]
    fn menu_selects_theme() {
        let mut w = Window::new();
        for (y, theme) in [(75.0, Theme::Red), (96.0, Theme::Green), (54.0, Theme::Scopsy)] {
            w.click(pos2(21.0, 19.0));
            w.click(pos2(40.0, 54.0));
            w.click(pos2(180.0, y));
            assert_eq!(w.theme, theme);
            assert_eq!(Theme::from_name(theme.name()), Some(theme));
        }
    }

    #[test]
    fn drag_moves_and_double_click_maximizes() {
        let mut w = Window::new();
        let pos = pos2(400.0, 19.0);
        w.frame(vec![egui::Event::PointerMoved(pos)]);
        w.frame(vec![Window::button(pos, true)]);
        assert_eq!(w.frame(vec![egui::Event::PointerMoved(pos2(420.0, 25.0))]), [Cmd::StartDrag]);
        w.frame(vec![Window::button(pos, false)]);
        w.time += 1.0;

        let mut cmds = vec![];
        for pressed in [true, false, true, false] {
            cmds.extend(w.frame(vec![egui::Event::PointerMoved(pos), Window::button(pos, pressed)]));
        }
        assert_eq!(cmds, [Cmd::Maximized(true)]);
    }

    #[test]
    fn edges_resize() {
        use egui::ResizeDirection as Dir;
        for (x, y, dir) in [
            (1.0, 300.0, Dir::West),
            (799.0, 300.0, Dir::East),
            (400.0, 1.0, Dir::North),
            (400.0, 599.0, Dir::South),
            (2.0, 2.0, Dir::NorthWest),
            (798.0, 2.0, Dir::NorthEast),
            (2.0, 598.0, Dir::SouthWest),
            (798.0, 598.0, Dir::SouthEast),
        ] {
            let mut w = Window::new();
            assert_eq!(w.click(pos2(x, y)), [Cmd::BeginResize(dir)], "at {x},{y}");
        }
    }
}

/// Dim everything below the title bar and swallow its mouse input while a dialog is open.
/// The title bar stays usable, so the window can still be moved or closed.
fn dialog_backdrop(ctx: &egui::Context) {
    let mut below = ctx.screen_rect();
    below.min.y += TITLE_BAR_HEIGHT;
    egui::Area::new(egui::Id::new("dialog_backdrop"))
        .order(egui::Order::Middle)
        .fixed_pos(below.min)
        .constrain(false)
        .show(ctx, |ui| {
            ui.allocate_exact_size(below.size(), egui::Sense::click_and_drag());
            ui.painter().rect_filled(below, 0.0, Color32::from_black_alpha(140));
        });
}

const NO_RECYCLE_BIN: &str = "There is no Recycle Bin for folders on a network share";

/// What a confirmation dialog does when it is confirmed.
#[derive(Clone, Debug, PartialEq)]
enum DialogAction {
    MoveToRejects(Vec<PathBuf>),
    RecycleFolder(PathBuf),
    RenameFolder(PathBuf), // to the name in the dialog's input field
    NewFolder(PathBuf),    // in this folder, named by the input field
    RemoveFavorite(PathBuf),
    SetNickname(PathBuf), // of this favorite, to the text in the input field
}

impl DialogAction {
    fn button(&self) -> &'static str {
        match self {
            DialogAction::MoveToRejects(_) => "Move",
            DialogAction::RecycleFolder(_) => "Recycle",
            DialogAction::RenameFolder(_) => "Rename",
            DialogAction::NewFolder(_) => "Create",
            DialogAction::RemoveFavorite(_) => "Remove",
            DialogAction::SetNickname(_) => "Save",
        }
    }
}

/// A question or an error message, drawn by Fitsy itself so that it follows the theme.
#[derive(Default)]
struct MessageDialog {
    title: &'static str,
    text: String,
    input: Option<String>, // editable text below the message
    focused: bool,         // the input field has been given the focus
    error: Option<String>, // why the input was not accepted
    action: Option<DialogAction>, // None: just a message with an OK button
    warning: Option<String>,
    checking: Option<Receiver<Option<String>>>, // the warning is on its way: can't be confirmed yet
}

/// Buttons for something that deserves a second look: white on red.
fn red_buttons(ui: &mut egui::Ui) {
    let w = &mut ui.visuals_mut().widgets;
    for (style, red) in [(&mut w.inactive, 185), (&mut w.hovered, 215), (&mut w.active, 150)] {
        style.weak_bg_fill = Color32::from_rgb(red, red / 5, red / 5);
        style.fg_stroke.color = Color32::WHITE;
    }
}

/// Show a modal message. Returns true / false once it is confirmed / dismissed with the mouse.
fn message_dialog(ctx: &egui::Context, dialog: &mut MessageDialog) -> Option<bool> {
    if let Some(warning) = dialog.checking.as_ref().and_then(|rx| rx.try_recv().ok()) {
        dialog.warning = warning;
        dialog.checking = None;
    }
    dialog_backdrop(ctx);
    let (mut open, mut answer) = (true, None);
    egui::Window::new(dialog.title)
        .id(egui::Id::new("message_dialog"))
        .order(egui::Order::Foreground) // above the backdrop
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(380.0);
            ui.add_space(6.0);
            ui.scope(|ui| {
                style_scrollbar(ui);
                egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                    ui.label(egui::RichText::new(&dialog.text).color(PANEL_TEXT));
                    if let Some(warning) = &dialog.warning {
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new(warning).color(DANGER));
                    }
                });
            });
            if dialog.checking.is_some() {
                ui.add_space(8.0);
                ui.weak("Checking for files that are not FIT files…");
            }
            if let Some(input) = &mut dialog.input {
                ui.add_space(6.0);
                let mut edit = egui::TextEdit::singleline(input).desired_width(f32::INFINITY).show(ui);
                if !dialog.focused {
                    // start with the whole name selected, so typing replaces it
                    dialog.focused = true;
                    edit.response.request_focus();
                    let all = egui::text::CCursorRange::two(
                        egui::text::CCursor::new(0),
                        egui::text::CCursor::new(input.chars().count()),
                    );
                    edit.state.cursor.set_char_range(Some(all));
                    edit.state.store(ui.ctx(), edit.response.id);
                }
            }
            if let Some(error) = &dialog.error {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(error).color(DANGER));
            }
            ui.add_space(12.0);
            let row = egui::vec2(ui.available_width(), 24.0);
            ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let button = |ui: &mut egui::Ui, text| {
                    ui.add(egui::Button::new(text).min_size(egui::vec2(76.0, 24.0))).clicked()
                };
                if let Some(action) = &dialog.action {
                    if button(ui, "Cancel") {
                        answer = Some(false);
                    }
                    ui.scope(|ui| {
                        if dialog.checking.is_some() {
                            ui.disable();
                        }
                        if matches!(action, DialogAction::RecycleFolder(_)) {
                            red_buttons(ui);
                        }
                        if button(ui, action.button()) {
                            answer = Some(true);
                        }
                    });
                } else if button(ui, "OK") {
                    answer = Some(false);
                }
            });
        });
    if open { answer } else { Some(false) }
}

/// Modal "About Fitsy" dialog, opened from the title bar menu.
fn about_dialog(ctx: &egui::Context, open: &mut bool) {
    if !*open {
        return;
    }
    dialog_backdrop(ctx);
    let mut close = false;
    egui::Window::new("About Fitsy")
        .order(egui::Order::Foreground) // above the backdrop
        .open(open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(300.0);
            ui.add_space(4.0);
            ui.vertical_centered(|ui| {
                ui.label(egui::RichText::new("Fitsy").size(24.0).strong());
                ui.label("FIT Viewer for Astrophotographers");
                ui.add_space(8.0);
                ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
                ui.label("Author: Kevin Umbach");
                ui.hyperlink_to(PROJECT_URL, PROJECT_URL);
                ui.add_space(10.0);
                close = ui.button("Close").clicked();
            });
            ui.add_space(4.0);
        });
    if close {
        *open = false;
    }
    if !*open {
        ctx.request_repaint(); // without the backdrop, or it would swallow the next click
    }
}

#[cfg(test)]
mod about_dialog_tests {
    use super::*;

    /// Click and scroll the app next to the dialog; returns (button clicked, scroll offset).
    fn use_app(mut open: bool) -> (bool, f32) {
        let ctx = egui::Context::default();
        let pos = egui::pos2(60.0, 100.0);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -200.0),
            modifiers: Default::default(),
        };
        let was_open = open;
        let (mut clicked, mut offset) = (false, 0.0);
        let frames = [vec![], vec![egui::Event::PointerMoved(pos)], vec![button(true)], vec![button(false)], vec![wheel]];
        for (i, events) in frames.into_iter().chain((0..10).map(|_| vec![])).enumerate() {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                time: Some(i as f64 * 0.05),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                about_dialog(ctx, &mut open);
                egui::CentralPanel::default().show(ctx, |ui| {
                    let out = egui::ScrollArea::vertical().show(ui, |ui| {
                        clicked |= ui.add_sized([200.0, 3000.0], egui::Button::new("app")).clicked();
                    });
                    offset = out.state.offset.y;
                });
            });
        }
        assert_eq!(open, was_open, "clicking beside the dialog must not close it");
        (clicked, offset)
    }

    #[test]
    fn app_reacts_to_first_click_after_closing() {
        let ctx = egui::Context::default();
        let mut dialog = Some(MessageDialog { title: "t", text: "x".into(), ..Default::default() });
        let pos = egui::pos2(60.0, 100.0);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let mut clicks = 0;
        // the pointer is already there; the dialog closes in frame 3, the click follows directly
        let frames = [vec![], vec![egui::Event::PointerMoved(pos)], vec![], vec![], vec![button(true)], vec![button(false)]];
        for (i, events) in frames.into_iter().enumerate() {
            if i == 3 {
                dialog = None;
            }
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                time: Some(i as f64 * 0.016),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                if let Some(dialog) = &mut dialog {
                    message_dialog(ctx, dialog);
                }
                egui::CentralPanel::default().show(ctx, |ui| {
                    clicks += ui.add_sized([200.0, 300.0], egui::Button::new("app")).clicked() as i32;
                });
            });
        }
        assert_eq!(clicks, 1);
    }

    #[test]
    fn blocks_the_app_while_open() {
        assert_eq!(use_app(true), (false, 0.0));
        let (clicked, offset) = use_app(false);
        assert!(clicked && offset > 0.0);
    }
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

/// Square "stop" button beside the thumbnail progress.
fn stop_icon(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click());
    let color = if resp.hovered() { DANGER } else { Color32::from_gray(200) };
    ui.painter().rect_filled(egui::Rect::from_center_size(rect.center(), egui::vec2(11.0, 11.0)), 1.5, color);
    resp.tip("Stop loading thumbnails")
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
    resp.tip("Refresh")
}

const VIEW_ICON: f32 = 28.0;

/// Square button drawn over the image: corner brackets around a block ("fit"),
/// or arrows pointing into the corners ("fill").
fn view_icon(ui: &mut egui::Ui, min: egui::Pos2, fill: bool, tip: &str) -> egui::Response {
    use egui::vec2;
    let rect = egui::Rect::from_min_size(min, egui::Vec2::splat(VIEW_ICON));
    let resp = ui.put(rect, egui::Button::new("").min_size(rect.size()));
    let stroke = egui::Stroke::new(1.6_f32, PANEL_TEXT);
    let (c, painter) = (rect.center(), ui.painter());
    for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let corner = c + vec2(sx, sy) * 8.0;
        painter.line_segment([corner, corner - vec2(sx * 5.0, 0.0)], stroke);
        painter.line_segment([corner, corner - vec2(0.0, sy * 5.0)], stroke);
        if fill {
            painter.line_segment([corner, c + vec2(sx, sy) * 2.5], stroke);
        }
    }
    if !fill {
        painter.rect_filled(egui::Rect::from_center_size(c, vec2(6.0, 8.0)), 0.0, PANEL_TEXT);
    }
    resp.tip(tip)
}

/// Where the "Beginning" / "End" bar goes: at the left / right edge of the view.
fn end_bar_rect(view: egui::Rect, at_end: bool) -> egui::Rect {
    let size = egui::vec2(28.0, 200.0_f32.min(view.height()));
    let gap = 3.0;
    let x = if at_end { view.right() - gap - size.x } else { view.left() + gap };
    egui::Rect::from_min_size(egui::pos2(x, view.center().y - size.y / 2.0), size)
}

/// Vertical bar that marks the first / last image of the folder.
fn paint_end_bar(painter: &egui::Painter, view: egui::Rect, at_end: bool) {
    let rect = end_bar_rect(view, at_end);
    let text_color = Color32::from_gray(209);
    painter.rect_filled(rect, 0.0, Color32::from_gray(70));
    let text = if at_end { "End" } else { "Beginning" };
    let galley = painter.layout_no_wrap(text.into(), egui::FontId::proportional(16.0), text_color);
    // turned a quarter to the left, so it reads upwards
    let pos = rect.center() + egui::vec2(-galley.size().y, galley.size().x) / 2.0;
    let text = egui::epaint::TextShape::new(pos, galley, text_color).with_angle(-std::f32::consts::FRAC_PI_2);
    painter.add(text);
}

#[cfg(test)]
mod end_bar_tests {
    use super::*;
    use egui::{pos2, Rect};

    #[test]
    fn at_the_edges_and_same_size() {
        let view = Rect::from_min_max(pos2(300.0, 50.0), pos2(1000.0, 800.0));
        let (first, last) = (end_bar_rect(view, false), end_bar_rect(view, true));
        assert_eq!(first.left() - view.left(), view.right() - last.right());
        assert_eq!(first.size(), last.size());
        assert!(view.contains_rect(first) && view.contains_rect(last));
    }
}

#[derive(Clone, Copy, PartialEq)]
enum HeaderIcon {
    Add,
    Rename,
    Recycle,
}

/// Plus, pencil or trash can button for the black-on-gray panel headers.
fn header_icon(ui: &mut egui::Ui, icon: HeaderIcon, enabled: bool, tip: &str) -> egui::Response {
    use egui::{vec2, Shape};
    let sense = if enabled { egui::Sense::click() } else { egui::Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(18.0, 18.0), sense);
    let painter = ui.painter();
    if enabled && resp.hovered() {
        painter.rect_filled(rect, 3.0, Color32::from_black_alpha(45));
    }
    let color = if enabled { Color32::BLACK } else { Color32::from_gray(130) };
    let stroke = egui::Stroke::new(1.4_f32, color);
    let at = |x: f32, y: f32| rect.center() + vec2(x, y);
    if icon == HeaderIcon::Add {
        painter.line_segment([at(-5.5, 0.0), at(5.5, 0.0)], stroke);
        painter.line_segment([at(0.0, -5.5), at(0.0, 5.5)], stroke);
    } else if icon == HeaderIcon::Recycle {
        painter.line_segment([at(-5.5, -4.0), at(5.5, -4.0)], stroke); // lid
        painter.add(Shape::line(vec![at(-2.0, -4.0), at(-2.0, -6.0), at(2.0, -6.0), at(2.0, -4.0)], stroke));
        painter.add(Shape::line(vec![at(-4.0, -4.0), at(-3.3, 6.0), at(3.3, 6.0), at(4.0, -4.0)], stroke));
        painter.line_segment([at(-1.2, -1.5), at(-1.2, 3.8)], stroke);
        painter.line_segment([at(1.2, -1.5), at(1.2, 3.8)], stroke);
    } else {
        let outline = vec![at(-6.0, 6.0), at(-5.0, 2.2), at(3.0, -5.8), at(5.8, -3.0), at(-2.2, 5.0)];
        painter.add(Shape::closed_line(outline, stroke));
        painter.line_segment([at(1.0, -3.8), at(3.8, -1.0)], stroke);
    }
    resp.tip(tip)
}

/// Small "x" button that removes a list entry.
fn remove_icon(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::click());
    let color = if resp.hovered() { DANGER } else { Color32::from_gray(140) };
    let stroke = egui::Stroke::new(1.5_f32, color);
    let (c, r) = (rect.center(), 3.5);
    ui.painter().line_segment([c - egui::vec2(r, r), c + egui::vec2(r, r)], stroke);
    ui.painter().line_segment([c + egui::vec2(-r, r), c + egui::vec2(r, -r)], stroke);
    resp.tip("Remove from favorites")
}

/// Panel title: full-width light-blue bar with black bold text; `add_right` adds
/// extra widgets (e.g. a Refresh button) after the label.
fn panel_header(ui: &mut egui::Ui, text: &str, add_right: impl FnOnce(&mut egui::Ui)) {
    header_bar(ui, |ui| {
        ui.label(egui::RichText::new(text).strong().color(Color32::BLACK));
        add_right(ui);
    });
}

/// The bar of a panel title, with any contents.
fn header_bar(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none()
        .fill(Color32::from_rgb(190, 190, 190))
        .inner_margin(egui::Margin::symmetric(6.0, 2.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(contents);
        });
}

/// Shorten a path until it `fits` by dropping leading folders: `…\Lights\a.fit`.
/// The last part is always kept.
fn shorten_path(path: &str, fits: impl Fn(&str) -> bool) -> String {
    let mut text = path.to_string();
    let mut rest = path;
    while !fits(&text) {
        let Some(i) = rest.find(['\\', '/']).filter(|i| i + 1 < rest.len()) else { break };
        rest = &rest[i + 1..];
        text = format!("…{}{rest}", std::path::MAIN_SEPARATOR);
    }
    text
}

#[cfg(all(test, windows))]
mod shorten_path_tests {
    use super::shorten_path;

    #[test]
    fn drops_leading_folders() {
        let short = |path: &str, max: usize| shorten_path(path, |t| t.chars().count() <= max);
        assert_eq!(short(r"D:\Astro\M 33\a.fit", 99), r"D:\Astro\M 33\a.fit");
        assert_eq!(short(r"D:\Astro\M 33\a.fit", 14), r"…\M 33\a.fit");
        assert_eq!(short(r"D:\Astro\M 33\a.fit", 3), r"…\a.fit");
        assert_eq!(short(r"D:\", 1), r"D:\");
        assert_eq!(short("", 0), "");
    }
}

/// Panel title showing a path, shortened to the available width; `add_left` adds
/// widgets before it.
fn path_header(ui: &mut egui::Ui, path: Option<&Path>, add_left: impl FnOnce(&mut egui::Ui)) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let max = ui.available_width() - 45.0; // margins and room for an icon
    let width = |t: &str| ui.fonts(|f| f.layout_no_wrap(t.to_string(), font.clone(), Color32::BLACK).size().x);
    let text = path.map(|p| p.display().to_string()).unwrap_or_default();
    let text = shorten_path(&text, |t| width(t) <= max);
    header_bar(ui, |ui| {
        add_left(ui);
        ui.label(egui::RichText::new(text).strong().color(Color32::BLACK));
    });
}

/// Make scroll bars always visible with an opaque gray handle.
/// egui paints the handle with the widget `bg_fill` colours, so those are changed on this `ui`;
/// the originals are returned so the scroll area's content can restore them.
fn style_scrollbar(ui: &mut egui::Ui) -> [Color32; 3] {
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
    w.inactive.bg_fill = Color32::from_gray(60);
    w.hovered.bg_fill = Color32::from_gray(75);
    w.active.bg_fill = Color32::from_gray(90);
    orig
}

fn restore_widget_bg(ui: &mut egui::Ui, o: &[Color32; 3]) {
    let w = &mut ui.visuals_mut().widgets;
    w.inactive.bg_fill = o[0];
    w.hovered.bg_fill = o[1];
    w.active.bg_fill = o[2];
}

/// Zoom Inspector levels (percent zoomed in).
const ZOOM_LEVELS: [u32; 5] = [200, 400, 800, 1600, 3200];

const THUMB: usize = 600; // max thumbnail dimension in pixels (matches slider max)

// thumbnail card layout, in points
const CARD_PAD: f32 = 6.0; // around the image
const CARD_CAPTION: f32 = 40.0; // two caption lines below the image
const CARD_GAP: f32 = 8.0; // between cards
const GRID_MARGIN: f32 = 5.0; // left of the first column

const ACCENT: Color32 = Color32::from_rgb(60, 130, 235); // border of checked thumbnails
const DANGER: Color32 = Color32::from_rgb(255, 110, 110);

/// Capture time from a `YYYYMMDD-HHMMSS` stamp in the file name.
fn capture_time(name: &str) -> Option<DateTime> {
    name.as_bytes().windows(15).find_map(|w| {
        let is_stamp = w.iter().enumerate().all(|(i, c)| {
            if i == 8 { matches!(c, b'-' | b'_' | b'T') } else { c.is_ascii_digit() }
        });
        if !is_stamp {
            return None;
        }
        let num = |i: usize| ((w[i] - b'0') * 10 + (w[i + 1] - b'0')) as u16;
        let (mon, day, h, m, sec) = (num(4), num(6), num(9), num(11), num(13));
        if !(1..=12).contains(&mon) || !(1..=31).contains(&day) || h > 23 || m > 59 || sec > 59 {
            return None;
        }
        Some([num(0) * 100 + num(2), mon, day, h, m, sec])
    })
}

/// Capture time for the caption of a thumbnail, e.g. "20 Dec 01:02:48".
fn capture_label(name: &str) -> Option<String> {
    const MONTHS: [&str; 12] =
        ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let [_, mon, day, h, m, sec] = capture_time(name)?;
    Some(format!("{day} {} {h:02}:{m:02}:{sec:02}", MONTHS[mon as usize - 1]))
}

/// Exposure time from the FITS header, e.g. "60s" or "0.5s".
fn exposure_label(cards: &[Card]) -> Option<String> {
    let seconds = ["EXPTIME", "EXPOSURE"].iter().find_map(|key| {
        let card = cards.iter().find(|c| c.key == *key)?;
        card.value.replace(['D', 'd'], "E").parse::<f64>().ok() // FITS allows 1.5D2 for 1.5E2
    })?;
    (seconds > 0.0 && seconds.is_finite()).then(|| format!("{}s", (seconds * 1e6).round() / 1e6))
}

#[cfg(test)]
mod capture_label_tests {
    use super::{capture_label, exposure_label, Card};

    #[test]
    fn formats_exposure() {
        let label = |cards: &[(&str, &str)]| {
            let card = |&(k, v): &(&str, &str)| Card { key: k.into(), value: v.into(), comment: String::new() };
            exposure_label(&cards.iter().map(card).collect::<Vec<_>>())
        };
        assert_eq!(label(&[("EXPOSURE", "10."), ("EXPTIME", "10.")]).as_deref(), Some("10s"));
        assert_eq!(label(&[("EXPOSURE", "0.50")]).as_deref(), Some("0.5s"));
        assert_eq!(label(&[("EXPTIME", "1.2D2")]).as_deref(), Some("120s"));
        assert_eq!(label(&[("EXPTIME", "n/a"), ("EXPOSURE", "60.0")]).as_deref(), Some("60s"));
        assert_eq!(label(&[("EXPTIME", "0")]), None);
        assert_eq!(label(&[("GAIN", "80")]), None);
    }

    #[test]
    fn reads_stamp_from_name() {
        let label = capture_label("Light_IC 434 Horsehead Nebula_60.0s_LP_20261220-002042.fit");
        assert_eq!(label.as_deref(), Some("20 Dec 00:20:42"));
    }

    #[test]
    fn ignores_names_without_valid_stamp() {
        for name in ["m42.fit", "", "Light_20261320-002042.fit", "Light_20261220-992042.fit", "né_2026.fit"] {
            assert_eq!(capture_label(name), None, "{name}");
        }
    }
}

type Msg = (u64, Result<Loaded, String>);

/// Thumbnails sent to the GPU per frame. Each is up to ~1.4 MB, so more would make scrolling stutter.
const MAX_UPLOADS_PER_FRAME: usize = 4;

/// Thumbnail result from the worker; `size` / `image` are None if the file could not be read / decoded.
struct ThumbMsg {
    gen: u64,
    path: PathBuf,
    size: Option<u64>,
    exposure: Option<String>,
    image: Option<egui::ColorImage>,
}

/// Decoded thumbnails waiting for upload. Kept short, so that after scrolling the newly
/// visible ones don't queue up behind many others.
const THUMB_BACKLOG: usize = 8;

/// Thumbnail files read at the same time. More would hold up every other use of the disk
/// (folder listings, the full image) and be slower on hard drives.
const THUMB_READERS: usize = 2;

/// Next thumbnail to load: from the first visible one downwards, then the ones above.
fn next_thumb(pending: &mut BTreeMap<usize, PathBuf>, first_visible: usize) -> Option<PathBuf> {
    let i = *pending.range(first_visible..).next().or_else(|| pending.iter().next())?.0;
    pending.remove(&i)
}

#[cfg(test)]
mod next_thumb_tests {
    use super::*;

    #[test]
    fn starts_at_first_visible_then_wraps() {
        let mut pending: BTreeMap<usize, PathBuf> = (0..5).map(|i| (i, PathBuf::from(i.to_string()))).collect();
        let mut next = |first| next_thumb(&mut pending, first).map(|p| p.display().to_string());
        assert_eq!(next(3).as_deref(), Some("3"));
        assert_eq!(next(1).as_deref(), Some("1")); // scrolled back up
        assert_eq!(next(3).as_deref(), Some("4"));
        assert_eq!(next(3).as_deref(), Some("0"));
        assert_eq!(next(3).as_deref(), Some("2"));
        assert_eq!(next(3), None);
    }
}

/// Let the UI thread go first when every core is busy decoding thumbnails.
fn lower_thread_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::*;
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

struct App {
    pending_dir: Option<PathBuf>,
    show_about: bool,
    dialog: Option<MessageDialog>,
    adding: Option<browse::AddFavorite>, // the "Add favorite" dialog
    import: Option<import::Import>, // the "Import folder" dialog
    moving: Option<move_to::MoveTo>, // the "Move to folder" dialog
    move_to: Option<move_to::Place>, // where it was browsing last time
    import_from: Option<PathBuf>,   // where it was browsing last time
    theme: Theme,
    tint_filter: SharedTintFilter,
    dir: Option<PathBuf>,
    files: Vec<PathBuf>,
    sel: Option<usize>,
    selected: HashSet<PathBuf>, // files checked for recycling
    highlight: HashSet<usize>,  // rows highlighted in the list
    anchor: usize,              // anchor row for shift-click ranges
    tex: Option<egui::TextureHandle>,
    cards: Vec<Card>,
    status: String,
    generation: Arc<AtomicU64>, // identifies the image to show; older ones needn't be loaded
    load_turn: Arc<Mutex<()>>,  // held while loading an image, so there is only one at a time
    loading: bool,
    zoom: f32,        // 1.0 = fit to window
    offset: egui::Vec2, // pan offset in screen pixels
    scale_pct: f32,   // actual on-screen scale, for display
    settings: settings::Settings,         // as they were saved last
    settings_path: Option<PathBuf>,       // None = don't save them
    settings_time: std::time::Instant,    // when they were saved
    favorites: Vec<PathBuf>,
    nicknames: settings::Nicknames, // of favorites
    tree_root: Option<PathBuf>, // the favorite shown in the folder tree
    restore_req: Option<Vec<PathBuf>>, // files to move from a rejects folder back to its parent
    children: HashMap<PathBuf, Option<Vec<PathBuf>>>, // sub-folders of expanded tree nodes (None = being listed)
    children_tx: Sender<(PathBuf, Vec<PathBuf>)>,
    children_rx: Receiver<(PathBuf, Vec<PathBuf>)>,
    fit_counts: HashMap<String, usize>, // FIT files per folder in the tree (normalised path)
    counts_tx: Sender<(PathBuf, usize)>,
    counts_rx: Receiver<(PathBuf, usize)>,
    scan_gen: u64, // identifies the latest folder scan
    scan_tx: Sender<(u64, Vec<PathBuf>)>,
    scan_rx: Receiver<(u64, Vec<PathBuf>)>,
    reveal: Option<PathBuf>,                  // expand tree down to this folder (and scroll to it)
    open_node: Option<String>,                // force this tree node open (normalised path)
    preview_zoom: u32,          // zoom-in percent for the Zoom Inspector panel
    preview_focus: egui::Vec2,  // focus point in image UV (0..1)
    thumb_mode: bool,
    thumb_size: f32, // longer side of a thumbnail image in points (slider)
    thumb_aspect: Option<f32>, // width / height of the folder's images (from the first one decoded)
    file_sizes: HashMap<PathBuf, u64>, // bytes, reported by the thumbnail worker
    exposures: HashMap<PathBuf, String>, // exposure times, reported by the thumbnail worker
    cols: usize,
    thumb_page_rows: usize, // visible thumbnail rows (for PageUp/PageDown)
    thumbs: HashMap<PathBuf, egui::TextureHandle>,
    thumb_failed: HashSet<PathBuf>,
    thumb_gen: Arc<AtomicU64>,
    thumbs_started: bool,
    thumbs_stopped: bool, // by the user
    thumb_worker: Option<std::thread::JoinHandle<()>>,
    scroll_thumb: bool,
    thumb_off: f32,
    thumb_first: Arc<AtomicUsize>, // first visible thumbnail, where the worker continues
    thumb_tx: SyncSender<ThumbMsg>,
    thumb_rx: Receiver<ThumbMsg>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

impl App {
    fn new(initial: Option<PathBuf>, preview_zoom: u32) -> Self {
        let (tx, rx) = channel();
        let (thumb_tx, thumb_rx) = sync_channel(THUMB_BACKLOG);
        let (children_tx, children_rx) = channel();
        let (counts_tx, counts_rx) = channel();
        let (scan_tx, scan_rx) = channel();
        App {
            pending_dir: initial,
            show_about: false,
            dialog: None,
            import: None,
            adding: None,
            moving: None,
            move_to: None,
            import_from: None,
            theme: Theme::default(),
            tint_filter: Default::default(),
            dir: None,
            files: vec![],
            sel: None,
            selected: HashSet::new(),
            highlight: HashSet::new(),
            anchor: 0,
            tex: None,
            cards: vec![],
            status: String::new(),
            generation: Default::default(),
            load_turn: Default::default(),
            loading: false,
            zoom: 1.0,
            offset: egui::Vec2::ZERO,
            scale_pct: 100.0,
            settings: Default::default(),
            settings_path: None,
            settings_time: std::time::Instant::now(),
            favorites: vec![],
            nicknames: Default::default(),
            tree_root: None,
            restore_req: None,
            children: HashMap::new(),
            children_tx,
            children_rx,
            fit_counts: HashMap::new(),
            counts_tx,
            counts_rx,
            scan_gen: 0,
            scan_tx,
            scan_rx,
            reveal: None,
            open_node: None,
            preview_zoom,
            preview_focus: egui::vec2(0.5, 0.5),
            thumb_mode: true,
            thumb_size: 220.0,
            thumb_aspect: None,
            file_sizes: HashMap::new(),
            exposures: HashMap::new(),
            cols: 1,
            thumb_page_rows: 1,
            thumbs: HashMap::new(),
            thumb_failed: HashSet::new(),
            thumb_gen: Arc::new(AtomicU64::new(0)),
            thumbs_started: false,
            thumbs_stopped: false,
            thumb_worker: None,
            scroll_thumb: false,
            thumb_off: 0.0,
            thumb_first: Arc::new(AtomicUsize::new(0)),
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
        // list the files in the background: a busy or sleeping disk must not freeze the window
        self.scan_gen += 1;
        let (gen, path, tx, ctx) = (self.scan_gen, dir.clone(), self.scan_tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send((gen, scan_dir(&path)));
            ctx.request_repaint();
        });
        self.generation.fetch_add(1, Ordering::SeqCst); // ignore an image of the previous folder that is still loading
        self.loading = true;
        // show it in the tree if it belongs to a favorite, preferably the current one
        let in_tree = self.tree_root.as_deref().is_some_and(|root| contains(root, &dir));
        if let Some(root) = self.favorite_of(&dir).filter(|_| !in_tree) {
            self.set_tree_root(Some(root));
        }
        self.reveal = Some(dir.clone());
        self.dir = Some(dir);
        self.thumb_mode = true; // a newly opened folder starts with its thumbnails
        self.reset_files();
    }

    /// Forget everything about the files of the open folder.
    fn reset_files(&mut self) {
        self.files.clear();
        self.sel = None;
        self.selected.clear();
        self.highlight.clear();
        self.preview_focus = egui::vec2(0.5, 0.5);
        self.thumb_gen.fetch_add(1, Ordering::SeqCst); // cancels running thumbnail worker
        self.thumbs.clear();
        self.thumb_failed.clear();
        self.thumb_aspect = None;
        self.file_sizes.clear();
        self.exposures.clear();
        self.thumbs_started = false;
        self.thumbs_stopped = false;
        self.tex = None;
        self.cards.clear();
        self.reset_view();
        self.status.clear();
    }

    /// List sub-folders in the background; the results arrive through `children_rx`.
    fn list_children(&self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let (tx, counts_tx, ctx) = (self.children_tx.clone(), self.counts_tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let mut to_count = paths.clone();
            for p in paths {
                let kids = list_subdirs(&p);
                to_count.extend(kids.iter().cloned());
                let _ = tx.send((p, kids));
                ctx.request_repaint();
            }
            // the numbers follow once all the names are known: they take longer
            let mut done = HashSet::new();
            for p in to_count.into_iter().filter(|p| done.insert(p.clone())) {
                let n = count_fits(&p);
                let _ = counts_tx.send((p, n));
                ctx.request_repaint();
            }
        });
    }

    /// Count the FIT files of one folder in the background.
    fn count_files(&self, dir: PathBuf, ctx: &egui::Context) {
        let (tx, ctx) = (self.counts_tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let n = count_fits(&dir);
            let _ = tx.send((dir, n));
            ctx.request_repaint();
        });
    }

    /// The files of the open folder are known, so its number in the tree is too.
    fn update_open_count(&mut self) {
        if let Some(dir) = &self.dir {
            self.fit_counts.insert(norm(dir), self.files.len());
        }
    }

    /// Text of a folder in the tree: its name and, if it has any, the number of FIT files.
    fn tree_label(&self, path: &Path) -> String {
        match self.fit_counts.get(&norm(path)) {
            Some(&n) if n > 0 => format!("{} ({n})", folder_label(path)),
            _ => folder_label(path),
        }
    }

    /// Add a sub-folder that may be missing from the tree, without selecting it.
    /// `unfold` also opens its parent, so that it can be seen.
    fn show_in_tree(&mut self, folder: &Path, unfold: bool, ctx: &egui::Context) {
        let (Some(parent), target) = (folder.parent().map(norm), norm(folder)) else { return };
        let outdated = self.children.iter().filter(|(k, kids)| {
            let listed = kids.as_ref().is_some_and(|kids| kids.iter().any(|k| norm(k) == target));
            norm(k) == parent && !listed
        });
        let outdated: Vec<PathBuf> = outdated.map(|(k, _)| k.clone()).collect();
        if !outdated.is_empty() {
            self.list_children(outdated, ctx);
        }
        if unfold {
            self.open_node = Some(parent);
        }
    }

    /// Can the tree still get to `target`? False if a folder on the way isn't listed (e.g. hidden).
    fn can_reveal(&self, target: &Path) -> bool {
        let Some(root) = self.tree_root.as_deref().map(norm) else { return false };
        let mut chain: Vec<String> = target.ancestors().map(norm).collect(); // target first
        // the parent of a network share is the computer
        if let Some((server, _)) = chain.iter().rfind(|c| !c.is_empty()).and_then(|c| c.rsplit_once('\\')) {
            if network::is_server(Path::new(server)) {
                chain.push(server.to_string());
            }
        }
        let Some(end) = chain.iter().position(|c| *c == root) else { return false };
        chain.truncate(end + 1); // folders above the root don't matter
        !self.children.iter().any(|(parent, kids)| {
            let (Some(kids), np) = (kids, norm(parent)) else { return false };
            match chain.iter().position(|c| *c == np) {
                Some(i) if i > 0 => !kids.iter().any(|k| norm(k) == chain[i - 1]),
                _ => false,
            }
        })
    }

    fn select(&mut self, i: usize, ctx: &egui::Context) {
        self.sel = Some(i);
        self.scroll_thumb = true; // keep the selected file in view in the thumbnail grid
        ctx.request_repaint();
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.loading = true;
        let (latest, turn) = (self.generation.clone(), self.load_turn.clone());
        let (path, tx, ctx) = (self.files[i].clone(), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            if let Some(r) = load_if_wanted(&path, &turn, &|| latest.load(Ordering::SeqCst) != gen) {
                let _ = tx.send((gen, r));
                ctx.request_repaint();
            }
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

    /// Full view: reject (check) or keep (uncheck) the current image, then go to the next one.
    fn mark_and_advance(&mut self, reject: bool, ctx: &egui::Context) {
        let Some(i) = self.sel else { return };
        let path = self.files[i].clone();
        if reject {
            self.selected.insert(path);
        } else {
            self.selected.remove(&path);
        }
        if i + 1 < self.files.len() {
            self.select_only(i + 1, ctx);
        }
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
        if self.thumbs_started || self.thumbs_stopped {
            return;
        }
        self.thumbs_started = true;
        let gen = self.thumb_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let cur = self.thumb_gen.clone();
        let pending: BTreeMap<usize, PathBuf> = self
            .files
            .iter()
            .enumerate()
            .filter(|(_, p)| !self.thumbs.contains_key(*p))
            .map(|(i, p)| (i, p.clone()))
            .collect();
        let first = self.thumb_first.clone();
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
            let Ok(pool) = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .stack_size(WORKER_STACK)
                .start_handler(|_| lower_thread_priority())
                .build()
            else {
                return;
            };
            let pending = Mutex::new(pending);
            let readers: [Mutex<()>; THUMB_READERS] = Default::default();
            let cancelled = || cur.load(Ordering::Relaxed) != gen;
            pool.broadcast(|worker| {
                while !cancelled() {
                    // choose the file only once it is this worker's turn to read, so the choice is up to date
                    let reading = readers[worker.index() % THUMB_READERS].lock().unwrap();
                    let next = next_thumb(&mut pending.lock().unwrap(), first.load(Ordering::Relaxed));
                    let Some(path) = next.filter(|_| !cancelled()) else { return };
                    let bytes = std::fs::read(&path).ok();
                    drop(reading);

                    let loaded = match bytes.as_deref().map(|b| process_with(b, THUMB, &cancelled)) {
                        Some(Err(e)) if e == "cancelled" => return,
                        Some(Ok(l)) => Some(l),
                        _ => None,
                    };
                    let exposure = loaded.as_ref().and_then(|l| exposure_label(&l.cards));
                    let image = loaded.map(|l| l.image);
                    let size = bytes.map(|b| b.len() as u64);
                    if tx.send(ThumbMsg { gen, path, size, exposure, image }).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            });
        }));
    }

    /// Stop loading thumbnails, until the folder is refreshed or another one is opened.
    fn stop_thumbs(&mut self) {
        self.thumb_gen.fetch_add(1, Ordering::SeqCst); // cancels the worker
        self.thumbs_started = false;
        self.thumbs_stopped = true;
    }

    /// File path, navigation and selection above the full image.
    fn full_toolbar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let path = self.sel.map(|i| self.files[i].clone());
        egui::Frame::none()
            .inner_margin(egui::Margin { left: GRID_MARGIN, right: 0.0, top: 6.0, bottom: 6.0 })
            .show(ui, |ui| {
                path_header(ui, path.as_deref(), |_| {});
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new("Back").small()).tip("Back to the thumbnails (Esc)").clicked() {
                        self.thumb_mode = true;
                        self.scroll_thumb = true;
                    }
                    let Some(i) = self.sel else { return };
                    let n = self.files.len();
                    ui.add_space(12.0);
                    if ui.add_enabled(i > 0, egui::Button::new("Previous").small()).clicked() {
                        self.select_only(i - 1, ctx);
                    }
                    if ui.add_enabled(i + 1 < n, egui::Button::new("Next").small()).clicked() {
                        self.select_only(i + 1, ctx);
                    }
                    ui.weak(format!("{} of {n}", i + 1));
                    ui.add_space(12.0);
                    let mut checked = self.selected.contains(&self.files[i]);
                    if ui.checkbox(&mut checked, "Select").changed() {
                        self.toggle(i);
                    }
                    ui.add_space(12.0);
                    let button = |ui: &mut egui::Ui, text, tip| {
                        ui.add(egui::Button::new(text).small()).tip(tip).clicked()
                    };
                    if button(ui, "R - Reject", "Select this image and go to the next one") {
                        self.mark_and_advance(true, ctx);
                    }
                    if button(ui, "K - Keep", "Unselect this image and go to the next one") {
                        self.mark_and_advance(false, ctx);
                    }
                    if self.tex.is_some() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(8.0);
                            ui.weak(format!("{:.0}%", self.scale_pct));
                        });
                    }
                });
            });
    }

    /// Folder path and selection buttons above the thumbnail grid.
    fn thumb_toolbar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, recycle: &mut bool) {
        let mut refresh = false;
        egui::Frame::none()
            .inner_margin(egui::Margin { left: GRID_MARGIN, right: 0.0, top: 6.0, bottom: 6.0 })
            .show(ui, |ui| {
                path_header(ui, self.dir.as_deref(), |ui| {
                    refresh = refresh_icon(ui, self.dir.is_some()).clicked();
                });
                ui.horizontal(|ui| {
                    let n = self.selected.len();
                    let all = n == self.files.len();
                    if ui.add_enabled(!all, egui::Button::new("Select all").small()).clicked() {
                        self.selected = self.files.iter().cloned().collect();
                    }
                    if ui.add_enabled(n > 0, egui::Button::new("Select none").small()).clicked() {
                        self.selected.clear();
                    }
                    let text = egui::RichText::new(format!("Move {n} to rejects…")).color(DANGER);
                    if ui.add_enabled(n > 0, egui::Button::new(text).small()).clicked() {
                        *recycle = true;
                    }
                    if ui.add_enabled(n > 0, egui::Button::new(format!("Move {n} to folder…")).small()).clicked() {
                        self.ask_move_to(ctx);
                    }
                });
            });
        if refresh {
            self.thumbs_stopped = false;
            self.refresh_files(ctx);
        }
    }

    fn thumb_grid(
        &mut self,
        ui: &mut egui::Ui,
        clicked: &mut Option<(usize, egui::Modifiers)>,
        toggled: &mut Option<usize>,
        open_full: &mut bool,
    ) {
        use egui::{pos2, vec2, Align2, FontId, Rect, Sense, Stroke};

        // cards hug the image, so their shape follows the folder's image orientation
        let aspect = self.thumb_aspect.unwrap_or(9.0 / 16.0).clamp(0.4, 2.5);
        let img = if aspect < 1.0 {
            vec2(self.thumb_size * aspect, self.thumb_size)
        } else {
            vec2(self.thumb_size, self.thumb_size / aspect)
        }
        .round();
        let card = img + vec2(2.0 * CARD_PAD, CARD_PAD + CARD_CAPTION);
        let (cell_w, cell_h) = (card.x + CARD_GAP, card.y + CARD_GAP);
        let rect = ui.available_rect_before_wrap();
        let avail_w = rect.width() - 14.0; // leave room for the scrollbar
        let cols = (((avail_w - GRID_MARGIN + CARD_GAP) / cell_w).floor() as usize).max(1);
        self.cols = cols;
        self.thumb_page_rows = ((rect.height() / cell_h).floor() as usize).max(1);
        let n = self.files.len();
        let rows = (n + cols - 1) / cols;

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
        let orig = style_scrollbar(ui);
        let out = sa.show_rows(ui, cell_h, rows, |ui, range| {
            restore_widget_bg(ui, &orig);
            self.thumb_first.store(range.start * cols, Ordering::Relaxed);
            for r in range {
                let (row_rect, _) = ui.allocate_exact_size(vec2(avail_w, cell_h), Sense::hover());
                for col in 0..cols {
                    let i = r * cols + col;
                    if i >= n {
                        break;
                    }
                    let path = &self.files[i];
                    let cell = Rect::from_min_size(row_rect.min + vec2(GRID_MARGIN + col as f32 * cell_w, 0.0), card);
                    let resp = ui.interact(cell, ui.id().with(("thumb", i)), Sense::click());
                    let cb = Rect::from_min_size(cell.min + vec2(10.0, 12.0), vec2(18.0, 18.0));
                    let cresp = ui.interact(cb, ui.id().with(("chk", i)), Sense::click());

                    let hl = self.highlight.contains(&i) || (self.highlight.is_empty() && self.sel == Some(i));
                    let checked = self.selected.contains(path);
                    let painter = ui.painter_at(cell);
                    let bg = if hl {
                        Color32::from_gray(64)
                    } else if resp.hovered() {
                        Color32::from_gray(48)
                    } else {
                        Color32::from_gray(34)
                    };
                    painter.rect_filled(cell, 4.0, bg);
                    // blue border = checked, gray border = the current image
                    let border = if checked {
                        Some(ACCENT)
                    } else if self.sel == Some(i) {
                        Some(Color32::from_gray(150))
                    } else {
                        None
                    };
                    if let Some(color) = border {
                        painter.rect_stroke(cell.shrink(0.75), 4.0, Stroke::new(1.5_f32, color));
                    }

                    // thumbnail
                    let area = Rect::from_min_size(cell.min + vec2(CARD_PAD, CARD_PAD), img);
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
                    painter.rect_filled(cb, 3.0, Color32::from_black_alpha(150));
                    painter.rect_stroke(cb, 3.0, Stroke::new(1.5_f32, Color32::from_gray(220)));
                    if checked {
                        painter.add(egui::Shape::line(
                            vec![cb.min + vec2(4.0, 9.5), cb.min + vec2(7.5, 13.5), cb.min + vec2(14.0, 4.5)],
                            Stroke::new(2.0_f32, Color32::WHITE),
                        ));
                    }

                    // caption: capture time (or file name), then file size and exposure time (or a problem)
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let caption = |text: String, size: f32, color: Color32, y: f32| {
                        let mut job =
                            egui::text::LayoutJob::simple(text, FontId::proportional(size), color, img.x);
                        job.wrap.max_rows = 1;
                        job.wrap.break_anywhere = true;
                        let galley = ui.fonts(|f| f.layout_job(job));
                        painter.galley(pos2(area.min.x, area.max.y + y), galley, color);
                    };
                    caption(capture_label(&name).unwrap_or_else(|| name.clone()), 13.0, PANEL_TEXT, 3.0);
                    if self.thumb_failed.contains(path) {
                        caption("Cannot read".to_string(), 11.5, DANGER, 20.0);
                    } else {
                        if let Some(&bytes) = self.file_sizes.get(path) {
                            let text = format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0));
                            caption(text, 11.5, Color32::from_gray(140), 20.0);
                        }
                        if let Some(exposure) = self.exposures.get(path) {
                            painter.text(
                                pos2(area.max.x, area.max.y + 20.0),
                                Align2::RIGHT_TOP,
                                exposure,
                                FontId::proportional(11.5),
                                Color32::from_gray(140),
                            );
                        }
                    }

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
                    resp.tip(name);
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

        self.scan_gen += 1; // supersedes a scan that is still running
        self.files = scan_dir(&dir);
        self.update_open_count();
        let present: HashSet<PathBuf> = self.files.iter().cloned().collect();
        self.selected.retain(|p| present.contains(p));
        self.thumbs.retain(|p, _| present.contains(p));
        self.thumb_failed.retain(|p| present.contains(p));
        self.file_sizes.retain(|p, _| present.contains(p));
        self.exposures.retain(|p, _| present.contains(p));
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

    fn add_favorite(&mut self, p: PathBuf) {
        if !self.favorites.iter().any(|f| norm(f) == norm(&p)) {
            self.favorites.push(p);
            self.check_tree_root();
        }
    }

    fn remove_favorite(&mut self, p: &Path) {
        let np = norm(p);
        self.favorites.retain(|f| norm(f) != np);
        self.nicknames.remove(&np);
        self.check_tree_root();
    }

    /// An empty nickname removes it.
    fn set_nickname(&mut self, favorite: &Path, nickname: &str) {
        let nickname = nickname.replace(char::is_control, " "); // it is saved on one line
        match nickname.trim() {
            "" => self.nicknames.remove(&norm(favorite)),
            nickname => self.nicknames.insert(norm(favorite), nickname.to_string()),
        };
    }

    /// Name of a favorite in the list, with its nickname: "M 33 (Best)".
    fn favorite_label(&self, favorite: &Path) -> String {
        match self.nicknames.get(&norm(favorite)) {
            Some(nickname) => format!("{} ({nickname})", folder_label(favorite)),
            None => folder_label(favorite),
        }
    }

    /// The innermost favorite that contains `dir`.
    fn favorite_of(&self, dir: &Path) -> Option<PathBuf> {
        self.favorites.iter().filter(|f| contains(f, dir)).max_by_key(|f| norm(f).len()).cloned()
    }

    fn set_tree_root(&mut self, root: Option<PathBuf>) {
        self.open_node = root.as_deref().map(norm); // unfold it
        self.tree_root = root;
    }

    /// If the favorite in the tree is gone, show the one with the open folder, or else the first one.
    fn check_tree_root(&mut self) {
        let valid = self.tree_root.as_deref().is_some_and(|r| self.favorites.iter().any(|f| norm(f) == norm(r)));
        if !valid {
            let current = self.dir.as_deref().and_then(|d| self.favorite_of(d));
            self.set_tree_root(current.or_else(|| self.favorites.first().cloned()));
        }
    }

    /// Show a favorite in the tree and open it.
    fn select_favorite(&mut self, dir: PathBuf, ctx: &egui::Context) {
        self.set_tree_root(Some(dir.clone()));
        self.set_dir(dir, ctx);
    }

    /// Move files out of the current "rejects" folder into its parent folder.
    fn restore_files(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let Some(parent) = self.dir.as_deref().and_then(|d| d.parent()).map(|p| p.to_path_buf()) else {
            return;
        };
        if let Err(e) = move_files(&parent, &paths) {
            self.show_error("Move failed", format!("Some files could not be moved:\n{e}"));
        }
        self.count_files(parent, ctx);
        self.refresh_files(ctx); // moved files drop out of the list
    }

    fn show_error(&mut self, title: &'static str, text: String) {
        self.dialog = Some(MessageDialog { title, text, ..Default::default() });
    }

    /// Close the message dialog and, if it was confirmed, do what it asked about.
    fn answer_dialog(&mut self, confirmed: bool, ctx: &egui::Context) {
        ctx.request_repaint(); // without the backdrop, or it would swallow the next click
        if confirmed && self.dialog.as_ref().is_some_and(|d| d.checking.is_some()) {
            return; // not before the user has seen the warning
        }
        let Some(mut dialog) = self.dialog.take().filter(|_| confirmed) else { return };
        match dialog.action.clone() {
            Some(DialogAction::MoveToRejects(paths)) => self.reject_files(paths, ctx),
            Some(DialogAction::RecycleFolder(dir)) => self.recycle_folder(dir, ctx),
            Some(DialogAction::RemoveFavorite(dir)) => self.remove_favorite(&dir),
            Some(DialogAction::SetNickname(dir)) => self.set_nickname(&dir, &dialog.input.unwrap_or_default()),
            Some(action @ (DialogAction::RenameFolder(_) | DialogAction::NewFolder(_))) => {
                let name = dialog.input.clone().unwrap_or_default();
                let result = match &action {
                    DialogAction::NewFolder(parent) => self.new_folder(parent, name.trim(), ctx),
                    DialogAction::RenameFolder(dir) => self.rename_folder(dir, name.trim()),
                    _ => Ok(()),
                };
                if let Err(e) = result {
                    dialog.error = Some(e); // keep asking
                    dialog.focused = false;
                    self.dialog = Some(dialog);
                }
            }
            None => {}
        }
    }

    fn ask_remove_favorite(&mut self, dir: PathBuf) {
        self.dialog = Some(MessageDialog {
            title: "Remove favorite",
            text: format!("Remove \"{}\" from the favorites?\nThe folder itself is not deleted.", folder_label(&dir)),
            action: Some(DialogAction::RemoveFavorite(dir)),
            ..Default::default()
        });
    }

    fn ask_nickname(&mut self, favorite: PathBuf) {
        self.dialog = Some(MessageDialog {
            title: "Nickname",
            text: format!("Nickname for \"{}\" (leave it empty for none):", favorite.display()),
            input: Some(self.nicknames.get(&norm(&favorite)).cloned().unwrap_or_default()),
            action: Some(DialogAction::SetNickname(favorite)),
            ..Default::default()
        });
    }

    fn ask_new_folder(&mut self, parent: PathBuf) {
        self.dialog = Some(MessageDialog {
            title: "New folder",
            text: format!("Name of the new folder in \"{}\":", parent.display()),
            input: Some("New folder".into()),
            action: Some(DialogAction::NewFolder(parent)),
            ..Default::default()
        });
    }

    /// Create a folder and show it in the tree, without selecting it.
    fn new_folder(&mut self, parent: &Path, name: &str, ctx: &egui::Context) -> Result<(), String> {
        check_folder_name(name)?;
        let folder = parent.join(name);
        std::fs::create_dir(&folder).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => format!("\"{name}\" already exists"),
            _ => format!("Could not create the folder: {e}"),
        })?;
        self.show_in_tree(&folder, true, ctx);
        Ok(())
    }

    fn ask_rename_folder(&mut self, dir: PathBuf) {
        self.dialog = Some(MessageDialog {
            title: "Rename folder",
            text: format!("New name for \"{}\":", dir.display()),
            input: Some(folder_label(&dir)),
            action: Some(DialogAction::RenameFolder(dir)),
            ..Default::default()
        });
    }

    /// Windows can't rename or recycle a folder while files in it are open, so stop loading
    /// thumbnails and wait (briefly) for the files being read.
    fn stop_reading(&mut self, dir: &Path) {
        // a file picker may have made it the working directory, which blocks it too
        if let Some(exe_dir) = std::env::current_exe().ok().as_deref().and_then(Path::parent) {
            let _ = std::env::set_current_dir(exe_dir);
        }
        if !self.dir.as_deref().is_some_and(|d| contains(dir, d)) {
            return;
        }
        self.thumb_gen.fetch_add(1, Ordering::SeqCst); // cancels the worker
        self.thumbs_started = false; // it starts again with whatever is left to load
        let start = std::time::Instant::now();
        while self.thumb_worker.as_ref().is_some_and(|w| !w.is_finished()) && start.elapsed().as_secs() < 3 {
            while self.thumb_rx.try_recv().is_ok() {} // it may be waiting to hand over a result
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn rename_folder(&mut self, old: &Path, name: &str) -> Result<(), String> {
        check_folder_name(name)?;
        let new = old.with_file_name(name);
        if new == old {
            return Ok(());
        }
        // a different spelling of the same name (upper / lower case) is fine
        if norm(&new) != norm(old) && new.exists() {
            return Err(format!("\"{name}\" already exists"));
        }
        self.stop_reading(old);
        rename_retrying(old, &new).map_err(|e| format!("Could not rename the folder: {e}"))?;
        self.folder_moved(old, &new);
        for kids in self.children.values_mut().flatten() {
            if let Some(kid) = kids.iter_mut().find(|k| norm(k) == norm(old)) {
                *kid = new.clone();
                kids.sort_by_key(|p| folder_label(p).to_lowercase());
            }
        }
        if self.tree_root.as_deref() == Some(new.as_path()) {
            self.open_node = Some(norm(&new));
        }
        Ok(())
    }

    /// Make everything that refers to a folder follow it to its new path.
    fn folder_moved(&mut self, old: &Path, new: &Path) {
        let moved = |p: &Path| moved_path(p, old, new);
        for f in &mut self.favorites {
            if let Some(p) = moved(f) {
                if let Some(nickname) = self.nicknames.remove(&norm(f)) {
                    self.nicknames.entry(norm(&p)).or_insert(nickname);
                }
                *f = p;
            }
        }
        if let Some(root) = self.tree_root.as_deref().and_then(moved) {
            self.tree_root = Some(root);
        }
        // sub-folders are listed again under their new path
        self.children.retain(|k, _| !contains(old, k));
        let count = self.fit_counts.remove(&norm(old));
        self.fit_counts.retain(|k, _| !contains(old, Path::new(k)));
        if let Some(n) = count {
            self.fit_counts.insert(norm(new), n);
        }

        if let Some(dir) = self.dir.as_deref().and_then(moved) {
            self.dir = Some(dir.clone());
            self.reveal = Some(dir);
            self.selected.clear(); // the ticks are not carried over
            for f in &mut self.files {
                *f = moved(f).unwrap_or_else(|| f.clone());
            }
            fn rekey<T>(map: &mut HashMap<PathBuf, T>, moved: impl Fn(&Path) -> Option<PathBuf>) {
                *map = map.drain().map(|(k, v)| (moved(&k).unwrap_or(k), v)).collect();
            }
            rekey(&mut self.thumbs, moved);
            rekey(&mut self.file_sizes, moved);
            rekey(&mut self.exposures, moved);
            self.thumb_failed = self.thumb_failed.drain().map(|p| moved(&p).unwrap_or(p)).collect();
        }
    }

    fn start_import(&mut self, source: PathBuf, moving: bool, ctx: &egui::Context) {
        if moving {
            self.stop_reading(&source);
        }
        if let Some(import) = &mut self.import {
            import.start(source, moving, ctx);
        }
    }

    /// Show an imported folder in the tree, without selecting it.
    fn finish_import(&mut self, done: import::Imported, ctx: &egui::Context) {
        let title = self.import.as_ref().map_or("Import folder", |i| i.title());
        self.close_import();
        let was_inside = done.moved && self.dir.as_deref().is_some_and(|d| contains(&done.source, d));
        if done.moved {
            self.folder_moved(&done.source, &done.target);
            for kids in self.children.values_mut().flatten() {
                kids.retain(|k| norm(k) != norm(&done.source));
            }
        }
        self.show_in_tree(&done.target, true, ctx);
        if done.merged {
            // both may have been favorites
            let mut seen = HashSet::new();
            self.favorites.retain(|f| seen.insert(norm(f)));
            // list and count again what is known of the target
            let mut known: Vec<PathBuf> =
                self.children.keys().filter(|k| contains(&done.target, k)).cloned().collect();
            known.push(done.target.clone());
            self.list_children(known, ctx);
        }
        if let Some(dir) = self.dir.clone() {
            if done.merged && was_inside {
                self.set_dir(dir, ctx); // files may have got another name
            } else if contains(&done.target, &dir) || contains(&done.source, &dir) {
                self.refresh_files(ctx);
            }
        }
        if let Some(note) = done.note {
            self.show_error(title, note);
        }
    }

    fn close_import(&mut self) {
        if let Some(location) = self.import.take().and_then(|i| i.import_location()) {
            self.import_from = location;
        }
    }

    /// Is an import or a move of files going on?
    fn importing(&self) -> bool {
        self.import.as_ref().is_some_and(|i| i.running()) || self.moving.as_ref().is_some_and(|m| m.running())
    }

    /// Ask before moving a whole folder to the Windows Recycle Bin.
    /// Warns about files in it that Fitsy doesn't show.
    fn ask_recycle_folder(&mut self, dir: PathBuf, ctx: &egui::Context) {
        let (tx, checking) = channel();
        let (folder, ctx) = (dir.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(OtherFiles::find(&folder).warning());
            ctx.request_repaint();
        });
        self.dialog = Some(MessageDialog {
            checking: Some(checking),
            title: "Move to Recycle Bin",
            text: format!("Move the folder \"{}\" and everything in it to the Recycle Bin?", dir.display()),
            action: Some(DialogAction::RecycleFolder(dir)),
            ..Default::default()
        });
    }

    fn recycle_folder(&mut self, dir: PathBuf, ctx: &egui::Context) {
        self.stop_reading(&dir);
        if let Err(e) = trash::delete(&dir) {
            self.show_error("Move to Recycle Bin failed", e.to_string());
            return;
        }
        let nr = norm(&dir);
        let inside = |p: &Path| {
            let n = norm(p);
            n == nr || is_ancestor(&nr, &n)
        };
        // forget cached listings of the folder and of its parent
        self.children.retain(|k, _| !inside(k.as_path()));
        self.fit_counts.retain(|k, _| !inside(Path::new(k)));
        if let Some(parent) = dir.parent() {
            self.list_children(vec![parent.to_path_buf()], ctx);
        }
        let before = self.favorites.len();
        self.favorites.retain(|f| !inside(f.as_path()));
        self.nicknames.retain(|k, _| !inside(Path::new(k)));
        if self.favorites.len() != before {
            self.check_tree_root();
        }
        // if we were looking at the deleted folder, go up to its parent, or to another favorite
        if self.dir.as_deref().map(inside).unwrap_or(false) {
            let parent = dir.parent().filter(|p| self.favorite_of(p).is_some()).map(Path::to_path_buf);
            if let Some(next) = parent.or_else(|| self.tree_root.clone()) {
                self.set_dir(next, ctx);
            } else {
                self.scan_gen += 1; // ignore results that are still on their way
                self.generation.fetch_add(1, Ordering::SeqCst);
                self.loading = false;
                self.dir = None;
                self.reset_files();
            }
        }
    }

    fn refresh_tree(&mut self, ctx: &egui::Context) {
        // the old listings stay visible until the new ones arrive
        self.list_children(self.children.keys().cloned().collect(), ctx);
    }

    /// One (lazily expanded) folder in the tree.
    fn tree_node(
        &mut self,
        ui: &mut egui::Ui,
        path: &Path,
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
        let (is_top, is_server) = (is_top(path), network::is_server(path));
        let is_root = self.tree_root.as_deref().is_some_and(|root| norm(root) == np); // the first one

        state
            .show_header(ui, |ui| {
                let mut r = ui.selectable_label(is_cur, self.tree_label(path));
                if is_root {
                    r = r.tip(path.display().to_string());
                }
                if r.clicked() {
                    *picked = Some(path.to_path_buf());
                }
                if scroll_here {
                    r.scroll_to_me(Some(egui::Align::Center));
                    // done once it is in view (its parents may still be unfolding)
                    if ui.clip_rect().y_range().contains(r.rect.center().y) {
                        self.reveal = None;
                    }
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
                    if !is_server {
                        ui.separator();
                        if ui.button("New Folder…").clicked() {
                            self.ask_new_folder(path.to_path_buf());
                            ui.close_menu();
                        }
                        if ui.button("Import Folder…").clicked() {
                            self.import = Some(import::Import::new(path.to_path_buf(), self.import_from.clone(), ui.ctx()));
                            ui.close_menu();
                        }
                    }
                    if !is_top {
                        if ui.button("Rename…").clicked() {
                            self.ask_rename_folder(path.to_path_buf());
                            ui.close_menu();
                        }
                        if ui.button("Move or Copy…").clicked() {
                            self.import = Some(import::Import::send(path.to_path_buf(), ui.ctx()));
                            ui.close_menu();
                        }
                        let recycle = ui.add_enabled(!network::is_remote(path), egui::Button::new("Move to Recycle Bin…"));
                        if recycle.disabled_tip(NO_RECYCLE_BIN).clicked() {
                            self.ask_recycle_folder(path.to_path_buf(), ui.ctx());
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    if ui.button("Open in File Explorer").clicked() {
                        if let Err(e) = open_in_file_manager(path) {
                            self.show_error("Cannot open folder", format!("{}\n{e}", path.display()));
                        }
                        ui.close_menu();
                    }
                });
            })
            .body(|ui| {
                if !self.children.contains_key(path) {
                    self.children.insert(path.to_path_buf(), None);
                    self.list_children(vec![path.to_path_buf()], ui.ctx());
                }
                let Some(kids) = self.children[path].clone() else {
                    ui.weak("Loading…");
                    return;
                };
                for k in kids {
                    self.tree_node(ui, &k, picked, fav_req);
                }
            });
    }

    fn toggle(&mut self, i: usize) {
        let p = self.files[i].clone();
        if !self.selected.remove(&p) {
            self.selected.insert(p);
        }
    }

    /// The checked files, in the order of the thumbnails.
    fn selected_files(&self) -> Vec<PathBuf> {
        self.files.iter().filter(|p| self.selected.contains(*p)).cloned().collect()
    }

    /// Ask for a folder to move the checked files to.
    fn ask_move_to(&mut self, ctx: &egui::Context) {
        let files = self.selected_files();
        if !files.is_empty() {
            // where it was last time, if files can be moved there from here; or next to this folder
            let dir = self.dir.clone().unwrap_or_default();
            let usable = |p: &move_to::Place| norm(&p.1) != norm(&dir) && move_to::same_drive(&dir, &p.1);
            let near = || dir.parent().map(|d| (Some(d.to_path_buf()), d.to_path_buf()));
            let start = self.move_to.clone().filter(usable).or_else(near);
            self.moving = Some(move_to::MoveTo::new(files, start, ctx));
        }
    }

    fn close_move_to(&mut self, dest: Option<PathBuf>, ctx: &egui::Context) {
        if let Some(moving) = self.moving.take() {
            self.move_to = moving.place(dest);
        }
        ctx.request_repaint(); // without the backdrop, or it would swallow the next click
    }

    fn finish_move_to(&mut self, moved: move_to::Moved, ctx: &egui::Context) {
        self.close_move_to(Some(moved.dest.clone()), ctx);
        self.drop_moved_files(ctx);
        if let Some(message) = moved.message() {
            self.show_error("Move to folder", message);
        }
        self.count_files(moved.dest, ctx);
    }

    /// Ask before moving the checked files to the "rejects" folder.
    fn ask_reject_selected(&mut self) {
        let paths = self.selected_files();
        if paths.is_empty() {
            return;
        }
        let what = if paths.len() == 1 { "1 selected file".into() } else { format!("{} selected files", paths.len()) };
        self.dialog = Some(MessageDialog {
            title: "Move to rejects",
            text: format!("Move {what} to the \"rejects\" folder?"),
            action: Some(DialogAction::MoveToRejects(paths)),
            ..Default::default()
        });
    }

    fn reject_files(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let rejects = self.dir.as_ref().map(|d| d.join("rejects"));
        let existed = rejects.as_ref().is_some_and(|r| r.exists());
        let result = move_to_rejects(self.dir.as_deref(), &paths);
        if let Some(rejects) = rejects.filter(|r| r.exists()) {
            self.show_in_tree(&rejects, !existed, ctx);
            self.count_files(rejects, ctx);
        }
        if let Err(e) = result {
            self.show_error("Move failed", format!("Some files could not be moved:\n{e}"));
        }
        self.drop_moved_files(ctx);
    }

    /// Forget the files that are no longer in the open folder.
    fn drop_moved_files(&mut self, ctx: &egui::Context) {
        let cur = self.sel.map(|i| self.files[i].clone());
        let old = self.sel.unwrap_or(0);
        // keep whatever is still on disk (robust even if some deletes failed)
        self.files.retain(|p| p.exists());
        self.update_open_count();
        self.selected.retain(|p| p.exists());
        self.thumbs.retain(|p, _| p.exists());
        self.thumbs_started = false; // the worker's list no longer matches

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

impl App {
    fn current_settings(&self) -> settings::Settings {
        let mut settings = self.settings.clone(); // window and panels: see read_layout()
        settings.theme = self.theme;
        settings.last_folder = self.dir.clone().or(settings.last_folder);
        settings.favorites = Some(self.favorites.clone());
        settings.nicknames = self.nicknames.clone();
        settings.favorite = self.tree_root.clone();
        settings.import_folder = self.import_from.clone();
        settings.zoom = Some(self.preview_zoom);
        settings
    }

    fn save_settings(&mut self, settings: settings::Settings) {
        let Some(path) = self.settings_path.as_ref().filter(|_| settings != self.settings) else { return };
        let mut text = settings.clone();
        if (&settings.favorites, &settings.nicknames) == (&self.settings.favorites, &self.settings.nicknames) {
            // another Fitsy window may have changed them
            if let Some(saved) = settings::Settings::load(path).ok().filter(|s| s.favorites.is_some()) {
                (text.favorites, text.nicknames) = (saved.favorites, saved.nicknames);
            }
        }
        self.settings_time = std::time::Instant::now();
        match text.save(path) {
            Ok(()) => self.settings = settings,
            Err(e) => self.status = format!("Could not save settings.cfg: {e}"), // tries again
        }
    }

    /// Save the settings when something has changed, but not in every frame while a window or
    /// panel is being resized.
    fn update_settings(&mut self, ctx: &egui::Context) {
        const PAUSE: std::time::Duration = std::time::Duration::from_secs(1);
        let mut settings = self.current_settings();
        settings.read_layout(ctx);
        if self.settings_path.is_some() && settings != self.settings {
            if self.settings_time.elapsed() >= PAUSE || ctx.input(|i| i.viewport().close_requested()) {
                self.save_settings(settings);
            } else {
                ctx.request_repaint_after(PAUSE);
            }
        }
    }
}

impl eframe::App for App {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let settings = self.current_settings();
        self.save_settings(settings);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(d) = self.pending_dir.take() {
            self.set_dir(d, ctx);
        }

        // folder listings from the background
        while let Ok((path, kids)) = self.children_rx.try_recv() {
            if let Some(entry) = self.children.get_mut(&path) {
                *entry = Some(kids);
            }
        }
        while let Ok((path, n)) = self.counts_rx.try_recv() {
            self.fit_counts.insert(norm(&path), n);
        }
        while let Ok((gen, files)) = self.scan_rx.try_recv() {
            if gen != self.scan_gen {
                continue;
            }
            self.files = files;
            self.update_open_count();
            if self.files.is_empty() {
                self.loading = false;
            } else {
                self.select_only(0, ctx);
            }
        }

        // results from the loader thread (ignore stale ones)
        while let Ok((gen, res)) = self.rx.try_recv() {
            if gen != self.generation.load(Ordering::SeqCst) {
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
        while let Ok(ThumbMsg { gen, path: p, size, exposure, image }) = self.thumb_rx.try_recv() {
            if gen != self.thumb_gen.load(Ordering::SeqCst) {
                continue;
            }
            if let Some(size) = size {
                self.file_sizes.insert(p.clone(), size);
            }
            if let Some(exposure) = exposure {
                self.exposures.insert(p.clone(), exposure);
            }
            match image {
                Some(ci) => {
                    if self.thumb_aspect.is_none() && ci.size[1] > 0 {
                        self.thumb_aspect = Some(ci.size[0] as f32 / ci.size[1] as f32);
                        self.scroll_thumb = true; // card size changes: keep the selection in view
                    }
                    let t = ctx.load_texture("thumb", ci, egui::TextureOptions::LINEAR);
                    self.thumbs.insert(p, t);
                }
                None => {
                    self.thumb_failed.insert(p);
                }
            }
            got += 1;
            if got >= MAX_UPLOADS_PER_FRAME {
                ctx.request_repaint();
                break;
            }
        }
        // closing the window now would leave half a folder behind
        if self.importing() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        // (a folder that is being moved must not be read)
        if self.thumb_mode && !self.thumbs_started && !self.files.is_empty() && !self.importing() {
            self.start_thumbs(ctx);
        }

        let mut dialog_events = vec![];
        // while a dialog is open, Esc closes it, Enter confirms it and the other shortcuts are off
        if self.dialog.is_some()
            || self.adding.is_some()
            || self.moving.is_some()
            || self.import.is_some()
            || self.show_about
        {
            let pressed = |k: Key| {
                ctx.input(|i| {
                    i.events.iter().any(
                        |e| matches!(e, egui::Event::Key { key, pressed: true, repeat: false, .. } if *key == k),
                    )
                })
            };
            let (esc, enter) = (pressed(Key::Escape), pressed(Key::Enter));
            if self.dialog.is_some() {
                if esc || enter {
                    self.answer_dialog(!esc, ctx);
                }
            } else if let Some(adding) = &mut self.adding {
                if esc && adding.escape() {
                    self.adding = None;
                    ctx.request_repaint();
                }
            } else if let Some(moving) = &self.moving {
                if esc && !moving.running() {
                    self.close_move_to(None, ctx);
                }
            } else if let Some(import) = &mut self.import {
                if esc && import.escape() {
                    self.close_import();
                }
            } else if esc {
                self.show_about = false;
            }
            dialog_events = ctx.input_mut(|i| std::mem::take(&mut i.events)); // back when the dialog is shown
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
        if enter && self.thumb_mode && self.sel.is_some() {
            self.thumb_mode = false;
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) && !self.thumb_mode {
            self.thumb_mode = true;
            self.scroll_thumb = true;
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
            // Left/Right move by one image; Up/Down too, or by a row in the thumbnail grid
            let vs = if self.thumb_mode { self.cols.max(1) } else { 1 };
            let last = self.files.len() - 1;
            // PageUp/PageDown: one screenful in the grid, 10 images in the full view
            let page = if self.thumb_mode {
                self.thumb_page_rows * self.cols.max(1)
            } else {
                10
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
            } else if right && s + 1 < self.files.len() {
                Some(s + 1)
            } else if left && s > 0 {
                Some(s - 1)
            } else {
                None
            };
            if let Some(t) = target.filter(|&t| t != s) {
                if shift && self.thumb_mode {
                    self.extend_to(t, ctx);
                } else {
                    self.select_only(t, ctx);
                }
            }
            if space {
                if self.thumb_mode {
                    self.toggle_highlighted();
                } else if let Some(i) = self.sel {
                    self.toggle(i); // only the image on screen
                }
            }
            if !self.thumb_mode {
                // ignore key repeat, so holding a key down can't mark a whole run of images
                let pressed = |k: Key| {
                    ctx.input(|i| {
                        i.events.iter().any(|e| {
                            matches!(e, egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. }
                                if *key == k && !modifiers.ctrl && !modifiers.alt && !modifiers.command)
                        })
                    })
                };
                if pressed(Key::R) {
                    self.mark_and_advance(true, ctx);
                } else if pressed(Key::K) {
                    self.mark_and_advance(false, ctx);
                }
            }
        }

        let mut add_fav = false;
        let mut recycle = del && !self.selected.is_empty();
        let mut open_full = false;

        title_bar(ctx, &mut self.theme, &mut self.show_about);
        resize_edges(ctx);
        ctx.input_mut(|i| i.events.append(&mut dialog_events));
        if let Some(dialog) = &mut self.dialog {
            if let Some(confirmed) = message_dialog(ctx, dialog) {
                self.answer_dialog(confirmed, ctx);
            }
        } else if let Some(adding) = &mut self.adding {
            if let Some(choice) = adding.show(ctx) {
                self.adding = None;
                if let browse::Choice::Add(dir) = choice {
                    self.add_favorite(dir.clone());
                    self.select_favorite(dir, ctx);
                }
                ctx.request_repaint(); // without the backdrop, or it would swallow the next click
            }
        } else if let Some(moving) = &mut self.moving {
            match moving.show(ctx) {
                Some(move_to::Outcome::Close) => {
                    self.close_move_to(None, ctx);
                    self.drop_moved_files(ctx);
                }
                Some(move_to::Outcome::Finished(moved)) => self.finish_move_to(moved, ctx),
                None => {}
            }
        } else if let Some(import) = &mut self.import {
            match import.show(ctx) {
                Some(import::Outcome::Close) => {
                    self.close_import();
                    ctx.request_repaint(); // without the backdrop, or it would swallow the next click
                }
                Some(import::Outcome::Start { source, moving }) => self.start_import(source, moving, ctx),
                Some(import::Outcome::Finished(done)) => {
                    self.finish_import(done, ctx);
                    ctx.request_repaint();
                }
                None => {}
            }
        } else {
            about_dialog(ctx, &mut self.show_about);
        }

        // full window width, so it must be added before the side panels
        status_bar(ctx, self.loading, &self.status);

        let mut clicked = None;
        let mut toggled = None;
        egui::SidePanel::left("files")
            .resizable(true)
            .default_width(self.settings.panel("files", 320.0))
            .frame(panel_frame(ctx))
            .show(ctx, |ui| {
                style_dark_panel(ui);
                // ── favorites ──
                let mut fav_pick: Option<PathBuf> = None;
                let mut fav_remove: Option<PathBuf> = None;
                let mut fav_nickname: Option<PathBuf> = None;
                egui::TopBottomPanel::top("favorites")
                    .resizable(true)
                    .default_height(self.settings.panel("favorites", 110.0))
                    .min_height(40.0)
                    .show_inside(ui, |ui| {
                        panel_header(ui, "Favorites", |ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let tip = "Add a folder to the favorites";
                                add_fav = header_icon(ui, HeaderIcon::Add, true, tip).clicked();
                            });
                        });
                        let orig = style_scrollbar(ui);
                        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                            restore_widget_bg(ui, &orig);
                            if self.favorites.is_empty() {
                                ui.weak("No favorites yet");
                            }
                            for f in self.favorites.clone() {
                                let shown = self.tree_root.as_deref().is_some_and(|r| norm(r) == norm(&f));
                                let r = ui
                                    .horizontal(|ui| {
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            ui.add_space(4.0);
                                            if remove_icon(ui).clicked() {
                                                fav_remove = Some(f.clone());
                                            }
                                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                                ui.selectable_label(shown, self.favorite_label(&f))
                                            })
                                            .inner
                                        })
                                        .inner
                                    })
                                    .inner
                                    .tip(f.display().to_string());
                                if r.clicked() {
                                    fav_pick = Some(f.clone());
                                }
                                r.context_menu(|ui| {
                                    if ui.button("Nickname…").clicked() {
                                        fav_nickname = Some(f.clone());
                                        ui.close_menu();
                                    }
                                    if ui.button("Remove from favorites").clicked() {
                                        fav_remove = Some(f.clone());
                                        ui.close_menu();
                                    }
                                });
                            }
                        });
                    });
                if let Some(d) = fav_remove {
                    self.ask_remove_favorite(d);
                }
                if let Some(d) = fav_nickname {
                    self.ask_nickname(d);
                }
                if let Some(d) = fav_pick {
                    self.select_favorite(d, ctx);
                }

                // ── folder tree (the selected favorite) ──
                let mut picked: Option<PathBuf> = None;
                let mut fav_req: Option<(PathBuf, bool)> = None;
                // same margins as the panels above and below, so the headers line up
                egui::Frame::none().inner_margin(egui::Margin::symmetric(8.0, 2.0)).show(ui, |ui| {
                    panel_header(ui, "Folders", |ui| {
                        if refresh_icon(ui, true).clicked() {
                            self.refresh_tree(ctx);
                        }
                        // right-justified: actions for the open folder
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let root = self.tree_root.as_deref();
                            let target = self.dir.clone().filter(|d| {
                                !is_top(d) && root.is_some_and(|root| contains(root, d))
                            });
                            let name = target.as_deref().map(folder_label).unwrap_or("the open folder".into());
                            let remote = target.as_deref().is_some_and(network::is_remote);
                            let tip = if remote { NO_RECYCLE_BIN.into() } else { format!("Move {name} to the Recycle Bin") };
                            let recycle = header_icon(ui, HeaderIcon::Recycle, target.is_some() && !remote, &tip);
                            let rename = header_icon(ui, HeaderIcon::Rename, target.is_some(), &format!("Rename {name}"));
                            if let Some(dir) = target {
                                if recycle.clicked() {
                                    self.ask_recycle_folder(dir, ctx);
                                } else if rename.clicked() {
                                    self.ask_rename_folder(dir);
                                }
                            }
                        });
                    });
                    let Some(root) = self.tree_root.clone() else {
                        ui.add_space(24.0);
                        ui.vertical_centered(|ui| {
                            ui.label("No favorites yet");
                            ui.weak("Click + above to choose a folder with your images.");
                        });
                        return;
                    };
                    let orig = style_scrollbar(ui);
                    egui::ScrollArea::both().auto_shrink([false; 2]).show(ui, |ui| {
                        restore_widget_bg(ui, &orig);
                        self.tree_node(ui, &root, &mut picked, &mut fav_req);
                    });
                });
                if self.reveal.as_deref().is_some_and(|t| !self.can_reveal(t)) {
                    self.reveal = None;
                }
                self.open_node = None;
                if let Some((d, add)) = fav_req {
                    if add {
                        self.add_favorite(d);
                    } else {
                        self.ask_remove_favorite(d);
                    }
                }
                if let Some(d) = picked {
                    self.open_node = Some(norm(&d)); // expand it on the next frame
                    self.set_dir(d, ctx);
                    self.reveal = None; // don't scroll the tree when the click came from it
                }
            });

        egui::SidePanel::right("props")
            .resizable(true)
            .default_width(self.settings.panel("props", 380.0))
            .frame(panel_frame(ctx))
            .show(ctx, |ui| {
                style_dark_panel(ui);
                // ── zoom inspector ──
                egui::TopBottomPanel::top("zoom")
                    .resizable(true)
                    .default_height(self.settings.panel("zoom", 300.0))
                    .min_height(120.0)
                    .show_inside(ui, |ui| {
                        panel_header(ui, "Zoom Inspector", |_| {});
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
                            .tip("Copy all metadata to the clipboard")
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
                let orig = style_scrollbar(ui);
                egui::ScrollArea::both().auto_shrink([false; 2]).show(ui, |ui| {
                    restore_widget_bg(ui, &orig);
                    egui::Grid::new("hdr").striped(true).num_columns(2).show(ui, |ui| {
                        for c in &self.cards {
                            ui.label(egui::RichText::new(&c.key).monospace().strong());
                            let r = ui.label(&c.value);
                            if !c.comment.is_empty() {
                                r.tip(&c.comment);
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
                        ui.add(egui::Slider::new(&mut self.thumb_size, 150.0..=THUMB as f32).show_value(false));
                        // thumbnail loading progress: hidden once everything is loaded
                        if done < total && self.thumbs_stopped {
                            ui.add_space(16.0);
                            ui.weak(format!("Loading stopped: {done} of {total} thumbnails"))
                                .tip("Click the refresh icon above the thumbnails to load the rest");
                        } else if done < total {
                            ui.add_space(16.0);
                            // light track + dark text, readable over the filled and unfilled parts
                            ui.scope(|ui| {
                                ui.visuals_mut().extreme_bg_color = Color32::from_gray(215);
                                ui.add(
                                    egui::ProgressBar::new(done as f32 / total as f32)
                                        .desired_width(ui.available_width() - 26.0) // room for the stop icon
                                        .fill(Color32::from_rgb(110, 190, 255))
                                        .text(
                                            egui::RichText::new(format!("Thumbnails {done} / {total}"))
                                                .color(Color32::from_gray(20)),
                                        ),
                                );
                            });
                            if stop_icon(ui).clicked() {
                                self.stop_thumbs();
                            }
                        }
                    });
                });
        }

        egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
            if self.thumb_mode {
                style_dark_panel(ui);
                ui.painter().rect_filled(ui.max_rect(), 0.0, Color32::from_gray(20));
                self.thumb_toolbar(ui, ctx, &mut recycle);
                self.thumb_grid(ui, &mut clicked, &mut toggled, &mut open_full);
                return;
            }
            style_dark_panel(ui);
            ui.painter().rect_filled(ui.max_rect(), 0.0, Color32::from_gray(20));
            self.full_toolbar(ui, ctx);
            let rect = ui.available_rect_before_wrap();
            let resp = ui.allocate_rect(rect, egui::Sense::click_and_drag());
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
                // the zoom inspector follows the mouse pointer over the image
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

            // mark the first and the last image
            if let Some(i) = self.sel.filter(|_| self.files.len() > 1) {
                if i == 0 {
                    paint_end_bar(&ui.painter_at(rect), rect, false);
                } else if i + 1 == self.files.len() {
                    paint_end_bar(&ui.painter_at(rect), rect, true);
                }
            }

            // view buttons live on the image itself (top-left corner)
            let min = rect.min + egui::vec2(8.0, 8.0);
            if view_icon(ui, min, false, "Fit to window (double-click the image)").clicked() {
                self.reset_view();
            }
            let fill = view_icon(ui, min + egui::vec2(0.0, VIEW_ICON + 8.0), true, "Zoom to fill the view");
            if let Some(tex) = self.tex.as_ref().filter(|_| fill.clicked()) {
                // zoom is relative to "fit", so filling is the ratio of the larger to the smaller scale
                let scale = rect.size() / tex.size_vec2();
                self.zoom = scale.max_elem() / scale.min_elem();
                self.offset = egui::Vec2::ZERO;
            }
        });

        // deferred actions
        if add_fav {
            // next to the favorite in the tree
            let start = match &self.tree_root {
                Some(root) => network::parent_folder(root),
                None => self.dir.clone(),
            };
            self.adding = Some(browse::AddFavorite::new(start, ctx));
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
        if open_full {
            self.thumb_mode = false;
        }
        if recycle {
            self.ask_reject_selected();
        }
        if let Some(paths) = self.restore_req.take() {
            self.restore_files(paths, ctx);
        }

        paint_theme(ctx, self.theme, &self.tint_filter);
        self.update_settings(ctx);
    }
}

#[cfg(all(test, windows))]
mod scan_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn oldest_first() {
        let dir = std::env::temp_dir().join(format!("fitsy_scan_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let day = |n: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(n * 86_400);
        // days since 1970: 20454 = 2026-01-01, 20800 = 2026-12-13
        for (name, changed) in [
            ("Light_A_60.0s_20261220-010000.fit", 20454),
            ("Light_B_20.0s_20261219-235959.fit", 20900),
            ("Light_B_60.0s_20251220-230000.fit", 20900),
            ("stack b.fits", 20800),
            ("stack a.fits", 20454),
            ("notes.txt", 20454),
        ] {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            file.set_modified(day(changed)).unwrap();
        }
        let names: Vec<_> =
            scan_dir(&dir).iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(
            names,
            [
                "Light_B_60.0s_20251220-230000.fit",
                "stack a.fits",
                "stack b.fits",
                "Light_B_20.0s_20261219-235959.fit",
                "Light_A_60.0s_20261220-010000.fit",
            ]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod load_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stopped_thumbnails_stay_stopped_until_another_folder() {
        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        app.files = (0..500).map(|i| PathBuf::from(format!("missing {i}.fit"))).collect();
        app.start_thumbs(&ctx);
        assert!(app.thumb_rx.recv_timeout(Duration::from_secs(10)).is_ok());
        app.stop_thumbs();
        let worker = app.thumb_worker.take().unwrap();
        while !worker.is_finished() {
            while app.thumb_rx.try_recv().is_ok() {} // it may be waiting to hand over a result
            std::thread::sleep(Duration::from_millis(1));
        }
        app.start_thumbs(&ctx);
        assert!(app.thumb_worker.is_none());

        app.reset_files();
        app.files = vec![PathBuf::from("missing.fit")];
        app.start_thumbs(&ctx);
        assert!(app.thumb_worker.is_some());
    }

    #[test]
    fn loads_only_the_latest_image() {
        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        app.files = (0..50).map(|i| PathBuf::from(format!("missing {i}.fit"))).collect();
        let turn = app.load_turn.clone();
        let busy = turn.lock().unwrap(); // another image is being loaded
        for i in 0..50 {
            app.select_only(i, &ctx);
        }
        assert!(app.rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(busy);
        let (gen, result) = app.rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(gen == app.generation.load(Ordering::SeqCst) && result.is_err());
        assert!(app.rx.recv_timeout(Duration::from_millis(300)).is_err()); // nothing else
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn old_file_is_copied_once() {
        let base = std::env::temp_dir().join(format!("fitsy_config_{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let (old, new) = (base.join("settings.cfg"), base.join("Fitsy").join("settings.cfg"));
        adopt_old_file(&old, &new).unwrap(); // nothing to copy, but the folder is there
        assert!(new.parent().unwrap().is_dir() && !new.exists());

        std::fs::write(&old, "one").unwrap();
        adopt_old_file(&old, &new).unwrap();
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "one");

        std::fs::write(&new, "").unwrap(); // what is there already is kept
        adopt_old_file(&old, &new).unwrap();
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "");
        assert!(old.exists());
        std::fs::remove_dir_all(&base).unwrap();
    }
}

#[cfg(all(test, windows))]
mod tree_root_tests {
    use super::*;

    #[test]
    fn follows_favorites() {
        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        app.favorites = vec![];
        app.check_tree_root();
        assert_eq!(app.tree_root, None);

        let [astro, m33, other] = [r"X:\Astro", r"X:\Astro\M 33", r"X:\Other"].map(PathBuf::from);
        app.favorites = vec![other.clone(), astro.clone(), m33.clone()];
        app.check_tree_root();
        assert_eq!(app.tree_root, Some(other.clone())); // the first one

        app.set_dir(m33.join("lights"), &ctx); // switches to the innermost favorite
        assert_eq!(app.tree_root, Some(m33.clone()));
        app.select_favorite(astro.clone(), &ctx);
        app.set_dir(m33.join("lights"), &ctx); // stays in the selected one
        assert_eq!(app.tree_root, Some(astro.clone()));
        app.set_dir(PathBuf::from(r"X:\Elsewhere"), &ctx);
        assert_eq!(app.tree_root, Some(astro.clone()));

        app.favorites.retain(|f| *f != astro);
        app.check_tree_root();
        assert_eq!(app.tree_root, Some(other));
    }

    #[test]
    fn warns_about_other_files_before_recycling() {
        let base = std::env::temp_dir().join(format!("fitsy_others_{}", std::process::id()));
        let (fits, mixed) = (base.join("fits"), base.join("mixed"));
        std::fs::create_dir_all(&fits).unwrap();
        std::fs::create_dir_all(mixed.join("sub")).unwrap();
        for file in [fits.join("a.fit"), fits.join("b.FITS"), mixed.join("a.fit"), mixed.join("sub").join("notes.txt")] {
            std::fs::write(file, "x").unwrap();
        }
        assert_eq!(OtherFiles::find(&fits).warning(), None);
        assert!(OtherFiles::find(&base.join("missing")).warning().unwrap().contains("could be read"));
        for i in 0..12 {
            std::fs::write(mixed.join(format!("{i}.jpg")), "x").unwrap();
        }
        let warning = OtherFiles::find(&mixed).warning().unwrap();
        assert!(warning.contains("13 files") && warning.ends_with("…and 3 more"), "{warning}");
        for i in 0..12 {
            std::fs::remove_file(mixed.join(format!("{i}.jpg"))).unwrap();
        }

        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        // while it is checking, Enter does nothing
        let (tx, rx) = channel();
        app.ask_recycle_folder(mixed.clone(), &ctx);
        let real = app.dialog.as_mut().unwrap().checking.replace(rx);
        app.answer_dialog(true, &ctx);
        assert!(app.dialog.is_some() && mixed.exists());
        tx.send(real.unwrap().recv().unwrap()).unwrap();
        let _ = ctx.run(Default::default(), |ctx| {
            assert_eq!(message_dialog(ctx, app.dialog.as_mut().unwrap()), None);
        });
        let dialog = app.dialog.as_ref().unwrap();
        assert!(dialog.checking.is_none() && dialog.warning.as_ref().unwrap().ends_with(r"sub\notes.txt"));
        app.answer_dialog(false, &ctx);
        assert!(app.dialog.is_none() && mixed.exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn nicknames() {
        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        let astro = PathBuf::from(r"D:\Astro");
        app.favorites = vec![astro.clone()];
        let enter = |app: &mut App, was: &str, text: &str, confirmed| {
            app.ask_nickname(astro.clone());
            let input = app.dialog.as_mut().unwrap().input.as_mut().unwrap();
            assert_eq!(std::mem::replace(input, text.into()), was);
            app.answer_dialog(confirmed, &ctx);
            assert!(app.dialog.is_none());
        };
        enter(&mut app, "", " My\nbest ", true);
        assert_eq!(app.favorite_label(&astro), "Astro (My best)");
        enter(&mut app, "My best", "other", false); // cancelled
        assert_eq!(app.current_settings().nicknames.values().collect::<Vec<_>>(), ["My best"]);

        // it follows a folder that is renamed
        let new = PathBuf::from(r"D:\Stars");
        app.folder_moved(&astro, &new);
        assert_eq!((app.favorite_label(&new), app.favorite_label(&astro)), ("Stars (My best)".into(), "Astro".into()));
        app.set_nickname(&new, " ");
        assert_eq!(app.favorite_label(&new), "Stars");
        app.set_nickname(&new, "x");
        app.remove_favorite(&new);
        assert!(app.nicknames.is_empty());
    }

    #[test]
    fn labels() {
        assert_eq!(folder_label(Path::new(r"D:\")), "D:");
        assert_eq!(folder_label(Path::new(r"D:\Astro")), "Astro");
        assert!(contains(Path::new(r"D:\"), Path::new(r"d:\Astro")));
        assert!(!contains(Path::new(r"D:\Astro"), Path::new(r"D:\Astro 2")));
    }
}

#[cfg(all(test, windows))]
mod rename_tests {
    use super::*;

    #[test]
    fn folder_names() {
        for ok in ["M 42", "2026-10-15", ".hidden", "né"] {
            assert!(check_folder_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "a/b", r"a\b", "..", "a.", "what?", "a:b", "a\tb"] {
            assert!(check_folder_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn creates_folder_and_shows_it() {
        let base = std::env::temp_dir().join(format!("fitsy_new_folder_test_{}", std::process::id()));
        std::fs::create_dir_all(base.join("taken")).unwrap();
        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        app.dir = Some(base.join("taken"));
        app.children.insert(base.clone(), Some(vec![base.join("taken")]));

        app.ask_new_folder(base.clone());
        app.answer_dialog(false, &ctx); // cancelled
        assert!(app.dialog.is_none() && !base.join("New folder").exists());

        app.ask_new_folder(base.clone());
        for bad in ["TAKEN", "a?b", " "] {
            app.dialog.as_mut().unwrap().input = Some(bad.into());
            app.answer_dialog(true, &ctx);
            assert!(app.dialog.as_ref().unwrap().error.is_some(), "{bad}");
        }
        app.dialog.as_mut().unwrap().input = Some(" lights ".into());
        app.answer_dialog(true, &ctx);
        assert!(app.dialog.is_none() && base.join("lights").is_dir());
        let listed = app.children_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(listed, (base.clone(), vec![base.join("lights"), base.join("taken")]));
        assert_eq!(app.open_node, Some(norm(&base)));
        assert_eq!(app.dir, Some(base.join("taken"))); // the open folder stays open

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn renames_folder_and_everything_that_refers_to_it() {
        let base = std::env::temp_dir().join(format!("fitsy_rename_test_{}", std::process::id()));
        let (old, new) = (base.join("old"), base.join("new"));
        std::fs::create_dir_all(old.join("lights")).unwrap();
        std::fs::create_dir_all(base.join("taken")).unwrap();
        std::fs::write(old.join("lights").join("a.fit"), "a").unwrap();

        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        app.favorites = vec![base.clone(), old.clone()];
        app.tree_root = Some(old.clone());
        app.dir = Some(old.join("lights"));
        app.files = vec![old.join("lights").join("a.fit")];
        app.selected.insert(app.files[0].clone());
        app.file_sizes.insert(app.files[0].clone(), 1);
        app.fit_counts.insert(norm(&old), 7);
        app.children.insert(base.clone(), Some(vec![old.clone(), base.join("taken")]));

        // refused names keep the dialog open and change nothing
        app.ask_rename_folder(old.clone());
        for bad in ["taken", "a?b", " "] {
            app.dialog.as_mut().unwrap().input = Some(bad.into());
            app.answer_dialog(true, &ctx);
            assert!(app.dialog.as_ref().unwrap().error.is_some(), "{bad}");
            assert!(old.exists());
        }

        app.dialog.as_mut().unwrap().input = Some("new".into());
        app.answer_dialog(true, &ctx);
        assert!(app.dialog.is_none() && !old.exists());
        let file = new.join("lights").join("a.fit");
        assert!(file.exists());
        assert_eq!(app.files, [file.clone()]);
        assert_eq!(app.favorites, [base.clone(), new.clone()]);
        assert_eq!(app.tree_root, Some(new.clone()));
        assert_eq!(app.tree_label(&new), "new (7)");
        assert_eq!(app.dir, Some(new.join("lights")));
        assert_eq!(app.children[&base], Some(vec![new.clone(), base.join("taken")]));
        assert_eq!(app.file_sizes.get(&file), Some(&1));
        assert!(app.selected.is_empty()); // ticks are not carried over

        // only upper / lower case differs
        app.rename_folder(&new, "NEW").unwrap();
        assert_eq!(app.tree_root, Some(base.join("NEW")));

        std::fs::remove_dir_all(&base).unwrap();
    }
}

#[cfg(test)]
mod reject_tests {
    use super::*;

    #[test]
    fn moves_files_only_when_confirmed() {
        let dir = std::env::temp_dir().join(format!("fitsy_reject_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.fit"), dir.join("b.fit"));
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();

        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        app.dir = Some(dir.clone());
        app.files = vec![a.clone(), b.clone()];
        app.children.insert(dir.clone(), Some(vec![])); // the tree has listed the folder already
        std::fs::write(dir.join("notes.txt"), "not an image").unwrap();
        assert_eq!(count_fits(&dir), 2);

        app.ask_reject_selected(); // nothing checked, nothing to ask
        assert!(app.dialog.is_none());

        app.selected.insert(a.clone());
        app.ask_reject_selected();
        assert!(app.dialog.is_some() && a.exists());
        app.answer_dialog(false, &ctx);
        assert!(app.dialog.is_none() && a.exists());

        app.ask_reject_selected();
        app.answer_dialog(true, &ctx);
        assert!(app.dialog.is_none() && !a.exists() && b.exists());
        assert!(dir.join("rejects").join("a.fit").exists());
        assert_eq!(app.files, [b.clone()]);

        // the new folder is added to the tree, but not selected
        let wait = std::time::Duration::from_secs(5);
        let listed = app.children_rx.recv_timeout(wait).unwrap();
        assert_eq!(listed, (dir.clone(), vec![dir.join("rejects")]));
        assert_eq!(app.open_node, Some(norm(&dir)));
        assert_eq!(app.dir, Some(dir.clone()));

        // both folders show their new number of files
        let rejects = dir.join("rejects");
        while !app.fit_counts.contains_key(&norm(&rejects)) {
            let (p, n) = app.counts_rx.recv_timeout(wait).unwrap();
            app.fit_counts.insert(norm(&p), n);
        }
        assert_eq!(app.tree_label(&rejects), "rejects (1)");
        assert_eq!(app.tree_label(&dir), format!("{} (1)", folder_label(&dir)));

        // next time it is there already: the tree is left alone
        app.children.insert(listed.0, Some(listed.1));
        app.open_node = None;
        app.reject_files(vec![b], &ctx);
        assert!(app.files.is_empty() && app.open_node.is_none());
        assert_eq!(app.tree_label(&dir), folder_label(&dir)); // no "(0)"
        assert!(app.children_rx.recv_timeout(std::time::Duration::from_millis(200)).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod mark_tests {
    use super::*;

    #[test]
    fn reject_and_keep_mark_then_advance() {
        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        app.files = vec![PathBuf::from("a.fit"), PathBuf::from("b.fit")];
        let (a, b) = (app.files[0].clone(), app.files[1].clone());

        app.mark_and_advance(true, &ctx); // nothing open: no effect
        assert!(app.selected.is_empty());

        app.select_only(0, &ctx);
        app.mark_and_advance(true, &ctx);
        assert!(app.selected.contains(&a));
        assert_eq!(app.sel, Some(1));
        // the last image is marked but stays open; rejecting twice leaves it rejected
        app.mark_and_advance(true, &ctx);
        app.mark_and_advance(true, &ctx);
        assert!(app.selected.contains(&b));
        assert_eq!(app.sel, Some(1));

        app.select_only(0, &ctx);
        app.mark_and_advance(false, &ctx);
        assert!(!app.selected.contains(&a));
        assert_eq!(app.sel, Some(1));
    }
}

#[cfg(test)]
mod thumb_grid_tests {
    use super::*;

    #[test]
    fn double_click_opens_full_view() {
        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        app.files = vec![PathBuf::from("a.fit"), PathBuf::from("b.fit")];
        let pos = egui::pos2(60.0, 120.0); // image area of the first card
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let (mut clicked, mut toggled, mut open_full) = (None, None, false);
        let steps = [egui::Event::PointerMoved(pos), press(true), press(false), press(true), press(false)];
        for (i, event) in steps.into_iter().enumerate() {
            assert!(!open_full, "opened before the second click");
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                time: Some(i as f64 * 0.05),
                events: vec![event],
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
                    app.thumb_grid(ui, &mut clicked, &mut toggled, &mut open_full);
                });
            });
        }
        assert!(open_full);
        assert_eq!(clicked.map(|c| c.0), Some(0));
        assert_eq!(toggled, None);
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
    let _ = rayon::ThreadPoolBuilder::new().stack_size(WORKER_STACK).build_global();
    let path = config_file("settings.cfg");
    let _ = adopt_old_file(&exe_dir_file("settings.cfg"), &path);
    let (mut settings, path) = match settings::Settings::load(&path) {
        Ok(settings) => (settings, Some(path)),
        // it is there but can't be read: don't overwrite it
        Err(_) => (Default::default(), None),
    };
    if let Some(path) = &path {
        settings.adopt_favorites(path, &[config_file("favorites.txt"), exe_dir_file("favorites.txt")]);
    }
    let opts = eframe::NativeOptions {
        viewport: settings
            .window()
            .with_min_inner_size([800.0, 500.0])
            .with_decorations(false) // see title_bar()
            .with_icon(app_icon()),
        ..Default::default()
    };
    eframe::run_native(
        "Fitsy - FIT Viewer for Astrophotographers",
        opts,
        Box::new(move |cc| {
            settings::keep_on_screen(cc);
            if settings.window_maximized {
                // not in the ViewportBuilder: setting the size would undo it
                cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
            }
            // the whole app is dark: menus and dialogs shouldn't follow the system theme
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            // reopen the folder from last time (if it still exists)
            let initial = settings.last_folder.clone().filter(|p| p.is_dir() || network::is_server(p));
            let zoom = settings.zoom.filter(|z| ZOOM_LEVELS.contains(z)).unwrap_or(400);
            let mut app = App::new(initial, zoom);
            app.favorites = settings.favorites.clone().unwrap_or_default();
            app.nicknames = settings.nicknames.clone();
            app.set_tree_root(settings.favorite.clone());
            app.check_tree_root(); // in case it is no longer a favorite
            app.import_from = settings.import_folder.clone();
            app.theme = settings.theme;
            app.settings = settings;
            app.settings_path = path;
            Ok(Box::new(app))
        }),
    )
}