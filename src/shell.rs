//! Windows integration: clipboard, right-click menu, continuing after a restart.
//! Everything is per user (HKCU); no administrator rights needed.

use crate::disk::wide;
use std::cell::RefCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use windows::core::{implement, w, Interface, Ref, Result, BOOL, GUID, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

pub const CLSID: GUID = GUID::from_u128(0x7b1c3f52_64de_4c0b_9a3e_2f8d51c6e0a7);
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

// ---------------------------------------------------------------------------
// File lists
// ---------------------------------------------------------------------------

unsafe fn hdrop_files(h: HDROP) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    (0..DragQueryFileW(h, u32::MAX, None))
        .map(|i| {
            let mut b = vec![0u16; DragQueryFileW(h, i, None) as usize + 1];
            let n = DragQueryFileW(h, i, Some(&mut b)) as usize;
            std::ffi::OsString::from_wide(&b[..n]).into()
        })
        .collect()
}

/// Files copied in Explorer, and whether they were cut instead of copied.
pub fn clipboard_files() -> (Vec<PathBuf>, bool) {
    unsafe {
        // Another program may be holding the clipboard for a moment.
        if !(0..20).any(|_| OpenClipboard(None).is_ok() || { std::thread::sleep(std::time::Duration::from_millis(25)); false }) {
            return (vec![], false);
        }
        let files = GetClipboardData(CF_HDROP.0 as u32).map(|h| hdrop_files(HDROP(h.0))).unwrap_or_default();
        let mut cut = false;
        if let Ok(h) = GetClipboardData(RegisterClipboardFormatW(w!("Preferred DropEffect"))) {
            let p = GlobalLock(HGLOBAL(h.0)) as *const u32;
            if !p.is_null() {
                cut = p.read_unaligned() & DROPEFFECT_MOVE.0 != 0;
                let _ = GlobalUnlock(HGLOBAL(h.0));
            }
        }
        let _ = CloseClipboard();
        (files, cut)
    }
}

// ---------------------------------------------------------------------------
// "Robocopy to...": Explorer starts us with -Embedding and hands over the
// whole selection at once. (A plain command would start one copy of the
// program per selected file.) Runs outside Explorer, so it can't crash it.
// ---------------------------------------------------------------------------

/// Sent by the short-menu DLL (menu/src/lib.rs): the item is a destination.
const PASTE: u32 = 0x4000_0000;

thread_local!(static PICKED: RefCell<Option<(Vec<PathBuf>, bool)>> = const { RefCell::new(None) });

#[implement(IDropTarget, Agile = false)]
struct Target;

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, _: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe { *effect = DROPEFFECT_COPY };
        Ok(())
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe { *effect = DROPEFFECT_COPY };
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        Ok(())
    }
    fn Drop(&self, data: Ref<IDataObject>, keys: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe {
            *effect = DROPEFFECT_COPY;
            let f = FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
            let files = match data.ok()?.GetData(&f) {
                Ok(mut m) => {
                    let files = hdrop_files(HDROP(m.u.hGlobal.0));
                    ReleaseStgMedium(&mut m);
                    files
                }
                Err(_) => vec![], // not real files (inside a zip, on a phone)
            };
            PICKED.with(|p| *p.borrow_mut() = Some((files, keys.0 & PASTE != 0)));
            PostQuitMessage(0);
        }
        Ok(())
    }
}

#[implement(IClassFactory, Agile = false)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Ref<windows::core::IUnknown>, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let t: IDropTarget = Target.into();
        unsafe { t.query(iid, out).ok() }
    }
    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

/// Wait for Explorer to hand over the selection. None if it never does.
/// The flag means "paste into this folder".
pub fn receive_selection() -> Option<(Vec<PathBuf>, bool)> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().ok()?;
        let f: IClassFactory = Factory.into();
        let cookie = CoRegisterClassObject(&CLSID, &f, CLSCTX_LOCAL_SERVER, REGCLS_SINGLEUSE).ok()?;
        SetTimer(None, 0, 60_000, None);
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).0 > 0 && !(m.message == WM_TIMER && m.hwnd.is_invalid()) {
            DispatchMessageW(&m);
        }
        let _ = CoRevokeClassObject(cookie);
        drop(f);
        CoUninitialize();
    }
    PICKED.with(|p| p.borrow_mut().take())
}

// ---------------------------------------------------------------------------
// Right-click menu
// ---------------------------------------------------------------------------

/// (registry key under HKCU\Software\Classes, is it the paste entry)
const VERBS: [(&str, bool); 6] = [
    (r"*\shell\RoboPaste.CopyTo", false),
    (r"Directory\shell\RoboPaste.CopyTo", false),
    (r"Drive\shell\RoboPaste.CopyTo", false),
    (r"Directory\Background\shell\RoboPaste.Paste", true),
    (r"Directory\shell\RoboPaste.Paste", true),
    (r"Drive\shell\RoboPaste.Paste", true),
];

fn classes() -> std::io::Result<RegKey> {
    Ok(RegKey::predef(HKEY_CURRENT_USER).create_subkey(r"Software\Classes")?.0)
}

fn clsid_key() -> String {
    format!(r"CLSID\{{{CLSID:?}}}")
}

pub fn install_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join(r"Programs\RoboPaste")
}

fn shortcut() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join(r"Microsoft\Windows\Start Menu\Programs\RoboPaste.lnk")
}

#[derive(Clone, Copy, PartialEq, Default)]
pub enum Menu {
    #[default]
    Off,
    /// Only under "Show more options".
    Full,
    Short,
}

pub fn menu() -> Menu {
    // The drive entries are there in both modes.
    if classes().and_then(|c| c.open_subkey(VERBS[2].0)).is_err() {
        Menu::Off
    } else if package_installed() {
        Menu::Short
    } else {
        Menu::Full
    }
}

// Windows 11's short menu only shows entries from signed app packages. This
// one holds just the menu registration; the DLL and exe stay in install_dir.
// See menu/package.ps1.
const MENU_DLL: &[u8] = include_bytes!("../menu/out/RoboPasteMenu.dll");
const MENU_MSIX: &[u8] = include_bytes!("../menu/out/RoboPasteMenu.msix");
const MENU_CER: &[u8] = include_bytes!("../menu/out/RoboPasteMenu.cer");
const MENU_THUMB: &str = include_str!("../menu/out/thumbprint.txt");
const FAMILY: PCWSTR = w!("RoboPaste.Menu_aedx522z31kee");

fn package_installed() -> bool {
    let (mut n, mut len) = (0, 0);
    unsafe {
        let _ = windows::Win32::Storage::Packaging::Appx::GetPackagesByPackageFamily(FAMILY, &mut n, None, &mut len, None);
    }
    n > 0
}

fn powershell(script: &str) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    let o = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &format!("$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'; try {{ {script} }} catch {{ [Console]::Out.Write($_.Exception.Message); exit 1 }}")])
        .creation_flags(0x0800_0000)
        .output()?;
    if o.status.success() { Ok(()) } else { Err(std::io::Error::other(String::from_utf8_lossy(&o.stdout).trim().to_string())) }
}

/// Runs certutil as administrator; Windows asks the user first.
fn certutil(args: &str) -> std::io::Result<()> {
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    let args = wide(args);
    unsafe {
        let mut i = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: w!("runas"),
            lpFile: w!("certutil.exe"),
            lpParameters: PCWSTR(args.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        ShellExecuteExW(&mut i).map_err(std::io::Error::other)?;
        WaitForSingleObject(i.hProcess, INFINITE);
        let mut code = 1;
        let _ = GetExitCodeProcess(i.hProcess, &mut code);
        let _ = CloseHandle(i.hProcess);
        if code == 0 { Ok(()) } else { Err(std::io::Error::other(format!("certutil error {code:#x}"))) }
    }
}

/// Write a file that may be in use: the old one is moved aside.
fn replace(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if std::fs::read(path).is_ok_and(|d| d == data) {
        return Ok(());
    }
    let old = path.with_extension("old");
    let _ = std::fs::remove_file(&old);
    let _ = std::fs::rename(path, &old);
    std::fs::write(path, data)?;
    let _ = std::fs::remove_file(&old);
    Ok(())
}

fn add_package(dir: &Path) -> std::io::Result<()> {
    let (msix, cer) = (dir.join("RoboPasteMenu.msix"), dir.join("RoboPasteMenu.cer"));
    replace(&dir.join("RoboPasteMenu.dll"), MENU_DLL)?;
    std::fs::write(&msix, MENU_MSIX)?;
    if package_installed() {
        return Ok(());
    }
    let q = |p: &Path| p.to_string_lossy().replace('\'', "''");
    let add = format!("Add-AppxPackage -Path '{}' -ExternalLocation '{}'", q(&msix), q(dir));
    if powershell(&add).is_err() {
        // Not trusted yet.
        std::fs::write(&cer, MENU_CER)?;
        certutil(&format!("-f -addstore TrustedPeople \"{}\"", cer.display()))?;
        powershell(&add)?;
    }
    Ok(())
}

/// Copy the program to a permanent place and add the menu entries.
pub fn install() -> std::io::Result<()> {
    let dir = install_dir();
    std::fs::create_dir_all(&dir)?;
    let exe = dir.join("RoboPaste.exe");
    let me = std::env::current_exe()?;
    if std::fs::canonicalize(&me).ok() != std::fs::canonicalize(&exe).ok() {
        // A running program can't be overwritten, but it can be renamed.
        let old = dir.join("RoboPaste.old.exe");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&exe, &old);
        std::fs::copy(&me, &exe)?;
        let _ = std::fs::remove_file(&old);
    }
    let ico = dir.join("RoboPaste.ico");
    std::fs::write(&ico, icon_file())?;

    let c = classes()?;
    let (k, _) = c.create_subkey(clsid_key())?;
    k.set_value("", &"RoboPaste")?;
    k.create_subkey("LocalServer32")?.0.set_value("", &format!("\"{}\"", exe.display()))?;
    for (key, paste) in VERBS {
        let (k, _) = c.create_subkey(key)?;
        k.set_value("MUIVerb", &if !paste { "Robocopy to..." } else if key.contains("ackground") { "Robo-Paste here" } else { "Robo-Paste into this" })?;
        k.set_value("Icon", &ico.display().to_string())?;
        if paste {
            k.set_value("MultiSelectModel", &"Single")?;
            let arg = if key.contains("ackground") { "%V" } else { "%1" };
            k.create_subkey("command")?.0.set_value("", &format!("\"{}\" --paste \"{arg}\"", exe.display()))?;
        } else {
            k.set_value("MultiSelectModel", &"Player")?; // any number of files
            k.create_subkey("DropTarget")?.0.set_value("CLSID", &format!("{{{CLSID:?}}}"))?;
        }
    }
    make_shortcut(&exe, &ico).map_err(std::io::Error::other)?;
    let short = add_package(&dir);
    if short.is_ok() {
        // The package's entries show in the full menu too; avoid doubles.
        for (key, _) in VERBS.iter().filter(|v| !v.0.starts_with("Drive")) {
            let _ = c.delete_subkey_all(key);
        }
    }
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    short.map_err(|e| std::io::Error::other(format!("only the full menu (Show more options) is on. The short menu failed: {e}")))
}

pub fn uninstall() -> std::io::Result<()> {
    if package_installed() {
        powershell("Get-AppxPackage RoboPaste.Menu | Remove-AppxPackage")?;
        let _ = certutil(&format!("-delstore TrustedPeople {MENU_THUMB}"));
    }
    let c = classes()?;
    for key in VERBS.iter().map(|v| v.0.to_string()).chain([clsid_key()]) {
        match c.delete_subkey_all(&key) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    let _ = std::fs::remove_file(shortcut());
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    Ok(())
}

fn make_shortcut(exe: &Path, ico: &Path) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        l.SetPath(PCWSTR(wide(exe).as_ptr()))?;
        l.SetIconLocation(PCWSTR(wide(ico).as_ptr()), 0)?;
        l.cast::<IPersistFile>()?.Save(PCWSTR(wide(shortcut()).as_ptr()), true)
    }
}

// ---------------------------------------------------------------------------
// Continue after a restart
// ---------------------------------------------------------------------------

/// Only present while a copy is running, so nothing starts with Windows otherwise.
pub fn set_autostart(id: &str, on: bool) {
    let Ok((k, _)) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN) else { return };
    let name = format!("RoboPaste {id}");
    if on {
        if let Ok(exe) = std::env::current_exe() {
            let _ = k.set_value(name, &format!("\"{}\" --job {id}", exe.display()));
        }
    } else {
        let _ = k.delete_value(name);
    }
}

// ---------------------------------------------------------------------------
// Icon: two overlapping pages, the front one with a tick
// ---------------------------------------------------------------------------

pub const ICON: usize = 64;

pub fn icon_rgba() -> Vec<u8> {
    const S: usize = 4; // supersampling
    let inside = |x: f32, y: f32, l: f32, t: f32, r: f32, b: f32| {
        let rad = 6.0;
        let (dx, dy) = ((l + rad - x).max(x - r + rad).max(0.0), (t + rad - y).max(y - b + rad).max(0.0));
        dx * dx + dy * dy <= rad * rad
    };
    let near = |x: f32, y: f32, (ax, ay): (f32, f32), (bx, by): (f32, f32)| {
        let t = (((x - ax) * (bx - ax) + (y - ay) * (by - ay)) / ((bx - ax).powi(2) + (by - ay).powi(2))).clamp(0.0, 1.0);
        (x - ax - t * (bx - ax)).hypot(y - ay - t * (by - ay)) < 3.4
    };
    let mut out = Vec::with_capacity(ICON * ICON * 4);
    for py in 0..ICON {
        for px in 0..ICON {
            let mut sum = [0f32; 4];
            for s in 0..S * S {
                let x = px as f32 + (s % S) as f32 / S as f32;
                let y = py as f32 + (s / S) as f32 / S as f32;
                let c = if inside(x, y, 20.0, 16.0, 60.0, 62.0) {
                    if near(x, y, (30.0, 40.0), (37.0, 48.0)) || near(x, y, (37.0, 48.0), (51.0, 30.0)) { [255.0; 3] } else { [0.0, 120.0, 212.0] }
                } else if inside(x, y, 4.0, 2.0, 44.0, 48.0) {
                    [140.0, 190.0, 232.0]
                } else {
                    continue;
                };
                for k in 0..3 {
                    sum[k] += c[k];
                }
                sum[3] += 1.0;
            }
            let n = sum[3].max(1.0);
            out.extend([(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8, (sum[3] * 255.0 / (S * S) as f32) as u8]);
        }
    }
    out
}

fn icon_file() -> Vec<u8> {
    let n = ICON as u32;
    let mask = (n / 8 * n) as usize;
    let size = 40 + n * n * 4 + mask as u32;
    let mut f = vec![0, 0, 1, 0, 1, 0, n as u8, n as u8, 0, 0, 1, 0, 32, 0];
    f.extend(size.to_le_bytes());
    f.extend(22u32.to_le_bytes());
    for v in [40, n, n * 2, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
        f.extend(v.to_le_bytes());
    }
    for row in icon_rgba().chunks(ICON * 4).rev() {
        for p in row.chunks(4) {
            f.extend([p[2], p[1], p[0], p[3]]);
        }
    }
    f.resize(f.len() + mask, 0);
    f
}

/// Plays Explorer's part: needs the class registered by a running
/// `robopaste -Embedding`, not the registry.
#[test]
fn selection_handover() {
    let dir = std::env::temp_dir().join(format!("robopaste-sel-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let files: Vec<PathBuf> = (0..300).map(|i| dir.join(format!("å {i}.txt"))).collect();
    files.iter().for_each(|f| std::fs::write(f, "x").unwrap());
    let server = std::thread::spawn(receive_selection);
    std::thread::sleep(std::time::Duration::from_millis(500));
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).unwrap();
        let ids: Vec<_> = files.iter().map(|f| ILCreateFromPathW(PCWSTR(wide(f).as_ptr())) as *const _).collect();
        let arr = SHCreateShellItemArrayFromIDLists(&ids).unwrap();
        let data: IDataObject = arr.BindToHandler(None, &BHID_DataObject).unwrap();
        let t: IDropTarget = CoCreateInstance(&CLSID, None, CLSCTX_LOCAL_SERVER).unwrap();
        let mut e = DROPEFFECT_COPY;
        t.DragEnter(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut e).unwrap();
        t.Drop(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut e).unwrap();
    }
    let (mut got, paste) = server.join().unwrap().unwrap();
    assert!(!paste);
    let mut want = files;
    got.sort();
    want.sort();
    assert_eq!(got, want);
    let _ = std::fs::remove_dir_all(dir);
}
