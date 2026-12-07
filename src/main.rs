// Robo-Paste: right-click robocopy that survives restarts and verifies copies.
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
    /// Opened from Explorer's menu: the files are already chosen.
    from_menu: bool,
    height: f32,
}

const WIDTH: f32 = 420.0;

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

#[derive(Clone, Copy)]
enum Tone {
    Plain,
    Good,
    Warn,
}

fn heading(ui: &mut egui::Ui, tone: Tone, text: impl Into<String>) {
    let dark = ui.visuals().dark_mode;
    let t = RichText::new(text).strong().size(15.0);
    ui.label(match (tone, dark) {
        (Tone::Plain, _) => t,
        (Tone::Good, true) => t.color(Color32::from_rgb(0x8f, 0xd6, 0xa5)),
        (Tone::Good, false) => t.color(Color32::from_rgb(0x1e, 0x6b, 0x3a)),
        (Tone::Warn, true) => t.color(Color32::from_rgb(0xf0, 0xc4, 0x6a)),
        (Tone::Warn, false) => t.color(Color32::from_rgb(0x8a, 0x5a, 0x00)),
    });
}

/// The one button most people want on each screen.
fn primary(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE)).fill(Color32::from_rgb(0, 103, 184))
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

    /// Copy the files on the clipboard into `dest`. Both ends are known, so it
    /// starts right away; different files are still asked about.
    fn paste(&mut self, dest: String) {
        self.dest = dest;
        let (files, cut) = shell::clipboard_files();
        self.sources = files;
        if self.sources.is_empty() {
            self.note = "Copy some files in Explorer first (Ctrl+C).".into();
        } else if cut {
            self.note = "These files were cut. Robo-Paste copies them and leaves the originals.".into();
        } else {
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
                    self.note = "That copy is open in another Robo-Paste window.".into();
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

        let mut act = None;
        for j in &self.unfinished {
            heading(ui, Tone::Warn, format!("Unfinished: {}", short(&j.title(), 40)));
            ui.horizontal(|ui| {
                if ui.add(primary("Continue")).on_hover_text(format!("To {}", j.dest.display())).clicked() {
                    act = Some((j.clone(), true));
                }
                if ui.button("Remove").on_hover_text("Files already copied stay where they are.").clicked() {
                    act = Some((j.clone(), false));
                }
            });
            ui.separator();
        }
        match act {
            Some((j, true)) => return self.start(j),
            Some((j, false)) => {
                match store::lock(&j.id) {
                    Some(_l) => self.discard(&j),
                    None => self.note = "That copy is open in another window.".into(),
                }
                self.unfinished = store::unfinished();
            }
            None => {}
        }

        if self.sources.is_empty() {
            heading(ui, Tone::Plain, "Drop files here");
        } else {
            let mut remove = None;
            egui::ScrollArea::vertical().max_height(120.0).auto_shrink([false, true]).show_rows(ui, 20.0, self.sources.len(), |ui, rows| {
                for i in rows {
                    let p = &self.sources[i];
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new("×").small().frame(false)).on_hover_text("Remove").clicked() {
                            remove = Some(i);
                        }
                        ui.label(short(&engine::target_name(p), 52)).on_hover_text(p.to_string_lossy());
                    });
                }
            });
            if let Some(i) = remove {
                self.sources.remove(i);
            }
        }
        if !self.from_menu || self.sources.is_empty() {
            ui.horizontal(|ui| {
                if ui.button("Add files").clicked() {
                    let f = rfd::FileDialog::new().pick_files();
                    self.add(f);
                }
                if ui.button("Add folders").clicked() {
                    let f = rfd::FileDialog::new().pick_folders();
                    self.add(f);
                }
            });
        }

        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.dest).desired_width(ui.available_width() - 90.0).margin(egui::vec2(8.0, 5.0)).hint_text("Copy to"));
            if ui.button("Browse").clicked() {
                if let Some(d) = rfd::FileDialog::new().set_directory(self.dest.trim()).pick_folder() {
                    self.dest = d.to_string_lossy().into_owned();
                }
            }
        });

        let problem = self.problem();
        // An empty form explains itself; only real problems need words.
        if let Some(p) = problem.as_ref().filter(|_| !self.sources.is_empty() && !self.dest.trim().is_empty()) {
            ui.label(p);
        }
        if !self.note.is_empty() {
            ui.label(&self.note);
        }
        if ui.add_enabled(problem.is_none(), primary("Copy")).clicked() {
            return self.start_new();
        }

        let mut r = None;
        if self.menu != shell::Menu::Short && !self.from_menu {
            let help = "Windows 11 only allows signed entries in its short menu, so Windows asks for administrator permission to trust Robo-Paste's certificate (certutil).";
            r = ui.button(if self.menu == shell::Menu::Old { "Update right-click menu" } else { "Add to right-click menu" }).on_hover_text(help).clicked().then(shell::install);
        }
        egui::CollapsingHeader::new("Options").show(ui, |ui| {
            let o = &mut self.opts;
            ui.checkbox(&mut o.verify, "Verify with checksums").on_hover_text("Reads every file back from both disks after copying and compares them.\nTakes about as long as the copy itself.");
            ui.checkbox(&mut o.autostart, "Continue after a restart").on_hover_text("When you sign in to Windows. Uses a startup entry that only exists while a copy runs.");
            egui::Grid::new("more").num_columns(2).show(ui, |ui| {
                ui.label("Files at once").on_hover_text("Robocopy /MT\nAutomatic uses 8 for many small files, otherwise 1.");
                egui::ComboBox::from_id_salt("mt").selected_text(if o.threads == 0 { "Automatic".into() } else { o.threads.to_string() }).show_ui(ui, |ui| {
                    ui.selectable_value(&mut o.threads, 0, "Automatic");
                    for n in [1, 4, 8, 16, 32] {
                        ui.selectable_value(&mut o.threads, n, n.to_string());
                    }
                });
                ui.end_row();
                ui.label("Retries").on_hover_text("Robocopy /R and /W\nFor files that are locked or can't be read, and the wait between tries.");
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut o.retries).range(0..=100));
                    ui.add(egui::DragValue::new(&mut o.wait).range(0..=300).suffix(" s"));
                });
                ui.end_row();
                ui.label("Skip files").on_hover_text("Robocopy /XF\nApplies inside folders. Separate with semicolons.");
                ui.add(egui::TextEdit::singleline(&mut o.exclude_files).hint_text("*.tmp; Thumbs.db"));
                ui.end_row();
                ui.label("Skip folders").on_hover_text("Robocopy /XD\nBy name. Separate with semicolons.");
                ui.add(egui::TextEdit::singleline(&mut o.exclude_dirs).hint_text("CacheClip; Proxy"));
                ui.end_row();
            });
            if self.menu != shell::Menu::Off && ui.button("Remove from right-click menu").clicked() {
                r = Some(shell::uninstall());
            }
        });
        if let Some(r) = r {
            self.note = r.err().map(|e| format!("That didn't work: {e}")).unwrap_or_default();
            self.menu = shell::menu();
        }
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
        let name = short(&job.title(), 44);

        if r.finished {
            return self.result(ui, &job, &v.outcome);
        }
        if !active {
            heading(ui, Tone::Plain, format!("Paused: {name}"));
            if !self.note.is_empty() {
                ui.label(&self.note);
            }
            if ui.add(primary("Continue")).clicked() {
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
                    heading(ui, Tone::Warn, "Not enough space");
                    ui.label(format!("Needs up to {}, {} free.", human(*need), human(*free)));
                    if *differ == 0 && ui.button("Copy anyway").clicked() {
                        answer = Some(Policy::Replace);
                    }
                }
                if *differ > 0 {
                    heading(ui, Tone::Warn, if *differ == 1 { "Replace 1 existing file?".into() } else { format!("Replace {}?", plural(*differ, "existing file")) });
                    let some_newer = *newer > 0 && newer < differ;
                    if *newer > 0 {
                        ui.label(if some_newer { format!("{} newer than what you're copying.", if *newer == 1 { "1 is".into() } else { format!("{newer} are") }) } else { "Newer than what you're copying.".into() });
                    }
                    ui.horizontal(|ui| {
                        // Only a real third choice when there are both kinds.
                        if some_newer && ui.button("Replace older").clicked() {
                            answer = Some(Policy::ReplaceOlder);
                        }
                        if ui.button(if some_newer { "Replace all" } else { "Replace" }).clicked() {
                            answer = Some(Policy::Replace);
                        }
                        if ui.button(if *differ == 1 { "Keep it" } else { "Keep them" }).clicked() {
                            answer = Some(Policy::Keep);
                        }
                    });
                }
            }
            Phase::Waiting(why) => {
                heading(ui, Tone::Warn, "Waiting for drive");
                ui.label(why);
            }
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
                heading(ui, Tone::Plain, format!("{} {name}", if verifying { "Verifying" } else { "Copying" }));
                // Verifying reads both sides; show the size people know.
                let half = if verifying { 2 } else { 1 };
                ui.add(egui::ProgressBar::new(frac).desired_height(8.0)).on_hover_text(format!(
                    "{} of {}, {}\nTo {}\n{}",
                    human(done / half), human(total / half), plural(v.files, "file"), job.dest.display(), v.current
                ));
                ui.label(if speed > 1.0 {
                    format!("{} left  ·  {}/s", duration((total.saturating_sub(done) as f64 / speed) as u64), human(speed as u64 / half))
                } else {
                    " ".into() // keeps the buttons still
                });
            }
            _ => heading(ui, Tone::Plain, "Preparing..."),
        }
        if answer.is_some() {
            *r.ctl.answer.lock().unwrap() = answer;
        }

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
            Some(q) => {
                let cancel = q == After::Cancel;
                ui.label(if cancel { "Finished files stay. The current one may be left incomplete." } else { "You can continue later." });
                ui.horizontal(|ui| {
                    if ui.button(if cancel { "Cancel copy" } else { "Pause and close" }).clicked() {
                        stop = Some(q);
                    }
                    if ui.button("Keep copying").clicked() {
                        r.ask = None;
                    }
                });
            }
        }
        if let Some(s) = stop {
            self.stop(s);
        }
    }

    fn result(&mut self, ui: &mut egui::Ui, job: &Job, o: &engine::Outcome) {
        let bad = o.failed.len() + o.mismatched.len();
        if bad == 0 {
            heading(ui, Tone::Good, if o.verified { "Copied and verified" } else { "Copied" });
            ui.label(format!("{}, {}", plural(o.files, "file"), human(o.bytes)));
        } else {
            heading(ui, Tone::Warn, format!("{} with problems", plural(bad, "item")));
            egui::ScrollArea::vertical().max_height(160.0).auto_shrink([false, true]).show(ui, |ui| {
                let wrong = o.mismatched.iter().map(|p| (p, "The copy doesn't match the original."));
                for (p, why) in wrong.chain(o.failed.iter().map(|f| (&f.0, f.1.as_str()))).take(500) {
                    ui.label(RichText::new(short(&engine::target_name(p), 52)).strong()).on_hover_text(p.to_string_lossy());
                    ui.label(why.split(" (os error").next().unwrap_or(why));
                }
            });
        }
        // Anything that was left out on purpose.
        if o.kept > 0 {
            ui.label(format!("{} kept", plural(o.kept, "existing file")));
        }
        if o.links > 0 {
            ui.label(format!("{} skipped", plural(o.links, "link"))).on_hover_text("Symbolic links and junctions, which point to other places.");
        }
        let mut again = None;
        ui.horizontal(|ui| {
            if bad > 0 && ui.add(primary("Try again")).clicked() {
                let mut j = job.clone();
                j.redo = o.mismatched.clone();
                again = Some(j);
            }
            if ui.button("Open folder").clicked() {
                open(&job.dest);
            }
            if bad > 0 && ui.button("Log").clicked() {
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
                format!("{}% - Robo-Paste", r.ctl.done.load(SeqCst) * 100 / t)
            }
            _ => "Robo-Paste".into(),
        };
        if ctx.input(|i| i.viewport().title.as_ref() != Some(&title)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }

        let mut height = 0.0;
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let r = egui::Frame::new().inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                    if self.run.is_some() { self.progress(ui) } else { self.setup(ui) }
                });
                height = r.response.rect.height();
            });
        });
        // The window is as tall as its content.
        let height = (height + 18.0).clamp(90.0, 640.0).ceil();
        if (height - self.height).abs() > 1.0 {
            self.height = height;
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(WIDTH, height)));
            ctx.request_repaint();
        }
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
            app.from_menu = true;
            if paste {
                app.paste(files.first().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default());
            } else {
                if files.is_empty() {
                    app.note = "Those aren't normal files, so they can't be copied.".into();
                }
                app.sources = files;
            }
        }
        "--paste" => {
            app = App::new();
            app.unfinished.clear();
            app.from_menu = true;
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

    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).unwrap();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("Robo-Paste").with_inner_size([WIDTH, 170.0]).with_resizable(false).with_maximize_button(false).with_icon(icon),
        centered: true,
        ..Default::default()
    };
    let _ = eframe::run_native(
        "Robo-Paste",
        options,
        Box::new(|cc| {
            // The Windows font looks at home and has more letters than the built-in one.
            if let Ok(b) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
                let mut f = egui::FontDefinitions::default();
                f.font_data.insert("segoe".into(), Arc::new(egui::FontData::from_owned(b)));
                f.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "segoe".into());
                cc.egui_ctx.set_fonts(f);
            }
            cc.egui_ctx.all_styles_mut(|s| {
                s.spacing.item_spacing = egui::vec2(8.0, 7.0);
                s.spacing.button_padding = egui::vec2(10.0, 5.0);
                // The default grey is hard to read.
                let text = if s.visuals.dark_mode { Color32::from_gray(0xd0) } else { Color32::from_gray(0x30) };
                s.visuals.widgets.noninteractive.fg_stroke.color = text;
            });
            Ok(Box::new(app))
        }),
    );
}
