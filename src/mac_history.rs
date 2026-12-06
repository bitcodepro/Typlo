use super::AxEditor;
#[cfg(feature = "gui")]
use super::{AXUIElementGetPid, Cf, input, status};
use crate::unix_clipboard::{DISMISS_HISTORY, HISTORY_PASTE_REPLY, history_command};
#[cfg(feature = "gui")]
use std::time::{Duration, Instant};
use std::{
    io::{self, Read, Write},
    path::Path,
    process::{Child, Stdio},
};

#[derive(Default)]
pub(super) struct History {
    child: Option<Child>,
    origin: Option<u32>,
    generation: u32,
    #[cfg(feature = "gui")]
    target: Option<HistoryTarget>,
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
                .and_then(|pid| history_target(editor, pid).ok()),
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
            self.target = opening.target;
        }
        self.origin = pid;
        self.generation = (self.generation % (u32::MAX - 2)) + 1;
        let origin = pid.map(|pid| [self.generation, pid]);
        if open {
            let [generation, pid] = origin.unwrap_or_default();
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

    pub fn paste(
        &mut self,
        editor: &AxEditor,
        child_pid: u32,
        generation: u32,
        version: isize,
    ) -> io::Result<()> {
        let Some(child) = self.child.as_mut().filter(|child| child.id() == child_pid) else {
            return Ok(());
        };
        #[cfg(not(feature = "gui"))]
        let result: io::Result<()> = {
            let _ = (editor, child, generation, version);
            Err(io::Error::from(io::ErrorKind::Unsupported))
        };
        #[cfg(feature = "gui")]
        let result = if generation != self.generation {
            Err(crate::edit::paste_origin_changed())
        } else if let Some(original) = self.target.as_ref() {
            paste_history(editor, original, version, child)
        } else {
            Err(io::Error::other(crate::locale::text(
                "rust.errors.originUnavailable",
                "The original window is unavailable",
            )))
        };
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

    pub fn dismiss_if_unfocused(&mut self, foreground: u32) -> io::Result<()> {
        if self.origin == Some(foreground)
            && let Some(child) = self.child.as_mut()
            && child.id() != foreground
            && child.try_wait()?.is_none()
        {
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
fn history_target(editor: &AxEditor, pid: i32) -> io::Result<HistoryTarget> {
    fn element_pid(element: &Cf) -> io::Result<i32> {
        let mut pid = 0;
        status(unsafe { AXUIElementGetPid(element.get(), &mut pid) })?;
        Ok(pid)
    }
    let application = editor.read(&editor.system, &editor.application)?;
    if element_pid(&application)? != pid {
        return Err(crate::edit::paste_origin_changed());
    }
    let window_attribute = Cf::string("AXFocusedWindow")?;
    let window = editor.read(&application, &window_attribute)?;
    let field = editor.read(&editor.system, &editor.focus_attribute)?;
    if element_pid(&window)? != pid
        || element_pid(&field)? != pid
        || window != editor.read(&application, &window_attribute)?
        || field != editor.read(&editor.system, &editor.focus_attribute)?
    {
        return Err(crate::edit::paste_origin_changed());
    }
    Ok(HistoryTarget { pid, window, field })
}

#[cfg(feature = "gui")]
fn paste_history(
    editor: &AxEditor,
    original: &HistoryTarget,
    version: isize,
    child: &mut Child,
) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(1200);
    let workspace = objc2_app_kit::NSWorkspace::sharedWorkspace();
    loop {
        if child.try_wait()?.is_some() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if workspace
            .frontmostApplication()
            .is_some_and(|app| app.processIdentifier() == original.pid)
            && input::paste_modifiers_released()
        {
            let current = history_target(editor, original.pid)
                .map_err(|_| crate::edit::paste_origin_changed())?;
            crate::edit::verify_paste_target(original, &current)?;
            if child.try_wait()?.is_some() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            return input::paste_to(original.pid, version);
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::Interrupted.into());
        }
        std::thread::sleep(Duration::from_millis(8));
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
    history.dismiss_if_unfocused(child_pid).unwrap();
    history.dismiss_if_unfocused(origin).unwrap();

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
