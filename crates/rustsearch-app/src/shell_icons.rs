//! Windows Shell icon extraction with a bounded extension/type cache.
#[cfg(windows)]
mod platform {
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON};
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;

    static CACHE: OnceLock<Mutex<HashMap<String, i32>>> = OnceLock::new();

    /// Returns the Shell's system image-list index for a file extension or folder.
    /// The cache is bounded and stores stable image-list indices, not HICON handles.
    pub fn system_icon_index(extension: Option<&str>, directory: bool) -> Option<i32> {
        let key = if directory { String::from("<folder>") }
            else { extension.unwrap_or("").to_ascii_lowercase() };
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(guard) = cache.lock() {
            if let Some(index) = guard.get(&key) { return Some(*index); }
        }

        let sample = if directory { String::from("C:\\") }
            else if key.is_empty() { String::from("C:\\rustsearch-file") }
            else { format!("C:\\rustsearch-file.{}", key.trim_start_matches('.')) };
        let wide: Vec<u16> = OsStr::new(&sample).encode_wide().chain(Some(0)).collect();
        let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
        let result = unsafe {
            SHGetFileInfoW(wide.as_ptr(), 0, &mut info, std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_SMALLICON)
        };
        if result == 0 { return None; }
        let index = info.iIcon;
        if !info.hIcon.is_null() { unsafe { DestroyIcon(info.hIcon); } }
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 512 { guard.clear(); }
            guard.insert(key, index);
        }
        Some(index)
    }
}

#[cfg(windows)]
pub use platform::system_icon_index;

#[cfg(not(windows))]
pub fn system_icon_index(_extension: Option<&str>, _directory: bool) -> Option<i32> { None }
