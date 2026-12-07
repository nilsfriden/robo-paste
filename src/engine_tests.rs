//! These run the real engine and the real robocopy in a temp folder.

use super::*;
use crate::store::Options;

struct T(PathBuf);
impl T {
    fn new(name: &str) -> T {
        static ENV: std::sync::Once = std::sync::Once::new();
        ENV.call_once(|| {
            std::env::set_var("ROBOPASTE_DATA", std::env::temp_dir().join(format!("robopaste-test-data-{}", std::process::id())));
            std::env::set_var("ROBOPASTE_BIG", (64 << 20).to_string());
        });
        let d = std::env::temp_dir().join(format!("robopaste-test-{}-{name}", std::process::id()));
        fs::create_dir_all(d.join("dst")).unwrap();
        T(d)
    }
    fn put(&self, rel: &str, data: &[u8]) -> PathBuf {
        let p = self.0.join(rel.replace('/', "\\"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        p
    }
    fn job(&self, id: &str, sources: Vec<PathBuf>) -> Job {
        let dest = self.0.join("dst");
        assert_eq!(problem(&sources, &dest), None);
        let opts = Options { retries: 0, ..Default::default() };
        Job { id: id.into(), serials: serials(&sources, &dest), sources, dest, opts, policy: None, kept: vec![], redo: vec![], paused: false }
    }
}
impl Drop for T {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn go(job: &Job, answer: Option<Policy>) -> Outcome {
    let ctl = Arc::new(Ctl::default());
    *ctl.answer.lock().unwrap() = answer;
    run(job.clone(), ctl.clone());
    let v = ctl.view.lock().unwrap().clone();
    assert_eq!(v.phase, Phase::Finished);
    v.outcome
}

fn clean(o: &Outcome) -> bool {
    o.failed.is_empty() && o.mismatched.is_empty() && o.verified
}

fn noise(n: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut v = Vec::with_capacity(n + 8);
    while v.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend(x.to_le_bytes());
    }
    v.truncate(n);
    v
}

#[test]
fn folders_files_unicode_and_excludes() {
    let t = T::new("basic");
    t.put("src/Mapp åäö/日本 & co.txt", b"hej");
    t.put("src/Mapp åäö/skip.tmp", b"x");
    t.put("src/empty.bin", b"");
    fs::create_dir_all(t.0.join("src/empty dir")).unwrap();
    for i in 0..250 {
        t.put(&format!("src/many/{i}.dat"), &noise(i * 37));
    }
    let single = t.put("one/single (1) 100%.mov", &noise(3_000_001));
    let mut j = t.job("basic", vec![t.0.join("src"), single]);
    j.opts.exclude_files = "*.tmp".into();
    let o = go(&j, None);
    assert!(clean(&o) && o.files == 253, "{o:?}");
    assert_eq!(fs::read(t.0.join("dst/src/Mapp åäö/日本 & co.txt")).unwrap(), b"hej");
    assert!(t.0.join("dst/src/empty dir").is_dir());
    assert!(!t.0.join("dst/src/Mapp åäö/skip.tmp").exists());
    assert!(t.0.join("dst/single (1) 100%.mov").exists());
    j.forget();
}

#[test]
fn existing_files_follow_the_answer() {
    for (p, newer, older) in [(Policy::Replace, "src", "src"), (Policy::ReplaceOlder, "dst", "src"), (Policy::Keep, "dst", "dst")] {
        let t = T::new(&format!("pol{p:?}"));
        let day = Duration::from_secs(86400);
        for (rel, is_newer) in [("newer.txt", true), ("older.txt", false)] {
            let s = t.put(&format!("src/{rel}"), b"src");
            let d = t.put(&format!("dst/src/{rel}"), b"dst");
            let m = fs::metadata(s).unwrap().modified().unwrap();
            File::options().write(true).open(d).unwrap().set_modified(if is_newer { m + day } else { m - day }).unwrap();
        }
        t.put("src/fresh.txt", b"fresh");
        let j = t.job(&format!("pol{p:?}"), vec![t.0.join("src")]);
        let o = go(&j, Some(p));
        assert!(clean(&o), "{p:?} {o:?}");
        let read = |n: &str| fs::read_to_string(t.0.join("dst/src").join(n)).unwrap();
        assert_eq!([read("newer.txt"), read("older.txt"), read("fresh.txt")], [newer, older, "fresh"], "{p:?}");
        j.forget();
    }
}

/// An interrupted robocopy leaves a full-size file with a wrong date; it must
/// be finished even when the answer was "keep existing files".
#[test]
fn half_written_file_is_finished_in_keep_mode() {
    let t = T::new("half");
    t.put("src/a.txt", b"whole");
    std::thread::sleep(Duration::from_millis(20));
    t.put("dst/src/a.txt", b"who\0\0");
    let mut j = t.job("half", vec![t.0.join("src")]);
    j.policy = Some(Policy::Keep);
    let o = go(&j, None);
    assert!(clean(&o), "{o:?}");
    assert_eq!(fs::read(t.0.join("dst/src/a.txt")).unwrap(), b"whole");
    j.forget();
}

#[test]
fn corruption_is_found_and_repaired() {
    let t = T::new("corrupt");
    let s = t.put("src/a.bin", &noise(5_000_000));
    let mut j = t.job("corrupt", vec![t.0.join("src")]);
    assert!(clean(&go(&j, None)));
    j.forget(); // forget it was verified
    // Flip one bit, keep size and date.
    let d = t.0.join("dst/src/a.bin");
    let m = fs::metadata(&d).unwrap().modified().unwrap();
    let mut b = fs::read(&d).unwrap();
    b[4_321_000] ^= 1;
    fs::write(&d, b).unwrap();
    File::options().write(true).open(&d).unwrap().set_modified(m).unwrap();
    assert_eq!(go(&j, None).mismatched, vec![s.clone()]);
    j.redo = vec![s.clone()];
    let o = go(&j, None);
    assert!(clean(&o), "{o:?}");
    assert_eq!(fs::read(&d).unwrap(), fs::read(&s).unwrap());
    j.forget();
}

#[test]
fn big_file_resumes_from_checkpoint() {
    let t = T::new("big");
    let data = noise((200 << 20) + 12345);
    let s = t.put("src/big.bin", &data);
    let (d, ck) = (t.0.join("dst\\big.bin"), t.0.join("ck"));
    let pos = AtomicU64::new(0);
    let r = disk::copy_big(&s, &d, &ck, &|p| pos.store(p, SeqCst), &|| pos.load(SeqCst) > 100 << 20);
    assert!(r.is_err() && !d.exists());
    let first = AtomicU64::new(u64::MAX);
    disk::copy_big(&s, &d, &ck, &|p| { first.fetch_min(p, SeqCst); }, &|| false).unwrap();
    assert!(first.load(SeqCst) > 100 << 20, "restarted from {first:?}");
    assert!(fs::read(&d).unwrap() == data);
    // The whole job agrees it is done (same size and exact date).
    let j = t.job("big", vec![s]);
    let o = go(&j, None);
    assert!(clean(&o) && o.files == 1, "{o:?}");
    let log = fs::read_to_string(log_file("big")).unwrap();
    assert!(!log.contains("Resumable copy") && !log.contains("\t209727545\t"), "copied again:\n{log}");
    j.forget();
}

#[test]
fn locked_file_is_reported() {
    use std::os::windows::fs::OpenOptionsExt;
    let t = T::new("locked");
    let s = t.put("src/a.txt", b"a");
    t.put("src/b.txt", b"b");
    let _hold = OpenOptions::new().read(true).share_mode(0).open(&s).unwrap();
    let j = t.job("locked", vec![t.0.join("src")]);
    let o = go(&j, None);
    assert!(o.files == 1 && o.failed.len() == 1 && o.failed[0].0 == s, "{o:?}");
    j.forget();
}

#[test]
fn bad_requests_and_wrong_drive() {
    let t = T::new("bad");
    let f = t.put("src/a.txt", b"a");
    let g = t.put("other/A.txt", b"a");
    let src = t.0.join("src");
    assert!(problem(&[src.clone()], &src.join("new\\sub")).unwrap().contains("inside"));
    assert!(problem(&[f.clone()], &src).unwrap().contains("already"));
    assert!(problem(&[f, g], &t.0.join("dst")).unwrap().contains("Two"));
    assert_eq!(problem(&[src.clone()], &t.0.join("src2")), None);
    let mut j = t.job("bad", vec![src]);
    assert_eq!(missing_drive(&j), None);
    j.serials[1] ^= 1;
    assert!(missing_drive(&j).unwrap().contains("different drive"));
}
