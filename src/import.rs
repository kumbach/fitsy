//! "Import Folder…": copy or move a folder from anywhere into a folder of the tree.
//! "Move or Copy…": copy or move a folder of the tree to anywhere.

use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

// ───────────────────────── file operations ─────────────────────────

/// Shared between the import thread and the dialog.
#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub files_done: AtomicU64,
    bytes: AtomicU64,
    bytes_done: AtomicU64,
    removing: AtomicBool, // everything is copied, the original is being removed
    pub cancel: AtomicBool,
}

#[derive(Debug, PartialEq)]
pub struct Imported {
    pub source: PathBuf,
    pub target: PathBuf,
    pub moved: bool,          // the source is gone
    pub merged: bool,         // the target existed already
    pub note: Option<String>, // something the user should know
}

/// Everything inside a folder, relative to it. Folders come before their contents.
#[derive(Default)]
struct Contents {
    dirs: Vec<PathBuf>,
    files: Vec<(PathBuf, u64)>, // with their size
}

impl Contents {
    fn read(&mut self, root: &Path, rel: &Path, cancel: &AtomicBool) -> Result<(), String> {
        let dir = root.join(rel);
        let err = |e: std::io::Error| format!("Could not read {}: {e}", dir.display());
        for entry in std::fs::read_dir(&dir).map_err(err)? {
            if cancel.load(Ordering::SeqCst) {
                return Ok(());
            }
            let entry = entry.map_err(err)?;
            let (kind, rel) = (entry.file_type().map_err(err)?, rel.join(entry.file_name()));
            if kind.is_symlink() {
                return Err(format!("{} is a link to another place, which can't be copied", root.join(rel).display()));
            } else if kind.is_dir() {
                self.dirs.push(rel.clone());
                self.read(root, &rel, cancel)?;
            } else {
                self.files.push((rel, entry.metadata().map_err(err)?.len()));
            }
        }
        Ok(())
    }
}

const OTHER_DRIVE: &str = "A folder can't be moved to another drive. Use Copy instead.";

/// Where the folder `source` will be when it is copied or moved into the folder `dest`.
fn target_in(source: &Path, dest: &Path) -> Result<PathBuf, String> {
    let name = source.file_name().filter(|_| source.is_absolute()).ok_or("Choose a folder, not a whole drive")?;
    for dir in [source, dest] {
        if !dir.is_dir() {
            return Err(format!("Folder not found: {}", dir.display()));
        }
    }
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if contains(&real(source), &real(dest)) {
        return Err("A folder can't be copied or moved into itself".into());
    }
    let target = dest.join(name);
    if contains(&real(&target), &real(source)) {
        return Err(format!("\"{}\" is already in \"{}\"", name.to_string_lossy(), folder_label(dest)));
    }
    Ok(target)
}

/// Copy or move the folder `source` into the folder `dest`. None if it was cancelled.
/// Moving to another drive is only possible with `any_drive`.
fn import_folder(
    source: &Path,
    dest: &Path,
    moving: bool,
    any_drive: bool,
    progress: &Progress,
) -> Result<Option<Imported>, String> {
    let target = target_in(source, dest)?;
    if moving && !any_drive && !move_to::same_drive(source, dest) {
        return Err(OTHER_DRIVE.into());
    }
    let merged = target.exists();
    if moving && !merged {
        match rename_retrying(source, &target) {
            Ok(()) => {
                let source = source.to_path_buf();
                return Ok(Some(Imported { source, target, moved: true, merged, note: None }));
            }
            Err(e) if is_other_drive(&e) && !any_drive => return Err(OTHER_DRIVE.into()),
            // another drive: copy, then remove the original
            Err(e) if is_other_drive(&e) => {}
            Err(e) => return Err(format!("Could not move the folder: {e}")),
        }
    }
    copy_folder(source, target, moving, merged, progress)
}

pub fn is_other_drive(e: &std::io::Error) -> bool {
    // ERROR_NOT_SAME_DEVICE / EXDEV
    e.raw_os_error() == Some(if cfg!(windows) { 17 } else { 18 })
}

/// Is this file the same as another one, byte for byte?
fn same_contents(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (mut a, mut b) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut buf_a, mut buf_b) = (vec![0; 1 << 20], vec![0; 1 << 20]);
    loop {
        let n = a.read(&mut buf_a)?;
        if n == 0 {
            return Ok(true);
        }
        if b.read_exact(&mut buf_b[..n]).is_err() || buf_a[..n] != buf_b[..n] {
            return Ok(false);
        }
    }
}

/// Where to put a file: `to`, or with a suffix _1, _2… if there is a different file already.
/// None if the same file is there.
fn free_path(from: &Path, to: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut path = to.to_path_buf();
    let mut n = 0;
    while path.exists() {
        if path.is_file() && same_contents(from, &path)? {
            return Ok(None);
        }
        n += 1;
        let stem = to.file_stem().unwrap_or_default().to_string_lossy();
        let ext = to.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        path = to.with_file_name(format!("{stem}_{n}{ext}"));
    }
    Ok(Some(path))
}

/// What has been done so far, so that it can be undone.
#[derive(Default)]
struct Done {
    dirs: Vec<PathBuf>,               // created
    copied: Vec<PathBuf>,             // created
    renamed: Vec<(PathBuf, PathBuf)>, // (from, to)
    originals: Vec<PathBuf>,          // files that exist in the target too
    skipped: usize,                   // the same file was there
    suffixed: usize,                  // a different file with that name was there
}

impl Done {
    /// False if something could not be undone.
    fn undo(&self) -> bool {
        let mut ok = true;
        for (from, to) in self.renamed.iter().rev() {
            ok &= rename_retrying(to, from).is_ok();
        }
        for file in &self.copied {
            ok &= std::fs::remove_file(file).is_ok() || !file.exists();
        }
        for dir in self.dirs.iter().rev() {
            ok &= std::fs::remove_dir(dir).is_ok();
        }
        ok
    }
}

/// Copy or move the contents of a folder into `target`, which is created or added to. No file is
/// overwritten. With `moving` the files are renamed if `rename` is set and possible; otherwise
/// the originals are removed, but only after everything has been copied.
/// If it is cancelled or fails, everything is put back as it was.
fn copy_folder(
    source: &Path,
    target: PathBuf,
    moving: bool,
    rename: bool,
    progress: &Progress,
) -> Result<Option<Imported>, String> {
    let cancelled = || progress.cancel.load(Ordering::SeqCst);
    let mut contents = Contents::default();
    contents.read(source, Path::new(""), &progress.cancel)?;
    if cancelled() {
        return Ok(None);
    }
    progress.files.store(contents.files.len() as u64, Ordering::SeqCst);
    progress.bytes.store(contents.files.iter().map(|f| f.1).sum(), Ordering::SeqCst);

    let merged = target.is_dir();
    let mut done = Done::default();
    let mut rename = rename && moving;
    let mut copy = || -> Result<(), String> {
        for dir in std::iter::once(target.clone()).chain(contents.dirs.iter().map(|d| target.join(d))) {
            if !dir.is_dir() {
                std::fs::create_dir(&dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
                done.dirs.push(dir);
            }
        }
        for (file, size) in &contents.files {
            if cancelled() {
                return Ok(());
            }
            let (from, to) = (source.join(file), target.join(file));
            let verb = if moving { "move" } else { "copy" };
            let err = |e: std::io::Error| format!("Could not {verb} {}: {e}", from.display());
            let free = free_path(&from, &to).map_err(err)?;
            done.suffixed += free.as_ref().is_some_and(|f| *f != to) as usize;
            match free {
                None => {
                    done.skipped += 1;
                    done.originals.push(from.clone());
                }
                Some(to) => {
                    if rename {
                        match rename_retrying(&from, &to) {
                            Ok(()) => done.renamed.push((from.clone(), to.clone())),
                            Err(e) if is_other_drive(&e) => rename = false,
                            Err(e) => return Err(err(e)),
                        }
                    }
                    if !rename {
                        done.copied.push(to.clone()); // even if it is only copied in part
                        if std::fs::copy(&from, &to).map_err(err)? != *size {
                            return Err(format!("{} changed while it was being copied", from.display()));
                        }
                        done.originals.push(from.clone());
                    }
                }
            }
            progress.files_done.fetch_add(1, Ordering::SeqCst);
            progress.bytes_done.fetch_add(*size, Ordering::SeqCst);
        }
        Ok(())
    };
    let result = copy();
    if result.is_err() || cancelled() {
        let undone = done.undo();
        return match result {
            Ok(()) if undone => Ok(None),
            Err(e) if undone => Err(e),
            result => Err(format!(
                "{}\nNot everything could be put back. Check these folders:\n{}\n{}",
                result.err().unwrap_or("Cancelled.".into()),
                source.display(),
                target.display()
            )),
        };
    }

    let mut notes = vec![];
    if done.skipped > 0 {
        notes.push(format!("Skipped, because the same file was already there: {}", done.skipped));
    }
    if done.suffixed > 0 {
        notes.push(format!(
            "Added with a number after the name, because a different file had that name: {}",
            done.suffixed
        ));
    }
    let mut moved = false;
    if moving {
        progress.removing.store(true, Ordering::SeqCst);
        // only what was copied: files that were added in the meantime stay
        for file in &done.originals {
            let _ = std::fs::remove_file(file);
        }
        for dir in contents.dirs.iter().rev() {
            let _ = std::fs::remove_dir(source.join(dir));
        }
        let _ = std::fs::remove_dir(source);
        moved = !source.exists();
        if !moved {
            notes.push(format!(
                "Everything was copied, but the original could not be removed completely:\n{}",
                source.display()
            ));
        }
    }
    let note = (!notes.is_empty()).then(|| notes.join("\n\n"));
    Ok(Some(Imported { source: source.to_path_buf(), target, moved, merged, note }))
}

// ───────────────────────── dialog ─────────────────────────

struct Job {
    moving: bool,
    name: String,
    progress: Arc<Progress>,
    result: Receiver<Result<Option<Imported>, String>>,
}

/// Modal dialog to browse for a folder and copy or move it into `dest`, or the other way round:
/// to browse for the place where a given folder is to go.
pub struct Import {
    dest: PathBuf,            // once it is known
    folder: Option<PathBuf>,  // to be moved or copied; None = the user chooses what to import
    browser: browse::Browser, // for the other one
    confirm: Option<Confirm>, // asking for confirmation
    job: Option<Job>,
}

#[derive(Clone)]
struct Confirm {
    source: PathBuf,
    target: PathBuf,
    moving: bool,
    exists: bool, // the target
}

/// What the user wants, or what happened, after a frame of the dialog.
pub enum Outcome {
    Close,
    Start { source: PathBuf, moving: bool },
    Finished(Imported),
}

impl Import {
    pub fn new(dest: PathBuf, start: Option<PathBuf>, ctx: &egui::Context) -> Self {
        Import { dest, folder: None, browser: browse::Browser::new(start, ctx), confirm: None, job: None }
    }

    /// Move or copy `folder` to a place that the user chooses.
    pub fn send(folder: PathBuf, ctx: &egui::Context) -> Self {
        let near = network::parent_folder(&folder);
        Import { folder: Some(folder), ..Import::new(PathBuf::new(), near, ctx) }
    }

    pub fn title(&self) -> &'static str {
        if self.folder.is_some() { "Move or copy folder" } else { "Import folder" }
    }

    pub fn running(&self) -> bool {
        self.job.is_some()
    }

    /// Esc goes back from the confirmation to the browser. True if the dialog is to be closed.
    pub fn escape(&mut self) -> bool {
        self.confirm.take().is_none() && !self.running()
    }

    /// Where the user was browsing for a folder to import, to start there next time.
    pub fn import_location(&self) -> Option<Option<PathBuf>> {
        self.folder.is_none().then(|| self.browser.location())
    }

    pub fn start(&mut self, source: PathBuf, moving: bool, ctx: &egui::Context) {
        let (tx, result) = channel();
        let progress = Arc::new(Progress::default());
        self.browser.error = None;
        self.job = Some(Job { moving, name: folder_label(&source), progress: progress.clone(), result });
        let (dest, any_drive, ctx) = (self.dest.clone(), self.folder.is_none(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(import_folder(&source, &dest, moving, any_drive, &progress));
            ctx.request_repaint();
        });
    }

    /// Has the import finished? If it failed, the dialog shows why and stays open.
    fn poll(&mut self) -> Option<Outcome> {
        use std::sync::mpsc::TryRecvError;
        let result = match self.job.as_ref()?.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("It stopped unexpectedly".into()),
        };
        self.job = None;
        match result {
            Ok(Some(imported)) => return Some(Outcome::Finished(imported)),
            Ok(None) => return Some(Outcome::Close),
            Err(e) => self.browser.error = Some(e),
        }
        None
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<Outcome> {
        self.browser.receive(ctx);
        let mut outcome = self.poll();
        if outcome.is_some() {
            return outcome;
        }
        dialog_backdrop(ctx);
        let mut open = true;
        egui::Window::new(self.title())
            .id(egui::Id::new("import_dialog"))
            .order(egui::Order::Foreground) // above the backdrop
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(480.0);
                ui.add_space(6.0);
                if let Some(job) = &self.job {
                    show_progress(ui, job);
                } else if self.confirm.is_some() {
                    outcome = self.show_confirm(ui);
                } else {
                    outcome = self.show_browser(ui);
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

    fn ask(&mut self, source: PathBuf, moving: bool) {
        let target = self.dest.join(source.file_name().unwrap_or_default());
        self.confirm = Some(Confirm { exists: target.is_dir(), source, target, moving });
    }

    /// Like `ask`, for the folder that is to go to `dest`. Says so if it can't.
    fn ask_to(&mut self, dest: PathBuf, moving: bool) {
        let Some(folder) = self.folder.clone() else { return };
        self.browser.error = match target_in(&folder, &dest) {
            Err(e) => Some(e),
            Ok(_) if moving && !move_to::same_drive(&folder, &dest) => Some(OTHER_DRIVE.into()),
            Ok(_) => None,
        };
        if self.browser.error.is_none() {
            self.dest = dest;
            self.ask(folder, moving);
        }
    }

    /// Ask before anything is copied or moved.
    fn show_confirm(&mut self, ui: &mut egui::Ui) -> Option<Outcome> {
        let Confirm { source, target, moving, exists } = self.confirm.clone()?;
        let question = if moving { "Move this folder and everything in it?" } else { "Copy this folder and everything in it?" };
        ui.label(egui::RichText::new(question).color(PANEL_TEXT));
        ui.add_space(8.0);
        for (title, path) in [("From", &source), ("To", &target)] {
            egui::Frame::none().fill(Color32::from_gray(20)).inner_margin(8.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.weak(title);
                ui.label(egui::RichText::new(path.display().to_string()).size(15.0).color(Color32::WHITE));
            });
            ui.add_space(6.0);
        }
        if exists {
            let text = "The destination folder already exists, so the files are added to it. Nothing is overwritten.";
            ui.label(egui::RichText::new(text).color(PANEL_TEXT));
            ui.add_space(4.0);
        }
        if moving {
            ui.label(egui::RichText::new("The original folder will be removed.").color(DANGER));
        } else {
            ui.weak("The original folder stays where it is.");
        }
        ui.add_space(10.0);
        let (mut yes, mut back) = (false, false);
        let row = egui::vec2(ui.available_width(), 24.0);
        ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let button = |ui: &mut egui::Ui, text| {
                ui.add(egui::Button::new(text).min_size(egui::vec2(76.0, 24.0))).clicked()
            };
            back = button(ui, "Back");
            yes = button(ui, if moving { "Move" } else { "Copy" });
        });
        // Enter confirms, as in the other dialogs (but not while it is held down)
        yes |= !back
            && ui.input(|i| {
                i.events.iter().any(
                    |e| matches!(e, egui::Event::Key { key: Key::Enter, pressed: true, repeat: false, .. }),
                )
            });
        if yes || back {
            self.confirm = None;
        }
        yes.then_some(Outcome::Start { source, moving })
    }

    fn show_browser(&mut self, ui: &mut egui::Ui) -> Option<Outcome> {
        let mut outcome = None;
        let sending = self.folder.is_some();
        // a drive or share can be the destination, but it can't be imported
        let chosen = self.browser.chosen().filter(|c| if sending { !network::is_server(c) } else { !is_top(c) });
        let what = match (&self.folder, &chosen) {
            (Some(f), Some(c)) => format!("Move or copy \"{}\" into \"{}\"", folder_label(f), folder_label(c)),
            (Some(f), None) => format!("Choose the folder to move or copy \"{}\" into", folder_label(f)),
            (None, Some(c)) => format!("Import \"{}\" into {}", folder_label(c), self.dest.display()),
            (None, None) => format!("Choose a folder to import into {}", self.dest.display()),
        };
        ui.label(egui::RichText::new(what).color(PANEL_TEXT));
        ui.add_space(6.0);
        self.browser.show(ui);
        ui.add_space(10.0);
        let row = egui::vec2(ui.available_width(), 24.0);
        ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let button = |ui: &mut egui::Ui, enabled, text, tip| {
                let button = egui::Button::new(text).min_size(egui::vec2(76.0, 24.0));
                ui.add_enabled(enabled, button).tip(tip).clicked()
            };
            if button(ui, true, "Cancel", "Close without moving or copying") {
                outcome = Some(Outcome::Close);
            }
            let ok = chosen.is_some();
            let moved = button(ui, ok, "Move…", "Move the folder: the original is removed");
            let copied = button(ui, ok, "Copy…", "Copy the folder: the original stays");
            if let Some(chosen) = chosen.filter(|_| moved || copied) {
                if sending {
                    self.ask_to(chosen, moved);
                } else {
                    self.ask(chosen, moved);
                }
            }
        });
        outcome
    }
}

fn show_progress(ui: &mut egui::Ui, job: &Job) {
    let p = &job.progress;
    let removing = p.removing.load(Ordering::SeqCst);
    let cancelling = p.cancel.load(Ordering::SeqCst) && !removing;
    let what = match (cancelling, removing, job.moving) {
        (true, ..) => "Cancelling",
        (_, true, _) => "Removing the original of",
        (_, _, true) => "Moving",
        _ => "Copying",
    };
    ui.label(egui::RichText::new(format!("{what} \"{}\"…", job.name)).color(PANEL_TEXT));
    ui.add_space(8.0);
    progress_bar(ui, p);
}

/// How far it is, with a Cancel button. Measured in bytes, or in files if the bytes aren't known.
pub fn progress_bar(ui: &mut egui::Ui, p: &Progress) {
    let get = |n: &AtomicU64| n.load(Ordering::SeqCst);
    let (done, all) = if get(&p.bytes) > 0 { (&p.bytes_done, &p.bytes) } else { (&p.files_done, &p.files) };
    let done = get(done) as f32 / get(all).max(1) as f32;
    let busy = p.cancel.load(Ordering::SeqCst) || p.removing.load(Ordering::SeqCst);
    ui.add(egui::ProgressBar::new(done).desired_width(ui.available_width()).fill(ACCENT));
    ui.add_space(4.0);
    ui.weak(format!("{} of {} files", get(&p.files_done), get(&p.files)));
    ui.add_space(8.0);
    let row = egui::vec2(ui.available_width(), 24.0);
    ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let cancel = egui::Button::new("Cancel").min_size(egui::vec2(76.0, 24.0));
        if ui.add_enabled(!busy, cancel).clicked() {
            p.cancel.store(true, Ordering::SeqCst);
        }
    });
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// `<temp>/fitsy_import_<name>/{from/night/{a.fit,sub/b.fit,empty},to}`
    fn setup(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("fitsy_import_{name}_{}", std::process::id()));
        let (night, to) = (base.join("from").join("night"), base.join("to"));
        std::fs::create_dir_all(night.join("sub")).unwrap();
        std::fs::create_dir_all(night.join("empty")).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(night.join("a.fit"), "aaaa").unwrap();
        std::fs::write(night.join("sub").join("b.fit"), "bb").unwrap();
        (base, night, to)
    }

    fn is_complete(night: &Path) -> bool {
        let text = |p: PathBuf| std::fs::read_to_string(p).unwrap_or_default();
        text(night.join("a.fit")) == "aaaa" && text(night.join("sub").join("b.fit")) == "bb" && night.join("empty").is_dir()
    }

    #[test]
    fn copies_and_refuses_bad_sources() {
        let (base, night, to) = setup("copy");
        let p = Progress::default();
        let done = import_folder(&night, &to, false, true, &p).unwrap().unwrap();
        assert_eq!((done.target, done.moved, done.merged, done.note), (to.join("night"), false, false, None));
        assert!(is_complete(&night) && is_complete(&to.join("night")));
        assert_eq!((p.files_done.into_inner(), p.bytes_done.into_inner()), (2, 6));

        let refused = |source: &Path, dest: &Path| {
            [false, true].map(|moving| import_folder(source, dest, moving, true, &Progress::default()).unwrap_err())
        };
        assert!(refused(&night, night.parent().unwrap())[1].contains("already in"));
        assert!(refused(&night, &night)[1].contains("into itself"));
        assert!(refused(&night, &night.join("sub"))[1].contains("into itself"));
        assert!(refused(&base.join("missing"), &to)[1].contains("not found"));
        assert!(refused(Path::new("C:\\"), &to)[1].contains("whole drive"));
        assert!(refused(Path::new("night"), &to)[1].contains("whole drive"));
        assert!(is_complete(&night));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn moves_on_same_drive_and_between_drives() {
        let (base, night, to) = setup("move");
        let done = import_folder(&night, &to, true, false, &Progress::default()).unwrap().unwrap();
        assert!(done.moved && !night.exists() && is_complete(&to.join("night")));

        // between drives it is copied first
        let back = base.join("back");
        let done = copy_folder(&to.join("night"), back.clone(), true, false, &Progress::default()).unwrap().unwrap();
        assert!(done.moved && !to.join("night").exists() && is_complete(&back));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn adds_to_existing_folder_without_overwriting() {
        // copied; moved by renaming; moved by copying and removing
        for (moving, rename) in [(false, false), (true, true), (true, false)] {
            let (base, night, to) = setup("merge");
            let target = to.join("night");
            std::fs::create_dir_all(target.join("sub")).unwrap();
            std::fs::write(target.join("a.fit"), "diff").unwrap(); // same name and size
            std::fs::write(target.join("sub").join("b.fit"), "bb").unwrap(); // same file
            std::fs::write(target.join("old.fit"), "old").unwrap();
            std::fs::write(night.join("new.fit"), "new").unwrap();

            let done = copy_folder(&night, target.clone(), moving, rename, &Progress::default()).unwrap().unwrap();
            assert!(done.merged && done.moved == moving && night.exists() != moving);
            let note = done.note.unwrap();
            assert!(note.contains("already there: 1") && note.contains("had that name: 1"), "{note}");
            let text = |name: &str| std::fs::read_to_string(target.join(name)).unwrap();
            assert_eq!(["a.fit", "a_1.fit", "old.fit", "new.fit"].map(text), ["diff", "aaaa", "old", "new"]);
            assert_eq!(std::fs::read_dir(target.join("sub")).unwrap().count(), 1);

            if !moving {
                // again: everything is there, also under its other name
                let done = import_folder(&night, &to, false, true, &Progress::default()).unwrap().unwrap();
                assert!(done.note.unwrap().ends_with("already there: 3"));
                assert_eq!(std::fs::read_dir(&target).unwrap().count(), 6);
            }
            std::fs::remove_dir_all(&base).unwrap();
        }
    }

    #[test]
    fn failed_or_cancelled_move_keeps_original_only() {
        use std::os::windows::fs::OpenOptionsExt;
        let (base, night, to) = setup("fail");
        // a file that nobody else may read
        let file = night.join("sub").join("b.fit");
        let locked = std::fs::OpenOptions::new().read(true).share_mode(0).open(&file).unwrap();
        let target = to.join("night");
        for rename in [false, true] {
            let e = copy_folder(&night, target.clone(), true, rename, &Progress::default()).unwrap_err();
            assert!(e.contains("b.fit") && !e.contains("put back"), "{e}");
            assert!(!target.exists() && night.join("a.fit").exists());
        }
        // what was in the target before stays
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("a.fit"), "old").unwrap();
        for rename in [false, true] {
            assert!(copy_folder(&night, target.clone(), true, rename, &Progress::default()).is_err());
            assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
            assert_eq!(std::fs::read_to_string(target.join("a.fit")).unwrap(), "old");
        }
        drop(locked);
        std::fs::remove_dir_all(&target).unwrap();
        assert!(is_complete(&night));

        let p = Progress::default();
        p.cancel.store(true, Ordering::SeqCst);
        assert_eq!(copy_folder(&night, target.clone(), true, false, &p), Ok(None));
        assert!(!target.exists() && is_complete(&night));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn app_follows_a_moved_folder() {
        let (base, night, to) = setup("app");
        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        let from = base.join("from");
        app.favorites = vec![base.clone(), night.clone()];
        app.tree_root = Some(base.clone());
        app.dir = Some(night.clone());
        app.files = vec![night.join("a.fit")];
        app.children.insert(from.clone(), Some(vec![night.clone()]));
        app.children.insert(to.clone(), Some(vec![]));

        app.import = Some(Import::new(to.clone(), None, &ctx));
        app.start_import(night.clone(), true, &ctx);
        let import = app.import.as_mut().unwrap();
        assert!(import.running());
        let done = loop {
            match import.poll() {
                Some(Outcome::Finished(done)) => break done,
                Some(_) => panic!(),
                None => assert_eq!(import.browser.error, None),
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        app.finish_import(done, &ctx);

        let target = to.join("night");
        assert!(app.import.is_none() && app.dialog.is_none());
        assert_eq!(app.favorites, [base.clone(), target.clone()]);
        assert_eq!(app.dir, Some(target.clone()));
        assert_eq!(app.files, [target.join("a.fit")]);
        assert_eq!(app.children[&from], Some(vec![]));
        assert_eq!(app.open_node, Some(norm(&to)));
        let listed = app.children_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(listed, (to, vec![target]));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn app_follows_a_merged_folder() {
        let (base, night, to) = setup("appmerge");
        let target = to.join("night");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("a.fit"), "diff").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::new(None, 400);
        app.favorites = vec![night.clone(), target.clone()];
        app.tree_root = Some(night.clone());
        app.dir = Some(night.clone());
        app.files = vec![night.join("a.fit")];
        app.selected.insert(night.join("a.fit"));
        app.set_nickname(&night, "Best");

        let done = import_folder(&night, &to, true, true, &Progress::default()).unwrap().unwrap();
        app.finish_import(done, &ctx);
        assert_eq!(app.favorites, [target.clone()]);
        assert_eq!(app.favorite_label(&target), "night (Best)");
        assert_eq!((app.dir.clone(), app.tree_root.clone()), (Some(target.clone()), Some(target.clone())));
        assert!(app.selected.is_empty() && app.files.is_empty()); // being listed again
        let mut files = app.scan_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap().1;
        files.sort(); // they are in order of time
        assert_eq!(files, [target.join("a.fit"), target.join("a_1.fit")]);
        assert!(app.dialog.is_some()); // tells about the other name
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn sends_a_folder_but_moves_it_only_on_the_same_drive() {
        let (base, night, to) = setup("send");
        let ctx = egui::Context::default();
        let mut send = Import::send(night.clone(), &ctx);
        assert_eq!((send.title(), send.import_location()), ("Move or copy folder", None));

        for (dest, error) in [(night.join("sub"), "into itself"), (base.join("from"), "already in"), (base.join("no"), "not found")] {
            for moving in [false, true] {
                send.ask_to(dest.clone(), moving);
                assert!(send.confirm.is_none() && send.browser.error.as_ref().unwrap().contains(error));
            }
        }
        // only asks, so nothing is written there
        if let Some(other) = list_drives().into_iter().find(|d| d.is_dir() && !move_to::same_drive(d, &base)) {
            send.ask_to(other.clone(), true);
            assert!(send.confirm.is_none() && send.browser.error.as_deref() == Some(OTHER_DRIVE));
            assert_eq!(import_folder(&night, &other, true, false, &Progress::default()), Err(OTHER_DRIVE.into()));
            send.ask_to(other.clone(), false);
            assert!(send.browser.error.is_none());
            assert_eq!(send.confirm.take().unwrap().target, other.join("night"));
        }

        for (moving, dest) in [(false, to.clone()), (true, base.clone())] {
            send.ask_to(dest.clone(), moving);
            let confirm = send.confirm.take().unwrap();
            assert_eq!((&confirm.source, confirm.moving), (&night, moving));
            send.start(confirm.source, moving, &ctx);
            let done = loop {
                match send.poll() {
                    Some(Outcome::Finished(done)) => break done,
                    Some(_) => panic!(),
                    None => assert_eq!(send.browser.error, None),
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            assert!(done.moved == moving && night.exists() != moving && is_complete(&dest.join("night")));
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn asks_before_importing() {
        let (base, night, to) = setup("ask");
        let ctx = egui::Context::default();
        let mut import = Import::new(to, None, &ctx);
        let frame = |import: &mut Import, enter: bool| {
            let key = |pressed| egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Default::default(),
            };
            // released first, or egui takes it for a key that is held down
            let events = if enter { vec![key(false), key(true)] } else { vec![] };
            let mut outcome = None;
            let _ = ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| outcome = import.show(ctx));
            outcome
        };
        assert!(frame(&mut import, true).is_none()); // nothing chosen, nothing asked

        import.ask(night.clone(), true);
        assert!(frame(&mut import, false).is_none()); // waits for an answer
        assert!(!import.escape() && import.confirm.is_none()); // Esc: back to the browser
        assert!(frame(&mut import, true).is_none());

        import.ask(night.clone(), true);
        assert!(matches!(frame(&mut import, true), Some(Outcome::Start { source, moving: true }) if source == night));
        assert!(import.confirm.is_none() && import.escape()); // Esc closes the browser
        std::fs::remove_dir_all(&base).unwrap();
    }
}
