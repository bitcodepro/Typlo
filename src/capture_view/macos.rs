use crate::{config::CaptureShape, unix_history_view};
use image::{ImageFormat, RgbaImage};
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAlert, NSApplication, NSApplicationActivationPolicy, NSModalResponseOK, NSPasteboard,
    NSPasteboardType, NSPasteboardTypePNG, NSPasteboardTypeTIFF, NSSavePanel,
};
use objc2_foundation::{NSArray, NSData, NSString, ns_string};
use std::{
    ffi::{CStr, OsStr},
    io::{self, Cursor},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Child, Command},
};

pub(super) use crate::unix_history::{Clip as OriginalClip, History};

pub(super) type Window = Option<MainThreadMarker>;
pub(super) const NO_WINDOW: Window = None;
pub(super) const CAPTURE_SHAPES: &[CaptureShape] = &[CaptureShape::Rectangle];

#[path = "macos_selector.rs"]
mod selector;

pub(super) fn select_capture(shape: CaptureShape) -> io::Result<Option<RgbaImage>> {
    if shape != CaptureShape::Rectangle {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Freehand capture requires Windows",
        ));
    }
    selector::select()
}

pub fn open_clipboard_images(profile: &Path, selected: Option<i64>) -> io::Result<Child> {
    let mut command = Command::new(crate::jobs::gui()?);
    command.arg("--clipboard-images").arg(profile);
    if let Some(id) = selected {
        command.arg("0").arg(id.to_string());
    }
    command.spawn()
}

pub(super) fn load_history_image(
    store: &History,
    id: i64,
) -> io::Result<(RgbaImage, OriginalClip)> {
    let clip = store.load(id)?.ok_or(io::ErrorKind::NotFound)?;
    let OriginalClip::Image(bytes) = &clip else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    Ok((unix_history_view::image(bytes)?, clip))
}

pub(super) fn caption(_: &OriginalClip) -> String {
    // The macOS history image records contain the image only.
    String::new()
}

pub(super) fn publish_original(
    window: Window,
    clip: &OriginalClip,
    image: &RgbaImage,
) -> io::Result<()> {
    if let OriginalClip::Image(bytes) = clip {
        match image::guess_format(bytes).map_err(io::Error::other)? {
            ImageFormat::Png => return publish(bytes, unsafe { NSPasteboardTypePNG }),
            ImageFormat::Tiff => return publish(bytes, unsafe { NSPasteboardTypeTIFF }),
            _ => {}
        }
    }
    publish_image(window, image)
}

pub(super) fn publish_image(_: Window, image: &RgbaImage) -> io::Result<()> {
    let mut png = Cursor::new(Vec::new());
    image
        .write_to(&mut png, ImageFormat::Png)
        .map_err(io::Error::other)?;
    publish(png.get_ref(), unsafe { NSPasteboardTypePNG })
}

fn publish(bytes: &[u8], kind: &NSPasteboardType) -> io::Result<()> {
    objc2::rc::autoreleasepool(|_| copy_to(&NSPasteboard::generalPasteboard(), bytes, kind))
}

fn copy_to(board: &NSPasteboard, bytes: &[u8], kind: &NSPasteboardType) -> io::Result<()> {
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::NSPasteboardItem;
    let item = NSPasteboardItem::new();
    let bytes = NSData::with_bytes(bytes);
    if !item.setData_forType(&bytes, kind) {
        return Err(io::Error::other("Could not prepare the clipboard image"));
    }
    let objects = NSArray::from_slice(&[ProtocolObject::from_ref(&*item)]);
    board.clearContents();
    if !board.writeObjects(&objects) {
        return Err(io::Error::other("Could not copy the image"));
    }
    Ok(())
}

pub(super) fn save_path(_: Window) -> io::Result<Option<PathBuf>> {
    let main =
        MainThreadMarker::new().ok_or_else(|| io::Error::other("Missing AppKit main thread"))?;
    let app = NSApplication::sharedApplication(main);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.activate();
    let panel = NSSavePanel::savePanel(main);
    panel.setNameFieldStringValue(ns_string!("Typlo.jpg"));
    // NSSavePanel performs extension handling and confirms replacement of existing files.
    #[allow(deprecated)]
    panel.setAllowedFileTypes(Some(&NSArray::from_slice(&[
        ns_string!("jpg"),
        ns_string!("jpeg"),
    ])));
    if panel.runModal() != NSModalResponseOK {
        return Ok(None);
    }
    let url = panel
        .URL()
        .ok_or_else(|| io::Error::other("JPEG destination unavailable"))?;
    let path = unsafe { CStr::from_ptr(url.fileSystemRepresentation().as_ptr()) };
    Ok(Some(OsStr::from_bytes(path.to_bytes()).into()))
}

pub(super) fn window(_: &eframe::Frame) -> Window {
    MainThreadMarker::new()
}

pub(super) fn hide_editor(frame: &eframe::Frame) {
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    if let Some(RawWindowHandle::AppKit(handle)) =
        frame.window_handle().ok().map(|handle| handle.as_raw())
    {
        // Winit owns this NSView and the handle is valid while the frame exists.
        let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
        if let Some(window) = view.window() {
            window.orderOut(None);
        }
    }
}

pub(super) fn notify(message: &str) {
    if let Some(main) = MainThreadMarker::new() {
        let app = NSApplication::sharedApplication(main);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.activate();
        let alert = NSAlert::new(main);
        alert.setMessageText(ns_string!("Typlo"));
        alert.setInformativeText(&NSString::from_str(message));
        alert.runModal();
    }
}

#[cfg(test)]
#[test]
fn copies_original_png_to_the_native_pasteboard_when_history_is_unavailable() {
    objc2::rc::autoreleasepool(|_| {
        let board = NSPasteboard::pasteboardWithUniqueName();
        let profile = tempfile::tempdir().unwrap();
        std::fs::create_dir(profile.path().join("history.sqlite3")).unwrap();
        let image = RgbaImage::from_pixel(2, 1, image::Rgba([8, 64, 240, 128]));
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, ImageFormat::Png).unwrap();
        let png = unsafe { NSPasteboardTypePNG };
        assert!(crate::capture::remember(&image, profile.path()).is_err());
        let export = copy_to(&board, bytes.get_ref(), png);
        assert!(super::finish_capture(profile.path(), &image, export).unwrap());
        let actual = board.dataForType(png).unwrap().to_vec();
        assert_eq!(&actual, bytes.get_ref());
        assert_eq!(unix_history_view::image(&actual).unwrap(), image);
        board.clearContents();
    });
}
