//! Low-level file work: volumes, the resumable big-file copier, checksums.

use crate::store::{load_json, save_json};
use serde::{Deserialize, Serialize};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileTimesExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::*;

pub fn wide(p: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    p.as_ref().encode_wide().chain([0]).collect()
}

pub struct Volume {
    pub serial: u32,
    pub fat_times: bool,
}

/// None when the drive or share isn't reachable.
pub fn volume(p: &Path) -> Option<Volume> {
    let w = wide(p);
    let mut root = [0u16; 1024];
    let mut serial = 0;
    let mut fs = [0u16; 64];
    unsafe {
        GetVolumePathNameW(PCWSTR(w.as_ptr()), &mut root).ok()?;
        GetVolumeInformationW(PCWSTR(root.as_ptr()), None, Some(&mut serial), None, None, Some(&mut fs)).ok()?;
    }
    let fs = String::from_utf16_lossy(&fs);
    Some(Volume { serial, fat_times: !matches!(fs.trim_end_matches('\0'), "NTFS" | "ReFS") })
}

pub fn free_space(p: &Path) -> Option<u64> {
    // The destination folder may not exist yet: ask its closest existing parent.
    let w = wide(p.ancestors().find(|a| a.exists())?);
    let mut free = 0;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(w.as_ptr()), Some(&mut free), None, None).ok()? };
    Some(free)
}

pub fn set_attributes(p: &Path, attrs: u32) {
    unsafe {
        let _ = SetFileAttributesW(PCWSTR(wide(p).as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(attrs));
    }
}

/// If Robo-Paste is killed, Windows ends robocopy too, so two runs never
/// write the same files.
pub fn die_with_us(child: &std::process::Child) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::System::JobObjects::*;
    static JOB: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    unsafe {
        let job = *JOB.get_or_init(|| {
            let Ok(h) = CreateJobObjectW(None, None) else { return 0 };
            let mut i = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            i.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(h, JobObjectExtendedLimitInformation, &i as *const _ as *const _, size_of_val(&i) as u32);
            h.0 as usize
        });
        let _ = AssignProcessToJobObject(HANDLE(job as *mut _), HANDLE(child.as_raw_handle()));
    }
}

// ---------------------------------------------------------------------------
// Unbuffered I/O: reads come from the disk, not from Windows' memory cache.
// ---------------------------------------------------------------------------

const BLOCK: usize = 8 << 20;
const ALIGN: usize = 4096;
const NO_BUFFERING: u32 = 0x2000_0000;

struct Buf(*mut u8);
unsafe impl Send for Buf {}
impl Buf {
    const L: Layout = unsafe { Layout::from_size_align_unchecked(BLOCK, ALIGN) };
    fn new() -> Buf {
        let p = unsafe { alloc_zeroed(Self::L) };
        assert!(!p.is_null(), "out of memory");
        Buf(p)
    }
    fn get(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.0, BLOCK) }
    }
}
impl Drop for Buf {
    fn drop(&mut self) {
        unsafe { dealloc(self.0, Self::L) }
    }
}

fn open_direct(o: &mut OpenOptions, p: &Path) -> io::Result<File> {
    match o.custom_flags(NO_BUFFERING).open(p) {
        // Some network file systems don't support it.
        Err(e) if matches!(e.raw_os_error(), Some(1 | 50 | 87)) => o.custom_flags(0).open(p),
        r => r,
    }
}

/// Fill as much of the block as possible. An unaligned total means end of file.
fn read_block(f: &mut File, b: &mut Buf) -> io::Result<usize> {
    let mut n = 0;
    while n < BLOCK {
        let r = f.read(&mut b.get()[n..])?;
        n += r;
        if r == 0 || n % ALIGN != 0 {
            break;
        }
    }
    Ok(n)
}

pub fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "stopped")
}

/// XXH3-128 of what is on the disk.
pub fn checksum(p: &Path, progress: &dyn Fn(u64), stop: &dyn Fn() -> bool) -> io::Result<u128> {
    let mut f = open_direct(OpenOptions::new().read(true), p)?;
    let len = f.metadata()?.len();
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    let mut b = Buf::new();
    let mut total = 0;
    while total < len {
        if stop() {
            return Err(stopped());
        }
        let n = read_block(&mut f, &mut b)?;
        if n == 0 {
            break;
        }
        h.update(&b.get()[..n]);
        total += n as u64;
        progress(n as u64);
    }
    if total != len {
        return Err(io::Error::other("the file changed while it was being read"));
    }
    Ok(h.digest128())
}

// ---------------------------------------------------------------------------
// Resumable copy for big files
// ---------------------------------------------------------------------------

/// Data up to `offset` is safely on the destination disk.
#[derive(Serialize, Deserialize, Debug)]
pub struct Checkpoint {
    pub part: PathBuf,
    pub size: u64,
    pub modified: u64,
    pub offset: u64,
}

pub fn part_path(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_owned();
    s.push(".robopart");
    s.into()
}

/// Can our own copier reproduce this file completely? Encrypted, sparse,
/// compressed, cloud-only files and files with extra data streams go to robocopy.
pub fn plain_file(p: &Path, attrs: u32) -> bool {
    const SPECIAL: u32 = 0x200 | 0x400 | 0x800 | 0x1000 | 0x4000 | 0x40000 | 0x400000;
    if attrs & SPECIAL != 0 {
        return false;
    }
    let w = wide(p);
    let mut d = WIN32_FIND_STREAM_DATA::default();
    unsafe {
        match FindFirstStreamW(PCWSTR(w.as_ptr()), FindStreamInfoStandard, &mut d as *mut _ as *mut _, None) {
            Ok(h) => {
                let more = FindNextStreamW(h, &mut d as *mut _ as *mut _).is_ok();
                let _ = FindClose(HANDLE(h.0));
                !more
            }
            // File systems without streams (exFAT, many NAS) report an error.
            Err(_) => true,
        }
    }
}

/// Copies into `<dst>.robopart`, which becomes `dst` when complete, so an
/// existing file isn't touched until its replacement is ready.
/// `progress` gets the position in the file.
pub fn copy_big(src: &Path, dst: &Path, ck_file: &PathBuf, progress: &dyn Fn(u64), stop: &dyn Fn() -> bool) -> io::Result<()> {
    let mut input = open_direct(OpenOptions::new().read(true).share_mode(1), src)?;
    let md = input.metadata()?;
    let (size, modified) = (md.len(), md.last_write_time());
    let part = part_path(dst);
    if let Some(d) = dst.parent() {
        fs::create_dir_all(d)?;
    }

    let resume = load_json::<Checkpoint>(ck_file)
        .filter(|c| c.part == part && c.size == size && c.modified == modified && c.offset <= size)
        .filter(|c| fs::metadata(&part).is_ok_and(|m| m.len() >= c.offset))
        .map_or(0, |c| c.offset);
    let mut out = open_direct(OpenOptions::new().write(true).create(true).truncate(resume == 0), &part)?;
    out.set_len(size)?; // reserve the space up front
    input.seek(SeekFrom::Start(resume))?;
    out.seek(SeekFrom::Start(resume))?;
    progress(resume);

    let save = |out: &File, offset: u64| -> io::Result<()> {
        out.sync_all()?;
        save_json(ck_file, &Checkpoint { part: part.clone(), size, modified, offset })
    };
    let mut pos = resume;
    // Read ahead on another thread so reading and writing overlap.
    std::thread::scope(|s| -> io::Result<()> {
        let (full_tx, full_rx) = sync_channel::<io::Result<(Buf, usize)>>(4);
        let (free_tx, free_rx) = sync_channel::<Buf>(5);
        for _ in 0..5 {
            let _ = free_tx.send(Buf::new());
        }
        s.spawn(move || {
            while let Ok(mut b) = free_rx.recv() {
                let r = read_block(&mut input, &mut b);
                let end = !matches!(r, Ok(BLOCK));
                if full_tx.send(r.map(|n| (b, n))).is_err() || end {
                    break;
                }
            }
        });
        let mut last = Instant::now();
        while pos < size {
            if stop() {
                save(&out, pos)?;
                return Err(stopped());
            }
            let (mut b, n) = full_rx.recv().map_err(|_| io::Error::other("the source file got shorter while copying"))??;
            if n == 0 {
                return Err(io::Error::other("the source file got shorter while copying"));
            }
            // Unbuffered writes must be whole sectors; the excess is cut off below.
            let padded = n.next_multiple_of(ALIGN);
            b.get()[n..padded].fill(0);
            out.write_all(&b.get()[..padded])?;
            pos += n as u64;
            progress(pos);
            let _ = free_tx.try_send(b);
            if last.elapsed() > Duration::from_secs(5) && pos < size {
                save(&out, pos)?;
                last = Instant::now();
            }
        }
        Ok(())
    })?;
    if pos != size {
        return Err(io::Error::other("the source file grew while copying"));
    }
    out.set_len(size)?;
    out.sync_all()?;
    out.set_times(FileTimes::new().set_modified(md.modified()?).set_created(md.created()?))?;
    drop(out);
    fs::rename(&part, dst)?;
    // Read-only, hidden, system, archive.
    set_attributes(dst, match md.file_attributes() & 0x27 { 0 => 0x80, a => a });
    let _ = fs::remove_file(ck_file);
    Ok(())
}
