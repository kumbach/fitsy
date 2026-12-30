//! Network computers such as `\\seestar`, and the prompt for a network path.
//!
//! Windows has no folder `\\seestar`: only the shares of that computer can be read as folders.

use super::*;

/// The computer if `p` is just that, without a share: `\\seestar`.
fn server_name(p: &Path) -> Option<&str> {
    let name = p.to_str()?.strip_prefix(r"\\")?.trim_end_matches('\\');
    (!name.is_empty() && !name.contains(['\\', '/', '?']) && name != ".").then_some(name)
}

pub fn is_server(p: &Path) -> bool {
    cfg!(windows) && server_name(p).is_some()
}

/// `\\computer` or anything on it, also with "/". Not `\\?\C:\`.
pub fn is_network(p: &Path) -> bool {
    let text = p.to_string_lossy().replace('/', "\\");
    cfg!(windows) && text.strip_prefix(r"\\").is_some_and(|rest| !rest.starts_with(['\\', '?', '.']) && !rest.is_empty())
}

/// Is it on another computer? Also true for a network share with a drive letter.
/// Windows has no Recycle Bin there.
pub fn is_remote(p: &Path) -> bool {
    #[cfg(windows)]
    if let Some(std::path::Component::Prefix(prefix)) = p.components().next() {
        use std::path::Prefix;
        const DRIVE_REMOTE: u32 = 4;
        return match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
                // SAFETY: `root` is a 0-terminated string
                unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
            }
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
            _ => false,
        };
    }
    is_server(p)
}

/// The folder that `p` is in. For a share that is its computer; drives and computers have none.
pub fn parent_folder(p: &Path) -> Option<PathBuf> {
    if is_server(p) {
        return None;
    }
    let share = || {
        let text = p.to_str().filter(|_| is_network(p))?.trim_end_matches('\\');
        text.rsplit_once('\\').map(|(server, _)| PathBuf::from(server))
    };
    p.parent().map(Path::to_path_buf).or_else(share)
}

/// Shared folders of a computer, without the hidden ones.
#[cfg(windows)]
pub fn list_shares(server: &Path) -> Result<Vec<PathBuf>, String> {
    use windows_sys::Win32::NetworkManagement::NetManagement::{NetApiBufferFree, MAX_PREFERRED_LENGTH};
    use windows_sys::Win32::Storage::FileSystem::{NetShareEnum, SHARE_INFO_1, STYPE_DISKTREE, STYPE_MASK, STYPE_SPECIAL};
    let server = format!(r"\\{}", server_name(server).ok_or("Not a network computer")?);
    let wide: Vec<u16> = server.encode_utf16().chain([0]).collect();
    let (mut buffer, mut count, mut total) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
    let mut shares = vec![];
    // SAFETY: on success the buffer holds `count` entries with 0-terminated names. It is ours to free.
    let code = unsafe {
        let code = NetShareEnum(
            wide.as_ptr(),
            1,
            &mut buffer,
            MAX_PREFERRED_LENGTH,
            &mut count,
            &mut total,
            std::ptr::null_mut(),
        );
        if code == 0 && !buffer.is_null() {
            for share in std::slice::from_raw_parts(buffer as *const SHARE_INFO_1, count as usize) {
                let name = share.shi1_netname;
                let len = (0..).take_while(|&i| *name.add(i) != 0).count();
                let name = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
                let folder = share.shi1_type & STYPE_MASK == STYPE_DISKTREE && share.shi1_type & STYPE_SPECIAL == 0;
                if folder && !name.ends_with('$') {
                    shares.push(PathBuf::from(format!(r"{server}\{name}")));
                }
            }
        }
        if !buffer.is_null() {
            NetApiBufferFree(buffer as *const _);
        }
        code
    };
    if code != 0 {
        return Err(format!("Could not open {server}: {}", std::io::Error::from_raw_os_error(code as i32)));
    }
    shares.sort_by_key(|p| norm(p));
    Ok(shares)
}

#[cfg(not(windows))]
pub fn list_shares(_server: &Path) -> Result<Vec<PathBuf>, String> {
    Err("Network paths are only supported on Windows".into())
}

/// The path for what was typed; the `\\` in front may be left out.
fn network_path(text: &str) -> Result<PathBuf, String> {
    let text = text.trim().trim_matches('"').replace('/', "\\");
    let path = text.trim_matches('\\');
    if path.is_empty() || path.contains([':', '?']) || path.split('\\').any(|part| part.is_empty() || part == ".") {
        return Err(r"Enter a network path, such as \\seestar or \\seestar\Images".into());
    }
    Ok(PathBuf::from(format!(r"\\{path}")))
}

/// Can this network path be opened? Slow if the computer is off.
fn check(path: &Path) -> Result<(), String> {
    if is_server(path) {
        return list_shares(path).map(|_| ());
    }
    std::fs::read_dir(path).map(|_| ()).map_err(|e| format!("Could not open {}: {e}", path.display()))
}

/// Modal prompt for a network path to browse, which is tried out before it is accepted.
pub struct NetworkPrompt {
    path: String,
    focused: bool, // the input field has been given the focus
    checking: Option<(PathBuf, Receiver<Result<(), String>>)>,
    error: Option<String>,
}

pub enum Answer {
    Cancel,
    Open(PathBuf),
}

impl NetworkPrompt {
    pub fn new() -> Self {
        NetworkPrompt { path: String::new(), focused: false, checking: None, error: None }
    }

    /// Try the path in the background.
    fn connect(&mut self, ctx: &egui::Context) {
        self.error = None;
        match network_path(&self.path) {
            Ok(path) => {
                let (tx, rx) = channel();
                self.checking = Some((path.clone(), rx));
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(check(&path));
                    ctx.request_repaint();
                });
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// The path, once it turns out to work.
    fn receive(&mut self) -> Option<PathBuf> {
        let result = self.checking.as_ref()?.1.try_recv().ok()?;
        let (path, _) = self.checking.take()?;
        match result {
            Ok(()) => return Some(path),
            Err(e) => self.error = Some(e),
        }
        self.focused = false;
        None
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<Answer> {
        if let Some(path) = self.receive() {
            return Some(Answer::Open(path));
        }
        let mut answer = None;
        let open = browse::dialog_window(ctx, "Network path", |ui| {
            ui.label(egui::RichText::new("Enter the path of a network computer or a shared folder").color(PANEL_TEXT));
            ui.add_space(6.0);
            let idle = self.checking.is_none();
            let edit = egui::TextEdit::singleline(&mut self.path)
                .hint_text(r"\\seestar")
                .margin(egui::Margin::symmetric(4.0, 4.0))
                .desired_width(f32::INFINITY);
            let edit = ui.add_enabled(idle, edit);
            if idle && !std::mem::replace(&mut self.focused, true) {
                edit.request_focus();
            }
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            ui.add_space(4.0);
            match &self.error {
                Some(error) => ui.label(egui::RichText::new(error).color(DANGER)),
                None => ui.weak(if idle { "" } else { "Connecting…" }),
            };
            let ready = idle && !self.path.trim().is_empty();
            let button = browse::dialog_buttons(ui, "Open", ready);
            if button == Some(false) {
                answer = Some(Answer::Cancel);
            } else if ready && (enter || button == Some(true)) {
                self.connect(ui.ctx());
            }
        });
        if open { answer } else { Some(Answer::Cancel) }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn network_paths() {
        for text in [r"\\seestar", " \"\\\\seestar\\\" ", "//seestar/", "seestar"] {
            assert_eq!(network_path(text).unwrap().to_str(), Some(r"\\seestar"));
        }
        assert_eq!(network_path(r"\\seestar\EMMC Images\").unwrap().to_str(), Some(r"\\seestar\EMMC Images"));
        for text in ["", r"\\", r"D:\Images", r"\\?\C:\x", r"a\\b"] {
            assert!(network_path(text).is_err(), "{text}");
        }
    }

    #[test]
    fn servers_and_shares() {
        let (server, share) = (Path::new(r"\\seestar"), Path::new(r"\\seestar\EMMC Images"));
        assert!(is_server(server) && !is_server(share));
        assert!(!is_server(Path::new(r"D:\")) && !is_server(Path::new(r"\\?\")) && !is_server(Path::new(r"\\")));
        assert!(is_top(server) && is_top(share) && is_top(Path::new(r"D:\")) && !is_top(&share.join("M 33")));
        assert_eq!(folder_label(server), r"\\seestar");
        assert!(contains(server, share));
        assert!(is_remote(server) && is_remote(share) && is_remote(&share.join("M 33")));
        assert!(!is_remote(Path::new(r"C:\Windows")));
    }

    #[test]
    fn tree_finds_folders_of_a_server() {
        let mut app = App::new(None, 400);
        let (server, share) = (PathBuf::from(r"\\seestar"), PathBuf::from(r"\\seestar\EMMC Images"));
        app.tree_root = Some(server.clone());
        app.children.insert(server.clone(), Some(vec![share.clone()]));
        assert!(app.can_reveal(&share.join("M 33")) && app.can_reveal(&server));
        assert!(!app.can_reveal(Path::new(r"\\seestar\Other\M 33")));
    }

    #[test]
    fn prompt_reports_what_does_not_work() {
        let ctx = egui::Context::default();
        let mut prompt = NetworkPrompt::new();
        prompt.path = r"D:\Images".into();
        prompt.connect(&ctx);
        assert!(prompt.checking.is_none() && prompt.error.is_some());

        prompt.path = r"\\localhost\fitsy_missing_share".into();
        prompt.connect(&ctx);
        assert!(prompt.error.is_none());
        while prompt.checking.is_some() {
            assert!(prompt.receive().is_none());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(prompt.error.unwrap().contains("Could not open"));
    }

    /// The "Add favorite" dialog, used with the mouse and keyboard.
    struct Bench {
        ctx: egui::Context,
        dialog: browse::AddFavorite,
        time: f64,
        texts: Vec<(String, egui::Pos2)>, // on screen
        added: Option<PathBuf>,
    }

    impl Bench {
        /// Enter `path` with the "Network…" button.
        fn new(path: &str) -> Self {
            let ctx = egui::Context::default();
            let dialog = browse::AddFavorite::new(None, &ctx);
            let mut b = Bench { ctx, dialog, time: 0.0, texts: vec![], added: None };
            b.frame(vec![]);
            b.click("Network…", 1);
            b.frame(vec![egui::Event::Text(path.into())]);
            b.frame(vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }]);
            b
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            self.time += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let out = self.ctx.run(input, |ctx| {
                if let Some(browse::Choice::Add(p)) = self.dialog.show(ctx) {
                    self.added = Some(p);
                }
            });
            let text = |s: &egui::epaint::ClippedShape| match &s.shape {
                egui::Shape::Text(t) => Some((t.galley.text().to_string(), t.visual_bounding_rect().center())),
                _ => None,
            };
            self.texts = out.shapes.iter().filter_map(text).collect();
        }

        /// Click the last thing with this text, once it is there.
        fn click(&mut self, text: &str, times: usize) {
            let mut tries = 0;
            let pos = loop {
                self.frame(vec![]);
                if let Some((_, pos)) = self.texts.iter().rfind(|(t, _)| t == text) {
                    break *pos;
                }
                tries += 1;
                assert!(tries < 200, "no {text} in {:?}", self.texts);
                std::thread::sleep(std::time::Duration::from_millis(50));
            };
            self.time += 1.0; // not a double click with the previous one
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false].repeat(times) {
                let button = egui::PointerButton::Primary;
                self.frame(vec![egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() }]);
            }
            self.frame(vec![]);
        }
    }

    #[test]
    fn parents() {
        let parent = |p: &str| parent_folder(Path::new(p)).map(|p| p.display().to_string());
        assert_eq!(parent(r"\\seestar\EMMC Images\M 33").map(|p| norm(Path::new(&p))), Some(r"\\seestar\emmc images".into()));
        assert_eq!(parent(r"\\seestar\EMMC Images").as_deref(), Some(r"\\seestar"));
        assert_eq!(parent(r"\\seestar\EMMC Images\").as_deref(), Some(r"\\seestar"));
        assert_eq!((parent(r"\\seestar"), parent(r"D:\")), (None, None));
        assert_eq!(parent(r"D:\Astro").as_deref(), Some(r"D:\"));
    }

    #[test]
    fn bad_path_keeps_the_prompt_open() {
        let mut b = Bench::new(r"D:\Images");
        b.frame(vec![]);
        assert_eq!(b.added, None);
        assert!(!b.dialog.escape() && b.dialog.escape()); // back to the browser, then closed
    }

    /// Needs the telescope: cargo test -- --ignored seestar
    #[test]
    #[ignore]
    fn seestar() {
        let shares = list_shares(Path::new(r"\\seestar")).unwrap();
        println!("{shares:?}");
        assert!(!shares.is_empty() && shares.iter().all(|s| check(s).is_ok()));
        println!("{:?}", list_subdirs(&shares[0]));

        // from the computer to a folder in its share, back up and down again
        let share = shares[0].to_str().unwrap();
        let folder = list_subdirs(&shares[0]).remove(0);
        let mut b = Bench::new(r"\\seestar");
        b.click(share, 2);
        b.click(&folder_label(&folder), 1);
        assert_eq!((b.dialog.browser.location(), b.dialog.browser.chosen()), (Some(shares[0].clone()), Some(folder.clone())));
        assert_eq!(b.added, None);
        b.click("Up", 1);
        b.click(share, 2);
        b.click(&folder_label(&folder), 1);
        b.click("Add", 1);
        assert_eq!(b.added, Some(folder));
    }
}
