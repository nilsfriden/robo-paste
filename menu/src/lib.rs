//! Robo-Paste's entries in Windows 11's short right-click menu.
//! Windows loads this in a helper process (dllhost), not in Explorer. It only
//! hands the selection to RoboPaste.exe through Robo-Paste's COM class.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use windows::core::{implement, w, Interface, IUnknown, Ref, Result, BOOL, GUID, HRESULT, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::*;

const APP: GUID = GUID::from_u128(0x7b1c3f52_64de_4c0b_9a3e_2f8d51c6e0a7);
/// Tells Robo-Paste the item is a destination, not something to copy.
const PASTE: MODIFIERKEYS_FLAGS = MODIFIERKEYS_FLAGS(0x4000_0000);

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    CopyTo,
    PasteInto,
    PasteHere,
}

const CLASSES: [(GUID, Kind); 3] = [
    (GUID::from_u128(0x7b1c3f52_64de_4c0b_9a3e_2f8d51c6e0b1), Kind::CopyTo),
    (GUID::from_u128(0x7b1c3f52_64de_4c0b_9a3e_2f8d51c6e0b2), Kind::PasteInto),
    (GUID::from_u128(0x7b1c3f52_64de_4c0b_9a3e_2f8d51c6e0b3), Kind::PasteHere),
];

static ALIVE: AtomicU32 = AtomicU32::new(0);

struct Count;
impl Count {
    fn new() -> Count {
        ALIVE.fetch_add(1, SeqCst);
        Count
    }
}
impl Drop for Count {
    fn drop(&mut self) {
        ALIVE.fetch_sub(1, SeqCst);
    }
}

#[implement(IExplorerCommand, IObjectWithSite, Agile = false)]
struct Command {
    kind: Kind,
    site: RefCell<Option<IUnknown>>,
    _count: Count,
}

fn text(s: PCWSTR) -> Result<PWSTR> {
    unsafe { SHStrDupW(s) }
}

/// Robo-Paste.ico sits next to this DLL.
fn icon() -> Result<PWSTR> {
    unsafe {
        let mut m = HMODULE::default();
        GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, PCWSTR(icon as *const () as *const u16), &mut m)?;
        let mut b = [0u16; 1024];
        let n = GetModuleFileNameW(Some(m), &mut b) as usize;
        let p = String::from_utf16_lossy(&b[..n]);
        let dir = p.rsplit_once('\\').map_or("", |x| x.0);
        text(PCWSTR(HSTRING::from(format!("{dir}\\Robo-Paste.ico")).as_ptr()))
    }
}

impl Command_Impl {
    /// The folder whose background was clicked.
    fn folder(&self) -> Result<IShellItemArray> {
        unsafe {
            let sp: IServiceProvider = self.site.borrow().as_ref().ok_or(E_FAIL)?.cast()?;
            let view: IFolderView = sp.QueryService(&IFolderView::IID)?;
            let item: IShellItem = view.GetFolder()?;
            SHCreateShellItemArrayFromShellItem(&item)
        }
    }
}

impl IExplorerCommand_Impl for Command_Impl {
    fn GetTitle(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        text(match self.kind {
            Kind::CopyTo => w!("Robocopy to..."),
            Kind::PasteInto => w!("Robo-Paste into this"),
            Kind::PasteHere => w!("Robo-Paste here"),
        })
    }
    fn GetIcon(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        icon()
    }
    fn GetToolTip(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(CLASSES.iter().find(|c| c.1 == self.kind).unwrap().0)
    }
    fn GetState(&self, _: Ref<IShellItemArray>, _: BOOL) -> Result<u32> {
        let files = unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32) }.is_ok();
        Ok(match self.kind {
            // Hidden, so folders get one direct entry instead of a submenu.
            Kind::PasteInto if !files => ECS_HIDDEN.0,
            Kind::PasteHere if !files => ECS_DISABLED.0,
            _ => ECS_ENABLED.0,
        } as u32)
    }
    fn Invoke(&self, items: Ref<IShellItemArray>, _: Ref<IBindCtx>) -> Result<()> {
        unsafe {
            let given = items.as_ref().filter(|a| a.GetCount().unwrap_or(0) > 0).cloned();
            let items = match given {
                Some(a) => a,
                None => self.folder()?,
            };
            let data: IDataObject = items.BindToHandler(None, &BHID_DataObject)?;
            // Started by Windows itself, so Robo-Paste runs as a normal program
            // outside this package.
            let app: IDropTarget = CoCreateInstance(&APP, None, CLSCTX_LOCAL_SERVER)?;
            let _ = CoAllowSetForegroundWindow(&app, None);
            let keys = if self.kind == Kind::CopyTo { MODIFIERKEYS_FLAGS(0) } else { PASTE };
            let mut effect = DROPEFFECT_COPY;
            app.Drop(&data, keys, POINTL::default(), &mut effect)
        }
    }
    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_DEFAULT.0 as u32)
    }
    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(E_NOTIMPL.into())
    }
}

impl IObjectWithSite_Impl for Command_Impl {
    fn SetSite(&self, site: Ref<IUnknown>) -> Result<()> {
        *self.site.borrow_mut() = site.cloned();
        Ok(())
    }
    fn GetSite(&self, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        match &*self.site.borrow() {
            Some(s) => unsafe { s.query(iid, out).ok() },
            None => {
                unsafe { *out = std::ptr::null_mut() };
                Err(E_FAIL.into())
            }
        }
    }
}

#[implement(IClassFactory)]
struct Factory(Kind, Count);

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Ref<IUnknown>, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let c: IExplorerCommand = Command { kind: self.0, site: RefCell::new(None), _count: Count::new() }.into();
        unsafe { c.query(iid, out).ok() }
    }
    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() { ALIVE.fetch_add(1, SeqCst) } else { ALIVE.fetch_sub(1, SeqCst) };
        Ok(())
    }
}

/// # Safety
/// Called by COM with valid pointers.
#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(class: *const GUID, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    *out = std::ptr::null_mut();
    match CLASSES.iter().find(|c| c.0 == *class) {
        Some((_, kind)) => {
            let f: IClassFactory = Factory(*kind, Count::new()).into();
            f.query(iid, out)
        }
        None => CLASS_E_CLASSNOTAVAILABLE,
    }
}

#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if ALIVE.load(SeqCst) == 0 { S_OK } else { S_FALSE }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn command(i: usize) -> IExplorerCommand {
        let mut p = std::ptr::null_mut();
        DllGetClassObject(&CLASSES[i].0, &IClassFactory::IID, &mut p).unwrap();
        IClassFactory::from_raw(p).CreateInstance(None).unwrap()
    }

    #[test]
    fn titles_icon_and_unload() {
        unsafe {
            for (i, want) in ["Robocopy to...", "Robo-Paste into this", "Robo-Paste here"].iter().enumerate() {
                let c = command(i);
                assert_eq!(c.GetTitle(None).unwrap().to_string().unwrap(), *want);
                assert!(c.GetIcon(None).unwrap().to_string().unwrap().ends_with("\\Robo-Paste.ico"));
                assert_eq!(DllCanUnloadNow(), S_FALSE);
            }
            assert_eq!(DllCanUnloadNow(), S_OK);
        }
    }

    /// Opens the installed Robo-Paste for real. Run by hand:
    /// `MENU_KIND=0 MENU_ITEM=C:\some\file cargo test -p robopaste-menu -- --ignored`
    #[test]
    #[ignore]
    fn invoke_installed_app() {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).unwrap();
            let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(std::env::var("MENU_ITEM").unwrap()), None).unwrap();
            let items = SHCreateShellItemArrayFromShellItem::<_, IShellItemArray>(&item).unwrap();
            command(std::env::var("MENU_KIND").unwrap().parse().unwrap()).Invoke(&items, None).unwrap();
        }
    }
}
