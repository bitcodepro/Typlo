use crate::{capture::MAX_PIXELS, unix_history_view};
use block2::RcBlock;
use image::RgbaImage;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::AnyClass,
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBezierPath,
    NSBitmapImageFileType, NSBitmapImageRep, NSColor, NSCursor, NSEventMask, NSEventType, NSScreen,
    NSStatusWindowLevel, NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_graphics::{CGImage, CGWindowImageOption, CGWindowListOption};
use objc2_foundation::{
    NSDate, NSDictionary, NSError, NSNumber, NSPoint, NSRect, NSRunLoop, NSSize, ns_string,
};
use std::{
    cell::Cell,
    ffi::{c_char, c_int, c_void},
    io,
    rc::Rc,
    sync::mpsc::sync_channel,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default)]
struct Selection {
    start: Option<NSPoint>,
    rectangle: Option<NSRect>,
}

impl Selection {
    fn begin(&mut self, pointer: NSPoint) {
        self.start = Some(pointer);
        self.rectangle = None;
    }

    fn update(&mut self, pointer: NSPoint) -> Option<NSRect> {
        let start = self.start?;
        self.rectangle = rectangle(start, pointer);
        self.rectangle
    }
}

fn rectangle(start: NSPoint, end: NSPoint) -> Option<NSRect> {
    let width = (start.x - end.x).abs();
    let height = (start.y - end.y).abs();
    (width >= 1. && height >= 1.).then(|| {
        NSRect::new(
            NSPoint::new(start.x.min(end.x), start.y.min(end.y)),
            NSSize::new(width, height),
        )
    })
}

fn quartz_rect(rect: NSRect, desktop_top: f64) -> NSRect {
    NSRect::new(
        NSPoint::new(
            rect.origin.x,
            desktop_top - rect.origin.y - rect.size.height,
        ),
        rect.size,
    )
}

struct Outline {
    selection: Rc<Cell<Selection>>,
    origin: NSPoint,
}

define_class!(
    #[unsafe(super = NSView)]
    #[name = "TyploCaptureOutline"]
    #[thread_kind = MainThreadOnly]
    #[ivars = Outline]
    struct OutlineView;

    impl OutlineView {
        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            self.addCursorRect_cursor(self.bounds(), &NSCursor::crosshairCursor());
        }

        #[unsafe(method(drawRect:))]
        fn draw(&self, _: NSRect) {
            let outline = self.ivars();
            // A nearly transparent fill keeps the overlay in AppKit's hit testing.
            NSColor::blackColor().colorWithAlphaComponent(0.02).setFill();
            NSBezierPath::fillRect(self.bounds());
            if let Some(mut rect) = outline.selection.get().rectangle {
                rect.origin.x -= outline.origin.x;
                rect.origin.y -= outline.origin.y;
                NSColor::systemOrangeColor().setStroke();
                let path = NSBezierPath::bezierPathWithRect(rect);
                path.setLineWidth(3.);
                path.stroke();
            }
        }
    }
);

define_class!(
    #[unsafe(super = NSWindow)]
    #[name = "TyploCaptureWindow"]
    #[thread_kind = MainThreadOnly]
    struct CaptureWindow;

    impl CaptureWindow {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }
    }
);

struct Layer {
    window: Retained<CaptureWindow>,
    view: Retained<OutlineView>,
}

impl Layer {
    fn new(frame: NSRect, selection: Rc<Cell<Selection>>, main: MainThreadMarker) -> Self {
        let view: Retained<OutlineView> = unsafe {
            msg_send![
                super(OutlineView::alloc(main).set_ivars(Outline { selection, origin: frame.origin })),
                initWithFrame: NSRect::new(NSPoint::ZERO, frame.size)
            ]
        };
        let window: Retained<CaptureWindow> = unsafe {
            msg_send![
                CaptureWindow::alloc(main),
                initWithContentRect: frame,
                styleMask: NSWindowStyleMask::Borderless,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setOpaque(false);
        window.setHasShadow(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setLevel(NSStatusWindowLevel);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        window.setContentView(Some(&view));
        window.orderFrontRegardless();
        Self { window, view }
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        self.window.close();
    }
}

fn displays(main: MainThreadMarker) -> Vec<(u32, NSRect)> {
    NSScreen::screens(main)
        .iter()
        .filter_map(|screen| {
            let id = screen
                .deviceDescription()
                .objectForKey(ns_string!("NSScreenNumber"))?
                .downcast::<NSNumber>()
                .ok()?
                .unsignedIntValue();
            Some((id, screen.frame()))
        })
        .collect()
}

pub(super) fn select() -> io::Result<Option<RgbaImage>> {
    autoreleasepool(|_| select_region())
}

fn select_region() -> io::Result<Option<RgbaImage>> {
    let main =
        MainThreadMarker::new().ok_or_else(|| io::Error::other("Missing AppKit main thread"))?;
    let app = NSApplication::sharedApplication(main);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();
    if !request_permission() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Allow Typlo in Screen & System Audio Recording to capture the screen",
        ));
    }
    let screens = displays(main);
    let (_, primary) = screens
        .first()
        .ok_or_else(|| io::Error::other("Display unavailable"))?;
    let desktop_top = primary.origin.y + primary.size.height;
    let selection = Rc::new(Cell::new(Selection::default()));
    let layers: Vec<_> = screens
        .iter()
        .map(|&(_, frame)| Layer::new(frame, selection.clone(), main))
        .collect();
    layers[0].window.makeKeyAndOrderFront(None);
    app.activate();
    let selected = choose(&app, &layers, &selection, &screens, main);
    drop(layers);
    let Some(rect) = selected else {
        return Ok(None);
    };
    // Give AppKit a display pass to remove the outline before capture.
    let until = NSDate::dateWithTimeIntervalSinceNow(0.05);
    NSRunLoop::currentRunLoop().runUntilDate(&until);
    if displays(main) != screens {
        return Ok(None);
    }
    capture(quartz_rect(rect, desktop_top)).map(Some)
}

fn choose(
    app: &NSApplication,
    layers: &[Layer],
    selection: &Cell<Selection>,
    screens: &[(u32, NSRect)],
    main: MainThreadMarker,
) -> Option<NSRect> {
    let started = Instant::now();
    let mut active = false;
    loop {
        if app.isActive() {
            active = true;
        } else if active || started.elapsed() > Duration::from_secs(2) {
            return None;
        }
        let selected = autoreleasepool(|_| {
            if displays(main) != screens {
                return Some(None);
            }
            let until = NSDate::dateWithTimeIntervalSinceNow(0.1);
            let event = app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&until),
                unsafe { objc2_foundation::NSDefaultRunLoopMode },
                true,
            )?;
            let kind = event.r#type();
            if (kind == NSEventType::KeyDown && event.keyCode() == 53)
                || kind == NSEventType::RightMouseDown
            {
                return Some(None);
            }
            let pointer = || {
                let position = event.locationInWindow();
                event
                    .window(main)
                    .map_or(position, |window| window.convertPointToScreen(position))
            };
            let mut state = selection.get();
            match kind {
                NSEventType::LeftMouseDown => {
                    let window = event.window(main)?;
                    if !layers
                        .iter()
                        .any(|layer| layer.window.windowNumber() == window.windowNumber())
                    {
                        return None;
                    }
                    state.begin(pointer());
                }
                NSEventType::LeftMouseDragged => {
                    state.update(pointer());
                }
                NSEventType::LeftMouseUp => {
                    if let Some(rect) = state.update(pointer()) {
                        return Some(Some(rect));
                    }
                    state = Selection::default();
                }
                _ => app.sendEvent(&event),
            }
            selection.set(state);
            for layer in layers {
                layer.view.setNeedsDisplay(true);
            }
            app.updateWindows();
            None
        });
        if let Some(selected) = selected {
            return selected;
        }
    }
}

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

fn request_permission() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess() }
}

fn screen_capture_manager() -> Option<&'static AnyClass> {
    // The rectangular API is available on 15.2 and later. Load dynamically so
    // the release also starts on macOS versions older than ScreenCaptureKit.
    unsafe {
        dlopen(
            c"/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit".as_ptr(),
            1,
        );
    }
    AnyClass::get(c"SCScreenshotManager").filter(|manager| {
        manager
            .metaclass()
            .responds_to(sel!(captureImageInRect:completionHandler:))
    })
}

fn capture(rect: NSRect) -> io::Result<RgbaImage> {
    if let Some(manager) = screen_capture_manager() {
        let (send, receive) = sync_channel(1);
        let block = RcBlock::new(move |image: *const CGImage, error: *const NSError| {
            let result =
                autoreleasepool(
                    |_| match (unsafe { image.as_ref() }, unsafe { error.as_ref() }) {
                        (Some(image), None) => decode(image),
                        (_, Some(error)) => {
                            Err(io::Error::other(error.localizedDescription().to_string()))
                        }
                        _ => Err(io::Error::other("macOS returned no screenshot")),
                    },
                );
            let _ = send.try_send(result);
        });
        unsafe {
            let _: () = msg_send![manager, captureImageInRect: rect, completionHandler: &*block];
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(result) = receive.try_recv() {
                return result;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "macOS screenshot timed out",
                ));
            }
            NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.05));
        }
    }
    capture_legacy(rect)
}

fn capture_legacy(rect: NSRect) -> io::Result<RgbaImage> {
    use objc2_core_graphics::CGImage;
    use std::ptr::NonNull;

    // Older macOS releases lack the ScreenCaptureKit rectangle API. Resolve
    // the legacy symbol only in this path, since new system versions can omit it.
    let symbol = unsafe { dlsym(-2isize as *mut c_void, c"CGWindowListCreateImage".as_ptr()) };
    if symbol.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "macOS screen capture API unavailable",
        ));
    }
    type Capture =
        unsafe extern "C" fn(NSRect, CGWindowListOption, u32, CGWindowImageOption) -> *mut CGImage;
    let capture: Capture = unsafe { std::mem::transmute(symbol) };
    let image = unsafe {
        capture(
            rect,
            CGWindowListOption::OptionOnScreenOnly,
            0,
            CGWindowImageOption::BestResolution,
        )
    };
    let image = NonNull::new(image)
        .ok_or_else(|| io::Error::other("macOS could not capture the screen"))?;
    // Core Graphics returns a retained image from this Create function.
    let image = unsafe { objc2_core_foundation::CFRetained::from_raw(image) };
    decode(&image)
}

fn decode(image: &CGImage) -> io::Result<RgbaImage> {
    if (CGImage::width(Some(image)) as u64).saturating_mul(CGImage::height(Some(image)) as u64)
        > MAX_PIXELS
    {
        return Err(io::Error::other("Screenshot exceeds the image limit"));
    }
    let bitmap = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), image);
    let png = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }
    .ok_or_else(|| io::Error::other("Could not encode the screenshot"))?;
    unix_history_view::image(&png.to_vec())
}

#[cfg(test)]
#[test]
fn selection_handles_any_drag_direction_and_mixed_display_origins() {
    let mut selection = Selection::default();
    assert!(selection.update(NSPoint::new(30., 40.)).is_none());
    selection.begin(NSPoint::new(30., 40.));
    assert!(selection.update(NSPoint::new(30., 50.)).is_none());
    let rect = selection.update(NSPoint::new(-20., -10.)).unwrap();
    assert_eq!(
        rect,
        NSRect::new(NSPoint::new(-20., -10.), NSSize::new(50., 50.))
    );
    assert_eq!(
        quartz_rect(rect, 100.),
        NSRect::new(NSPoint::new(-20., 60.), NSSize::new(50., 50.))
    );
}

#[cfg(test)]
#[test]
fn system_image_is_decoded_in_memory() {
    use image::{ImageFormat, Rgba};
    use objc2_foundation::NSData;
    use std::io::Cursor;

    let original = RgbaImage::from_pixel(4, 3, Rgba([15, 44, 231, 255]));
    let mut png = Cursor::new(Vec::new());
    original.write_to(&mut png, ImageFormat::Png).unwrap();
    let bitmap = NSBitmapImageRep::initWithData(
        NSBitmapImageRep::alloc(),
        &NSData::with_bytes(png.get_ref()),
    )
    .unwrap();
    assert_eq!(decode(&bitmap.CGImage().unwrap()).unwrap(), original);
}

#[cfg(test)]
#[test]
fn runtime_selects_screen_capture_kit_rectangles_on_supported_macos() {
    use objc2_foundation::{NSOperatingSystemVersion, NSProcessInfo};
    if NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(NSOperatingSystemVersion {
        majorVersion: 15,
        minorVersion: 2,
        patchVersion: 0,
    }) {
        assert!(screen_capture_manager().is_some());
    }
}
