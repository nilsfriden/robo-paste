//! Runs a copy job: scan, copy, check, verify. Safe to run again at any point;
//! it carries on from what is already at the destination.

use crate::disk::{self, volume};
use crate::robo::{self, Unit};
use crate::store::{job_file, log_file, Job, Policy};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{GetProcessIoCounters, IO_COUNTERS};

/// Files this big get the copier that can resume partway through.
/// (Robocopy's /Z started over from zero after being killed when tested on
/// Windows 11 build 26300.)
pub fn big_limit() -> u64 {
    std::env::var("ROBOPASTE_BIG").ok().and_then(|v| v.parse().ok()).unwrap_or(1 << 30)
}

#[derive(Clone, PartialEq, Debug, Default)]
pub enum Phase {
    #[default]
    Scanning,
    /// Different files already exist, or space looks short.
    Ask { differ: usize, newer: usize, need: u64, free: u64 },
    Waiting(String),
    Copying,
    Verifying,
    Finished,
    Stopped,
}

#[derive(Clone, Default, Debug)]
pub struct Outcome {
    pub files: usize,
    pub bytes: u64,
    pub verified: bool,
    pub kept: usize,
    pub links: usize,
    /// (file, reason)
    pub failed: Vec<(PathBuf, String)>,
    /// Source files whose copy has different contents.
    pub mismatched: Vec<PathBuf>,
}

#[derive(Clone, Default, Debug)]
pub struct View {
    pub phase: Phase,
    pub current: String,
    pub files: usize,
    pub outcome: Outcome,
}

/// Shared between the window and the worker.
#[derive(Default)]
pub struct Ctl {
    pub stop: AtomicBool,
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub answer: Mutex<Option<Policy>>,
    pub view: Mutex<View>,
}

impl Ctl {
    fn phase(&self, p: Phase) {
        self.view.lock().unwrap().phase = p;
    }
    fn current(&self, s: &str) {
        self.view.lock().unwrap().current = s.into();
    }
    fn stopped(&self) -> bool {
        self.stop.load(SeqCst)
    }
}

enum Halt {
    Stopped,
    /// A drive disappeared: wait for it and start over.
    Gone,
}

/// The name an item gets at the destination.
pub fn target_name(src: &Path) -> String {
    match src.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None => {
            let s = src.to_string_lossy();
            let t = s.trim_end_matches('\\');
            match t.strip_suffix(':') {
                Some(letter) => format!("Drive {letter}"),
                None => t.rsplit('\\').next().unwrap_or("Copy").to_string(),
            }
        }
    }
}

/// Why this copy can't start, if it can't.
pub fn problem(sources: &[PathBuf], dest: &Path) -> Option<String> {
    if sources.is_empty() {
        return Some("Add the files or folders to copy.".into());
    }
    if dest.as_os_str().is_empty() {
        return Some("Choose where to copy to.".into());
    }
    if !dest.is_absolute() {
        return Some("The destination needs a full path, like E:\\Backup.".into());
    }
    if dest.is_file() {
        return Some("The destination is a file, not a folder.".into());
    }
    if volume(dest).is_none() {
        return Some("The destination drive isn't available.".into());
    }
    // Resolve the part that exists, so subst drives, links and case don't fool the checks.
    let real = |p: &Path| -> String {
        let base = p.ancestors().find(|a| a.exists()).unwrap_or(p);
        let full = fs::canonicalize(base).unwrap_or(base.into()).join(p.strip_prefix(base).unwrap_or(Path::new("")));
        format!("{}\\", full.to_string_lossy().to_lowercase().trim_end_matches('\\'))
    };
    let d = real(dest);
    let mut names = HashSet::new();
    for s in sources {
        let name = target_name(s);
        if !s.exists() {
            return Some(format!("\"{name}\" can't be found."));
        }
        if !names.insert(name.to_lowercase()) {
            return Some(format!("Two of the items are called \"{name}\". Copy them separately."));
        }
        if s.is_dir() && d.starts_with(&real(s)) {
            return Some(format!("The destination is inside \"{name}\", which is being copied."));
        }
        if real(&dest.join(&name)) == real(s) {
            return Some(format!("\"{name}\" is already in this folder."));
        }
    }
    None
}

pub fn serials(sources: &[PathBuf], dest: &Path) -> Vec<u32> {
    sources.iter().map(|s| s.as_path()).chain([dest]).map(|p| volume(p).map_or(0, |v| v.serial)).collect()
}

/// What we're waiting for, if a drive is missing or isn't the same drive.
fn missing_drive(job: &Job) -> Option<String> {
    let mut seen = HashSet::new();
    for (p, serial) in job.sources.iter().map(|s| s.as_path()).chain([job.dest.as_path()]).zip(&job.serials) {
        let root: PathBuf = p.components().take(1).collect();
        if !seen.insert((root.clone(), *serial)) {
            continue;
        }
        match volume(p) {
            None => return Some(format!("{} isn't connected.", root.display())),
            Some(v) if v.serial != *serial => return Some(format!("{} is a different drive than when this copy started.", root.display())),
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Scan
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum At {
    Missing,
    Same,
    Differs { newer: bool },
}

struct Item {
    src: PathBuf,
    dst: PathBuf,
    size: u64,
    time: u64,
    attrs: u32,
    at: At,
}

#[derive(Default)]
struct Scan {
    items: Vec<Item>,
    units: Vec<Unit>,
    links: usize,
    failed: Vec<(PathBuf, String)>,
}

/// Lower-case file name -> (size, modified).
type Listing = HashMap<String, (u64, u64)>;

fn list(dir: &Path) -> Listing {
    let Ok(rd) = fs::read_dir(dir) else { return Listing::new() };
    rd.flatten()
        .filter_map(|e| {
            let m = e.metadata().ok().filter(|m| !m.is_dir())?;
            Some((e.file_name().to_string_lossy().to_lowercase(), (m.len(), m.last_write_time())))
        })
        .collect()
}

fn compare(size: u64, time: u64, there: Option<&(u64, u64)>, fat: bool) -> At {
    let slack = if fat { 20_000_000 } else { 0 }; // 2 s
    match there {
        None => At::Missing,
        Some((s, t)) if *s == size && t.abs_diff(time) <= slack => At::Same,
        Some((_, t)) => At::Differs { newer: *t > time + slack },
    }
}

fn scan(job: &Job, fat: bool, ctl: &Ctl) -> Result<Scan, Halt> {
    let mut sc = Scan::default();
    let top = list(&job.dest);
    let mut singles = vec![];
    for s in &job.sources {
        let name = target_name(s);
        let dst = job.dest.join(&name);
        let m = match fs::metadata(s) {
            Ok(m) => m,
            Err(e) => {
                sc.failed.push((s.clone(), e.to_string()));
                continue;
            }
        };
        if !m.is_dir() {
            let at = compare(m.len(), m.last_write_time(), top.get(&name.to_lowercase()), fat);
            singles.push((s.clone(), dst.clone()));
            sc.items.push(Item { src: s.clone(), dst, size: m.len(), time: m.last_write_time(), attrs: m.file_attributes(), at });
            continue;
        }
        let xf = robo::split_list(&job.opts.exclude_files);
        let xd = robo::excluded_dirs(&job.opts, s);
        sc.units.push(Unit { src: s.clone(), dst: dst.clone(), files: vec![] });
        let mut stack = vec![(s.clone(), dst)];
        while let Some((sd, dd)) = stack.pop() {
            if ctl.stopped() {
                return Err(Halt::Stopped);
            }
            ctl.current(&sd.to_string_lossy());
            let rd = match fs::read_dir(&sd) {
                Ok(rd) => rd,
                Err(e) => {
                    sc.failed.push((sd, e.to_string()));
                    continue;
                }
            };
            let there = list(&dd);
            for e in rd {
                let (e, m) = match e.and_then(|e| e.metadata().map(|m| (e, m))) {
                    Ok(x) => x,
                    Err(err) => {
                        sc.failed.push((sd.clone(), err.to_string()));
                        continue;
                    }
                };
                let n = e.file_name();
                let name = n.to_string_lossy();
                if m.file_type().is_symlink() {
                    sc.links += 1;
                } else if m.is_dir() {
                    if !xd.iter().any(|p| robo::wildcard(p, &name)) {
                        stack.push((e.path(), dd.join(&n)));
                    }
                } else if !xf.iter().any(|p| robo::wildcard(p, &name)) {
                    let at = compare(m.len(), m.last_write_time(), there.get(&name.to_lowercase()), fat);
                    sc.items.push(Item { src: e.path(), dst: dd.join(&n), size: m.len(), time: m.last_write_time(), attrs: m.file_attributes(), at });
                }
            }
            ctl.view.lock().unwrap().files = sc.items.len();
        }
    }
    singles.sort();
    sc.units.extend(robo::group_files(singles.into_iter()));
    Ok(sc)
}

// ---------------------------------------------------------------------------
// Copy
// ---------------------------------------------------------------------------

struct Log(Option<File>);
impl Log {
    fn line(&mut self, s: &str) {
        if let Some(f) = &mut self.0 {
            let _ = writeln!(f, "{s}");
        }
    }
}

/// Console programs write in the OEM code page.
fn decode(bytes: &[u8]) -> String {
    use windows::Win32::Globalization::{MultiByteToWideChar, CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS as F};
    let mut buf = vec![0u16; bytes.len() + 1];
    let n = unsafe { MultiByteToWideChar(CP_OEMCP, F(0), bytes, Some(&mut buf)) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn run_robocopy(job: &Job, args: &[String], ctl: &Ctl, log: &mut Log) -> Result<(), Halt> {
    log.line(&format!("> robocopy {}", args.join(" ")));
    let mut cmd = Command::new("robocopy.exe");
    for a in args {
        cmd.raw_arg(a);
    }
    cmd.creation_flags(0x0800_0000 /* no window */).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            log.line(&format!("robocopy couldn't start: {e}"));
            return Ok(()); // every file will be reported as not copied
        }
    };
    disk::die_with_us(&child);
    let base = ctl.done.load(SeqCst);
    let total = ctl.total.load(SeqCst);
    let out = child.stdout.take().unwrap();
    let h = HANDLE(child.as_raw_handle());
    let lines = Mutex::new(Vec::new());
    let r = std::thread::scope(|s| {
        s.spawn(|| {
            let mut rd = BufReader::new(out);
            let mut b = vec![];
            while rd.read_until(b'\n', &mut b).is_ok_and(|n| n > 0) {
                let l = decode(&b);
                let l = l.trim_end();
                if let Some(p) = robo::file_line(l) {
                    ctl.current(p);
                }
                if !l.trim().is_empty() {
                    lines.lock().unwrap().push(l.to_string());
                }
                b.clear();
            }
        });
        let mut checked = Instant::now();
        loop {
            let ended = !matches!(child.try_wait(), Ok(None));
            let mut io = IO_COUNTERS::default();
            if unsafe { GetProcessIoCounters(h, &mut io) }.is_ok() {
                ctl.done.store((base + io.WriteTransferCount).min(total), SeqCst);
            }
            for l in lines.lock().unwrap().drain(..) {
                log.line(&l);
            }
            if ended {
                return Ok(());
            }
            let halt = if ctl.stopped() {
                Some(Halt::Stopped)
            } else if checked.elapsed() > Duration::from_secs(2) {
                checked = Instant::now();
                missing_drive(job).map(|_| Halt::Gone)
            } else {
                None
            };
            if let Some(halt) = halt {
                let _ = child.kill();
                let _ = child.wait();
                return Err(halt);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    for l in lines.into_inner().unwrap() {
        log.line(&l);
    }
    r
}

fn kept_key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

/// Look at the destination again.
fn recheck(items: &mut [Item], fat: bool) {
    let mut cached: Option<(PathBuf, Listing)> = None; // items come folder by folder
    for i in items {
        let dir = i.dst.parent().unwrap_or(&i.dst);
        if cached.as_ref().is_none_or(|(d, _)| d != dir) {
            cached = Some((dir.into(), list(dir)));
        }
        let name = i.dst.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        i.at = compare(i.size, i.time, cached.as_ref().and_then(|(_, l)| l.get(&name)), fat);
    }
}

/// One pass over the whole job.
fn pass(job: &mut Job, ctl: &Ctl, log: &mut Log) -> Result<Outcome, Halt> {
    let fat = [&job.dest].into_iter().chain(&job.sources).any(|p| volume(p).is_some_and(|v| v.fat_times));
    ctl.phase(Phase::Scanning);
    let mut sc = scan(job, fat, ctl)?;
    if missing_drive(job).is_some() {
        return Err(Halt::Gone); // the scan may be incomplete
    }

    if job.policy.is_none() {
        let differ = sc.items.iter().filter(|i| matches!(i.at, At::Differs { .. })).count();
        let newer = sc.items.iter().filter(|i| i.at == At::Differs { newer: true }).count();
        let need: u64 = sc.items.iter().filter(|i| i.at != At::Same).map(|i| i.size).sum();
        let free = disk::free_space(&job.dest).unwrap_or(u64::MAX);
        let policy = if differ > 0 || need > free {
            ctl.phase(Phase::Ask { differ, newer, need, free });
            loop {
                if ctl.stopped() {
                    return Err(Halt::Stopped);
                }
                if let Some(p) = ctl.answer.lock().unwrap().take() {
                    break p;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        } else {
            Policy::Replace
        };
        job.kept = sc
            .items
            .iter()
            .filter(|i| match policy {
                Policy::Replace => false,
                Policy::ReplaceOlder => i.at == At::Differs { newer: true },
                Policy::Keep => matches!(i.at, At::Differs { .. }),
            })
            .map(|i| kept_key(&i.dst))
            .collect();
        job.policy = Some(policy);
        if let Err(e) = job.save() {
            log.line(&format!("Couldn't save the job: {e}"));
        }
    }
    let policy = job.policy.unwrap_or(Policy::Keep);
    let before = sc.items.len();
    if !job.kept.is_empty() {
        let kept: HashSet<&String> = job.kept.iter().collect();
        sc.items.retain(|i| !kept.contains(&kept_key(&i.dst)));
    }
    let kept_count = before - sc.items.len();

    let total: u64 = sc.items.iter().map(|i| i.size).sum();
    let mut same: u64 = sc.items.iter().filter(|i| i.at == At::Same).map(|i| i.size).sum();
    ctl.total.store(total, SeqCst);
    ctl.done.store(same, SeqCst);
    ctl.view.lock().unwrap().files = sc.items.len();
    ctl.phase(Phase::Copying);

    // Big files first; robocopy then sees them as already copied.
    let ck = job_file(&job.id, "part");
    let stop = || ctl.stopped();
    for i in sc.items.iter().filter(|i| i.at != At::Same && i.size >= big_limit() && disk::plain_file(&i.src, i.attrs)) {
        ctl.current(&i.src.to_string_lossy());
        log.line(&format!("Resumable copy: {}", i.src.display()));
        for attempt in 0..=job.opts.retries {
            match disk::copy_big(&i.src, &i.dst, &ck, &|pos| ctl.done.store(same + pos, SeqCst), &stop) {
                Ok(()) => {
                    same += i.size;
                    break;
                }
                Err(_) if ctl.stopped() => return Err(Halt::Stopped),
                Err(e) => {
                    log.line(&format!("  {e}"));
                    if missing_drive(job).is_some() {
                        return Err(Halt::Gone);
                    }
                    if attempt == job.opts.retries {
                        // Robocopy gets a try below.
                        let _ = fs::remove_file(disk::part_path(&i.dst));
                        let _ = fs::remove_file(&ck);
                    } else {
                        std::thread::sleep(Duration::from_secs(job.opts.wait.into()));
                    }
                }
            }
        }
        ctl.done.store(same, SeqCst);
    }

    // Many small files copy faster in parallel; larger ones don't, especially on hard drives.
    let (n, b) = sc.items.iter().filter(|i| i.at != At::Same && i.size < big_limit()).fold((0, 0), |(n, b), i| (n + 1, b + i.size));
    let threads = match job.opts.threads {
        0 if n > 20 && b / n < 8 << 20 => 8,
        0 => 1,
        t => t,
    };
    for u in &sc.units {
        run_robocopy(job, &robo::args(u, &job.opts, policy, threads, fat, false), ctl, log)?;
        if robo::is_drive_root(&u.src) && u.files.is_empty() {
            disk::set_attributes(&u.dst, 0x80); // drive roots are hidden + system
        }
    }
    if !job.redo.is_empty() {
        let redo: HashSet<&PathBuf> = job.redo.iter().collect();
        let files = sc.items.iter().filter(|i| redo.contains(&i.src)).map(|i| (i.src.clone(), i.dst.clone()));
        for u in robo::group_files(files) {
            run_robocopy(job, &robo::args(&u, &job.opts, policy, 1, fat, true), ctl, log)?;
        }
        job.redo.clear();
        let _ = job.save();
    }

    // What is really there now?
    recheck(&mut sc.items, fat);
    // /XO and friends also skip half-written files from an interrupted run.
    // Those aren't on the kept list, so finish them by name.
    if policy != Policy::Replace {
        let left = sc.items.iter().filter(|i| matches!(i.at, At::Differs { .. })).map(|i| (i.src.clone(), i.dst.clone()));
        let units = robo::group_files(left);
        for u in &units {
            run_robocopy(job, &robo::args(u, &job.opts, Policy::Replace, 1, fat, false), ctl, log)?;
        }
        if !units.is_empty() {
            recheck(&mut sc.items, fat);
        }
    }
    if missing_drive(job).is_some() {
        return Err(Halt::Gone);
    }
    let mut out = Outcome { kept: kept_count, links: sc.links, failed: sc.failed, ..Default::default() };
    sc.items.retain(|i| {
        if i.at != At::Same {
            let why = match fs::metadata(&i.src) {
                Err(e) => e.to_string(),
                Ok(m) if (m.len(), m.last_write_time()) != (i.size, i.time) => "It changed while it was being copied.".into(),
                Ok(_) => match File::open(&i.src) {
                    Err(e) => e.to_string(),
                    Ok(_) => "It couldn't be copied. The log has the reason.".into(),
                },
            };
            out.failed.push((i.src.clone(), why));
        }
        i.at == At::Same
    });
    ctl.done.store(total, SeqCst);

    out.files = sc.items.len();
    out.bytes = sc.items.iter().map(|i| i.size).sum();
    if job.opts.verify {
        verify(job, &sc.items, ctl, log, &mut out)?;
    }
    Ok(out)
}

/// Read both sides back from disk and compare checksums. Verified files are
/// remembered, so an interrupted verification carries on.
fn verify(job: &Job, items: &[Item], ctl: &Ctl, log: &mut Log, out: &mut Outcome) -> Result<(), Halt> {
    let path = job_file(&job.id, "verified");
    let mut text = vec![];
    let _ = File::open(&path).and_then(|mut f| f.read_to_end(&mut text));
    let text = String::from_utf8_lossy(&text);
    let known: HashSet<&str> = text.lines().collect();
    let mut memo = OpenOptions::new().append(true).create(true).open(&path).ok();
    if let Some(f) = &mut memo {
        let _ = writeln!(f); // ends a line cut short by a power failure
    }

    ctl.done.store(0, SeqCst);
    ctl.total.store(items.iter().map(|i| i.size * 2).sum(), SeqCst);
    ctl.phase(Phase::Verifying);
    let stop = || ctl.stopped();
    let add = |n| {
        ctl.done.fetch_add(n, SeqCst);
    };
    for i in items {
        let start = ctl.done.load(SeqCst);
        let key = format!("{} {} {}", i.size, i.time, i.dst.display());
        if !known.contains(key.as_str()) {
            ctl.current(&i.dst.to_string_lossy());
            let (a, b) = if i.size < 1 << 20 {
                (disk::checksum(&i.src, &add, &stop), disk::checksum(&i.dst, &add, &stop))
            } else {
                std::thread::scope(|s| {
                    let a = s.spawn(|| disk::checksum(&i.src, &|n| { ctl.done.fetch_add(n, SeqCst); }, &|| ctl.stopped()));
                    let b = disk::checksum(&i.dst, &add, &stop);
                    (a.join().unwrap(), b)
                })
            };
            if ctl.stopped() {
                return Err(Halt::Stopped);
            }
            match (a, b) {
                (Ok(a), Ok(b)) if a == b => {
                    log.line(&format!("Verified XXH3-128 {a:032x}  {}", i.dst.display()));
                    if let Some(f) = &mut memo {
                        let _ = writeln!(f, "{key}");
                    }
                }
                (Ok(_), Ok(_)) => {
                    log.line(&format!("MISMATCH  {}", i.dst.display()));
                    out.mismatched.push(i.src.clone());
                }
                (Err(e), _) | (_, Err(e)) => {
                    if missing_drive(job).is_some() {
                        return Err(Halt::Gone);
                    }
                    out.failed.push((i.src.clone(), format!("Copied, but couldn't be verified: {e}")));
                }
            }
        }
        ctl.done.store(start + i.size * 2, SeqCst);
    }
    out.verified = true;
    Ok(())
}

/// Runs until finished or stopped. Call on its own thread.
pub fn run(mut job: Job, ctl: Arc<Ctl>) {
    use windows::Win32::System::Power::*;
    unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) }; // no sleep while copying
    let mut log = Log(OpenOptions::new().append(true).create(true).open(log_file(&job.id)).ok());
    loop {
        while let Some(m) = missing_drive(&job) {
            ctl.phase(Phase::Waiting(m));
            for _ in 0..30 {
                if ctl.stopped() {
                    return ctl.phase(Phase::Stopped);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        match pass(&mut job, &ctl, &mut log) {
            Ok(out) => {
                for (p, why) in &out.failed {
                    log.line(&format!("NOT OK  {}: {why}", p.display()));
                }
                let mut v = ctl.view.lock().unwrap();
                v.outcome = out;
                v.phase = Phase::Finished;
                return;
            }
            Err(Halt::Stopped) => return ctl.phase(Phase::Stopped),
            Err(Halt::Gone) => log.line("A drive disappeared; waiting for it."),
        }
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
