use super::AxEditor;
#[cfg(feature = "gui")]
use super::{
    AXUIElementCopyAttributeValue, AXUIElementCreateApplication, AXUIElementGetPid, Cf, NULL,
    input, status,
};
#[cfg(feature = "gui")]
use crate::unix_clipboard::HISTORY_PASTE_PREPARED;
use crate::unix_clipboard::{
    DISMISS_HISTORY, HISTORY_PASTE_COPIED_ONLY, HISTORY_PASTE_REPLY, HistoryPasteRequest,
    history_command,
};
use std::{
    io::{self, Read, Write},
    path::Path,
    process::{Child, Stdio},
    sync::atomic::AtomicUsize,
    time::Duration,
};
#[cfg(feature = "gui")]
use std::{sync::atomic::Ordering, time::Instant};

#[derive(Default)]
pub(super) struct History {
    child: Option<Child>,
    origin: Option<u32>,
    generation: u32,
    #[cfg(feature = "gui")]
    target: Option<HistoryTarget>,
    #[cfg(feature = "gui")]
    pending: Option<PendingPaste>,
}

#[cfg(feature = "gui")]
const PASTE_POLL_INTERVAL: Duration = Duration::from_millis(8);
#[cfg(feature = "gui")]
const PASTE_TIMEOUT: Duration = Duration::from_millis(1200);

#[cfg(feature = "gui")]
struct PendingPaste {
    version: isize,
    input_revision: usize,
    activated: bool,
    next_check: Instant,
    deadline: Instant,
}

pub(super) struct Opening {
    pid: Option<u32>,
    #[cfg(feature = "gui")]
    target: Option<HistoryTarget>,
}

impl History {
    pub fn capture(&self, editor: &AxEditor, origin: Option<[u32; 2]>) -> Opening {
        let pid = origin.map(|[_, pid]| pid);
        #[cfg(not(feature = "gui"))]
        let _ = editor;
        Opening {
            pid,
            #[cfg(feature = "gui")]
            target: pid
                .filter(|&pid| self.child.as_ref().is_none_or(|child| child.id() != pid))
                .and_then(|pid| i32::try_from(pid).ok())
                .and_then(|pid| match history_target(editor, pid) {
                    Ok(target) => Some(target),
                    Err(error) => {
                        crate::runtime_error!(
                            "Typlo clipboard could not capture the paste target: {error}"
                        );
                        None
                    }
                }),
        }
    }

    pub fn show(
        &mut self,
        profile: &Path,
        opening: Opening,
        request_paste: impl Fn(u32, HistoryPasteRequest) + Send + 'static,
    ) -> io::Result<()> {
        let pid = opening.pid;
        let open = if let Some(child) = self.child.as_mut() {
            child.try_wait()?.is_none()
        } else {
            false
        };
        if open
            && self
                .child
                .as_ref()
                .is_some_and(|child| Some(child.id()) == pid)
        {
            // The second shortcut while history is focused uses its existing origin.
            return self.send(&[0; 8]);
        }

        #[cfg(feature = "gui")]
        {
            self.pending = None;
            self.target = opening.target;
        }
        self.origin = pid;
        self.generation = (self.generation % (HISTORY_PASTE_COPIED_ONLY - 1)) + 1;
        let origin = pid.map(|pid| [self.generation, pid]);
        if open {
            // A nonzero generation starts a new session even without a paste target.
            let [generation, pid] = [self.generation, pid.unwrap_or_default()];
            let frame = [generation.to_le_bytes(), pid.to_le_bytes()].concat();
            match self.send(&frame) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
                Err(error) => return Err(error),
            }
        }
        let mut child = history_command(profile, origin)?
            .stdout(Stdio::piped())
            .spawn()?;
        let pid = child.id();
        let mut output = child.stdout.take().expect("history stdout is piped");
        let reader = std::thread::Builder::new()
            .name("typlo-history-request".into())
            .spawn(move || {
                let mut frame = [0; HistoryPasteRequest::SIZE];
                while output.read_exact(&mut frame).is_ok() {
                    if let Some(request) = HistoryPasteRequest::decode(frame) {
                        request_paste(pid, request);
                    }
                }
            });
        if let Err(error) = reader {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        self.child = Some(child);
        Ok(())
    }

    pub fn request_paste(
        &mut self,
        child_pid: u32,
        request: HistoryPasteRequest,
        input_revision: usize,
        observing_clicks: impl FnOnce() -> bool,
    ) -> io::Result<()> {
        if request.generation() != self.generation
            || self
                .child
                .as_ref()
                .is_none_or(|child| child.id() != child_pid)
        {
            return Ok(());
        }
        #[cfg(feature = "gui")]
        match request {
            HistoryPasteRequest::Prepare {
                generation,
                version,
            } => {
                if self.pending.is_some() {
                    return Ok(());
                }
                let Some(target) = &self.target else {
                    return self.reply_to_paste(Err(io::Error::other(crate::locale::text(
                        "rust.errors.originUnavailable",
                        "The original window is unavailable",
                    ))));
                };
                if !target.can_paste(observing_clicks) {
                    // The child has already written the chosen item to the clipboard.
                    return self.reply_copied_only();
                }

                // Take the input snapshot before the popup gives up focus.
                let deadline = Instant::now() + PASTE_TIMEOUT;
                self.pending = Some(PendingPaste {
                    version,
                    input_revision,
                    activated: false,
                    next_check: deadline,
                    deadline,
                });
                let reply = [
                    HISTORY_PASTE_PREPARED.to_le_bytes(),
                    generation.to_le_bytes(),
                ]
                .concat();
                if let Err(error) = self.send(&reply) {
                    self.pending = None;
                    if error.kind() != io::ErrorKind::BrokenPipe {
                        return Err(error);
                    }
                }
                Ok(())
            }
            HistoryPasteRequest::Activated { .. } => {
                if let Some(pending) = &mut self.pending {
                    if self
                        .target
                        .as_ref()
                        .is_some_and(|target| !target.can_paste(observing_clicks))
                    {
                        self.pending = None;
                        return self.reply_copied_only();
                    }
                    pending.activated = true;
                    pending.next_check = Instant::now();
                }
                Ok(())
            }
            HistoryPasteRequest::Cancel { .. } => {
                if self.pending.take().is_some() {
                    self.reply_to_paste(Err(io::Error::other(crate::locale::text(
                        "rust.errors.originWindow",
                        "Could not return to the original window",
                    ))))
                } else {
                    Ok(())
                }
            }
        }
        #[cfg(not(feature = "gui"))]
        {
            let _ = (input_revision, observing_clicks);
            if let HistoryPasteRequest::Prepare { version, .. } = request {
                let _ = version;
                self.reply_to_paste(Err(io::ErrorKind::Unsupported.into()))
            } else {
                Ok(())
            }
        }
    }

    pub fn poll_interval(&self) -> Option<Duration> {
        #[cfg(feature = "gui")]
        if let Some(pending) = &self.pending {
            return Some(pending.next_check.saturating_duration_since(Instant::now()));
        }
        None
    }

    pub fn poll_paste(
        &mut self,
        editor: &AxEditor,
        input_revision: &AtomicUsize,
        observing_clicks: impl Fn() -> bool,
    ) -> io::Result<()> {
        #[cfg(not(feature = "gui"))]
        let _ = (editor, input_revision, observing_clicks);
        #[cfg(feature = "gui")]
        if let Some(pending) = &mut self.pending {
            let now = Instant::now();
            if now >= pending.next_check {
                let result = match (self.child.as_mut(), self.target.as_ref()) {
                    (Some(child), Some(target)) => {
                        if !target.can_paste(&observing_clicks) {
                            self.pending = None;
                            return self.reply_copied_only();
                        }
                        pending.poll(now, editor, child, target, input_revision, observing_clicks)
                    }
                    _ => Some(Err(io::ErrorKind::Interrupted.into())),
                };
                if let Some(result) = result {
                    self.pending = None;
                    return self.reply_to_paste(result);
                }
            }
        }
        Ok(())
    }

    #[cfg(feature = "gui")]
    fn reply_copied_only(&mut self) -> io::Result<()> {
        crate::runtime_log::write(
            "WARN",
            format_args!("Clipboard history copied without pasting: mouse observation unavailable"),
        );
        let reply = [
            HISTORY_PASTE_COPIED_ONLY.to_le_bytes(),
            self.generation.to_le_bytes(),
        ]
        .concat();
        match self.send(&reply) {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    }

    fn reply_to_paste(&mut self, result: io::Result<()>) -> io::Result<()> {
        let text = result
            .err()
            .map_or_else(String::new, |error| error.to_string());
        let text = &text.as_bytes()[..text.floor_char_boundary(2048)];
        let mut reply = Vec::with_capacity(8 + text.len());
        reply.extend_from_slice(&HISTORY_PASTE_REPLY.to_le_bytes());
        reply.extend_from_slice(&(text.len() as u32).to_le_bytes());
        reply.extend_from_slice(text);
        match self.send(&reply) {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    }

    pub fn dismiss(&mut self, foreground: Option<u32>) -> io::Result<()> {
        #[cfg(feature = "gui")]
        let was_pasting = self.pending.take().is_some();
        #[cfg(not(feature = "gui"))]
        let was_pasting = false;
        if let Some(child) = self.child.as_mut()
            && (was_pasting
                || foreground.is_some_and(|pid| self.origin == Some(pid) && child.id() != pid))
            && child.try_wait()?.is_none()
        {
            self.origin = None;
            #[cfg(feature = "gui")]
            {
                self.target = None;
            }
            match self.send(&DISMISS_HISTORY) {
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
                result => result?,
            }
        }
        Ok(())
    }

    fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        self.child
            .as_mut()
            .and_then(|child| child.stdin.as_mut())
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?
            .write_all(frame)
    }
}

#[cfg(feature = "gui")]
#[derive(Debug, PartialEq, Eq)]
struct HistoryTarget<T = Cf> {
    pid: i32,
    window: HistoryWindow<T>,
    field: Option<T>,
    document: Option<T>,
}

#[cfg(feature = "gui")]
impl<T> HistoryTarget<T> {
    fn can_paste(&self, observing_clicks: impl FnOnce() -> bool) -> bool {
        self.field.is_some() || observing_clicks()
    }
}

#[cfg(feature = "gui")]
#[derive(Debug, PartialEq, Eq)]
enum HistoryWindow<T> {
    Accessible(T),
    WindowServer(u32),
}

#[cfg(feature = "gui")]
fn app_is_frontmost(pid: i32) -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .is_some_and(|app| app.processIdentifier() == pid)
}

#[cfg(feature = "gui")]
fn focus_attribute(element: &Cf, attribute: &Cf) -> io::Result<Option<Cf>> {
    let mut value = NULL;
    let code = unsafe { AXUIElementCopyAttributeValue(element.get(), attribute.get(), &mut value) };
    focus_attribute_available(code, !value.is_null())?
        .then(|| Cf::take(value))
        .transpose()
}

#[cfg(feature = "gui")]
fn focus_attribute_available(code: i32, value_present: bool) -> io::Result<bool> {
    match code {
        0 => Ok(value_present),
        // AttributeUnsupported, NotImplemented, NoValue.
        -25205 | -25208 | -25212 => Ok(false),
        -25211 => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "macOS Accessibility is disabled for Typlo",
        )),
        code => Err(io::Error::other(format!(
            "macOS Accessibility returned {code}"
        ))),
    }
}

#[cfg(feature = "gui")]
fn unique_visible_window(pid: i32) -> Option<u32> {
    use objc2_core_foundation::{CFDictionary, CFNumber, CFString, CFType};
    use objc2_core_graphics::{
        CGWindowListCopyWindowInfo, CGWindowListOption, kCGWindowLayer, kCGWindowNumber,
        kCGWindowOwnerPID,
    };

    let windows = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        0,
    )?;
    // Core Graphics supplies an array of CF window dictionaries.
    let windows = unsafe { windows.cast_unchecked::<CFType>() };
    let mut candidates = windows.iter().filter_map(|window| {
        let dictionary = window.downcast::<CFDictionary>().ok()?;
        let dictionary = unsafe { dictionary.cast_unchecked::<CFType, CFType>() };
        let number = |key: &CFString| dictionary.get(key)?.downcast::<CFNumber>().ok()?.as_i64();
        if number(unsafe { kCGWindowOwnerPID })? != i64::from(pid)
            || number(unsafe { kCGWindowLayer })? != 0
        {
            return None;
        }
        u32::try_from(number(unsafe { kCGWindowNumber })?).ok()
    });
    let window = candidates.next()?;
    (window != 0 && candidates.next().is_none()).then_some(window)
}

#[cfg(feature = "gui")]
fn history_target(editor: &AxEditor, pid: i32) -> io::Result<HistoryTarget> {
    fn element_pid(element: &Cf) -> io::Result<i32> {
        let mut pid = 0;
        status(unsafe { AXUIElementGetPid(element.get(), &mut pid) })?;
        Ok(pid)
    }
    let application = Cf::take(unsafe { AXUIElementCreateApplication(pid) })?;
    let focused_field = || {
        if let Some(field) = focus_attribute(&application, &editor.focus_attribute)? {
            return Ok(Some(field));
        }
        focus_attribute(&editor.system, &editor.focus_attribute)
    };
    let field = focused_field()?;
    if let Some(field) = &field
        && element_pid(field)? != pid
    {
        return Err(crate::edit::paste_origin_changed());
    }
    let mut ax_window = None;
    if let Some(field) = &field {
        ax_window = focus_attribute(field, &Cf::string("AXWindow")?)?;
    }
    if ax_window.is_none() {
        ax_window = focus_attribute(&application, &Cf::string("AXFocusedWindow")?)?;
    }
    let (window, document) = if let Some(window) = ax_window {
        if element_pid(&window)? != pid {
            return Err(crate::edit::paste_origin_changed());
        }
        let document = if field.is_none() {
            focus_attribute(&window, &Cf::string("AXDocument")?)?
        } else {
            None
        };
        (HistoryWindow::Accessible(window), document)
    } else if let Some(window) = unique_visible_window(pid) {
        (HistoryWindow::WindowServer(window), None)
    } else {
        return Err(io::Error::other(
            "The foreground window could not be identified",
        ));
    };
    if field != focused_field()? || !app_is_frontmost(pid) {
        return Err(crate::edit::paste_origin_changed());
    }
    Ok(HistoryTarget {
        pid,
        window,
        field,
        document,
    })
}

#[cfg(feature = "gui")]
impl PendingPaste {
    fn poll(
        &mut self,
        now: Instant,
        editor: &AxEditor,
        child: &mut Child,
        original: &HistoryTarget,
        input_revision: &AtomicUsize,
        observing_clicks: impl FnOnce() -> bool,
    ) -> Option<io::Result<()>> {
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(_)) => return Some(Err(io::ErrorKind::Interrupted.into())),
            Err(error) => return Some(Err(error)),
        }
        let expected_input = self.input_revision;
        let activated = self.activated;
        self.poll_when_ready(
            now,
            || input_revision.load(Ordering::Acquire) == expected_input,
            || {
                if !activated
                    || !input::paste_modifiers_released()
                    || !app_is_frontmost(original.pid)
                {
                    return Ok(false);
                }
                let Ok(current) = history_target(editor, original.pid) else {
                    // The app can be frontmost before it has restored AX focus.
                    return Ok(false);
                };
                crate::edit::verify_paste_target(original, &current)?;
                Ok(true)
            },
            |version| {
                if child.try_wait()?.is_some() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                input::paste_to(original.pid, version, || {
                    app_is_frontmost(original.pid)
                        && original.can_paste(observing_clicks)
                        && input_revision.load(Ordering::Acquire) == expected_input
                })
            },
        )
    }

    fn poll_when_ready(
        &mut self,
        now: Instant,
        input_is_current: impl Fn() -> bool,
        ready: impl FnOnce() -> io::Result<bool>,
        paste: impl FnOnce(isize) -> io::Result<()>,
    ) -> Option<io::Result<()>> {
        if now >= self.deadline {
            return Some(Err(io::ErrorKind::TimedOut.into()));
        }
        if !input_is_current() {
            return Some(Err(crate::edit::paste_origin_changed()));
        }
        match ready() {
            Ok(true) if input_is_current() => Some(paste(self.version)),
            Ok(true) => Some(Err(crate::edit::paste_origin_changed())),
            Ok(false) => {
                self.next_check = self.deadline.min(now + PASTE_POLL_INTERVAL);
                None
            }
            Err(error) => Some(Err(error)),
        }
    }
}

#[cfg(test)]
#[test]
fn only_the_original_foreground_app_dismisses_an_unfocused_history() {
    use std::io::Read;
    use std::process::Command;

    let child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let child_pid = child.id();
    let origin = child_pid.saturating_add(1);
    let mut history = History {
        child: Some(child),
        origin: Some(origin),
        ..History::default()
    };
    history.dismiss(Some(child_pid)).unwrap();
    history.dismiss(Some(origin)).unwrap();

    let mut child = history.child.take().unwrap();
    drop(child.stdin.take());
    let mut commands = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut commands)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(commands, crate::unix_clipboard::DISMISS_HISTORY);
}

#[cfg(all(test, feature = "gui"))]
#[test]
fn unavailable_accessibility_attributes_are_distinct_from_disabled_access() {
    assert!(!focus_attribute_available(-25205, false).unwrap());
    assert!(!focus_attribute_available(-25208, false).unwrap());
    assert!(!focus_attribute_available(-25212, false).unwrap());
    assert!(focus_attribute_available(0, true).unwrap());
    assert_eq!(
        focus_attribute_available(-25211, false).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(focus_attribute_available(-25204, false).is_err());
}

#[cfg(all(test, feature = "gui"))]
#[test]
fn focused_window_can_be_verified_without_a_field() {
    use crate::edit::verify_paste_target;
    let target = |window, field, document| HistoryTarget {
        pid: 7,
        window,
        field,
        document,
    };
    let window = HistoryWindow::Accessible(0);
    assert!(
        verify_paste_target(
            &target(HistoryWindow::Accessible(0), None, Some(2)),
            &target(window, None, Some(2))
        )
        .is_ok()
    );
    assert!(
        verify_paste_target(
            &target(HistoryWindow::Accessible(0), None, Some(2)),
            &target(HistoryWindow::Accessible(0), None, Some(3))
        )
        .is_err()
    );
    let original = target(HistoryWindow::WindowServer(12), None, None);
    assert!(
        verify_paste_target(
            &original,
            &target(HistoryWindow::WindowServer(12), None, None)
        )
        .is_ok()
    );
    assert!(
        verify_paste_target(
            &original,
            &target(HistoryWindow::WindowServer(13), None, None)
        )
        .is_err()
    );
    let original = target(HistoryWindow::Accessible(0), Some(1), None);
    assert!(
        verify_paste_target(&original, &target(HistoryWindow::Accessible(0), None, None)).is_err()
    );
    assert!(
        verify_paste_target(
            &original,
            &target(HistoryWindow::Accessible(0), Some(2), None)
        )
        .is_err()
    );
}

#[cfg(all(test, feature = "gui"))]
#[test]
fn pending_paste_yields_until_ready_or_timed_out() {
    let now = Instant::now();
    let mut pending = PendingPaste {
        version: 17,
        input_revision: 42,
        activated: true,
        next_check: now,
        deadline: now + PASTE_TIMEOUT,
    };
    assert!(
        pending
            .poll_when_ready(
                now,
                || true,
                || Ok(false),
                |_| panic!("paste must wait for focus")
            )
            .is_none()
    );
    assert_eq!(pending.next_check, now + PASTE_POLL_INTERVAL);
    assert!(
        pending
            .poll_when_ready(
                pending.next_check,
                || true,
                || Err(crate::edit::paste_origin_changed()),
                |_| panic!("paste must never run in a different field"),
            )
            .unwrap()
            .is_err()
    );
    assert!(
        pending
            .poll_when_ready(
                pending.next_check,
                || true,
                || Ok(true),
                |version| {
                    assert_eq!(version, 17);
                    Ok(())
                }
            )
            .unwrap()
            .is_ok()
    );
    assert_eq!(
        pending
            .poll_when_ready(
                now + PASTE_TIMEOUT,
                || panic!("expired request must not check input"),
                || Ok(true),
                |_| panic!("paste expired")
            )
            .unwrap()
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
}

#[cfg(all(test, feature = "gui"))]
#[test]
fn pending_paste_never_dispatches_after_input_changes_during_focus_verification() {
    let now = Instant::now();
    let mut pending = PendingPaste {
        version: 17,
        input_revision: 42,
        activated: true,
        next_check: now,
        deadline: now + PASTE_TIMEOUT,
    };
    let unchanged = std::cell::Cell::new(true);
    assert!(
        pending
            .poll_when_ready(
                now,
                || unchanged.get(),
                || {
                    unchanged.set(false);
                    Ok(true)
                },
                |_| panic!("paste must not run after a new click or keypress"),
            )
            .unwrap()
            .is_err()
    );
}

#[cfg(all(test, feature = "gui"))]
#[test]
fn window_only_paste_copies_without_mouse_observation_before_or_during_handoff() {
    for start_observing in [false, true] {
        let child = std::process::Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let child_pid = child.id();
        let generation = 23;
        let mut history = History {
            child: Some(child),
            origin: Some(7),
            generation,
            target: Some(HistoryTarget {
                pid: 7,
                window: HistoryWindow::WindowServer(12),
                field: None,
                document: None,
            }),
            ..History::default()
        };
        history
            .request_paste(
                child_pid,
                HistoryPasteRequest::Prepare {
                    generation,
                    version: 17,
                },
                42,
                || start_observing,
            )
            .unwrap();

        let mut expected = Vec::new();
        if start_observing {
            assert!(history.pending.is_some());
            expected.extend(HISTORY_PASTE_PREPARED.to_le_bytes());
            expected.extend(generation.to_le_bytes());
        } else {
            assert!(history.pending.is_none());
        }

        // With the tap disabled, an unobserved click would leave the revision
        // unchanged. A window-only target must still never get a paste.
        history
            .request_paste(
                child_pid,
                HistoryPasteRequest::Activated { generation },
                42,
                || false,
            )
            .unwrap();
        assert!(history.pending.is_none());
        expected.extend(HISTORY_PASTE_COPIED_ONLY.to_le_bytes());
        expected.extend(generation.to_le_bytes());

        let mut child = history.child.take().unwrap();
        drop(child.stdin.take());
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, expected);
    }
}

#[cfg(all(test, feature = "gui"))]
#[test]
fn a_verified_field_can_still_receive_paste_without_mouse_observation() {
    let target = HistoryTarget {
        pid: 7,
        window: HistoryWindow::Accessible(12),
        field: Some(13),
        document: None,
    };
    assert!(target.can_paste(|| false));
}

#[cfg(all(test, feature = "gui"))]
#[test]
fn click_between_activation_and_delayed_child_reply_cancels_window_only_paste() {
    let child = std::process::Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let child_pid = child.id();
    let generation = 23;
    let mut history = History {
        child: Some(child),
        origin: Some(7),
        generation,
        target: Some(HistoryTarget {
            pid: 7,
            window: HistoryWindow::WindowServer(12),
            field: None,
            document: None,
        }),
        ..History::default()
    };

    let input = AtomicUsize::new(42);
    history
        .request_paste(
            child_pid,
            HistoryPasteRequest::Prepare {
                generation,
                version: 17,
            },
            input.load(Ordering::Acquire),
            || true,
        )
        .unwrap();
    assert!(!history.pending.as_ref().unwrap().activated);

    // The popup can now activate the original app. Before its activation
    // acknowledgement reaches the worker, the user clicks a different field.
    input.fetch_add(1, Ordering::AcqRel);
    std::thread::sleep(Duration::from_millis(20));
    history
        .request_paste(
            child_pid,
            HistoryPasteRequest::Activated { generation },
            input.load(Ordering::Acquire),
            || true,
        )
        .unwrap();
    let pending = history.pending.as_mut().unwrap();
    assert!(pending.activated);
    assert_eq!(pending.input_revision, 42);
    let baseline = pending.input_revision;
    assert!(
        pending
            .poll_when_ready(
                Instant::now(),
                || input.load(Ordering::Acquire) == baseline,
                || panic!("the click must be noticed before verifying the window"),
                |_| panic!("paste must never go to the newly clicked field"),
            )
            .unwrap()
            .is_err()
    );

    let mut child = history.child.take().unwrap();
    drop(child.stdin.take());
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    assert_eq!(
        result.stdout,
        [
            HISTORY_PASTE_PREPARED.to_le_bytes(),
            generation.to_le_bytes()
        ]
        .concat()
    );
}

#[cfg(all(test, feature = "gui"))]
#[test]
fn escape_cancels_a_waiting_paste_even_if_the_original_app_is_not_focused() {
    let child = std::process::Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let now = Instant::now();
    let mut history = History {
        origin: Some(child.id().saturating_add(1)),
        child: Some(child),
        pending: Some(PendingPaste {
            version: 17,
            input_revision: 42,
            activated: true,
            next_check: now + PASTE_POLL_INTERVAL,
            deadline: now + PASTE_TIMEOUT,
        }),
        ..History::default()
    };

    history.dismiss(None).unwrap();
    assert!(history.poll_interval().is_none());
    let mut child = history.child.take().unwrap();
    drop(child.stdin.take());
    let mut frame = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut frame)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(frame, DISMISS_HISTORY);
}
