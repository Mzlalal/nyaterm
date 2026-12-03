//! Windows native icons follow the profile branding while the process is running.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::Write as _;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::ptr;

use gpui::{Context, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_PublicDesktop, IShellLinkW, KF_FLAG_DEFAULT, SHCNE_UPDATEITEM,
    SHCNF_PATHW, SHChangeNotify, SHGetKnownFolderPath, ShellLink,
};
use windows::core::{GUID, Interface as _, PCWSTR};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, GetSystemMetrics, HICON, ICON_BIG, ICON_SMALL,
    SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SendMessageW, WM_SETICON,
};

use super::DesktopController;

pub(super) struct WindowIcons {
    large: HICON,
    small: HICON,
}

impl WindowIcons {
    /// Create handles at the native taskbar and title bar sizes.
    fn new(png: &[u8]) -> io::Result<Self> {
        let mut icons = Self {
            large: ptr::null_mut(),
            small: ptr::null_mut(),
        };
        icons.large = create_icon(png, SM_CXICON, SM_CYICON)?;
        icons.small = create_icon(png, SM_CXSMICON, SM_CYSMICON)?;
        Ok(icons)
    }

    /// Borrow both handles for the lifetime of the window override.
    pub(super) fn apply(&self, window: &mut Window) {
        apply_window_icons(window, Some(self));
    }
}

impl Drop for WindowIcons {
    /// Release handles after the controller has replaced them on all open windows.
    fn drop(&mut self) {
        for icon in [self.large, self.small] {
            if !icon.is_null() {
                unsafe { DestroyIcon(icon) };
            }
        }
    }
}

impl DesktopController {
    /// Switch native windows before releasing the previous icons.
    pub(super) fn update_windows_branding(&mut self, cx: &mut Context<Self>) {
        // Set both native sizes explicitly so Windows can refresh the taskbar icon.
        const DEFAULT_WINDOW_ICON: &[u8] = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../nyaterm-app/resources/icons/256x256.png"
        ));

        let png = self
            .app_icon
            .image
            .as_ref()
            .map_or(DEFAULT_WINDOW_ICON, |icon| icon.png.as_ref());
        let icons = match WindowIcons::new(png) {
            Ok(icons) => Some(icons),
            Err(error) => {
                tracing::warn!(
                    %error,
                    custom = self.app_icon.image.is_some(),
                    "could not prepare the application window icon"
                );
                None
            }
        };
        if icons.is_some() || self.app_icon.windows.is_some() {
            for entry in self.windows.values() {
                let _ = entry.handle.update(cx, |_, window, _| {
                    apply_window_icons(window, icons.as_ref())
                });
            }
        }
        self.app_icon.windows = icons;
    }
}

/// Decode a PNG icon resource with the size selected by the system.
fn create_icon(png: &[u8], width_metric: i32, height_metric: i32) -> io::Result<HICON> {
    // Win32 identifies PNG-backed icon resources through the Windows 3.x icon version value.
    const ICON_RESOURCE_VERSION: u32 = 0x0003_0000;
    // SAFETY: the PNG buffer stays valid during decoding. The returned handle is owned by the caller.
    let icon = unsafe {
        CreateIconFromResourceEx(
            png.as_ptr(),
            png.len() as u32,
            1,
            ICON_RESOURCE_VERSION,
            GetSystemMetrics(width_metric),
            GetSystemMetrics(height_metric),
            0,
        )
    };
    if icon.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(icon)
    }
}

/// Assign both window overrides or clear them to reveal GPUI's class icon.
fn apply_window_icons(window: &mut Window, icons: Option<&WindowIcons>) {
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let (large, small) = icons.map_or((ptr::null_mut(), ptr::null_mut()), |icons| {
        (icons.large, icons.small)
    });
    // SAFETY: GPUI owns a live HWND on this thread. The controller retains both HICONs.
    unsafe {
        let hwnd = handle.hwnd.get() as _;
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, large as isize);
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as isize);
    }
}

/// Update existing installed desktop links for the running executable.
/// Run from a worker so resolution and persistence never block GPUI.
pub(super) fn sync_desktop_icon(png_path: &Path, png: Option<&[u8]>) -> anyhow::Result<()> {
    let executable = std::env::current_exe()?;
    let icon_path = png_path.with_extension("ico");
    let packaged_icon = executable.with_file_name("icon.ico");
    if let Some(png) = png {
        // An ICO directory with one PNG entry represents the same 256px image.
        const HEADER: &[u8] = &[0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 1, 0, 32, 0];
        const PNG_OFFSET: u32 = 22;
        let parent = icon_path
            .parent()
            .expect("app icon has a profile directory");
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(HEADER)?;
        temporary.write_all(&(png.len() as u32).to_le_bytes())?;
        temporary.write_all(&PNG_OFFSET.to_le_bytes())?;
        temporary.write_all(png)?;
        temporary.persist(&icon_path)?;
    }

    let default = if packaged_icon.is_file() {
        &packaged_icon
    } else {
        &executable
    };
    let display_name = nyaterm_core::app_identity::AppFlavor::current().display_name();
    let _com = ShortcutCom::enter()?;
    let mut failure = None;
    for folder in [&FOLDERID_Desktop, &FOLDERID_PublicDesktop] {
        let result = (|| {
            let path = desktop_folder(folder)?.join(format!("{display_name}.lnk"));
            if path.try_exists()? {
                update_shortcut(&path, &executable, &icon_path, png.is_some(), default)?;
            }
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(error) = result {
            failure = Some(error);
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    if png.is_none()
        && let Err(error) = fs::remove_file(icon_path)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error.into());
    }
    Ok(())
}

struct ShortcutCom;

impl ShortcutCom {
    /// Balance each successful COM initialization on the current worker.
    fn enter() -> windows::core::Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for ShortcutCom {
    /// Release this worker's COM apartment reference.
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Look up the shell desktop path, including a redirected Windows desktop.
fn desktop_folder(id: &GUID) -> windows::core::Result<PathBuf> {
    unsafe {
        let value = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
        let path = PathBuf::from(OsString::from_wide(value.as_wide()));
        CoTaskMemFree(Some(value.0.cast()));
        Ok(path)
    }
}

/// Change only the icon field of a matching link. Reset overrides owned by this profile.
fn update_shortcut(
    path: &Path,
    executable: &Path,
    custom_icon: &Path,
    custom: bool,
    default: &Path,
) -> anyhow::Result<()> {
    // Windows extended paths fit within a 32K UTF-16 buffer.
    const PATH_CAPACITY: usize = 32_768;
    let mut buffer = vec![0; PATH_CAPACITY];
    let link_path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let file: IPersistFile = link.cast()?;
        file.Load(PCWSTR(link_path.as_ptr()), STGM_READ)?;
        link.GetPath(&mut buffer, ptr::null_mut(), 0)?;
        if !read_wide_path(&buffer).eq_ignore_ascii_case(&executable.to_string_lossy()) {
            return Ok(());
        }
        if !custom {
            buffer.fill(0);
            let mut index = 0;
            link.GetIconLocation(&mut buffer, &mut index)?;
            if !read_wide_path(&buffer).eq_ignore_ascii_case(&custom_icon.to_string_lossy()) {
                return Ok(());
            }
        }
        let icon = if custom { custom_icon } else { default };
        let value: Vec<_> = icon.as_os_str().encode_wide().chain([0]).collect();
        link.SetIconLocation(PCWSTR(value.as_ptr()), 0)?;
        file.Save(PCWSTR(link_path.as_ptr()), true)?;
        SHChangeNotify(
            SHCNE_UPDATEITEM,
            SHCNF_PATHW,
            Some(link_path.as_ptr().cast()),
            None,
        );
    }
    Ok(())
}

/// Read a null-terminated shell path from an initialized buffer.
fn read_wide_path(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

#[cfg(test)]
mod tests {
    use super::{ShortcutCom, read_wide_path, update_shortcut};
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface as _, PCWSTR};

    /// Verify that reset replaces a profile icon on a native Windows shortcut.
    #[test]
    fn reset_restores_the_bundled_shortcut_icon() -> anyhow::Result<()> {
        let _com = ShortcutCom::enter()?;
        let directory = tempfile::tempdir()?;
        let shortcut = directory.path().join("app.lnk");
        let executable = std::env::current_exe()?;
        let custom = directory.path().join("app-icon.ico");
        let bundled = directory.path().join("icon.ico");
        let wide = |path: &Path| {
            path.as_os_str()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>()
        };
        let link: IShellLinkW =
            unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)? };
        let persist: IPersistFile = link.cast()?;
        // The test link points to the running test executable and stays under a temporary folder.
        unsafe {
            link.SetPath(PCWSTR(wide(&executable).as_ptr()))?;
            link.SetIconLocation(PCWSTR(wide(&custom).as_ptr()), 0)?;
            persist.Save(PCWSTR(wide(&shortcut).as_ptr()), true)?;
        }

        update_shortcut(&shortcut, &executable, &custom, false, &bundled)?;

        let mut location = [0; 1024];
        let mut index = -1;
        unsafe {
            persist.Load(PCWSTR(wide(&shortcut).as_ptr()), STGM_READ)?;
            link.GetIconLocation(&mut location, &mut index)?;
        }
        assert_eq!(Path::new(&read_wide_path(&location)), bundled);
        assert_eq!(index, 0);
        Ok(())
    }
}
