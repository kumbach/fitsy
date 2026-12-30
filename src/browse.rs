//! Browsing for a folder, for the dialogs that need one, and the "Add favorite" dialog.

use super::*;

type Listing = (u64, Option<PathBuf>, Result<Vec<PathBuf>, String>);

/// Path field and list of folders.
pub struct Browser {
    at: Option<PathBuf>, // folder whose sub-folders are listed; None = the drives
    path: String,        // the chosen folder, can be typed too
    chosen: bool,        // by the user, so not just where the dialog opened
    preselect: Option<PathBuf>, // to be chosen once the first folder is listed
    reveal: bool,               // scroll to the chosen folder
    folders: Vec<PathBuf>,
    listing: bool, // new folders are on their way
    listing_gen: u64,
    tx: Sender<Listing>,
    rx: Receiver<Listing>,
    pub error: Option<String>,
}

/// Folder for what was typed or pasted into the path field.
fn typed_path(text: &str) -> PathBuf {
    let text = text.trim().trim_matches('"');
    // "D:" alone means the current folder of that drive
    let text = if text.len() == 2 && text.ends_with(':') { format!("{text}\\") } else { text.to_string() };
    if network::is_network(Path::new(&text)) {
        return PathBuf::from(text.replace('/', "\\").trim_end_matches('\\'));
    }
    Path::new(&text).components().collect() // without "/" or a "\" at the end
}

impl Browser {
    pub fn new(start: Option<PathBuf>, ctx: &egui::Context) -> Self {
        let (tx, rx) = channel();
        let mut browser = Browser {
            at: None,
            path: String::new(),
            chosen: false,
            preselect: None,
            reveal: false,
            folders: vec![],
            listing: false,
            listing_gen: 0,
            tx,
            rx,
            error: None,
        };
        browser.browse(start, ctx);
        browser
    }

    /// Lists `at`, with a folder that counts as chosen already.
    pub fn with_choice(at: Option<PathBuf>, choice: PathBuf, ctx: &egui::Context) -> Self {
        Browser { preselect: Some(choice), chosen: true, ..Browser::new(at, ctx) }
    }

    /// The folder being browsed, to start there next time.
    pub fn location(&self) -> Option<PathBuf> {
        self.at.clone()
    }

    /// The folder that the user chose.
    pub fn chosen(&self) -> Option<PathBuf> {
        Some(typed_path(&self.path)).filter(|p| self.chosen && (p.is_absolute() || network::is_server(p)))
    }

    /// List a folder in the background: the drive may be slow or a network share.
    fn browse(&mut self, dir: Option<PathBuf>, ctx: &egui::Context) {
        self.listing_gen += 1;
        self.listing = true;
        let (gen, tx, ctx) = (self.listing_gen, self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let folders = match &dir {
                None => Ok(list_drives()),
                Some(d) if network::is_server(d) => network::list_shares(d),
                Some(d) if !d.is_absolute() => Err("Enter a full path, such as D:\\Images".into()),
                Some(d) => std::fs::read_dir(d)
                    .map(|_| list_subdirs(d))
                    .map_err(|e| format!("Could not open {}: {e}", d.display())),
            };
            let _ = tx.send((gen, dir, folders));
            ctx.request_repaint();
        });
    }

    /// Go to a folder that the user entered elsewhere.
    pub fn open(&mut self, dir: PathBuf, ctx: &egui::Context) {
        self.chosen = true;
        self.error = None;
        self.browse(Some(dir), ctx);
    }

    pub fn receive(&mut self, ctx: &egui::Context) {
        while let Ok((gen, dir, folders)) = self.rx.try_recv() {
            if gen != self.listing_gen {
                continue;
            }
            self.listing = false;
            match folders {
                Ok(folders) => {
                    let choice = self.preselect.take();
                    self.reveal = choice.is_some();
                    self.path = choice.as_ref().or(dir.as_ref()).map(|d| d.display().to_string()).unwrap_or_default();
                    self.at = dir;
                    self.folders = folders;
                    self.error = None;
                }
                // the folder of last time is gone: start with the drives
                Err(_) if gen == 1 => {
                    self.preselect = None;
                    self.browse(None, ctx);
                }
                Err(e) => self.error = Some(e),
            }
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        let mut go = None;
        ui.horizontal(|ui| {
            let up = ui.add_enabled(self.at.is_some(), egui::Button::new("Up").min_size(egui::vec2(40.0, 22.0)));
            if up.tip("Go to the parent folder").clicked() {
                go = Some(self.at.as_deref().and_then(network::parent_folder));
            }
            let edit = egui::TextEdit::singleline(&mut self.path)
                .hint_text("Choose a folder below or enter its path")
                .margin(egui::Margin::symmetric(4.0, 4.0))
                .desired_width(f32::INFINITY);
            let edit = ui.add(edit);
            self.chosen |= edit.changed();
            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !self.path.trim().is_empty() {
                go = Some(Some(typed_path(&self.path)));
            }
        });
        ui.add_space(6.0);
        egui::Frame::none().fill(Color32::from_gray(20)).inner_margin(4.0).show(ui, |ui| {
            let orig = style_scrollbar(ui);
            egui::ScrollArea::vertical().id_salt(&self.at).max_height(260.0).min_scrolled_height(260.0).auto_shrink(false).show(
                ui,
                |ui| {
                    restore_widget_bg(ui, &orig);
                    ui.visuals_mut().widgets.inactive.fg_stroke.color = PANEL_TEXT;
                    if self.folders.is_empty() {
                        ui.weak(if self.listing { "Loading…" } else { "No folders in here" });
                    }
                    let chosen = norm(&typed_path(&self.path));
                    for folder in &self.folders {
                        let is_chosen = norm(folder) == chosen;
                        let r = ui.selectable_label(is_chosen, folder_label(folder));
                        if is_chosen && std::mem::take(&mut self.reveal) {
                            r.scroll_to_me(Some(egui::Align::Center));
                        }
                        if r.double_clicked() {
                            go = Some(Some(folder.clone()));
                        } else if r.clicked() {
                            self.path = folder.display().to_string();
                            self.chosen = true;
                            self.error = None;
                        }
                    }
                },
            );
        });
        ui.add_space(4.0);
        match &self.error {
            Some(error) => ui.label(egui::RichText::new(error).color(DANGER)),
            None => ui.weak("Click a folder to choose it, double-click to open it."),
        };
        if let Some(dir) = go {
            self.chosen = true;
            self.browse(dir, ui.ctx());
        }
    }
}

/// Modal window. False if the user closed it.
pub fn dialog_window(ctx: &egui::Context, title: &str, contents: impl FnOnce(&mut egui::Ui)) -> bool {
    dialog_backdrop(ctx);
    let mut open = true;
    egui::Window::new(title)
        .id(egui::Id::new((title, "dialog")))
        .order(egui::Order::Foreground) // above the backdrop
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(480.0);
            ui.add_space(6.0);
            contents(ui);
        });
    open
}

/// Buttons below the browser: Some(true) for the one named `ok`, Some(false) for Cancel.
pub fn dialog_buttons(ui: &mut egui::Ui, ok: &str, enabled: bool) -> Option<bool> {
    ui.add_space(10.0);
    let row = egui::vec2(ui.available_width(), 24.0);
    ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let button = |text| egui::Button::new(text).min_size(egui::vec2(76.0, 24.0));
        let cancel = ui.add(button("Cancel")).clicked();
        let ok = ui.add_enabled(enabled, button(ok)).clicked();
        (ok || cancel).then_some(ok)
    })
    .inner
}

/// Modal dialog to choose a folder for the favorites.
pub struct AddFavorite {
    pub browser: Browser,
    network: Option<network::NetworkPrompt>, // shown instead of the browser
}

pub enum Choice {
    Close,
    Add(PathBuf),
}

impl AddFavorite {
    pub fn new(start: Option<PathBuf>, ctx: &egui::Context) -> Self {
        AddFavorite { browser: Browser::new(start, ctx), network: None }
    }

    /// Esc goes back from the network prompt to the browser. True if the dialog is to be closed.
    pub fn escape(&mut self) -> bool {
        self.network.take().is_none()
    }

    fn add(&mut self, folder: PathBuf) -> Option<Choice> {
        if folder.is_dir() || network::is_server(&folder) {
            return Some(Choice::Add(folder));
        }
        self.browser.error = Some(format!("Folder not found: {}", folder.display()));
        None
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<Choice> {
        self.browser.receive(ctx);
        if let Some(prompt) = &mut self.network {
            match prompt.show(ctx) {
                Some(answer) => {
                    self.network = None;
                    if let network::Answer::Open(path) = answer {
                        self.browser.open(path, ctx);
                    }
                    ctx.request_repaint();
                }
                None => {}
            }
            return None;
        }
        let mut choice = None;
        let open = dialog_window(ctx, "Add favorite", |ui| {
            let folder = self.browser.chosen();
            let what = match &folder {
                Some(f) => format!("Add \"{}\" to the favorites", folder_label(f)),
                None => "Choose a folder to add to the favorites".into(),
            };
            let row = egui::vec2(ui.available_width(), 24.0);
            ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let button = ui.add(egui::Button::new("Network…").min_size(egui::vec2(76.0, 24.0)));
                if button.tip(r"Enter a network path, such as \\seestar").clicked() {
                    self.network = Some(network::NetworkPrompt::new());
                    ui.ctx().request_repaint();
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    tip::short_label(ui, egui::RichText::new(what).color(PANEL_TEXT));
                });
            });
            ui.add_space(6.0);
            self.browser.show(ui);
            choice = match dialog_buttons(ui, "Add", folder.is_some()) {
                Some(true) => self.add(folder.unwrap_or_default()),
                Some(false) => Some(Choice::Close),
                None => None,
            };
        });
        if !open {
            choice = Some(Choice::Close);
        }
        choice
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn typed_paths() {
        assert_eq!(typed_path(" \"D:\\My images\" "), PathBuf::from("D:\\My images"));
        assert_eq!(typed_path("D:/My images/").to_str(), Some("D:\\My images"));
        assert_eq!(typed_path("D:").to_str(), Some("D:\\"));
        assert_eq!(typed_path(r"\\seestar\").to_str(), Some(r"\\seestar"));
        assert_eq!(typed_path("//seestar/EMMC Images/").to_str(), Some(r"\\seestar\EMMC Images"));
        assert!(list_drives().contains(&PathBuf::from("C:\\")));
    }

    #[test]
    fn adds_only_a_chosen_folder_that_exists() {
        let ctx = egui::Context::default();
        let dir = std::env::temp_dir();
        let mut dialog = AddFavorite::new(Some(dir.clone()), &ctx);
        while dialog.browser.listing {
            dialog.browser.receive(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // where it opened is not a choice yet
        assert!(dialog.browser.location() == Some(dir.clone()) && dialog.browser.chosen().is_none());

        dialog.browser.chosen = true;
        let folder = dialog.browser.chosen().unwrap();
        assert_eq!(norm(&folder), norm(&dir));
        assert!(matches!(dialog.add(folder), Some(Choice::Add(f)) if norm(&f) == norm(&dir)));
        assert!(dialog.add(dir.join("fitsy_missing_folder")).is_none());
        assert!(dialog.browser.error.take().unwrap().contains("not found"));

        // whole drives can be favorites, relative paths can't
        dialog.browser.path = "C:".into();
        assert_eq!(dialog.browser.chosen(), Some(PathBuf::from("C:\\")));
        dialog.browser.path = "images".into();
        assert_eq!(dialog.browser.chosen(), None);
    }
}
