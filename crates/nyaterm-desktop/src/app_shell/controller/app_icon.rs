//! Profile-local app branding. Disk and image preparation run off the UI thread.

use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{App, AppContext as _, Context, PathPromptOptions, RenderImage, Window};
use nyaterm_preview::icons::{TrayIconImage, decode_app_icon, normalize_app_icon};

use super::{DesktopController, DesktopControllerGlobal};
use crate::image_presentation::render_image_from_bgra;

/// Managed icon file in the active configuration directory.
const APP_ICON_FILE: &str = "app-icon.png";

#[derive(Default)]
pub(super) struct AppIconState {
    pub(super) image: Option<AppIcon>,
    busy: bool,
    draft: Option<PathBuf>,
    #[cfg(windows)]
    pub(super) windows: Option<super::windows_app_icon::WindowIcons>,
}

pub(super) struct AppIcon {
    render: Arc<RenderImage>,
    pub(super) tray: Arc<TrayIconImage>,
    #[cfg(windows)]
    pub(super) png: Arc<[u8]>,
}

/// Return the current full-color branding image, if one was loaded for this profile.
pub(crate) fn app_icon_image(cx: &App) -> Option<Arc<RenderImage>> {
    let controller = cx.try_global::<DesktopControllerGlobal>()?.0.read(cx);
    controller
        .app_icon
        .image
        .as_ref()
        .map(|icon| icon.render.clone())
}

/// Read the active icon controls without opening files or changing branding.
pub(crate) fn app_icon_controls(cx: &App) -> (Option<String>, bool, bool) {
    let Some(controller) = cx.try_global::<DesktopControllerGlobal>() else {
        return (None, false, true);
    };
    let state = &controller.0.read(cx).app_icon;
    let chosen = state
        .draft
        .as_ref()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned());
    (chosen, state.image.is_some(), state.busy)
}

/// Stage a local image path for Apply. Dismissed pickers preserve the current selection.
pub(crate) fn select_app_icon(cx: &mut App) {
    let Some(controller) = cx
        .try_global::<DesktopControllerGlobal>()
        .map(|global| global.0.clone())
    else {
        return;
    };
    controller.update(cx, |controller, cx| {
        if controller.app_icon.busy {
            return;
        }
        controller.app_icon.busy = true;
        cx.refresh_windows();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let selected = match picker.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let _ = this.update(cx, |controller, cx| {
                controller.app_icon.busy = false;
                if let Some(path) = selected {
                    controller.app_icon.draft = Some(path);
                }
                cx.refresh_windows();
            });
        })
        .detach();
    });
}

/// Apply the staged selection or reset branding. Only one disk update may run per profile.
pub(crate) fn change_app_icon(reset: bool, window: &mut Window, cx: &mut App) {
    let Some(controller) = cx
        .try_global::<DesktopControllerGlobal>()
        .map(|global| global.0.clone())
    else {
        return;
    };
    let origin = window.window_handle();
    controller.update(cx, |controller, cx| {
        let state = &mut controller.app_icon;
        if state.busy || (!reset && state.draft.is_none()) {
            return;
        }
        if reset && state.image.is_none() {
            state.draft = None;
            cx.refresh_windows();
            return;
        }
        let source = if reset { None } else { state.draft.clone() };
        state.busy = true;
        cx.refresh_windows();
        let path = controller.runtime.config_dir().join(APP_ICON_FILE);
        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move {
                let icon = save_app_icon(&path, source)?;
                #[cfg(windows)]
                if let Err(error) = super::windows_app_icon::sync_desktop_icon(
                    &path, icon.as_ref().map(|icon| icon.png.as_ref())
                ) {
                    tracing::warn!(reset, error = %error, "could not update the desktop shortcut icon");
                }
                Ok::<_, anyhow::Error>(icon)
            }).await;
            let _ = this.update(cx, |controller, cx| {
                controller.app_icon.busy = false;
                match result {
                    Ok(icon) => {
                        controller.app_icon.draft = None;
                        controller.apply_app_icon(icon, cx);
                    }
                    Err(error) => {
                        tracing::warn!(reset, error = %error, "could not save app icon");
                        cx.refresh_windows();
                        let _ = origin.update(cx, |_, window, cx| {
                            use nyaterm_ui::notification::NyaNotificationWindowExt as _;
                            window.notify_operation(
                                "app-icon",
                                nyaterm_ui::notification::NyaNotificationKind::Error,
                                rust_i18n::t!("settings.appIconFailed").to_string(),
                                cx,
                            );
                        });
                    }
                }
            });
        }).detach();
    });
}

impl DesktopController {
    /// Read the profile's managed PNG at startup. Missing files select the bundled icon.
    pub(super) fn load_app_icon(&mut self, cx: &mut Context<Self>) {
        self.app_icon.busy = true;
        let path = self.runtime.config_dir().join(APP_ICON_FILE);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    match read_icon_bytes(&path) {
                        Ok(bytes) => AppIcon::from_png(bytes).map(Some),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                        Err(error) => Err(error.into()),
                    }
                })
                .await;
            let _ = this.update(cx, |controller, cx| {
                controller.app_icon.busy = false;
                match result {
                    Ok(Some(icon)) => controller.apply_app_icon(Some(icon), cx),
                    Ok(None) => {}
                    Err(error) => tracing::warn!(error = %error, "could not load app icon"),
                }
            });
        })
        .detach();
    }

    /// Publish the prepared image to every workspace and update the native icon consumers.
    fn apply_app_icon(&mut self, icon: Option<AppIcon>, cx: &mut Context<Self>) {
        self.app_icon.image = icon;
        self.update_tray_branding();
        #[cfg(windows)]
        self.update_windows_branding(cx);
        cx.refresh_windows();
    }
}

impl AppIcon {
    /// Prepare the UI and tray pixel formats before publishing the icon.
    fn from_png(png: Vec<u8>) -> anyhow::Result<Self> {
        let mut image = decode_app_icon(&png)?;
        // The tray API expects a small RGBA buffer from the same image.
        const TRAY_SIDE: u32 = 32;
        let tray = image::imageops::resize(
            &image,
            TRAY_SIDE,
            TRAY_SIDE,
            image::imageops::FilterType::Lanczos3,
        );
        for pixel in image.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        let render = render_image_from_bgra(image.width(), image.height(), image.as_raw())
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            render,
            tray: Arc::new(TrayIconImage {
                pixels: tray.into_raw(),
                width: TRAY_SIDE,
                height: TRAY_SIDE,
            }),
            #[cfg(windows)]
            png: png.into(),
        })
    }
}

/// Read a bounded file without allocating based on untrusted file metadata.
fn read_icon_bytes(path: &Path) -> io::Result<Vec<u8>> {
    // Bounds the compressed input and accommodates ordinary screenshots.
    const MAX_INPUT_BYTES: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "app icon file exceeds 16 MiB",
        ));
    }
    Ok(bytes)
}

/// Validate and persist a new image atomically, or remove the profile override on reset.
fn save_app_icon(path: &Path, source: Option<PathBuf>) -> anyhow::Result<Option<AppIcon>> {
    let Some(source) = source else {
        match fs::remove_file(path) {
            Ok(()) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    };
    let png = normalize_app_icon(&read_icon_bytes(&source)?)?;
    let icon = AppIcon::from_png(png.clone())?;
    let parent = path
        .parent()
        .expect("profile icon has a configuration directory");
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&png)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    Ok(Some(icon))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{AppIcon, read_icon_bytes, save_app_icon};

    /// Import persists independently of the source and keeps the last valid icon after an error.
    #[test]
    fn app_icon_survives_source_removal_and_failed_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.png");
        let managed = directory.path().join("profile").join("app-icon.png");
        let image = image::RgbaImage::from_pixel(400, 200, image::Rgba([3, 45, 67, 89]));
        image.save(&source).unwrap();
        assert!(
            save_app_icon(&managed, Some(source.clone()))
                .unwrap()
                .is_some()
        );
        fs::remove_file(&source).unwrap();
        let persisted = read_icon_bytes(&managed).unwrap();
        let restored = AppIcon::from_png(persisted.clone()).unwrap();
        assert_eq!(restored.tray.width, 32);
        fs::write(&source, b"invalid").unwrap();
        assert!(save_app_icon(&managed, Some(source)).is_err());
        assert_eq!(read_icon_bytes(&managed).unwrap(), persisted);
        assert!(save_app_icon(&managed, None).unwrap().is_none());
        assert_eq!(
            read_icon_bytes(&managed).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }
}
