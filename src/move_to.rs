//! "Move n to folder…": move the selected files to a folder that the user chooses,
//! on the same drive.

use super::*;
use crate::import::{is_other_drive, progress_bar, Progress};

/// What became of the files.
#[derive(Debug, Default, PartialEq)]
pub struct Moved {
    pub dest: PathBuf,
    pub moved: usize,
    existing: Vec<PathBuf>, // left alone, because the folder has a file with that name
    errors: Vec<String>,
    left: usize, // not tried, because the user cancelled
}

/// Drive letter or network share of a path.
fn drive(path: &Path) -> Option<String> {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = path.components().next() else { return None };
    match prefix.kind() {
        Prefix::Disk(c) | Prefix::VerbatimDisk(c) => Some((c as char).to_uppercase().to_string()),
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            Some(format!("{}\\{}", server.to_string_lossy(), share.to_string_lossy()).to_lowercase())
        }
        _ => None,
    }
}

pub fn same_drive(a: &Path, b: &Path) -> bool {
    // follow links, which may lead to another drive
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    drive(&real(a)) == drive(&real(b))
}

/// Move a file without ever replacing one, and only on the same drive. Ok(false) if the name is taken.
fn move_file(from: &Path, to: &Path) -> Result<bool, String> {
    if to.try_exists().map_err(|e| e.to_string())? {
        return Ok(false);
    }
    match std::fs::rename(from, to) {
        Ok(()) => Ok(true),
        Err(e) if is_other_drive(&e) => Err("the folder is on another drive".into()),
        Err(e) => Err(e.to_string()),
    }
}

fn move_all(files: &[PathBuf], dest: PathBuf, progress: &Progress) -> Moved {
    let mut result = Moved { dest, ..Default::default() };
    progress.files.store(files.len() as u64, Ordering::SeqCst);
    for (i, file) in files.iter().enumerate() {
        if progress.cancel.load(Ordering::SeqCst) {
            result.left = files.len() - i;
            break;
        }
        match move_file(file, &result.dest.join(file.file_name().unwrap_or_default())) {
            Ok(true) => result.moved += 1,
            Ok(false) => result.existing.push(file.clone()),
            Err(e) => result.errors.push(format!("{}: {e}", file.display())),
        }
        progress.files_done.fetch_add(1, Ordering::SeqCst);
    }
    result
}

fn count(n: usize) -> String {
    if n == 1 { "1 file".into() } else { format!("{n} files") }
}

impl Moved {
    /// What the user should know. None if everything went as expected.
    pub fn message(&self) -> Option<String> {
        const MAX_LINES: usize = 100;
        let list = |lines: Vec<String>| {
            let more = lines.len().saturating_sub(MAX_LINES);
            let mut text = lines.into_iter().take(MAX_LINES).collect::<Vec<_>>().join("\n");
            if more > 0 {
                text += &format!("\n…and {more} more");
            }
            text
        };
        let mut parts = vec![];
        if !self.existing.is_empty() {
            let (n, names) = (self.existing.len(), self.existing.iter());
            let (exist, them) = if n == 1 { ("already exists", "it") } else { ("already exist", "them") };
            let names = names.map(|f| f.file_name().unwrap_or_default().to_string_lossy().into_owned());
            parts.push(format!(
                "{} {exist} in the destination folder and {} not moved. You have to move {them} manually:\n{}",
                count(n),
                if n == 1 { "was" } else { "were" },
                list(names.collect())
            ));
        }
        if !self.errors.is_empty() {
            parts.push(format!("{} could not be moved:\n{}", count(self.errors.len()), list(self.errors.clone())));
        }
        if self.left > 0 {
            parts.push(format!("Cancelled: {} left where they were.", count(self.left)));
        }
        if parts.is_empty() {
            return None;
        }
        parts.insert(0, format!("{} moved to {}", count(self.moved), self.dest.display()));
        Some(parts.join("\n\n"))
    }
}

struct Job {
    progress: Arc<Progress>,
    result: Receiver<Moved>,
}

/// Where the dialog was last time: the folder being browsed and the chosen one.
pub type Place = (Option<PathBuf>, PathBuf);

/// Modal dialog to choose the folder, and to show the progress.
pub struct MoveTo {
    files: Vec<PathBuf>,
    browser: browse::Browser,
    job: Option<Job>,
}

pub enum Outcome {
    Close,
    Finished(Moved),
}

impl MoveTo {
    pub fn new(files: Vec<PathBuf>, start: Option<Place>, ctx: &egui::Context) -> Self {
        let browser = match start {
            Some((at, choice)) => browse::Browser::with_choice(at, choice, ctx),
            None => browse::Browser::new(None, ctx),
        };
        MoveTo { files, browser, job: None }
    }

    pub fn running(&self) -> bool {
        self.job.is_some()
    }

    /// To start there next time; `dest` is where the files went.
    pub fn place(&self, dest: Option<PathBuf>) -> Option<Place> {
        let at = self.browser.location();
        dest.or(at.clone()).map(|choice| (at, choice))
    }

    fn start(&mut self, dest: PathBuf, ctx: &egui::Context) {
        if !dest.is_dir() {
            self.browser.error = Some(format!("Folder not found: {}", dest.display()));
            return;
        }
        let from = self.files.first().and_then(|f| f.parent()).unwrap_or(Path::new(""));
        let real = |p: &Path| std::fs::canonicalize(p).ok();
        if real(from) == real(&dest) {
            self.browser.error = Some("The files are in this folder already".into());
            return;
        }
        if !same_drive(from, &dest) {
            self.browser.error = Some("Files can't be moved to another drive. Choose a folder on the same drive.".into());
            return;
        }
        let (tx, result) = channel();
        let progress = Arc::new(Progress::default());
        self.job = Some(Job { progress: progress.clone(), result });
        let (files, ctx) = (self.files.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(move_all(&files, dest, &progress));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) -> Option<Outcome> {
        use std::sync::mpsc::TryRecvError;
        match self.job.as_ref()?.result.try_recv() {
            Ok(moved) => Some(Outcome::Finished(moved)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Outcome::Close),
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<Outcome> {
        self.browser.receive(ctx);
        let mut outcome = self.poll();
        if outcome.is_some() {
            return outcome;
        }
        let open = browse::dialog_window(ctx, "Move to folder", |ui| {
            let n = count(self.files.len());
            if let Some(job) = &self.job {
                ui.label(egui::RichText::new(format!("Moving {n}…")).color(PANEL_TEXT));
                ui.add_space(8.0);
                progress_bar(ui, &job.progress);
                return;
            }
            let folder = self.browser.chosen();
            let what = match &folder {
                Some(f) => format!("Move {n} to \"{}\"", folder_label(f)),
                None => format!("Choose a folder to move {n} to"),
            };
            ui.label(egui::RichText::new(what).color(PANEL_TEXT));
            ui.add_space(6.0);
            self.browser.show(ui);
            match browse::dialog_buttons(ui, "Move", folder.is_some()) {
                Some(true) => self.start(folder.unwrap_or_default(), ui.ctx()),
                Some(false) => outcome = Some(Outcome::Close),
                None => {}
            }
        });
        if !open {
            match &self.job {
                Some(job) => job.progress.cancel.store(true, Ordering::SeqCst),
                None => outcome = Some(Outcome::Close),
            }
        }
        outcome
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn existing_files_stay_as_they_are() {
        let base = std::env::temp_dir().join(format!("fitsy_move_to_{}", std::process::id()));
        let (from, to) = (base.join("from"), base.join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let files = ["a.fit", "b.fit", "c.fit"].map(|n| from.join(n));
        for f in &files {
            std::fs::write(f, "new").unwrap();
        }
        std::fs::write(to.join("b.fit"), "old").unwrap();

        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        app.dir = Some(from.clone());
        app.files = files.to_vec();
        app.ask_move_to(&ctx); // nothing selected
        assert!(app.moving.is_none());
        app.selected = files[..2].iter().cloned().collect();
        app.ask_move_to(&ctx);

        let dialog = app.moving.as_mut().unwrap();
        dialog.start(from.clone(), &ctx);
        assert!(!dialog.running() && dialog.browser.error.as_ref().unwrap().contains("already"));
        dialog.start(base.join("missing"), &ctx);
        assert!(!dialog.running());
        dialog.start(to.clone(), &ctx);
        assert!(app.importing());
        let moved = loop {
            match app.moving.as_mut().unwrap().poll() {
                Some(Outcome::Finished(moved)) => break moved,
                Some(Outcome::Close) => panic!(),
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        };
        app.finish_move_to(moved, &ctx);

        // next time that folder is chosen from the start
        app.ask_move_to(&ctx);
        let browser = &mut app.moving.as_mut().unwrap().browser;
        for _ in 0..1000 {
            browser.receive(&ctx);
            if browser.chosen().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(browser.chosen(), Some(to.clone()));
        app.moving = None;

        let text = |p: PathBuf| std::fs::read_to_string(p).unwrap();
        assert_eq!((text(to.join("a.fit")), text(to.join("b.fit"))), ("new".into(), "old".into()));
        assert_eq!(text(from.join("b.fit")), "new");
        assert!(!files[0].exists() && files[2].exists());
        assert_eq!(app.files, files[1..]);
        assert!(app.moving.is_none() && app.selected.len() == 1 && app.selected.contains(&files[1]));
        let message = app.dialog.unwrap().text;
        assert!(message.contains("1 file already exists") && message.ends_with("manually:\nb.fit"), "{message}");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn knows_other_drives() {
        let same = |a: &str, b: &str| drive(Path::new(a)) == drive(Path::new(b));
        assert!(same_drive(Path::new("C:\\"), Path::new("c:\\missing folder"))); // one of them is resolved
        assert!(same("\\\\?\\C:\\a", "c:\\b") && same("Q:\\a", "q:\\b\\c"));
        assert!(!same("C:\\", "Q:\\a") && !same("C:\\", "\\\\server\\share\\a"));
        assert!(same("\\\\server\\share\\a", "\\\\Server\\share\\b") && !same("\\\\server\\a\\x", "\\\\server\\b\\x"));
    }

    #[test]
    fn says_nothing_if_all_went_well_and_can_be_cancelled() {
        let base = std::env::temp_dir().join(format!("fitsy_move_cancel_{}", std::process::id()));
        let to = base.join("to");
        std::fs::create_dir_all(&to).unwrap();
        let files = [base.join("a.fit"), base.join("b.fit")];
        for f in &files {
            std::fs::write(f, "x").unwrap();
        }
        let p = Progress::default();
        p.cancel.store(true, Ordering::SeqCst);
        let r = move_all(&files, to.clone(), &p);
        assert!((r.moved, r.left) == (0, 2) && files.iter().all(|f| f.exists()));
        assert!(r.message().unwrap().contains("Cancelled: 2 files left"));

        let r = move_all(&files, to.clone(), &Progress::default());
        assert!(r.moved == 2 && r.message().is_none() && to.join("b.fit").exists());

        let r = move_all(&files, to, &Progress::default()); // they are gone from here
        assert_eq!((r.moved, r.existing.len()), (0, 2));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
