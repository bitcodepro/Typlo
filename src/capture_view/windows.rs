pub(super) use crate::windows::{clipio::Clip as OriginalClip, history::History};
use crate::{
    capture::{self, Point},
    config::CaptureShape,
    windows::{capture_selector, clipio, desktop},
};
use image::RgbaImage;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    io,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Dwm::DwmFlush,
    System::Threading::{AttachThreadInput, GetCurrentThreadId},
    UI::{
        Controls::Dialogs::{
            CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR,
            OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
        },
        WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId, MB_ICONINFORMATION, MessageBoxW,
            SW_HIDE, SW_SHOW, SetForegroundWindow, ShowWindow,
        },
    },
};

pub(super) type Window = HWND;
pub(super) const NO_WINDOW: Window = std::ptr::null_mut();
pub(super) const CAPTURE_SHAPES: &[CaptureShape] = &[CaptureShape::Rectangle, CaptureShape::Free];

pub fn run_capture(profile: PathBuf, destination: &str, shape: CaptureShape) -> super::AppResult {
    let to_file = match destination {
        "file" => true,
        "clipboard" => false,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unknown screenshot destination",
            )
            .into());
        }
    };
    let Some(image) = select_capture(shape)? else {
        return Ok(());
    };
    capture::remember(&image, &profile)?;
    if to_file {
        if let Some(path) = save_path(NO_WINDOW)? {
            capture::write_jpeg(&image, &path)?;
        }
    } else {
        // Copying only fills the clipboard. The editor has its own shortcut.
        clipio::publish_screenshot(&image, NO_WINDOW)?;
    }
    Ok(())
}

fn select_capture(shape: CaptureShape) -> io::Result<Option<RgbaImage>> {
    let Some(selection) = capture_selector::select(shape)? else {
        return Ok(None);
    };
    // Wait for the compositor to remove the outline before reading the screen.
    unsafe { DwmFlush() };
    let desktop = desktop::capture(selection.bounds())?;
    Ok(Some(if selection.shape == CaptureShape::Free {
        let points: Vec<_> = selection
            .points
            .iter()
            .map(|point| Point {
                x: point.x.saturating_sub(desktop.x) as f32,
                y: point.y.saturating_sub(desktop.y) as f32,
            })
            .collect();
        capture::crop(&desktop.image, &points, true)?
    } else {
        desktop.image
    }))
}

pub(super) fn notify(message: &str) {
    let message: Vec<_> = message.encode_utf16().chain([0]).collect();
    let title: Vec<_> = "Typlo".encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_ICONINFORMATION,
        );
    }
}

pub(super) fn mark_window(creation: &eframe::CreationContext<'_>, screenshot: bool) {
    if screenshot {
        crate::windows::mark_screenshot_editor(window(creation) as usize);
    } else {
        crate::windows::mark_clipboard_images(window(creation) as usize);
    }
}

pub(super) fn caption(clip: &OriginalClip) -> String {
    clip.editable_text()
}

pub(super) fn publish_original(
    window: Window,
    clip: &OriginalClip,
    _: &RgbaImage,
) -> io::Result<()> {
    clipio::publish(window, clip, false).map(|_| ())
}

pub(super) fn publish_image(window: Window, image: &RgbaImage) -> io::Result<()> {
    clipio::publish_screenshot(image, window)
}

pub(super) fn retake(
    window: Window,
    profile: &Path,
    for_save: bool,
    shape: CaptureShape,
) -> io::Result<()> {
    let executable = std::env::current_exe()?;
    unsafe {
        ShowWindow(window, SW_HIDE);
    }
    let result = std::process::Command::new(executable)
        .arg("--capture")
        .arg(profile)
        .arg(if for_save { "file" } else { "clipboard" })
        .arg(shape.arg())
        .spawn();
    if result.is_err() {
        unsafe {
            ShowWindow(window, SW_SHOW);
        }
    }
    result.map(|_| ())
}

pub(super) fn load_history_image(
    store: &History,
    id: i64,
) -> io::Result<(RgbaImage, OriginalClip)> {
    let clip = store.load(id)?.ok_or(io::ErrorKind::NotFound)?;
    Ok((clip.image()?.into_rgba8(), clip))
}

pub(super) fn focus_gallery(viewer: Window, origin: usize) {
    let origin = origin as HWND;
    unsafe {
        if GetForegroundWindow() != origin || SetForegroundWindow(viewer) != 0 {
            return;
        }
        let thread = GetCurrentThreadId();
        let origin_thread = GetWindowThreadProcessId(origin, std::ptr::null_mut());
        if origin_thread == 0 || AttachThreadInput(thread, origin_thread, 1) == 0 {
            return;
        }
        // Avoid taking focus if the user switched apps while the viewer was opening.
        if GetForegroundWindow() == origin {
            SetForegroundWindow(viewer);
        }
        AttachThreadInput(thread, origin_thread, 0);
    }
}

pub(super) fn window(frame: &impl HasWindowHandle) -> Window {
    match frame.window_handle().ok().map(|handle| handle.as_raw()) {
        Some(RawWindowHandle::Win32(handle)) => handle.hwnd.get() as HWND,
        _ => std::ptr::null_mut(),
    }
}

pub(super) fn save_path(owner: Window) -> io::Result<Option<PathBuf>> {
    let filter: Vec<_> = "JPEG\0*.jpg;*.jpeg\0\0".encode_utf16().collect();
    let extension: Vec<_> = "jpg\0".encode_utf16().collect();
    let mut path = vec![0u16; 32768];
    for (slot, unit) in path.iter_mut().zip("Typlo.jpg".encode_utf16()) {
        *slot = unit;
    }
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: path.as_mut_ptr(),
        nMaxFile: path.len() as u32,
        lpstrDefExt: extension.as_ptr(),
        Flags: OFN_EXPLORER | OFN_NOCHANGEDIR | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 {
        let error = unsafe { CommDlgExtendedError() };
        return if error == 0 {
            Ok(None)
        } else {
            Err(io::Error::other(format!("Save dialog failed ({error:#x})")))
        };
    }
    let end = path
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(path.len());
    Ok(Some(std::ffi::OsString::from_wide(&path[..end]).into()))
}
