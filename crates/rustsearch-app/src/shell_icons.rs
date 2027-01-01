//! Native Shell type and per-file icons with bounded, expiring caches.
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

pub const ICON_SIZE: usize = 16;
pub const CACHE_LIMIT: usize = 256;
pub type Pixels = Arc<Vec<u8>>;

pub fn key(name: &str, directory: bool) -> String {
    if directory { return "<folder>".into(); }
    let extension = std::path::Path::new(name).extension().and_then(|v| v.to_str()).unwrap_or("");
    if extension.len() > 64 || extension.chars().any(|ch| matches!(ch, '\\' | '/' | ':' | '\0')) {
        String::new()
    } else {
        extension.to_lowercase()
    }
}

// Owned by the metadata worker; both positive and negative lookups are cached.
#[derive(Default)]
pub struct IconCache {
    entries: HashMap<String, (std::time::Instant, Option<Pixels>)>,
    order: VecDeque<String>,
}

impl IconCache {
    pub fn get(&mut self, key: &str) -> Option<Pixels> {
        if let Some((loaded, value)) = self.entries.get(key) {
            if loaded.elapsed() < std::time::Duration::from_secs(if value.is_some() { 60 } else { 5 }) {
            let value = value.clone();
            self.order.retain(|old| old != key);
            self.order.push_back(key.to_owned());
            return value;
            }
        }
        self.order.retain(|old| old != key);
        self.entries.remove(key);
        let value = platform::extract(key).map(Arc::new);
        if self.entries.len() >= CACHE_LIMIT {
            if let Some(old) = self.order.pop_front() { self.entries.remove(&old); }
        }
        self.entries.insert(key.to_owned(), (std::time::Instant::now(), value.clone()));
        self.order.push_back(key.to_owned());
        value
    }

    /// Cache an icon for one concrete filesystem object, not just its extension.
    pub fn get_path(&mut self, path: &str) -> Option<Pixels> {
        let cache_key = format!("path:{path}");
        if let Some((loaded, value)) = self.entries.get(&cache_key) {
            if loaded.elapsed() < std::time::Duration::from_secs(if value.is_some() { 60 } else { 5 }) {
            let value = value.clone();
            self.order.retain(|old| old != &cache_key);
            self.order.push_back(cache_key);
            return value;
            }
        }
        self.order.retain(|old| old != &cache_key);
        self.entries.remove(&cache_key);
        let value = platform::extract_path(path).map(Arc::new);
        if self.entries.len() >= CACHE_LIMIT {
            if let Some(old) = self.order.pop_front() { self.entries.remove(&old); }
        }
        self.entries.insert(cache_key.clone(), (std::time::Instant::now(), value.clone()));
        self.order.push_back(cache_key);
        value
    }
}

#[cfg(windows)]
mod platform {
    use super::ICON_SIZE;
    use std::{ffi::c_void, mem::{size_of, zeroed}, ptr::null_mut};
    use windows_sys::Win32::{
        Graphics::Gdi::{CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
            SelectObject, BITMAPINFO, BI_RGB, DIB_RGB_COLORS},
        UI::{Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_SYSICONINDEX, SHGFI_SMALLICON,
            SHGFI_USEFILEATTRIBUTES, ExtractIconExW}, WindowsAndMessaging::{DestroyIcon, DrawIconEx, DI_NORMAL, HICON}},
    };

    #[link(name = "comctl32")]
    extern "system" {
        fn ImageList_GetIcon(list: *mut c_void, index: i32, flags: u32) -> HICON;
    }

    pub fn extract(key: &str) -> Option<Vec<u8>> {
        let directory = key == "<folder>";
        let sample = if directory { "rustsearch-folder".to_owned() }
            else if key.is_empty() { "rustsearch-file".to_owned() }
            else { format!("rustsearch-file.{key}") };
        let wide: Vec<u16> = sample.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let mut info: SHFILEINFOW = zeroed();
            let list = SHGetFileInfoW(wide.as_ptr(), if directory { 0x10 } else { 0x80 },
                &mut info, size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES);
            if list == 0 { return None; }
            // System-owned list: never destroy it. GetIcon returns an owned copy.
            let icon = ImageList_GetIcon(list as *mut c_void, info.iIcon, 0);
            if icon.is_null() { return None; }
            let pixels = render(icon);
            DestroyIcon(icon);
            pixels
        }
    }

    pub fn extract_path(path: &str) -> Option<Vec<u8>> {
        use std::os::windows::ffi::OsStrExt;

        // Only extract embedded icons from PE executables and .ico files.
        // Calling SHGetFileInfoW with SHGFI_ICON on arbitrary paths can invoke
        // third-party Shell handlers; RustSearch may be elevated for NTFS access.
        let extension = std::path::Path::new(path).extension()?.to_str()?;
        if !extension.eq_ignore_ascii_case("exe") && !extension.eq_ignore_ascii_case("ico") {
            return None;
        }

        let wide: Vec<u16> = std::ffi::OsStr::new(path).encode_wide().chain(Some(0)).collect();
        unsafe {
            let mut large: HICON = null_mut();
            let mut small: HICON = null_mut();
            let count = ExtractIconExW(wide.as_ptr(), 0, &mut large, &mut small, 1);
            if count == 0 || (large.is_null() && small.is_null()) {
                if !large.is_null() { DestroyIcon(large); }
                if !small.is_null() { DestroyIcon(small); }
                return None;
            }

            // Prefer the small icon, but always release both returned handles.
            let selected = if !small.is_null() { small } else { large };
            let pixels = render(selected);
            if !small.is_null() { DestroyIcon(small); }
            if !large.is_null() { DestroyIcon(large); }
            pixels
        }
    }

    unsafe fn render(icon: HICON) -> Option<Vec<u8>> {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() { return None; }
        let mut info: BITMAPINFO = zeroed();
        info.bmiHeader.biSize = size_of::<windows_sys::Win32::Graphics::Gdi::BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = ICON_SIZE as i32;
        info.bmiHeader.biHeight = -(ICON_SIZE as i32);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            if !bitmap.is_null() { DeleteObject(bitmap); }
            DeleteDC(dc);
            return None;
        }
        let previous = SelectObject(dc, bitmap);
        if previous.is_null() || previous as isize == -1 {
            DeleteObject(bitmap); DeleteDC(dc); return None;
        }
        // Render over black and white to recover transparency for both alpha
        // icons and legacy AND-mask icons, without trusting unused BGRA bytes.
        let len = ICON_SIZE * ICON_SIZE * 4;
        let draw = |background: u8| -> Option<Vec<u8>> {
            std::ptr::write_bytes(bits.cast::<u8>(), background, len);
            if DrawIconEx(dc, 0, 0, icon, ICON_SIZE as i32, ICON_SIZE as i32,
                0, null_mut(), DI_NORMAL) == 0 { return None; }
            // GDI may batch writes to DIB memory.
            windows_sys::Win32::Graphics::Gdi::GdiFlush();
            Some(std::slice::from_raw_parts(bits.cast::<u8>(), len).to_vec())
        };
        let black = draw(0);
        let white = draw(255);
        SelectObject(dc, previous);
        DeleteObject(bitmap);
        DeleteDC(dc);
        let (black, white) = (black?, white?);
        let mut rgba = Vec::with_capacity(len);
        for (b, w) in black.chunks_exact(4).zip(white.chunks_exact(4)) {
            let transparency = (0..3).map(|i| w[i].saturating_sub(b[i]) as u16).sum::<u16>() / 3;
            let alpha = 255 - transparency;
            for i in [2, 1, 0] {
                rgba.push(if alpha == 0 { 0 } else { ((b[i] as u16 * 255 / alpha).min(255)) as u8 });
            }
            rgba.push(alpha as u8);
        }
        Some(rgba)
    }
}

#[cfg(not(windows))]
mod platform {
    pub fn extract(_: &str) -> Option<Vec<u8>> { None }
    pub fn extract_path(_: &str) -> Option<Vec<u8>> { None }
}
