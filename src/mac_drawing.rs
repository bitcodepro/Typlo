use crate::hotkeys::{DrawingButton, DrawingShortcut};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, sel,
};
use objc2_app_kit::{
    NSBackingStoreType, NSBezierPath, NSColor, NSLineCapStyle, NSLineJoinStyle, NSScreen,
    NSStatusWindowLevel, NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    NSObject, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSTimer,
};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

const DOWN: [u32; 3] = [1, 3, 25];
const UP: [u32; 3] = [2, 4, 26];
const DRAG: [u32; 3] = [6, 7, 27];
const SCROLL: u32 = 22;
pub(super) const EVENT_MASK: u64 = (1 << 1)
    | (1 << 2)
    | (1 << 3)
    | (1 << 4)
    | (1 << 6)
    | (1 << 7)
    | (1 << SCROLL)
    | (1 << 25)
    | (1 << 26)
    | (1 << 27);

struct Stroke {
    width: f64,
    points: Vec<NSPoint>,
}

struct Canvas {
    width: f64,
    pressed: Option<usize>,
    strokes: VecDeque<Stroke>,
    changed: bool,
}

impl Default for Canvas {
    fn default() -> Self {
        Self {
            width: 6.,
            pressed: None,
            strokes: VecDeque::new(),
            changed: false,
        }
    }
}

impl Canvas {
    fn event(
        &mut self,
        kind: u32,
        modifiers: u32,
        point: NSPoint,
        wheel: i64,
        shortcut: DrawingShortcut,
    ) -> bool {
        if kind == SCROLL
            && wheel != 0
            && (self.pressed.is_some()
                || shortcut.button != DrawingButton::Off && shortcut.modifiers == modifiers)
        {
            self.width = (self.width + wheel.signum() as f64).clamp(2., 32.);
            return true;
        }
        if let Some(index) = self.pressed {
            if kind == UP[index] || kind == DRAG[index] {
                if kind == UP[index] {
                    self.pressed = None;
                }
                if let Some(stroke) = self.strokes.back_mut() {
                    if stroke.points.len() < 4096 && stroke.points.last() != Some(&point) {
                        stroke.points.push(point);
                        self.changed = true;
                    }
                }
                return true;
            }
        }
        false
    }

    fn start(&mut self, index: usize, point: NSPoint) {
        if self.strokes.len() == 32 {
            self.strokes.pop_front();
        }
        self.strokes.push_back(Stroke {
            width: self.width,
            points: vec![point],
        });
        self.pressed = Some(index);
        self.changed = true;
    }
}

struct Ink {
    canvas: Rc<RefCell<Canvas>>,
    frame: NSRect,
    desktop_top: f64,
}

define_class!(
    #[unsafe(super = NSView)]
    #[name = "TyploInkView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ink]
    struct InkView;

    impl InkView {
        #[unsafe(method(drawRect:))]
        fn draw_ink(&self, _: NSRect) {
            let ink = self.ivars();
            let canvas = ink.canvas.borrow();
            let local = |point: NSPoint| NSPoint::new(
                point.x - ink.frame.origin.x,
                ink.desktop_top - point.y - ink.frame.origin.y,
            );
            let color = NSColor::systemRedColor();
            color.setStroke();
            color.setFill();
            for stroke in &canvas.strokes {
                let origin = local(stroke.points[0]);
                if stroke.points.len() == 1 {
                    let radius = stroke.width / 2.;
                    NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                        NSPoint::new(origin.x - radius, origin.y - radius),
                        NSSize::new(stroke.width, stroke.width),
                    )).fill();
                } else {
                    let path = NSBezierPath::bezierPath();
                    path.setLineWidth(stroke.width);
                    path.setLineCapStyle(NSLineCapStyle::Round);
                    path.setLineJoinStyle(NSLineJoinStyle::Round);
                    path.moveToPoint(origin);
                    for &point in &stroke.points[1..] {
                        path.lineToPoint(local(point));
                    }
                    path.stroke();
                }
            }
        }
    }
);

struct Layer {
    window: Retained<NSWindow>,
    view: Retained<InkView>,
}

struct DisplayState {
    canvas: Rc<RefCell<Canvas>>,
    layers: RefCell<Vec<Layer>>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[name = "TyploInkDisplay"]
    #[thread_kind = MainThreadOnly]
    #[ivars = DisplayState]
    struct Display;

    impl Display {
        #[unsafe(method(refreshInk:))]
        fn refresh(&self, _: &NSTimer) {
            let mut layers = self.ivars().layers.borrow_mut();
            let (changed, empty) = {
                let mut canvas = self.ivars().canvas.borrow_mut();
                (std::mem::take(&mut canvas.changed), canvas.strokes.is_empty())
            };
            if !changed {
                return;
            }
            if empty {
                for layer in layers.drain(..) {
                    layer.window.orderOut(None);
                }
                return;
            }
            if layers.is_empty() {
                let main = self.mtm();
                let screens = NSScreen::screens(main);
                let Some(primary) = screens.firstObject() else { return; };
                let desktop_top = primary.frame().size.height + primary.frame().origin.y;
                for index in 0..screens.count() {
                    let frame = screens.objectAtIndex(index).frame();
                    let window = unsafe {
                        NSWindow::initWithContentRect_styleMask_backing_defer(
                            NSWindow::alloc(main), frame, NSWindowStyleMask::Borderless, NSBackingStoreType::Buffered, false,
                        )
                    };
                    unsafe { window.setReleasedWhenClosed(false) };
                    window.setBackgroundColor(Some(&NSColor::clearColor()));
                    window.setOpaque(false);
                    window.setHasShadow(false);
                    window.setIgnoresMouseEvents(true);
                    window.setLevel(NSStatusWindowLevel);
                    window.setCollectionBehavior(NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary);
                    let bounds = NSRect::new(NSPoint::new(0., 0.), frame.size);
                    let view: Retained<InkView> = unsafe {
                        msg_send![super(InkView::alloc(main).set_ivars(Ink {
                            canvas: Rc::clone(&self.ivars().canvas), frame, desktop_top,
                        })), initWithFrame: bounds]
                    };
                    window.setContentView(Some(&view));
                    window.orderFrontRegardless();
                    layers.push(Layer { window, view });
                }
            }
            for layer in &*layers {
                layer.view.setNeedsDisplay(true);
            }
        }
    }
);

pub(super) struct PendingClick {
    pub(super) event: super::Cf,
    index: usize,
    origin: NSPoint,
}

impl PendingClick {
    pub(super) fn start(
        kind: u32,
        button: i64,
        modifiers: u32,
        origin: NSPoint,
        shortcut: DrawingShortcut,
        copy: impl FnOnce() -> Option<super::Cf>,
    ) -> Option<Self> {
        let index = DOWN.iter().position(|&down| down == kind)?;
        let button = match button {
            0 => DrawingButton::Left,
            1 => DrawingButton::Right,
            2 => DrawingButton::Middle,
            _ => return None,
        };
        shortcut
            .matches(button, modifiers)
            .then(|| {
                copy().map(|event| Self {
                    event,
                    index,
                    origin,
                })
            })
            .flatten()
    }

    pub(super) fn released(&self, kind: u32) -> bool {
        kind == UP[self.index]
    }

    pub(super) fn dragged(&self, kind: u32, point: NSPoint) -> bool {
        kind == DRAG[self.index] && drag_threshold(self.origin, point)
    }

    pub(super) fn undecided_drag(&self, kind: u32) -> bool {
        kind == DRAG[self.index]
    }
}

fn drag_threshold(origin: NSPoint, point: NSPoint) -> bool {
    (point.x - origin.x).hypot(point.y - origin.y) >= 3.
}

pub(super) struct Drawing {
    canvas: Rc<RefCell<Canvas>>,
    timer: Retained<NSTimer>,
}

impl Drawing {
    pub(super) fn new(main: MainThreadMarker) -> Self {
        let canvas = Rc::new(RefCell::new(Canvas::default()));
        let display: Retained<Display> = unsafe {
            msg_send![
                super(Display::alloc(main).set_ivars(DisplayState {
                    canvas: Rc::clone(&canvas),
                    layers: RefCell::new(Vec::new()),
                })),
                init
            ]
        };
        let timer = unsafe {
            NSTimer::timerWithTimeInterval_target_selector_userInfo_repeats(
                1. / 60.,
                &display,
                sel!(refreshInk:),
                None,
                true,
            )
        };
        unsafe { NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes) };
        Self { canvas, timer }
    }

    pub(super) fn start(&self, pending: PendingClick) {
        self.canvas
            .borrow_mut()
            .start(pending.index, pending.origin);
    }

    pub(super) fn pointer(
        &self,
        kind: u32,
        modifiers: u32,
        point: NSPoint,
        wheel: i64,
        shortcut: DrawingShortcut,
    ) -> bool {
        self.canvas
            .borrow_mut()
            .event(kind, modifiers, point, wheel, shortcut)
    }

    pub(super) fn clear(&self) {
        let mut canvas = self.canvas.borrow_mut();
        canvas.strokes.clear();
        canvas.changed = true;
    }

    pub(super) fn released(&self) {
        self.canvas.borrow_mut().pressed = None;
    }
}

impl Drop for Drawing {
    fn drop(&mut self) {
        self.timer.invalidate();
    }
}

#[cfg(test)]
#[test]
fn draws_only_with_the_configured_gesture_and_wheel_applies_to_future_strokes() {
    let mut canvas = Canvas::default();
    let point = NSPoint::new(100., 200.);
    let shortcut = DrawingShortcut::default();
    let candidate = || {
        PendingClick::start(1, 0, 2, point, shortcut, || {
            super::Cf::string("test click").ok()
        })
        .unwrap()
    };

    let click = candidate();
    assert!(click.released(2));
    assert!(!click.dragged(6, NSPoint::new(102., 200.)));
    assert!(canvas.strokes.is_empty());

    let drag = candidate();
    assert!(drag.dragged(6, NSPoint::new(120., 200.)));
    canvas.start(drag.index, drag.origin);
    assert!(canvas.event(6, 2, NSPoint::new(120., 200.), 0, shortcut));
    assert!(canvas.event(22, 2, point, 1, shortcut));
    assert!(canvas.event(2, 0, point, 0, shortcut));
    assert!(!canvas.event(22, 0, point, 1, shortcut));
    canvas.start(0, point);
    assert_eq!(canvas.strokes[0].width, 6.);
    assert_eq!(canvas.strokes[1].width, 7.);
}
