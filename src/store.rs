//! Copy jobs on disk, so a copy can continue after a restart.
//! Everything lives in %LOCALAPPDATA%\RoboPaste.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Policy {
    Replace,
    ReplaceOlder,
    Keep,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Options {
    pub verify: bool,
    pub autostart: bool,
    pub start_now: bool,
    /// 0 = automatic
    pub threads: u32,
    pub retries: u32,
    pub wait: u32,
    pub exclude_files: String,
    pub exclude_dirs: String,
}

impl Default for Options {
    fn default() -> Self {
        Self { verify: true, autostart: true, start_now: false, threads: 0, retries: 2, wait: 3, exclude_files: String::new(), exclude_dirs: String::new() }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Job {
    pub id: String,
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
    pub opts: Options,
    /// Volume serial numbers (sources, then destination) from when the job was
    /// made: drive letters can move between USB drives after a restart.
    pub serials: Vec<u32>,
    /// What to do with different files already at the destination. None = not asked yet.
    pub policy: Option<Policy>,
    /// Destination files (lower case) left alone because of `policy`.
    pub kept: Vec<String>,
    /// Source files whose copy failed verification and should be copied again.
    pub redo: Vec<PathBuf>,
    pub paused: bool,
}

pub fn data_dir() -> PathBuf {
    let d = match std::env::var_os("ROBOPASTE_DATA") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("RoboPaste"),
    };
    let _ = fs::create_dir_all(d.join("jobs"));
    let _ = fs::create_dir_all(d.join("logs"));
    d
}

/// A job's side files: json, lock, part (big-file checkpoint), verified.
pub fn job_file(id: &str, ext: &str) -> PathBuf {
    data_dir().join("jobs").join(format!("{id}.{ext}"))
}

pub fn log_file(id: &str) -> PathBuf {
    data_dir().join("logs").join(format!("{id}.log"))
}

/// Write to a temporary file, flush it to disk, then swap it in, so a power
/// cut leaves either the old or the new version.
pub fn save_json<T: Serialize>(path: &PathBuf, v: &T) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(&serde_json::to_vec(v)?)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)
}

pub fn load_json<T: DeserializeOwned>(path: &PathBuf) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

impl Job {
    pub fn save(&self) -> std::io::Result<()> {
        save_json(&job_file(&self.id, "json"), self)
    }
    pub fn load(id: &str) -> Option<Job> {
        load_json(&job_file(id, "json"))
    }
    pub fn forget(&self) {
        for ext in ["json", "part", "verified"] {
            let _ = fs::remove_file(job_file(&self.id, ext));
        }
    }
    pub fn title(&self) -> String {
        let first = self.sources.first().map(|s| crate::engine::target_name(s)).unwrap_or_default();
        match self.sources.len() {
            0 | 1 => first,
            n => format!("{first} and {} more", n - 1),
        }
    }
}

pub fn unfinished() -> Vec<Job> {
    let Ok(rd) = fs::read_dir(data_dir().join("jobs")) else { return vec![] };
    let mut ids: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(String::from))
        .collect();
    ids.sort();
    ids.iter().filter_map(|id| Job::load(id)).collect()
}

/// Exclusive while a window has the job open; Windows releases it if we crash.
pub fn lock(id: &str) -> Option<File> {
    OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).custom_flags(0x0400_0000 /* delete on close */).open(job_file(id, "lock")).ok()
}

pub fn prune_logs() {
    let Ok(rd) = fs::read_dir(data_dir().join("logs")) else { return };
    for e in rd.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a.as_secs() > 60 * 86400);
        if old {
            let _ = fs::remove_file(e.path());
        }
    }
}
