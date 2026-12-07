// RoboPaste: right-click robocopy that survives restarts and verifies copies.
//
//   robopaste.exe                  opens the window
//   robopaste.exe --paste <dir>    copy the files on the clipboard into <dir>
//   robopaste.exe --job <id>       continue an unfinished copy
//   robopaste.exe --install        add the right-click menu (--uninstall removes it)
//   robopaste.exe -Embedding       started by Explorer for "Robocopy to..."
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod disk;
mod engine;
mod robo;
mod shell;
mod store;

use eframe::egui::{self, Color32, RichText};
use engine::{Ctl, Phase};
use robo::human;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use store::{Job, Options, Policy};

#[derive(Clone, Copy, PartialEq)]
enum After {
    Pause,
    PauseAndClose,
    Cancel,
}

struct Running {
    job: Job,
    ctl: Arc<Ctl>,
    worker: Option<JoinHandle<()>>,
    _lock: std::fs::File,
    /// What to do once the worker has stopped.
    after: Option<After>,
    ask: Option<After>,
    samples: VecDeque<(Instant, u64)>,
    phase: Phase,
    finished: bool,
}

#[derive(Default)]
struct App {
    sources: Vec<PathBuf>,
    dest: String,
    opts: Options,
    note: String,
    run: Option<Running>,
    unfinished: Vec<Job>,
    menu: shell::Menu,
    /// Cached result of engine::problem, which touches the disk.
    checked: Option<(Vec<PathBuf>, String, Option<String>)>,
    close: bool,
    raised: u8,
}

fn plural(n: usize, one: &str) -> String {
    let s: Vec<u8> = n.to_string().into_bytes();
    let parts: Vec<&str> = s.rchunks(3).rev().map(|c| std::str::from_utf8(c).unwrap()).collect();
    format!("{} {one}{}", parts.join(" "), if n == 1 { "" } else { "s" })
}

fn duration(s: u64) -> String {
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

/// Keep the end of a path visible.
fn short(p: &str, max: usize) -> String {
    let n = p.chars().count();
    if n <= max { p.into() } else { format!("...{}", p.chars().skip(n - max).collect::<String>()) }
}

fn card(ui: &mut egui::Ui, good: Option<bool>, add: impl FnOnce(&mut egui::Ui)) {
    let dark = ui.visuals().dark_mode;
    let c = |r: u8, g: u8, b: u8| Color32::from_rgb(r, g, b);
    let fill = match (good, dark) {
        (Some(true), true) => c(0x1d, 0x35, 0x27),
        (Some(true), false) => c(0xe3, 0xf3, 0xe8),
        (Some(false), true) => c(0x3b, 0x31, 0x18),
        (Some(false), false) => c(0xfb, 0xf0, 0xd9),
        (None, true) => c(0x2b, 0x2b, 0x2b),
        (None, false) => c(0xef, 0xef, 0xef),
    };
    egui::Frame::new().fill(fill).corner_radius(8.0).inner_margin(egui::Margin::same(14)).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        add(ui);
    });
}

fn open(what: &std::path::Path) {
    let _ = std::process::Command::new("explorer.exe").arg(what).spawn();
}

impl App {
    fn new() -> App {
        store::prune_logs();
        App {
            opts: store::load_json(&store::data_dir().join("options.json")).unwrap_or_default(),
            unfinished: store::unfinished(),
            menu: shell::menu(),
            ..Default::default()
        }
    }

    /// The files on the clipboard, into `dest`.
    fn paste(&mut self, dest: String) {
        self.dest = dest;
        let (files, cut) = shell::clipboard_files();
        self.sources = files;
        if self.sources.is_empty() {
            self.note = "No files on the clipboard. Copy some in Explorer first (Ctrl+C).".into();
        } else if cut {
            self.note = "These files were cut, but RoboPaste only copies. The originals stay.".into();
        }
        if self.opts.start_now && !cut {
            self.start_new();
        }
    }

    fn problem(&mut self) -> Option<String> {
        if !self.checked.as_ref().is_some_and(|(s, d, _)| *s == self.sources && *d == self.dest) {
            let p = engine::problem(&self.sources, self.dest.trim().as_ref());
            self.checked = Some((self.sources.clone(), self.dest.clone(), p));
        }
        self.checked.as_ref().unwrap().2.clone()
    }

    fn start_new(&mut self) {
        self.checked = None; // things may have changed on disk
        if self.problem().is_some() {
            return;
        }
        let _ = store::save_json(&store::data_dir().join("options.json"), &self.opts);
        let dest = PathBuf::from(self.dest.trim());
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        self.start(Job {
            id: format!("{ms}-{}", std::process::id()),
            serials: engine::serials(&self.sources, &dest),
            sources: self.sources.clone(),
            dest,
            opts: self.opts.clone(),
            policy: None,
            kept: vec![],
            redo: vec![],
            paused: false,
        });
    }

    fn start(&mut self, mut job: Job) {
        // Continuing in the same window: we already hold the lock.
        let lock = match self.run.take().filter(|r| r.job.id == job.id) {
            Some(r) => r._lock,
            None => match store::lock(&job.id) {
                Some(l) => l,
                None => {
                    self.note = "That copy is open in another RoboPaste window.".into();
                    return;
                }
            },
        };
        job.paused = false;
        if let Err(e) = job.save() {
            self.note = format!("Couldn't save the copy job: {e}");
            return;
        }
        if job.opts.autostart {
            shell::set_autostart(&job.id, true);
        }
        let ctl = Arc::new(Ctl::default());
        let worker = std::thread::spawn({
            let (job, ctl) = (job.clone(), ctl.clone());
            move || engine::run(job, ctl)
        });
        self.run = Some(Running { job, ctl, worker: Some(worker), _lock: lock, after: None, ask: None, samples: VecDeque::new(), phase: Phase::Scanning, finished: false });
    }

    fn discard(&mut self, job: &Job) {
        shell::set_autostart(&job.id, false);
        if let Some(c) = store::load_json::<disk::Checkpoint>(&store::job_file(&job.id, "part")) {
            let _ = std::fs::remove_file(c.part);
        }
        job.forget();
    }

    /// React when the worker thread ends.
    fn poll(&mut self) {
        let Some(r) = &mut self.run else { return };
        if !r.worker.as_ref().is_some_and(|w| w.is_finished()) {
            return;
        }
        let crashed = r.worker.take().unwrap().join().is_err();
        // The engine saved its own changes (what to keep, what is repaired).
        if let Some(j) = Job::load(&r.job.id) {
            r.job = j;
        }
        let finished = !crashed && r.ctl.view.lock().unwrap().phase == Phase::Finished;
        let after = r.after.take();
        if finished {
            r.finished = true;
            let job = r.job.clone();
            shell::set_autostart(&job.id, false);
            let o = r.ctl.view.lock().unwrap().outcome.clone();
            if o.failed.is_empty() && o.mismatched.is_empty() {
                job.forget();
            } else {
                r.job.paused = true; // stays in the list until retried or removed
                let _ = r.job.save();
            }
            if after == Some(After::PauseAndClose) {
                self.close = true;
            }
            return;
        }
        match after {
            Some(After::Cancel) => {
                let job = r.job.clone();
                self.discard(&job);
                self.close = true;
            }
            a => {
                r.job.paused = true;
                let _ = r.job.save();
                shell::set_autostart(&r.job.id, false);
                if crashed {
                    self.note = "The copy stopped because of an internal error. Continue picks it up again.".into();
                }
                self.close = a == Some(After::PauseAndClose);
            }
        }
    }

    fn stop(&mut self, after: After) {
        if let Some(r) = &mut self.run {
            r.ask = None;
            r.after = Some(after);
            r.ctl.stop.store(true, SeqCst);
        }
    }

    // -----------------------------------------------------------------------
    // Setup screen
    // -----------------------------------------------------------------------

    fn setup(&mut self, ui: &mut egui::Ui) {
        for f in ui.input(|i| i.raw.dropped_files.clone()) {
            self.add(Some(vec![f.path().to_path_buf()]));
        }

        let jobs = std::mem::take(&mut self.unfinished);
        let mut act = None;
        for j in &jobs {
            card(ui, Some(false), |ui| {
                ui.label(RichText::new(format!("Unfinished: {}", j.title())).strong());
                ui.label(format!("to {}", short(&j.dest.to_string_lossy(), 70)));
                ui.horizontal(|ui| {
                    if ui.button("Continue").clicked() {
                        act = Some((j.clone(), true));
                    }
                    if ui.button("Remove from list").on_hover_text("Files already copied stay where they are.").clicked() {
                        act = Some((j.clone(), false));
                    }
                });
            });
        }
        self.unfinished = jobs;
        match act {
            Some((j, true)) => return self.start(j),
            Some((j, false)) => {
                match store::lock(&j.id) {
                    Some(_l) => self.discard(&j),
                    None => self.note = "That copy is open in another RoboPaste window.".into(),
                }
                self.unfinished = store::unfinished();
            }
            None => {}
        }

        ui.label(RichText::new("Copy").strong());
        card(ui, None, |ui| {
            let mut remove = None;
            egui::ScrollArea::vertical().max_height(130.0).auto_shrink([false, true]).show_rows(ui, 24.0, self.sources.len(), |ui, rows| {
                for i in rows {
                    ui.horizontal(|ui| {
                        if ui.small_button("x").on_hover_text("Remove").clicked() {
                            remove = Some(i);
                        }
                        let p = self.sources[i].to_string_lossy();
                        ui.label(short(&p, 72)).on_hover_text(&*p);
                    });
                }
            });
            if let Some(i) = remove {
                self.sources.remove(i);
            }
            if self.sources.is_empty() {
                ui.label("Drop files or folders here, or add them:");
            }
            ui.horizontal(|ui| {
                if ui.button("Add files...").clicked() {
                    let f = rfd::FileDialog::new().pick_files();
                    self.add(f);
                }
                if ui.button("Add folders...").clicked() {
                    let f = rfd::FileDialog::new().pick_folders();
                    self.add(f);
                }
            });
        });

        ui.label(RichText::new("To").strong());
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.dest).desired_width(ui.available_width() - 100.0).hint_text("Destination folder"));
            if ui.button("Browse...").clicked() {
                if let Some(d) = rfd::FileDialog::new().set_directory(self.dest.trim()).pick_folder() {
                    self.dest = d.to_string_lossy().into_owned();
                }
            }
        });

        ui.add_space(4.0);
        let o = &mut self.opts;
        ui.checkbox(&mut o.verify, "Verify with checksums").on_hover_text("Reads every file back from both disks after copying and compares them (XXH3-128).\nTakes about as long as the copy itself.");
        ui.checkbox(&mut o.autostart, "Continue automatically after a restart").on_hover_text("Adds a startup entry while the copy runs and removes it when it's done.\nContinues when you sign in to Windows.");
        egui::CollapsingHeader::new("More options").show(ui, |ui| {
            egui::Grid::new("more").num_columns(2).show(ui, |ui| {
                ui.label("Files at the same time").on_hover_text("Robocopy /MT\nAutomatic uses 8 for many small files, otherwise 1.");
                egui::ComboBox::from_id_salt("mt").selected_text(if o.threads == 0 { "Automatic".into() } else { o.threads.to_string() }).show_ui(ui, |ui| {
                    ui.selectable_value(&mut o.threads, 0, "Automatic");
                    for n in [1, 4, 8, 16, 32] {
                        ui.selectable_value(&mut o.threads, n, n.to_string());
                    }
                });
                ui.end_row();
                ui.label("Retries").on_hover_text("Robocopy /R\nFor files that are locked or can't be read.");
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut o.retries).range(0..=100));
                    ui.label("with");
                    ui.add(egui::DragValue::new(&mut o.wait).range(0..=300).suffix(" s"));
                    ui.label("between");
                });
                ui.end_row();
                ui.label("Skip files").on_hover_text("Robocopy /XF\nApplies inside folders. Separate with semicolons.");
                ui.add(egui::TextEdit::singleline(&mut o.exclude_files).hint_text("*.tmp; Thumbs.db"));
                ui.end_row();
                ui.label("Skip folders").on_hover_text("Robocopy /XD\nBy name. Separate with semicolons.");
                ui.add(egui::TextEdit::singleline(&mut o.exclude_dirs).hint_text("CacheClip; Proxy"));
                ui.end_row();
            });
            ui.checkbox(&mut o.start_now, "Start right away on Robo-Paste").on_hover_text("Skips this screen. You're still asked before anything is replaced.");
        });

        ui.add_space(4.0);
        if !self.note.is_empty() {
            ui.label(&self.note);
        }
        let problem = self.problem();
        ui.horizontal(|ui| {
            let b = egui::Button::new(RichText::new("Start copying").strong()).min_size(egui::vec2(130.0, 32.0));
            if ui.add_enabled(problem.is_none(), b).clicked() {
                self.start_new();
            }
            if let Some(p) = problem {
                ui.label(p);
            }
        });

        ui.separator();
        ui.horizontal(|ui| {
            let mut r = None;
            if self.menu != shell::Menu::Short {
                let t = if self.menu == shell::Menu::Off { "Add to right-click menu" } else { "Add to the short right-click menu" };
                let help = "Adds RoboPaste to Explorer's right-click menu and to Start.\n\nWindows 11 only allows signed entries in its short menu, so Windows asks for administrator permission to trust RoboPaste's certificate (certutil).";
                r = ui.button(t).on_hover_text(help).clicked().then(shell::install);
            }
            if self.menu != shell::Menu::Off {
                ui.label(if self.menu == shell::Menu::Short { "The right-click menu is on." } else { "It's under Show more options now." });
                r = r.or(ui.small_button("Remove it").clicked().then(shell::uninstall));
            }
            if let Some(r) = r {
                self.note = r.err().map(|e| format!("That didn't work: {e}")).unwrap_or_default();
                self.menu = shell::menu();
            }
        });
    }

    fn add(&mut self, files: Option<Vec<PathBuf>>) {
        for f in files.into_iter().flatten() {
            if !self.sources.contains(&f) {
                self.sources.push(f);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Progress screen
    // -----------------------------------------------------------------------

    fn progress(&mut self, ui: &mut egui::Ui) {
        let Some(r) = &mut self.run else { return };
        let v = r.ctl.view.lock().unwrap().clone();
        let (done, total) = (r.ctl.done.load(SeqCst), r.ctl.total.load(SeqCst));
        if v.phase != r.phase {
            r.phase = v.phase.clone();
            r.samples.clear();
        }
        let job = r.job.clone();
        let active = r.worker.is_some();
        ui.label(RichText::new(job.title()).strong().size(17.0));
        ui.label(format!("to {}", short(&job.dest.to_string_lossy(), 76)));
        ui.add_space(4.0);

        if r.finished {
            return self.result(ui, &job, &v.outcome);
        }
        if !active {
            let mut go = false;
            card(ui, Some(false), |ui| {
                ui.label(RichText::new("Paused").strong());
                ui.label("It carries on from here, even if you close this window or restart.");
                go = ui.button("Continue").clicked();
            });
            ui.label(&self.note);
            if go {
                self.note.clear();
                self.start(job);
            }
            return;
        }
        if r.after.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Stopping...");
            });
            return;
        }

        let mut answer = None;
        match &v.phase {
            Phase::Ask { differ, newer, need, free } => {
                if need > free {
                    card(ui, Some(false), |ui| {
                        ui.label(RichText::new("There may not be enough space").strong());
                        ui.label(format!("The copy needs up to {}, and {} is free.", human(*need), human(*free)));
                        if *differ == 0 && ui.button("Copy anyway").clicked() {
                            answer = Some(Policy::Replace);
                        }
                    });
                }
                if *differ > 0 {
                    card(ui, Some(false), |ui| {
                        ui.label(RichText::new(format!("{} already there with the same name but different", plural(*differ, "file"))).strong());
                        ui.label(match *newer {
                            0 => "The ones at the destination are older.".into(),
                            n if n == *differ => "The ones at the destination are newer.".into(),
                            n => format!("{n} of them are newer at the destination."),
                        });
                        ui.horizontal(|ui| {
                            for (p, t) in [(Policy::ReplaceOlder, "Replace older ones"), (Policy::Replace, "Replace all"), (Policy::Keep, "Keep existing")] {
                                if ui.button(t).clicked() {
                                    answer = Some(p);
                                }
                            }
                        });
                    });
                }
            }
            Phase::Waiting(why) => card(ui, Some(false), |ui| {
                ui.label(RichText::new("Waiting for a drive").strong());
                ui.label(why);
                ui.label("The copy continues by itself when the drive is back.");
            }),
            Phase::Copying | Phase::Verifying => {
                let now = Instant::now();
                if r.samples.back().is_none_or(|s| now - s.0 > Duration::from_millis(250)) {
                    r.samples.push_back((now, done));
                    while r.samples.front().is_some_and(|s| now - s.0 > Duration::from_secs(10)) {
                        r.samples.pop_front();
                    }
                }
                let speed = match (r.samples.front(), r.samples.back()) {
                    (Some(a), Some(b)) if b.0 - a.0 > Duration::from_secs(1) => b.1.saturating_sub(a.1) as f64 / (b.0 - a.0).as_secs_f64(),
                    _ => 0.0,
                };
                let frac = if total == 0 { 0.0 } else { done as f32 / total as f32 };
                let verifying = v.phase == Phase::Verifying;
                ui.label(format!("{} {}", if verifying { "Verifying" } else { "Copying" }, plural(v.files, "file")));
                ui.add(egui::ProgressBar::new(frac).text(format!("{:.0}%", (frac * 100.0).floor())));
                let mut line = format!("{} of {}", human(done), human(total));
                if verifying {
                    line += " read";
                }
                if speed > 1.0 {
                    line += &format!("  ·  {}/s  ·  about {} left", human(speed as u64), duration((total.saturating_sub(done) as f64 / speed) as u64));
                }
                ui.label(line);
                ui.label(RichText::new(short(&v.current, 84)).weak());
            }
            _ => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("Looking through the files... {}", plural(v.files, "file")));
                });
            }
        }
        if answer.is_some() {
            *r.ctl.answer.lock().unwrap() = answer;
        }

        ui.add_space(8.0);
        let asking = matches!(v.phase, Phase::Ask { .. });
        let mut stop = None;
        match r.ask {
            None => {
                ui.horizontal(|ui| {
                    if !asking && ui.button("Pause").clicked() {
                        stop = Some(After::Pause);
                    }
                    if ui.button("Cancel").clicked() {
                        if asking { stop = Some(After::Cancel) } else { r.ask = Some(After::Cancel) }
                    }
                });
            }
            Some(q) => card(ui, None, |ui| {
                let (text, yes) = if q == After::Cancel {
                    ("Cancel this copy? Finished files stay at the destination. Files being copied right now may be left incomplete.", "Cancel the copy")
                } else {
                    ("The copy is still running.", "Pause and close")
                };
                ui.label(text);
                ui.horizontal(|ui| {
                    if ui.button(yes).clicked() {
                        stop = Some(q);
                    }
                    if ui.button("Keep copying").clicked() {
                        r.ask = None;
                    }
                });
            }),
        }
        if let Some(s) = stop {
            self.stop(s);
        }
    }

    fn result(&mut self, ui: &mut egui::Ui, job: &Job, o: &engine::Outcome) {
        let good = o.failed.is_empty() && o.mismatched.is_empty();
        let mut again = None;
        card(ui, Some(good), |ui| {
            let ok = o.files - o.mismatched.len().min(o.files);
            let what = format!("{}, {}", plural(o.files, "file"), human(o.bytes));
            ui.label(RichText::new(match (good, o.verified) {
                (true, true) => format!("Copied and verified: {what}"),
                (true, false) => format!("Copied: {what}"),
                _ => format!("Finished with problems. {} OK.", plural(ok.saturating_sub(o.failed.iter().filter(|f| f.1.starts_with("Copied")).count()), "file")),
            }).strong());
            if o.kept > 0 {
                ui.label(format!("{} at the destination left as they were.", plural(o.kept, "different file")));
            }
            if o.links > 0 {
                ui.label(format!("{} skipped (shortcuts to other folders).", plural(o.links, "link")));
            }
            if !o.mismatched.is_empty() {
                ui.label(format!("{} didn't match the original.", plural(o.mismatched.len(), "copied file")));
            }
            if !o.failed.is_empty() {
                ui.label(format!("{} had problems.", plural(o.failed.len(), "item")));
            }
            if !good && ui.button("Try those again").clicked() {
                let mut j = job.clone();
                j.redo = o.mismatched.clone();
                again = Some(j);
            }
        });
        if !good {
            egui::ScrollArea::vertical().max_height(220.0).auto_shrink([false, true]).show(ui, |ui| {
                let bad = o.mismatched.iter().map(|p| (p, "The copy is different from the original."));
                for (p, why) in bad.chain(o.failed.iter().map(|f| (&f.0, f.1.as_str()))).take(500) {
                    ui.label(short(&p.to_string_lossy(), 80));
                    ui.label(RichText::new(why).weak());
                }
            });
        }
        ui.horizontal(|ui| {
            if ui.button("Close").clicked() {
                self.close = true;
            }
            if ui.button("Open folder").clicked() {
                open(&job.dest);
            }
            if ui.button("Show log").on_hover_text("Includes the robocopy commands and every checksum.").clicked() {
                open(&store::log_file(&job.id));
            }
        });
        if let Some(j) = again {
            self.start(j);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll();
        // Explorer starts us in the background; come to the front once.
        match self.raised {
            0 => ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop)),
            2 => {
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(egui::WindowLevel::Normal));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            _ => {}
        }
        self.raised = self.raised.saturating_add(1);

        let active = self.run.as_ref().is_some_and(|r| r.worker.is_some());
        if ctx.input(|i| i.viewport().close_requested()) && active && !self.close {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if let Some(r) = &mut self.run {
                if matches!(r.phase, Phase::Ask { .. }) {
                    self.stop(After::Cancel);
                } else if r.after.is_none() {
                    r.ask = Some(After::PauseAndClose);
                }
            }
        }
        if self.close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(Duration::from_millis(if active || self.raised < 4 { 100 } else { 2000 }));

        let title = match &self.run {
            Some(r) if active && matches!(r.phase, Phase::Copying | Phase::Verifying) => {
                let t = r.ctl.total.load(SeqCst).max(1);
                format!("{}% - RoboPaste", r.ctl.done.load(SeqCst) * 100 / t)
            }
            _ => "RoboPaste".into(),
        };
        if ctx.input(|i| i.viewport().title.as_ref() != Some(&title)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                egui::Frame::new().inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                    if self.run.is_some() { self.progress(ui) } else { self.setup(ui) }
                });
            });
        });
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|a| a.to_lowercase()).unwrap_or_default();
    let arg = args.get(1).cloned().unwrap_or_default();
    let mut app;
    match cmd.as_str() {
        "--install" | "--uninstall" => {
            let r = if cmd == "--install" { shell::install() } else { shell::uninstall() };
            std::process::exit(r.is_err() as i32);
        }
        "-embedding" | "/embedding" => {
            let Some((files, paste)) = shell::receive_selection() else { return };
            app = App::new();
            app.unfinished.clear();
            if paste {
                app.paste(files.first().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default());
            } else {
                if files.is_empty() {
                    app.note = "Those items aren't normal files, so they can't be copied this way.".into();
                }
                app.sources = files;
            }
        }
        "--paste" => {
            app = App::new();
            app.unfinished.clear();
            // Windows turns "D:\" in quotes into D:" - put it right.
            let d = arg.trim_end_matches('"');
            app.paste(if d.len() == 2 && d.ends_with(':') { format!("{d}\\") } else { d.into() });
        }
        "--job" => {
            app = App::new();
            match Job::load(&arg) {
                Some(j) => app.start(j),
                None => shell::set_autostart(&arg, false),
            }
            if app.run.is_none() {
                return;
            }
        }
        _ => app = App::new(),
    }

    let icon = egui::IconData { rgba: shell::icon_rgba(), width: shell::ICON as u32, height: shell::ICON as u32 };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("RoboPaste").with_inner_size([620.0, 560.0]).with_min_inner_size([480.0, 320.0]).with_icon(icon),
        centered: true,
        ..Default::default()
    };
    let _ = eframe::run_native(
        "RoboPaste",
        options,
        Box::new(|cc| {
            // The Windows font looks at home and has more letters than the built-in one.
            if let Ok(b) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
                let mut f = egui::FontDefinitions::default();
                f.font_data.insert("segoe".into(), Arc::new(egui::FontData::from_owned(b)));
                f.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "segoe".into());
                cc.egui_ctx.set_fonts(f);
            }
            cc.egui_ctx.global_style_mut(|s| {
                s.spacing.item_spacing = egui::vec2(8.0, 7.0);
                s.spacing.button_padding = egui::vec2(10.0, 5.0);
            });
            Ok(Box::new(app))
        }),
    );
}
