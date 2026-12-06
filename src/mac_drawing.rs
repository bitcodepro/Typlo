use crate::hotkeys::{DrawingButton, DrawingShortcut};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, sel,
};
use objc2_app_kit::{
    NSApplicationDidChangeScreenParametersNotification, NSBackingStoreType, NSBezierPath, NSColor,
    NSLineCapStyle, NSLineJoinStyle, NSScreen, NSStatusWindowLevel, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSNumber, NSObject, NSPoint, NSRect, NSRunLoop,
    NSRunLoopCommonModes, NSSize, NSTimer, ns_string,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Rc,
};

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

#[derive(Clone, Copy, PartialEq)]
struct Screen {
    id: u32,
    frame: NSRect,
    quartz_origin: NSPoint,
}

impl Screen {
    fn new(id: u32, frame: NSRect, desktop_top: f64) -> Self {
        Self {
            id,
            frame,
            quartz_origin: NSPoint::new(
                frame.origin.x,
                desktop_top - frame.origin.y - frame.size.height,
            ),
        }
    }

    fn clip(self, start: NSPoint, end: NSPoint) -> Option<InkSegment> {
        let start = NSPoint::new(
            start.x - self.quartz_origin.x,
            start.y - self.quartz_origin.y,
        );
        let end = NSPoint::new(end.x - self.quartz_origin.x, end.y - self.quartz_origin.y);
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        let mut enter: f64 = 0.;
        let mut exit: f64 = 1.;
        // Intersect the segment's parameter range with each screen axis.
        for (origin, delta, size) in [
            (start.x, dx, self.frame.size.width),
            (start.y, dy, self.frame.size.height),
        ] {
            if delta == 0. {
                if !(0. ..=size).contains(&origin) {
                    return None;
                }
            } else {
                let a = -origin / delta;
                let b = (size - origin) / delta;
                enter = enter.max(a.min(b));
                exit = exit.min(a.max(b));
                if enter > exit {
                    return None;
                }
            }
        }
        Some(InkSegment {
            screen: self.id,
            start: NSPoint::new(start.x + dx * enter, start.y + dy * enter),
            end: NSPoint::new(start.x + dx * exit, start.y + dy * exit),
        })
    }
}

fn current_screens(main: MainThreadMarker) -> Vec<Screen> {
    let screens = NSScreen::screens(main);
    let Some(primary) = screens.firstObject() else {
        return Vec::new();
    };
    let frame = primary.frame();
    let desktop_top = frame.origin.y + frame.size.height;
    (0..screens.count())
        .filter_map(|index| {
            let screen = screens.objectAtIndex(index);
            let id = screen
                .deviceDescription()
                .objectForKey(ns_string!("NSScreenNumber"))?
                .downcast::<NSNumber>()
                .ok()?
                .unsignedIntValue();
            Some(Screen::new(id, screen.frame(), desktop_top))
        })
        .collect()
}

struct InkSegment {
    screen: u32,
    start: NSPoint,
    end: NSPoint,
}

struct Stroke {
    width: f64,
    samples: usize,
    segments: Vec<InkSegment>,
}

struct Canvas {
    width: f64,
    pressed: Option<usize>,
    previous: Option<NSPoint>,
    screens: Vec<Screen>,
    screen_revision: u64,
    strokes: VecDeque<Stroke>,
    changed: bool,
}

impl Default for Canvas {
    fn default() -> Self {
        Self {
            width: 6.,
            pressed: None,
            previous: None,
            screens: Vec::new(),
            screen_revision: 0,
            strokes: VecDeque::new(),
            changed: false,
        }
    }
}

impl Canvas {
    fn event(&mut self, kind: u32, point: NSPoint, wheel: i64) -> bool {
        if kind == SCROLL && wheel != 0 && self.pressed.is_some() {
            self.width = (self.width + wheel.signum() as f64).clamp(2., 32.);
            return true;
        }
        if let Some(index) = self.pressed {
            if kind == UP[index] || kind == DRAG[index] {
                self.extend(point);
                if kind == UP[index] {
                    self.pressed = None;
                    self.previous = None;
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
            samples: 0,
            segments: Vec::new(),
        });
        self.pressed = Some(index);
        self.previous = None;
        self.extend(point);
    }

    fn extend(&mut self, point: NSPoint) {
        let previous = self.previous.replace(point);
        if let Some(stroke) = self.strokes.back_mut()
            && stroke.samples < 4096
            && previous != Some(point)
        {
            let start = previous.unwrap_or(point);
            stroke.samples += 1;
            stroke.segments.extend(
                self.screens
                    .iter()
                    .filter_map(|screen| screen.clip(start, point)),
            );
            self.changed = true;
        }
    }

    fn update_screens(&mut self, screens: Vec<Screen>) {
        if self.screens == screens {
            return;
        }
        self.screens = screens;
        self.screen_revision = self.screen_revision.wrapping_add(1);
        // The next mouse sample starts a new segment in the new coordinate space.
        self.previous = None;
    }
}

struct Ink {
    canvas: Rc<RefCell<Canvas>>,
    screen: u32,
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
            let height = self.bounds().size.height;
            let local = |point: NSPoint| NSPoint::new(point.x, height - point.y);
            let color = NSColor::systemRedColor();
            color.setStroke();
            color.setFill();
            for stroke in &canvas.strokes {
                let path = NSBezierPath::bezierPath();
                path.setLineWidth(stroke.width);
                path.setLineCapStyle(NSLineCapStyle::Round);
                path.setLineJoinStyle(NSLineJoinStyle::Round);
                let mut previous = None;
                for segment in stroke.segments.iter().filter(|segment| segment.screen == ink.screen) {
                    let start = local(segment.start);
                    let end = local(segment.end);
                    if start == end {
                        let radius = stroke.width / 2.;
                        NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                            NSPoint::new(start.x - radius, start.y - radius),
                            NSSize::new(stroke.width, stroke.width),
                        )).fill();
                    } else {
                        if previous != Some(start) {
                            path.moveToPoint(start);
                        }
                        path.lineToPoint(end);
                        previous = Some(end);
                    }
                }
                path.stroke();
            }
        }
    }
);

struct Layer {
    window: Retained<NSWindow>,
    view: Retained<InkView>,
}

#[derive(Debug, PartialEq, Eq)]
enum LayerRefresh {
    Idle,
    Remove,
    Rebuild,
    Redraw,
}

fn layer_refresh(
    ink_changed: bool,
    screens_changed: bool,
    has_ink: bool,
    has_layers: bool,
) -> LayerRefresh {
    if !ink_changed && !screens_changed {
        LayerRefresh::Idle
    } else if !has_ink {
        LayerRefresh::Remove
    } else if screens_changed || !has_layers {
        LayerRefresh::Rebuild
    } else {
        LayerRefresh::Redraw
    }
}

struct DisplayState {
    canvas: Rc<RefCell<Canvas>>,
    layers: RefCell<Vec<Layer>>,
    screens_changed: Cell<bool>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[name = "TyploInkDisplay"]
    #[thread_kind = MainThreadOnly]
    #[ivars = DisplayState]
    struct Display;

    impl Display {
        #[unsafe(method(screenParametersChanged:))]
        fn change_screens(&self, _: &NSNotification) {
            self.ivars().canvas.borrow_mut().update_screens(current_screens(self.mtm()));
            self.ivars().screens_changed.set(true);
        }

        #[unsafe(method(refreshInk:))]
        fn refresh(&self, _: &NSTimer) {
            let mut layers = self.ivars().layers.borrow_mut();
            let (ink_changed, has_ink) = {
                let mut canvas = self.ivars().canvas.borrow_mut();
                (std::mem::take(&mut canvas.changed), !canvas.strokes.is_empty())
            };
            let refresh = layer_refresh(
                ink_changed, self.ivars().screens_changed.replace(false), has_ink, !layers.is_empty(),
            );
            if matches!(refresh, LayerRefresh::Remove | LayerRefresh::Rebuild) {
                for layer in layers.drain(..) {
                    layer.window.close();
                }
            }
            if matches!(refresh, LayerRefresh::Idle | LayerRefresh::Remove) {
                return;
            }
            if refresh == LayerRefresh::Rebuild {
                let main = self.mtm();
                let screens = self.ivars().canvas.borrow().screens.clone();
                for screen in screens {
                    let frame = screen.frame;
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
                            canvas: Rc::clone(&self.ivars().canvas), screen: screen.id,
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

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PendingGesture {
    Ignore,
    AwaitDrag,
    Draw,
    Replay,
}

pub(super) struct PendingClick {
    pub(super) event: super::Cf,
    index: usize,
    origin: NSPoint,
    screen_revision: u64,
}

impl PendingClick {
    pub(super) fn start(
        kind: u32,
        button: i64,
        modifiers: u32,
        origin: NSPoint,
        screen_revision: u64,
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
                    screen_revision,
                })
            })
            .flatten()
    }

    pub(super) fn has_stale_origin(&self, screen_revision: u64) -> bool {
        self.screen_revision != screen_revision
    }

    pub(super) fn on_event(&self, kind: u32, point: NSPoint) -> PendingGesture {
        if kind == DRAG[self.index] {
            if drag_threshold(self.origin, point) {
                PendingGesture::Draw
            } else {
                PendingGesture::AwaitDrag
            }
        } else if kind == UP[self.index] || DOWN.contains(&kind) {
            PendingGesture::Replay
        } else {
            PendingGesture::Ignore
        }
    }
}

#[derive(Default)]
pub(super) struct CanceledClicks(u8);

impl CanceledClicks {
    pub(super) fn discard_stale(
        &mut self,
        pending: &mut Option<PendingClick>,
        screen_revision: u64,
    ) {
        if let Some(click) = pending.as_ref()
            && click.has_stale_origin(screen_revision)
        {
            self.0 |= 1 << click.index;
            *pending = None;
        }
    }

    pub(super) fn discard_event(&mut self, kind: u32, button: i64) -> bool {
        let Ok(index) = usize::try_from(button) else {
            return false;
        };
        if index >= DOWN.len() {
            return false;
        }
        let mask = 1 << index;
        let canceled = self.0 & mask != 0;
        if kind == DOWN[index] || kind == UP[index] {
            self.0 &= !mask;
        }
        // The down event was never delivered, so drop the rest of that sequence.
        canceled && (kind == DRAG[index] || kind == UP[index])
    }
}

fn drag_threshold(origin: NSPoint, point: NSPoint) -> bool {
    (point.x - origin.x).hypot(point.y - origin.y) >= 3.
}

pub(super) struct Drawing {
    canvas: Rc<RefCell<Canvas>>,
    display: Retained<Display>,
    timer: Retained<NSTimer>,
}

impl Drawing {
    pub(super) fn new(main: MainThreadMarker) -> Self {
        let canvas = Rc::new(RefCell::new(Canvas {
            screens: current_screens(main),
            ..Canvas::default()
        }));
        let display: Retained<Display> = unsafe {
            msg_send![
                super(Display::alloc(main).set_ivars(DisplayState {
                    canvas: Rc::clone(&canvas),
                    layers: RefCell::new(Vec::new()),
                    screens_changed: Cell::new(false),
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
        unsafe {
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                &display,
                sel!(screenParametersChanged:),
                Some(NSApplicationDidChangeScreenParametersNotification),
                None,
            );
        }
        Self {
            canvas,
            display,
            timer,
        }
    }

    pub(super) fn screen_revision(&self) -> u64 {
        self.canvas.borrow().screen_revision
    }

    pub(super) fn start(&self, pending: PendingClick) {
        self.canvas
            .borrow_mut()
            .start(pending.index, pending.origin);
    }

    pub(super) fn pointer(&self, kind: u32, point: NSPoint, wheel: i64) -> bool {
        self.canvas.borrow_mut().event(kind, point, wheel)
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
        unsafe { NSNotificationCenter::defaultCenter().removeObserver(&self.display) };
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
        PendingClick::start(1, 0, 2, point, 0, shortcut, || {
            super::Cf::string("test click").ok()
        })
        .unwrap()
    };

    assert!(!canvas.event(SCROLL, point, 1));
    let click = candidate();
    assert!(!canvas.event(SCROLL, point, 1));
    assert_eq!(click.on_event(UP[0], point), PendingGesture::Replay);
    assert_eq!(
        click.on_event(DRAG[0], NSPoint::new(102., 200.)),
        PendingGesture::AwaitDrag
    );
    assert!(canvas.strokes.is_empty());

    let drag = candidate();
    assert_eq!(
        drag.on_event(DRAG[0], NSPoint::new(120., 200.)),
        PendingGesture::Draw
    );
    canvas.start(drag.index, drag.origin);
    assert!(canvas.event(6, NSPoint::new(120., 200.), 0));
    assert!(canvas.event(SCROLL, point, 1));
    assert!(canvas.event(2, point, 0));
    assert!(!canvas.event(SCROLL, point, 1));
    canvas.start(0, point);
    assert_eq!(canvas.strokes[0].width, 6.);
    assert_eq!(canvas.strokes[1].width, 7.);
}

#[cfg(test)]
#[test]
fn changing_screens_rebuilds_layers_even_when_no_new_ink_was_drawn() {
    assert_eq!(
        layer_refresh(false, true, true, true),
        LayerRefresh::Rebuild
    );
    assert_eq!(
        layer_refresh(false, true, true, false),
        LayerRefresh::Rebuild
    );
    assert_eq!(
        layer_refresh(false, true, false, false),
        LayerRefresh::Remove
    );
    assert_eq!(layer_refresh(false, false, true, true), LayerRefresh::Idle);
    assert_eq!(layer_refresh(true, false, true, true), LayerRefresh::Redraw);
    assert_eq!(
        layer_refresh(true, false, true, false),
        LayerRefresh::Rebuild
    );
    assert_eq!(
        layer_refresh(true, false, false, true),
        LayerRefresh::Remove
    );
}

#[cfg(test)]
#[test]
fn existing_strokes_keep_their_display_and_local_position_when_primary_changes() {
    let screen = |id, x, y, desktop_top| {
        Screen::new(
            id,
            NSRect::new(NSPoint::new(x, y), NSSize::new(100., 100.)),
            desktop_top,
        )
    };
    let mut canvas = Canvas {
        screens: vec![screen(1, 0., 0., 100.), screen(2, 100., 0., 100.)],
        ..Canvas::default()
    };
    canvas.start(0, NSPoint::new(80., 25.));
    canvas.event(DRAG[0], NSPoint::new(120., 25.), 0);

    // Display 2 becomes primary, and display 1 is arranged above it.
    canvas.update_screens(vec![screen(2, 0., 0., 100.), screen(1, 0., 100., 100.)]);
    let stroke = canvas.strokes.back().unwrap();
    let display1 = stroke
        .segments
        .iter()
        .find(|part| part.screen == 1 && part.start != part.end)
        .unwrap();
    let display2 = stroke
        .segments
        .iter()
        .find(|part| part.screen == 2)
        .unwrap();
    assert_eq!(
        (display1.start, display1.end),
        (NSPoint::new(80., 25.), NSPoint::new(100., 25.))
    );
    assert_eq!(
        (display2.start, display2.end),
        (NSPoint::new(0., 25.), NSPoint::new(20., 25.))
    );

    canvas.event(DRAG[0], NSPoint::new(40., 50.), 0);
    let latest = canvas.strokes.back().unwrap().segments.last().unwrap();
    assert_eq!(
        (latest.screen, latest.start, latest.end),
        (2, NSPoint::new(40., 50.), NSPoint::new(40., 50.))
    );
}

#[cfg(test)]
#[test]
fn reconfiguring_screens_discards_a_pending_click_without_replaying_it() {
    let display = |id, x| {
        Screen::new(
            id,
            NSRect::new(NSPoint::new(x, 0.), NSSize::new(100., 100.)),
            100.,
        )
    };
    let mut canvas = Canvas {
        screens: vec![display(1, 0.), display(2, 100.)],
        ..Canvas::default()
    };
    let original = NSPoint::new(120., 25.);
    let capture = |revision| {
        PendingClick::start(
            DOWN[0],
            0,
            2,
            original,
            revision,
            DrawingShortcut::default(),
            || super::Cf::string("test mouse down").ok(),
        )
    };
    let mut pending = capture(canvas.screen_revision);
    let mut canceled = CanceledClicks::default();

    canvas.update_screens(canvas.screens.clone());
    canceled.discard_stale(&mut pending, canvas.screen_revision);
    assert_eq!(
        pending
            .as_ref()
            .unwrap()
            .on_event(DRAG[0], NSPoint::new(121., 25.)),
        PendingGesture::AwaitDrag
    );

    canvas.update_screens(vec![display(2, 0.), display(1, -100.)]);
    canceled.discard_stale(&mut pending, canvas.screen_revision);
    assert!(pending.is_none());
    assert!(canceled.discard_event(DRAG[0], 0));
    assert!(!canceled.discard_event(DOWN[1], 1));
    assert!(!canceled.discard_event(UP[1], 1));
    assert!(!canceled.discard_event(SCROLL, 0));
    assert!(canceled.discard_event(UP[0], 0));
    assert!(!canceled.discard_event(UP[0], 0));
    assert!(canvas.strokes.is_empty());

    // A lost release cannot quarantine the next click on the same button.
    let mut pending = capture(canvas.screen_revision);
    canceled.discard_stale(&mut pending, canvas.screen_revision + 1);
    assert!(!canceled.discard_event(DOWN[0], 0));
    assert!(!canceled.discard_event(UP[0], 0));
}
