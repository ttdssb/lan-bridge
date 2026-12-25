use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::SystemInformation::{
    ComputerNameDnsHostname, GetComputerNameExW, GetSystemWindowsDirectoryW,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, ILCreateFromPathW, ILFree, IShellItem,
    SHCreateItemFromParsingName, SHOpenFolderAndSelectItems, FOS_ALLOWMULTISELECT,
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
    SIGDN_FILESYSPATH,
};

struct ComStaGuard {
    should_uninit: bool,
}

impl ComStaGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Self {
            should_uninit: hr == S_OK || hr == S_FALSE,
        }
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// RAII guard for COM task-allocated `PWSTR` pointers (guarantees `CoTaskMemFree` on drop).
struct CoTaskMemPwstr(PWSTR);

impl CoTaskMemPwstr {
    fn to_path_buf(&self) -> Option<PathBuf> {
        if self.0.is_null() {
            return None;
        }
        unsafe {
            let mut len = 0usize;
            while *self.0 .0.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(self.0 .0, len);
            Some(PathBuf::from(OsString::from_wide(slice)))
        }
    }
}

impl Drop for CoTaskMemPwstr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 .0 as *const core::ffi::c_void)) };
        }
    }
}

/// RAII guard for Shell `ITEMIDLIST` pointers allocated by `ILCreateFromPathW`.
struct PidlGuard(*mut ITEMIDLIST);

impl PidlGuard {
    fn from_path(path: &Path) -> Option<Self> {
        let wide = path_to_wide_null(path);
        let ptr = unsafe { ILCreateFromPathW(PCWSTR(wide.as_ptr())) };
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }

    fn as_const_ptr(&self) -> *const ITEMIDLIST {
        self.0 as *const ITEMIDLIST
    }
}

impl Drop for PidlGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ILFree(Some(self.0 as *const ITEMIDLIST)) };
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn path_to_wide_null(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Convert a path to an absolute clean Win32 path without `\\?\` extended-length prefix
/// (so Shell APIs like `ILCreateFromPathW` and `explorer.exe` accept it reliably).
fn normalize_shell_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let s = abs.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        abs
    }
}

/// Resolve the trusted absolute path to `%SystemRoot%\explorer.exe` via Win32
/// `GetSystemWindowsDirectoryW`, preventing CWD/app-dir binary hijack.
fn system_explorer_path() -> io::Result<PathBuf> {
    let mut buf = vec![0u16; 260];
    let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut buf)) } as usize;
    let win_dir = if len > 0 && len < buf.len() {
        PathBuf::from(OsString::from_wide(&buf[..len]))
    } else if len >= buf.len() {
        let mut bigger = vec![0u16; len + 1];
        let len2 = unsafe { GetSystemWindowsDirectoryW(Some(&mut bigger)) } as usize;
        if len2 > 0 && len2 < bigger.len() {
            PathBuf::from(OsString::from_wide(&bigger[..len2]))
        } else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "无法定位 Windows 系统目录",
            ));
        }
    } else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "无法定位 Windows 系统目录",
        ));
    };

    let explorer = win_dir.join("explorer.exe");
    if explorer.is_file() {
        Ok(explorer)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "未找到系统 explorer.exe",
        ))
    }
}

unsafe fn shell_item_to_path(item: &IShellItem) -> Option<PathBuf> {
    let pwstr = CoTaskMemPwstr(item.GetDisplayName(SIGDN_FILESYSPATH).ok()?);
    pwstr.to_path_buf()
}

/// Open a native Windows multi-file picker dialog (`IFileOpenDialog` with `FOS_ALLOWMULTISELECT`).
/// Safe to run on a dedicated worker thread so the UI never stalls.
pub fn pick_files(title: &str) -> Vec<PathBuf> {
    let _com = ComStaGuard::init();
    unsafe {
        let dialog: IFileOpenDialog =
            match CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) {
                Ok(d) => d,
                Err(_) => return Vec::new(),
            };

        if let Ok(opts) = dialog.GetOptions() {
            let _ = dialog.SetOptions(
                opts | FOS_ALLOWMULTISELECT
                    | FOS_FILEMUSTEXIST
                    | FOS_PATHMUSTEXIST
                    | FOS_FORCEFILESYSTEM,
            );
        }

        let wide_title = to_wide_null(title);
        let _ = dialog.SetTitle(PCWSTR(wide_title.as_ptr()));

        if let Err(err) = dialog.Show(HWND::default()) {
            if err.code() == ERROR_CANCELLED.to_hresult() {
                return Vec::new();
            }
            return Vec::new();
        }

        let results = match dialog.GetResults() {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

        let count = results.GetCount().unwrap_or(0);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            if let Ok(item) = results.GetItemAt(i) {
                if let Some(p) = shell_item_to_path(&item) {
                    out.push(p);
                }
            }
        }
        out
    }
}

/// Open a native Windows folder picker dialog (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
pub fn pick_folder(title: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    let _com = ComStaGuard::init();
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;

        if let Ok(opts) = dialog.GetOptions() {
            let _ = dialog.SetOptions(
                opts | FOS_PICKFOLDERS | FOS_PATHMUSTEXIST | FOS_FORCEFILESYSTEM,
            );
        }

        let wide_title = to_wide_null(title);
        let _ = dialog.SetTitle(PCWSTR(wide_title.as_ptr()));

        if let Some(dir) = initial_dir.filter(|p| p.is_dir()) {
            let wide_dir = path_to_wide_null(dir);
            if let Ok(folder_item) =
                SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide_dir.as_ptr()), None)
            {
                let _ = dialog.SetFolder(&folder_item);
            }
        }

        if let Err(err) = dialog.Show(HWND::default()) {
            if err.code() == ERROR_CANCELLED.to_hresult() {
                return None;
            }
            return None;
        }

        let item = dialog.GetResult().ok()?;
        shell_item_to_path(&item)
    }
}

fn open_verified_dir_in_explorer(dir: &Path) -> io::Result<()> {
    let clean_dir = normalize_shell_path(dir);
    if !clean_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "目标目录不存在",
        ));
    }
    let explorer = system_explorer_path()?;
    Command::new(explorer).arg(&clean_dir).spawn()?;
    Ok(())
}

/// Safely reveal a file in Windows Explorer (via native `SHOpenFolderAndSelectItems`, never
/// executing the file and immune to command-line comma/quoting or PATH hijack) or open an
/// existing directory via `%SystemRoot%\explorer.exe`.
///
/// Never creates directories on non-existent paths.
pub fn open_in_explorer(path: &Path) -> io::Result<()> {
    let clean = normalize_shell_path(path);

    if clean.is_file() {
        let _com = ComStaGuard::init();
        if let Some(pidl) = PidlGuard::from_path(&clean) {
            let hr = unsafe { SHOpenFolderAndSelectItems(pidl.as_const_ptr(), None, 0) };
            if hr.is_ok() {
                return Ok(());
            }
        }
        // Safe fallback if Shell item selection fails: open parent directory (never execute file).
        if let Some(parent) = clean.parent() {
            if parent.is_dir() {
                return open_verified_dir_in_explorer(parent);
            }
        }
        return Err(io::Error::new(
            io::ErrorKind::Other,
            "无法在资源管理器中定位该文件",
        ));
    }

    if clean.is_dir() {
        return open_verified_dir_in_explorer(&clean);
    }

    if let Some(parent) = clean.parent() {
        if parent.is_dir() {
            return open_verified_dir_in_explorer(parent);
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "目标路径不存在",
    ))
}

/// Return the Windows local hostname using Win32 `GetComputerNameExW`.
pub fn local_hostname() -> String {
    unsafe {
        let mut size: u32 = 0;
        let _ = GetComputerNameExW(ComputerNameDnsHostname, PWSTR::null(), &mut size);
        if size > 1 {
            let mut buf = vec![0u16; size as usize];
            if GetComputerNameExW(
                ComputerNameDnsHostname,
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
            .is_ok()
            {
                let name = String::from_utf16_lossy(&buf[..size as usize]);
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }

    std::env::var("COMPUTERNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Windows-PC".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_local_hostname_non_empty() {
        let host = local_hostname();
        assert!(!host.trim().is_empty());
    }

    #[test]
    fn test_system_explorer_path_is_absolute_system_binary() {
        let exe = system_explorer_path().expect("resolve system explorer.exe");
        assert!(exe.is_absolute());
        assert!(exe.is_file());
        assert_eq!(
            exe.file_name().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()),
            Some("explorer.exe".to_string())
        );
    }

    #[test]
    fn test_open_in_explorer_missing_path_does_not_create_dir() {
        let missing = std::env::temp_dir()
            .join(format!("lanbridge_nonexistent_parent_{}", std::process::id()))
            .join("deleted_file.exe");
        let res = open_in_explorer(&missing);
        assert!(res.is_err());
        assert!(!missing.exists());
        assert!(!missing.parent().unwrap().exists());
    }
}
