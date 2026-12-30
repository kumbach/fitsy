//! What is remembered between runs, in a small text file: one `name = value` per line,
//! then the favorites, one folder per line: `D:\Astro` or `D:\Astro | Nickname`.

use super::*;

/// Panels whose size is remembered: name in the file, egui id, is it the width?
const PANELS: [(&str, &str, bool); 4] = [
    ("left_panel_width", "files", true),
    ("right_panel_width", "props", true),
    ("favorites_height", "favorites", false),
    ("zoom_inspector_height", "zoom", false),
];

const FAVORITES: &str = "[favorites]";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub theme: Theme,
    pub last_folder: Option<PathBuf>,
    pub favorites: Option<Vec<PathBuf>>, // None = not in the file
    pub nicknames: Nicknames,
    pub favorite: Option<PathBuf>, // shown in the folder tree
    pub import_folder: Option<PathBuf>,
    pub zoom: Option<u32>,
    window_size: Option<(i32, i32)>, // when it is not maximized
    window_position: Option<(i32, i32)>,
    pub window_maximized: bool,
    panels: [Option<i32>; 4],
}

fn pair(text: &str, separator: char) -> Option<(i32, i32)> {
    let (a, b) = text.split_once(separator)?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// Name and value of a line. Also understands the files of older versions: `"name": "value",`
fn split_line(line: &str) -> Option<(&str, String)> {
    let line = line.trim();
    if let Some(old) = line.strip_prefix('"') {
        let (name, value) = old.trim_end_matches(',').strip_suffix('"')?.split_once("\": \"")?;
        return Some((name, value.replace("\\\\", "\\")));
    }
    let (name, value) = line.split_once('=').filter(|_| !line.starts_with('#'))?;
    Some((name.trim(), value.trim().to_string()))
}

/// Nicknames of favorites, by `norm`alised path.
pub type Nicknames = BTreeMap<String, String>;

/// One folder per line, without duplicates.
fn folder_list<'a>(lines: impl Iterator<Item = &'a str>) -> (Vec<PathBuf>, Nicknames) {
    let (mut folders, mut nicknames): (Vec<PathBuf>, _) = (vec![], Nicknames::new());
    for line in lines.map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        // a path can't contain a "|"
        let (folder, nickname) = line.split_once('|').unwrap_or((line, ""));
        let (folder, nickname) = (Path::new(folder.trim()), nickname.trim());
        if !folders.iter().any(|f| norm(f) == norm(folder)) {
            folders.push(folder.into());
            if !nickname.is_empty() {
                nicknames.insert(norm(folder), nickname.into());
            }
        }
    }
    (folders, nicknames)
}

impl Settings {
    /// Lines that make no sense are ignored.
    fn parse(text: &str) -> Self {
        let mut s = Settings::default();
        let mut lines = text.lines();
        let names = lines.by_ref().take_while(|l| l.trim() != FAVORITES);
        for (name, value) in names.filter_map(split_line).filter(|(_, v)| !v.is_empty()) {
            let folder = || Some(PathBuf::from(&value));
            match name {
                "theme" => s.theme = Theme::from_name(&value).unwrap_or_default(),
                "last_folder" | "last_dir" => s.last_folder = folder(),
                "selected_favorite" | "favorite" => s.favorite = folder(),
                "import_folder" | "import_from" => s.import_folder = folder(),
                "zoom_inspector" | "preview_zoom" => s.zoom = value.trim_end_matches('%').parse().ok(),
                "window_size" => s.window_size = pair(&value, 'x').filter(|(w, h)| *w > 0 && *h > 0),
                "window_position" => s.window_position = pair(&value, ','),
                "window_maximized" => s.window_maximized = value == "yes",
                _ => {
                    if let Some(i) = PANELS.iter().position(|p| p.0 == name) {
                        s.panels[i] = value.parse().ok().filter(|n| *n > 0);
                    }
                }
            }
        }
        if text.lines().any(|l| l.trim() == FAVORITES) {
            let (favorites, nicknames) = folder_list(lines);
            (s.favorites, s.nicknames) = (Some(favorites), nicknames);
        }
        s
    }

    fn to_text(&self) -> String {
        let folder = |f: &Option<PathBuf>| f.as_ref().map(|f| f.display().to_string());
        let mut lines = vec![
            ("theme", Some(self.theme.name().to_string())),
            ("last_folder", folder(&self.last_folder)),
            ("selected_favorite", folder(&self.favorite)),
            ("import_folder", folder(&self.import_folder)),
            ("zoom_inspector", self.zoom.map(|z| format!("{z}%"))),
            ("window_size", self.window_size.map(|(w, h)| format!("{w} x {h}"))),
            ("window_position", self.window_position.map(|(x, y)| format!("{x}, {y}"))),
            ("window_maximized", Some(if self.window_maximized { "yes" } else { "no" }.into())),
        ];
        lines.extend(PANELS.iter().zip(self.panels).map(|(p, size)| (p.0, size.map(|n| n.to_string()))));
        let lines = lines.into_iter().filter_map(|(name, value)| Some(format!("{name} = {}\r\n", value?)));
        let mut text: String = std::iter::once("# Fitsy settings\r\n".to_string()).chain(lines).collect();
        if let Some(favorites) = &self.favorites {
            text += &format!("\r\n{FAVORITES}\r\n");
            text.extend(favorites.iter().map(|f| match self.nicknames.get(&norm(f)) {
                Some(nickname) => format!("{} | {nickname}\r\n", f.display()),
                None => format!("{}\r\n", f.display()),
            }));
        }
        text
    }

    /// The defaults if there is no file yet.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        match std::fs::read(path) {
            Ok(text) => Ok(Self::parse(&String::from_utf8_lossy(&text))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Writes another file first, so that a crash can't leave half a file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let new = path.with_extension("new");
        std::fs::write(&new, self.to_text())?;
        std::fs::rename(new, path)
    }

    /// The favorites used to be in a file of their own: take them from the first of `old` that
    /// exists. A favorites.txt beside the settings is removed once they are saved.
    pub fn adopt_favorites(&mut self, path: &Path, old: &[PathBuf]) {
        if self.favorites.is_some() {
            return;
        }
        let Some((file, text)) = old.iter().find_map(|f| Some((f, std::fs::read_to_string(f).ok()?))) else { return };
        let (favorites, nicknames) = folder_list(text.lines());
        (self.favorites, self.nicknames) = (Some(favorites), nicknames);
        if self.save(path).is_ok() && file.parent() == path.parent() {
            let _ = std::fs::remove_file(file);
        }
    }

    /// Update the sizes of the window and its panels.
    pub fn read_layout(&mut self, ctx: &egui::Context) {
        let view = ctx.input(|i| i.viewport().clone());
        if view.minimized != Some(true) {
            self.window_maximized = view.maximized == Some(true);
            if !self.window_maximized {
                if let (Some(inner), Some(outer)) = (view.inner_rect, view.outer_rect) {
                    self.window_size = Some((inner.width().round() as i32, inner.height().round() as i32));
                    self.window_position = Some((outer.left().round() as i32, outer.top().round() as i32));
                }
            }
        }
        for (size, (_, id, is_width)) in self.panels.iter_mut().zip(PANELS) {
            if let Some(panel) = egui::containers::panel::PanelState::load(ctx, egui::Id::new(id)) {
                *size = Some(if is_width { panel.rect.width() } else { panel.rect.height() }.round() as i32);
            }
        }
    }

    /// The remembered width or height of the panel with this egui id.
    pub fn panel(&self, id: &str, default: f32) -> f32 {
        let i = PANELS.iter().position(|p| p.1 == id);
        i.and_then(|i| self.panels[i]).map_or(default, |n| n as f32)
    }

    pub fn window(&self) -> egui::ViewportBuilder {
        let (w, h) = self.window_size.unwrap_or((1400, 850));
        let window = egui::ViewportBuilder::default().with_inner_size([w as f32, h as f32]);
        match self.window_position {
            Some((x, y)) => window.with_position([x as f32, y as f32]),
            None => window,
        }
    }
}

/// Bring the window back if it is (partly) outside of the screen, for example because it was on
/// a monitor that is no longer connected.
#[cfg(windows)]
pub fn keep_on_screen(cc: &eframe::CreationContext) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    let Ok(RawWindowHandle::Win32(handle)) = cc.window_handle().map(|h| h.as_raw()) else { return };
    let hwnd = handle.hwnd.get() as *mut core::ffi::c_void;
    unsafe {
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let mut r = std::mem::zeroed();
        if IsZoomed(hwnd) != 0
            || GetWindowRect(hwnd, &mut r) == 0
            || GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) == 0
        {
            return;
        }
        let area = info.rcWork;
        let (w, h) = ((r.right - r.left).min(area.right - area.left), (r.bottom - r.top).min(area.bottom - area.top));
        let (x, y) = (r.left.clamp(area.left, area.right - w), r.top.clamp(area.top, area.bottom - h));
        if (x, y, w, h) != (r.left, r.top, r.right - r.left, r.bottom - r.top) {
            SetWindowPos(hwnd, std::ptr::null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

#[cfg(not(windows))]
pub fn keep_on_screen(_: &eframe::CreationContext) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_and_back() {
        let s = Settings {
            theme: Theme::Red,
            last_folder: Some("D:\\Astro = Fotos\\M 31 #2".into()),
            favorites: Some(vec!["D:\\Astro".into(), "D:\\a = b".into()]),
            nicknames: [("d:\\a = b".to_string(), "Best | of #1 (new)".to_string())].into(),
            favorite: Some("D:\\Astro".into()),
            import_folder: None,
            zoom: Some(800),
            window_size: Some((1400, 850)),
            window_position: Some((-1200, 20)),
            window_maximized: true,
            panels: [Some(320), Some(380), None, Some(300)],
        };
        let text = s.to_text();
        assert!(text.contains("last_folder = D:\\Astro = Fotos\\M 31 #2\r\n") && !text.contains("import_folder"));
        assert!(text.ends_with("[favorites]\r\nD:\\Astro\r\nD:\\a = b | Best | of #1 (new)\r\n"));
        assert_eq!(Settings::parse(&text), s);
        assert_eq!(Settings::parse(&Settings::default().to_text()), Settings::default());
    }

    #[test]
    fn takes_favorites_from_their_old_file_once() {
        let base = std::env::temp_dir().join(format!("fitsy_favorites_{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let (cfg, old) = (base.join("settings.cfg"), base.join("favorites.txt"));
        std::fs::write(&cfg, "theme = Red\nfavorite = D:\\b\n").unwrap();
        std::fs::write(&old, "D:\\a\r\n\r\nD:\\b\nD:\\a\n").unwrap();

        let mut s = Settings::load(&cfg).unwrap();
        s.adopt_favorites(&cfg, &[base.join("missing.txt"), old.clone()]);
        assert_eq!(s.favorites, Some(vec!["D:\\a".into(), "D:\\b".into()]));
        assert_eq!((s.theme, s.favorite.clone()), (Theme::Red, Some("D:\\b".into())));
        assert_eq!(Settings::load(&cfg).unwrap(), s);
        assert!(!old.exists() && !base.join("settings.new").exists());

        // all favorites removed: they don't come back
        s.favorites = Some(vec![]);
        s.save(&cfg).unwrap();
        std::fs::write(&old, "D:\\a").unwrap();
        let mut s = Settings::load(&cfg).unwrap();
        s.adopt_favorites(&cfg, &[old.clone()]);
        assert!(s.favorites == Some(vec![]) && old.exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn bad_lines_are_ignored() {
        let s = Settings::parse("# theme = Red\nnonsense\ntheme = Pink\nwindow_size = 0 x 5\nleft_panel_width = wide\n = \n\"");
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn reads_files_of_older_versions() {
        let old = "{\n    \"window\": \"(fullscreen:false)\",\n    \"theme\": \"Green\",\n    \"preview_zoom\": \"200\",\n    \
                   \"last_dir\": \"D:\\\\Astro\\\\M 31\",\n    \"egui\": \"(data:[(1,(ron:\\\"(x:1)\\\"))])\",\n    \
                   \"import_from\": \"\",\n    \"favorite\": \"D:\\\\Astro\",\n}";
        let s = Settings::parse(old);
        assert_eq!((s.theme, s.zoom), (Theme::Green, Some(200)));
        assert_eq!(s.last_folder, Some("D:\\Astro\\M 31".into()));
        assert_eq!((s.favorite, s.import_folder), (Some("D:\\Astro".into()), None));
    }
}
