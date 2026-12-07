use super::AxEditor;
#[cfg(feature = "gui")]
use super::{AXUIElementCreateApplication, AXUIElementGetPid, Cf, input, status};
use crate::unix_clipboard::{DISMISS_HISTORY, HISTORY_PASTE_REPLY, history_command};
#[cfg(feature = "gui")]
use std::time::Instant;
use std::{
    io::{self, Read, Write},
    path::Path,
    process::{Child, Stdio},
    time::Duration,
};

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
        request_paste: impl Fn(u32, u32, isize) + Send + 'static,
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
        self.generation = (self.generation % (u32::MAX - 2)) + 1;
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
                let mut frame = [0; 12];
                while output.read_exact(&mut frame).is_ok() {
                    let generation = u32::from_le_bytes(frame[..4].try_into().unwrap());
                    let version = i64::from_le_bytes(frame[4..].try_into().unwrap());
                    if let Ok(version) = isize::try_from(version) {
                        request_paste(pid, generation, version);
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
        generation: u32,
        version: isize,
    ) -> io::Result<()> {
        if generation != self.generation
            || self
                .child
                .as_ref()
                .is_none_or(|child| child.id() != child_pid)
        {
            return Ok(());
        }
        #[cfg(feature = "gui")]
        {
            if self.target.is_none() {
                return self.reply_to_paste(Err(io::Error::other(crate::locale::text(
                    "rust.errors.originUnavailable",
                    "The original window is unavailable",
                ))));
            }
            if self.pending.is_none() {
                let now = Instant::now();
                self.pending = Some(PendingPaste {
                    version,
                    next_check: now + PASTE_POLL_INTERVAL,
                    deadline: now + PASTE_TIMEOUT,
                });
            }
            Ok(())
        }
        #[cfg(not(feature = "gui"))]
        {
            let _ = version;
            self.reply_to_paste(Err(io::ErrorKind::Unsupported.into()))
        }
    }

    pub fn poll_interval(&self) -> Option<Duration> {
        #[cfg(feature = "gui")]
        if let Some(pending) = &self.pending {
            return Some(pending.next_check.saturating_duration_since(Instant::now()));
        }
        None
    }

    pub fn poll_paste(&mut self, editor: &AxEditor) -> io::Result<()> {
        #[cfg(not(feature = "gui"))]
        let _ = editor;
        #[cfg(feature = "gui")]
        if let Some(pending) = &mut self.pending {
            let now = Instant::now();
            if now >= pending.next_check {
                let result = match (self.child.as_mut(), self.target.as_ref()) {
                    (Some(child), Some(target)) => pending.poll(now, editor, child, target),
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
struct HistoryTarget {
    pid: i32,
    window: Cf,
    field: Cf,
}

#[cfg(feature = "gui")]
fn app_is_frontmost(pid: i32) -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .is_some_and(|app| app.processIdentifier() == pid)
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
        editor
            .read(&application, &editor.focus_attribute)
            .or_else(|_| editor.read(&editor.system, &editor.focus_attribute))
            .map_err(|error| io::Error::other(format!("Focused element: {error}")))
    };
    let field = focused_field()?;
    if element_pid(&field)? != pid {
        return Err(crate::edit::paste_origin_changed());
    }
    // The focused element's window is available even in apps that omit
    // AXFocusedWindow on their application object.
    let window = editor
        .read(&field, &Cf::string("AXWindow")?)
        .or_else(|_| editor.read(&application, &Cf::string("AXFocusedWindow")?))
        .map_err(|error| io::Error::other(format!("Focused window: {error}")))?;
    if element_pid(&window)? != pid || field != focused_field()? || !app_is_frontmost(pid) {
        return Err(crate::edit::paste_origin_changed());
    }
    Ok(HistoryTarget { pid, window, field })
}

#[cfg(feature = "gui")]
impl PendingPaste {
    fn poll(
        &mut self,
        now: Instant,
        editor: &AxEditor,
        child: &mut Child,
        original: &HistoryTarget,
    ) -> Option<io::Result<()>> {
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(_)) => return Some(Err(io::ErrorKind::Interrupted.into())),
            Err(error) => return Some(Err(error)),
        }
        self.poll_when_ready(
            now,
            || {
                if !input::paste_modifiers_released() || !app_is_frontmost(original.pid) {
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
                input::paste_to(original.pid, version)
            },
        )
    }

    fn poll_when_ready(
        &mut self,
        now: Instant,
        ready: impl FnOnce() -> io::Result<bool>,
        paste: impl FnOnce(isize) -> io::Result<()>,
    ) -> Option<io::Result<()>> {
        if now >= self.deadline {
            return Some(Err(io::ErrorKind::TimedOut.into()));
        }
        match ready() {
            Ok(true) => Some(paste(self.version)),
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
fn pending_paste_yields_until_ready_or_timed_out() {
    let now = Instant::now();
    let mut pending = PendingPaste {
        version: 17,
        next_check: now,
        deadline: now + PASTE_TIMEOUT,
    };
    assert!(
        pending
            .poll_when_ready(now, || Ok(false), |_| panic!("paste must wait for focus"))
            .is_none()
    );
    assert_eq!(pending.next_check, now + PASTE_POLL_INTERVAL);
    assert!(
        pending
            .poll_when_ready(
                pending.next_check,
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
