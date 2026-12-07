//! Robocopy command lines and output. Pure logic.

use crate::store::{Options, Policy};
use std::path::{Path, PathBuf};

/// One robocopy run.
#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    pub src: PathBuf,
    pub dst: PathBuf,
    /// Empty = the whole folder with subfolders.
    pub files: Vec<String>,
}

/// Always quoted. A trailing backslash would escape the closing quote, so
/// `E:\` becomes `E:\.` and others lose theirs.
fn quote_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    let t = s.trim_end_matches('\\');
    if t.len() == 2 && t.ends_with(':') { format!("\"{t}\\.\"") } else { format!("\"{t}\"") }
}

pub fn split_list(s: &str) -> Vec<String> {
    s.split(';').map(|x| x.trim().replace('"', "")).filter(|x| !x.is_empty()).collect()
}

pub fn is_drive_root(p: &Path) -> bool {
    p.parent().is_none()
}

pub fn excluded_dirs(o: &Options, root: &Path) -> Vec<String> {
    let mut v = split_list(&o.exclude_dirs);
    if is_drive_root(root) {
        v.extend(["System Volume Information", "$RECYCLE.BIN"].map(String::from));
    }
    v
}

/// `force`: copy even if the destination looks identical (repairs).
pub fn args(u: &Unit, o: &Options, policy: Policy, threads: u32, fat_times: bool, force: bool) -> Vec<String> {
    let mut a = vec![quote_path(&u.src), quote_path(&u.dst)];
    if u.files.is_empty() {
        a.extend(["/E", "/XJ"].map(String::from));
    } else {
        a.extend(u.files.iter().map(|f| format!("\"{f}\"")));
    }
    a.extend(["/COPY:DAT", "/DCOPY:DAT"].map(String::from));
    if force {
        a.extend(["/IS", "/IT", "/IM"].map(String::from));
    } else {
        match policy {
            Policy::Replace => {}
            Policy::ReplaceOlder => a.push("/XO".into()),
            Policy::Keep => a.extend(["/XC", "/XN", "/XO"].map(String::from)),
        }
    }
    if fat_times {
        a.push("/FFT".into());
    }
    if threads > 1 {
        a.push(format!("/MT:{}", threads.min(128)));
    }
    a.push(format!("/R:{}", o.retries));
    a.push(format!("/W:{}", o.wait));
    a.extend(["/BYTES", "/FP", "/NP", "/NDL", "/NJH", "/NJS"].map(String::from));
    if u.files.is_empty() {
        for (flag, list) in [("/XF", split_list(&o.exclude_files)), ("/XD", excluded_dirs(o, &u.src))] {
            if !list.is_empty() {
                a.push(flag.into());
                a.extend(list.iter().map(|x| format!("\"{x}\"")));
            }
        }
    }
    a
}

/// Group single files by folder, keeping each command line well under
/// Windows' 32 767 character limit.
pub fn group_files(files: impl Iterator<Item = (PathBuf, PathBuf)>) -> Vec<Unit> {
    let mut out: Vec<Unit> = vec![];
    let mut len = 0;
    for (s, d) in files {
        let (Some(sp), Some(dp), Some(n)) = (s.parent(), d.parent(), s.file_name()) else { continue };
        let n = n.to_string_lossy().into_owned();
        len += n.len() + 3;
        match out.last_mut() {
            Some(u) if u.src == sp && u.dst == dp && len < 16000 && u.files.len() < 200 => u.files.push(n),
            _ => {
                len = n.len() + 3;
                out.push(Unit { src: sp.into(), dst: dp.into(), files: vec![n] });
            }
        }
    }
    out
}

/// The path in a robocopy file line (`class \t\t size \t path`). Class names
/// are translated on non-English Windows, so only the shape is checked.
pub fn file_line(line: &str) -> Option<&str> {
    let f: Vec<&str> = line.split('\t').map(str::trim).filter(|f| !f.is_empty()).collect();
    let [.., size, path] = f[..] else { return None };
    (size.bytes().all(|b| b.is_ascii_digit()) && path.contains('\\')).then_some(path)
}

/// Case-insensitive `*` / `?` match, like /XF and /XD.
pub fn wildcard(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let n: Vec<char> = name.to_lowercase().chars().collect();
    let (mut pi, mut ni, mut star) = (0, 0, None);
    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ni));
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if let Some((s, m)) = star {
            star = Some((s, m + 1));
            pi = s + 1;
            ni = m + 1;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

pub fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut v, mut i) = (b as f64, 0);
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[i]) }
}

#[test]
fn robo_logic() {
    assert_eq!(quote_path(Path::new(r"E:\")), r#""E:\.""#);
    assert_eq!(quote_path(Path::new(r"C:\My Dir\")), r#""C:\My Dir""#);
    assert!(wildcard("*.tmp", "a.TMP") && wildcard("*cache*", "MyCacheClip") && !wildcard("Cache", "CacheClip") && wildcard("*", "x"));
    assert_eq!(file_line("\t    Ny fil  \t\t   42\tC:\\s\\åäö.mov"), Some("C:\\s\\åäö.mov"));
    assert_eq!(file_line("2026/11/17 04:00:01 ERROR 32 (0x00000020) Copying File C:\\x"), None);
    let many = (0..450).map(|i| (PathBuf::from(format!(r"C:\a\{i}")), PathBuf::from(format!(r"D:\b\{i}"))));
    assert_eq!(group_files(many).iter().map(|u| u.files.len()).collect::<Vec<_>>(), [200, 200, 50]);
}
