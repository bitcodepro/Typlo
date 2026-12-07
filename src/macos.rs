use crate::{
    config,
    edit::{Editor, Session, Snapshot},
    layout::{self, Language},
};
use std::{
    ffi::c_void,
    io,
    ops::Range,
    path::{Path, PathBuf},
    ptr::{self, NonNull},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "mac_drawing.rs"]
mod drawing;
#[path = "mac_history.rs"]
mod history;
#[path = "mac_input.rs"]
mod input;
#[path = "mac_tray.rs"]
mod tray;

type Raw = *const c_void;
const NULL: Raw = ptr::null();
const MAX_UNITS: usize = 60_000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CfRange {
    location: isize,
    length: isize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(value: Raw) -> Raw;
    fn CFRelease(value: Raw);
    fn CFEqual(first: Raw, second: Raw) -> u8;
    fn CFGetTypeID(value: Raw) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFStringGetLength(value: Raw) -> isize;
    fn CFStringGetCharacters(value: Raw, range: CfRange, buffer: *mut u16);
    fn CFStringCreateWithCharacters(allocator: Raw, characters: *const u16, length: isize) -> Raw;
    fn CFArrayGetCount(value: Raw) -> isize;
    fn CFArrayGetValueAtIndex(value: Raw, index: isize) -> Raw;
    fn CFBooleanGetValue(value: Raw) -> u8;
    fn CFDataGetBytePtr(value: Raw) -> *const u8;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateSystemWide() -> Raw;
    #[cfg(feature = "gui")]
    fn AXUIElementCreateApplication(pid: i32) -> Raw;
    fn AXUIElementGetPid(element: Raw, pid: *mut i32) -> i32;
    fn AXUIElementSetMessagingTimeout(element: Raw, timeout: f32) -> i32;
    fn AXUIElementCopyAttributeValue(element: Raw, name: Raw, result: *mut Raw) -> i32;
    fn AXUIElementIsAttributeSettable(element: Raw, name: Raw, result: *mut u8) -> i32;
    fn AXUIElementSetAttributeValue(element: Raw, name: Raw, value: Raw) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueCreate(kind: i32, value: *const c_void) -> Raw;
    fn AXValueGetValue(value: Raw, kind: i32, result: *mut c_void) -> u8;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn TISCreateInputSourceList(properties: Raw, include_all: u8) -> Raw;
    fn TISCopyCurrentKeyboardInputSource() -> Raw;
    fn TISGetInputSourceProperty(source: Raw, property: Raw) -> Raw;
    fn TISSelectInputSource(source: Raw) -> i32;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const u8,
        key: u16,
        action: u16,
        modifiers: u32,
        keyboard: u32,
        options: u32,
        dead: *mut u32,
        capacity: usize,
        length: *mut usize,
        output: *mut u16,
    ) -> i32;

    static kTISPropertyInputSourceID: Raw;
    static kTISPropertyLocalizedName: Raw;
    static kTISPropertyInputSourceLanguages: Raw;
    static kTISPropertyInputSourceIsSelectCapable: Raw;
    static kTISPropertyInputSourceCategory: Raw;
    static kTISCategoryKeyboardInputSource: Raw;
    static kTISPropertyUnicodeKeyLayoutData: Raw;
}

#[link(name = "proc")]
unsafe extern "C" {
    fn proc_name(pid: i32, output: *mut c_void, size: u32) -> i32;
}

#[derive(Debug)]
struct Cf(NonNull<c_void>);

impl Cf {
    fn take(value: Raw) -> io::Result<Self> {
        NonNull::new(value.cast_mut())
            .map(Self)
            .ok_or_else(unsupported)
    }

    fn get(&self) -> Raw {
        self.0.as_ptr()
    }

    fn string(text: &str) -> io::Result<Self> {
        let data: Vec<_> = text.encode_utf16().collect();
        Self::take(unsafe {
            CFStringCreateWithCharacters(NULL, data.as_ptr(), data.len() as isize)
        })
    }
}

impl Clone for Cf {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.get()) };
        Self(self.0)
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.get()) };
    }
}

impl PartialEq for Cf {
    fn eq(&self, other: &Self) -> bool {
        unsafe { CFEqual(self.get(), other.get()) != 0 }
    }
}

impl Eq for Cf {}

fn units(value: Raw) -> io::Result<Vec<u16>> {
    if value.is_null() || unsafe { CFGetTypeID(value) != CFStringGetTypeID() } {
        return Err(unsupported());
    }
    let size = unsafe { CFStringGetLength(value) };
    if !(0..=MAX_UNITS as isize).contains(&size) {
        return Err(unsupported());
    }
    let mut data = vec![0; size as usize];
    if size != 0 {
        unsafe {
            CFStringGetCharacters(
                value,
                CfRange {
                    location: 0,
                    length: size,
                },
                data.as_mut_ptr(),
            )
        };
    }
    Ok(data)
}

fn string(value: Raw) -> io::Result<String> {
    String::from_utf16(&units(value)?).map_err(io::Error::other)
}

fn id(value: Raw) -> io::Result<String> {
    string(unsafe { TISGetInputSourceProperty(value, kTISPropertyInputSourceID) })
}

fn locale(source: Raw) -> u16 {
    let languages = unsafe { TISGetInputSourceProperty(source, kTISPropertyInputSourceLanguages) };
    if languages.is_null() || unsafe { CFArrayGetCount(languages) } == 0 {
        return 0;
    }
    let language = string(unsafe { CFArrayGetValueAtIndex(languages, 0) }).unwrap_or_default();
    match language.split(['-', '_']).next().unwrap_or_default() {
        "en" => 0x409,
        "ru" => 0x419,
        "uk" => 0x422,
        "fr" => 0x40c,
        "es" => 0x40a,
        "it" => 0x410,
        "de" => 0x407,
        "pt" => 0x416,
        _ => 0,
    }
}

struct Keyboard {
    sources: Cf,
    groups: Vec<(isize, String, Language)>,
}

impl Keyboard {
    fn load() -> io::Result<Self> {
        let sources = Cf::take(unsafe { TISCreateInputSourceList(NULL, 0) })?;
        let count = unsafe { CFArrayGetCount(sources.get()) }.min(256);
        let mut groups = Vec::new();
        for index in 0..count {
            let source = unsafe { CFArrayGetValueAtIndex(sources.get(), index) };
            let category =
                unsafe { TISGetInputSourceProperty(source, kTISPropertyInputSourceCategory) };
            if category.is_null()
                || unsafe { CFEqual(category, kTISCategoryKeyboardInputSource) } == 0
            {
                continue;
            }
            let select = unsafe {
                TISGetInputSourceProperty(source, kTISPropertyInputSourceIsSelectCapable)
            };
            if select.is_null() || unsafe { CFBooleanGetValue(select) } == 0 {
                continue;
            }
            let source_id = id(source)?;
            let language = Language::mac(&source_id, locale(source));
            let Language::Mac { id: key, .. } = language else {
                unreachable!()
            };
            let name =
                string(unsafe { TISGetInputSourceProperty(source, kTISPropertyLocalizedName) })
                    .unwrap_or_else(|_| source_id.clone());
            let mapping = keyboard_map(source);
            layout::register_mac_layout(
                key,
                &source_id,
                name,
                mapping
                    .as_ref()
                    .map(|[normal, shift]| (normal.as_str(), shift.as_str())),
            );
            groups.push((index, source_id, language));
        }
        Ok(Self { sources, groups })
    }

    fn current(&self) -> Option<Language> {
        let source = Cf::take(unsafe { TISCopyCurrentKeyboardInputSource() }).ok()?;
        let source = id(source.get()).ok()?;
        self.groups
            .iter()
            .find_map(|(_, name, language)| (*name == source).then_some(*language))
    }

    fn installed_cycle(&self, configured: &[Language]) -> Vec<Language> {
        let mut cycle = Vec::new();
        for &wanted in configured {
            let matching = self.groups.iter().find(|(_, _, installed)| {
                *installed == wanted
                    || (!matches!(wanted, Language::Mac { .. })
                        && wanted.dictionary_index().is_some()
                        && wanted.dictionary_index() == installed.dictionary_index())
            });
            if let Some((_, _, installed)) = matching
                && !cycle.contains(installed)
            {
                cycle.push(*installed);
            }
        }
        cycle
    }

    fn select(&self, language: Language) -> io::Result<()> {
        let (index, _, _) = self
            .groups
            .iter()
            .find(|(_, _, group)| *group == language)
            .ok_or_else(|| io::Error::other("Requested macOS input source is unavailable"))?;
        let source = unsafe { CFArrayGetValueAtIndex(self.sources.get(), *index) };
        let code = unsafe { TISSelectInputSource(source) };
        if code != 0 {
            return Err(io::Error::other(format!(
                "TISSelectInputSource returned {code}"
            )));
        }
        Ok(())
    }
}

fn keyboard_map(source: Raw) -> Option<[String; 2]> {
    const PHYSICAL: [u16; 48] = [
        50, 18, 19, 20, 21, 23, 22, 26, 28, 25, 29, 27, 24, 12, 13, 14, 15, 17, 16, 32, 34, 31, 35,
        33, 30, 0, 1, 2, 3, 5, 4, 38, 40, 37, 41, 39, 6, 7, 8, 9, 11, 45, 46, 43, 47, 44, 42, 10,
    ];
    let data = unsafe { TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData) };
    if data.is_null() {
        return None;
    }
    let data = unsafe { CFDataGetBytePtr(data) };
    if data.is_null() {
        return None;
    }
    let keyboard = u32::from(unsafe { LMGetKbdType() });
    Some([0, 2].map(|modifiers| {
        PHYSICAL
            .into_iter()
            .map(|key| {
                let mut output = [0; 4];
                let (mut dead, mut length) = (0, 0);
                let status = unsafe {
                    UCKeyTranslate(
                        data,
                        key,
                        3,
                        modifiers,
                        keyboard,
                        1,
                        &mut dead,
                        4,
                        &mut length,
                        output.as_mut_ptr(),
                    )
                };
                if status == 0 && (1..=2).contains(&length) {
                    char::decode_utf16(output[..length].iter().copied())
                        .next()
                        .and_then(Result::ok)
                        .unwrap_or('\0')
                } else {
                    '\0'
                }
            })
            .collect()
    }))
}

pub fn available_layouts() -> io::Result<Vec<Language>> {
    type Cached = Mutex<Option<(Instant, Vec<Language>)>>;
    static CACHE: LazyLock<Cached> = LazyLock::new(Mutex::default);
    let mut cached = CACHE
        .lock()
        .map_err(|_| io::Error::other("macOS layout cache unavailable"))?;
    if let Some((read, layouts)) = &*cached
        && read.elapsed() < Duration::from_secs(2)
    {
        return Ok(layouts.clone());
    }
    let layouts: Vec<_> = Keyboard::load()?
        .groups
        .into_iter()
        .map(|(_, _, language)| language)
        .collect();
    *cached = Some((Instant::now(), layouts.clone()));
    Ok(layouts)
}

pub fn active_layout() -> io::Result<Option<Language>> {
    Ok(Keyboard::load()?.current())
}

pub fn set_layout(value: &str) -> io::Result<()> {
    let keyboard = Keyboard::load()?;
    let groups: Vec<_> = keyboard
        .groups
        .iter()
        .map(|(_, _, language)| *language)
        .collect();
    let target = target(value, &groups, keyboard.current())?;
    keyboard.select(target)
}

fn target(value: &str, groups: &[Language], active: Option<Language>) -> io::Result<Language> {
    if value == "toggle" {
        return layout::next_language(groups, active).ok_or_else(unsupported);
    }
    let index = match value {
        "en" => 0,
        "ru" => 1,
        "ua" | "uk" => 2,
        _ => return Err(unsupported()),
    };
    groups
        .iter()
        .copied()
        .find(|layout| layout.dictionary_index() == Some(index))
        .ok_or_else(unsupported)
}

struct InterruptedInsertion<T> {
    start: usize,
    confirmed: Snapshot<T>,
    sent: Snapshot<T>,
}

impl<T: Clone + Eq> InterruptedInsertion<T> {
    fn inserted_range(&self, current: &Snapshot<T>) -> Option<Range<usize>> {
        // The recorded caret bounds the inserted prefix even after the user
        // clicks back into the original field.
        [&self.confirmed, &self.sent]
            .into_iter()
            .find(|recorded| {
                current.target == recorded.target && current.document == recorded.document
            })
            .map(|recorded| self.start..recorded.selection.start)
    }

    fn undo(
        editor: &mut impl Editor<Target = T>,
        session: &mut Session<T>,
        pending: &mut Option<Self>,
    ) -> io::Result<()> {
        if let Some(recovery) = pending.as_ref() {
            let current = editor.snapshot()?;
            if current.target == recovery.confirmed.target {
                if let Some(range) = recovery.inserted_range(&current) {
                    if !range.is_empty() {
                        let mut expected = current.clone();
                        expected.document.drain(range.clone());
                        expected.selection = range.start..range.start;
                        editor.replace(&current, range, &[])?;
                        if editor.snapshot()? != expected {
                            return Err(io::Error::other("The editor did not confirm Undo"));
                        }
                    }
                    *pending = None;
                    return Ok(());
                }

                *pending = None;
                if session.undo(editor)? {
                    return Ok(());
                }
                return Err(io::Error::other(crate::locale::text(
                    "rust.snippet.undoChanged",
                    "The original text changed. Typlo could not safely undo the partial insertion.",
                )));
            }
        }
        session.undo(editor).map(|_| ())
    }
}

struct AxEditor {
    system: Cf,
    focus_attribute: Cf,
    application: Cf,
    role: Cf,
    subrole: Cf,
    value: Cf,
    range: Cf,
    selection: Cf,
    guard: Option<(Arc<AtomicUsize>, usize)>,
    recent: Option<String>,
    lease: Option<input::EditLease>,
    interrupted_insertion: Option<InterruptedInsertion<Cf>>,
}

impl AxEditor {
    fn new() -> io::Result<Self> {
        if unsafe { AXIsProcessTrusted() } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Allow Typlo in macOS Accessibility settings",
            ));
        }
        let system = Cf::take(unsafe { AXUIElementCreateSystemWide() })?;
        status(unsafe { AXUIElementSetMessagingTimeout(system.get(), 0.15) })?;
        Ok(Self {
            system,
            focus_attribute: Cf::string("AXFocusedUIElement")?,
            application: Cf::string("AXFocusedApplication")?,
            role: Cf::string("AXRole")?,
            subrole: Cf::string("AXSubrole")?,
            value: Cf::string("AXValue")?,
            range: Cf::string("AXSelectedTextRange")?,
            selection: Cf::string("AXSelectedText")?,
            guard: None,
            recent: None,
            lease: None,
            interrupted_insertion: None,
        })
    }

    fn read(&self, element: &Cf, attribute: &Cf) -> io::Result<Cf> {
        let mut value = NULL;
        status(unsafe {
            AXUIElementCopyAttributeValue(element.get(), attribute.get(), &mut value)
        })?;
        Cf::take(value)
    }

    fn quiet(&self) -> bool {
        self.guard
            .as_ref()
            .is_none_or(|(current, expected)| current.load(Ordering::Acquire) == *expected)
    }

    fn can_set(&self, target: &Cf, attribute: &Cf) -> bool {
        let mut writable = 0;
        (unsafe { AXUIElementIsAttributeSettable(target.get(), attribute.get(), &mut writable) })
            == 0
            && writable != 0
    }

    fn wait_for_edit(&mut self, expected: &Snapshot<Cf>, before: &Snapshot<Cf>) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_millis(75);
        loop {
            if !self.lease.as_ref().is_none_or(input::EditLease::quiet) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let current = self.snapshot()?;
            if current == *expected {
                return Ok(());
            }
            if current != *before || Instant::now() >= deadline {
                return Err(io::ErrorKind::Interrupted.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn undo(&mut self, session: &mut Session<Cf>) -> io::Result<()> {
        let mut pending = self.interrupted_insertion.take();
        let result = InterruptedInsertion::undo(self, session, &mut pending);
        if self.interrupted_insertion.is_none() {
            self.interrupted_insertion = pending;
        }
        result
    }

    fn set_range(&self, target: &Cf, range: Range<usize>) -> io::Result<()> {
        let location = isize::try_from(range.start).map_err(io::Error::other)?;
        let length = isize::try_from(range.len()).map_err(io::Error::other)?;
        let range = CfRange { location, length };
        let value = Cf::take(unsafe { AXValueCreate(4, (&range as *const CfRange).cast()) })?;
        status(unsafe { AXUIElementSetAttributeValue(target.get(), self.range.get(), value.get()) })
    }

    fn pid(&self) -> io::Result<i32> {
        let application = self.read(&self.system, &self.application)?;
        let mut pid = 0;
        status(unsafe { AXUIElementGetPid(application.get(), &mut pid) })?;
        Ok(pid)
    }

    fn process(&self) -> io::Result<String> {
        process_name(self.pid()?)
    }
}

fn process_name(pid: i32) -> io::Result<String> {
    let mut bytes = [0; 256];
    let written = unsafe { proc_name(pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
    if written <= 0 {
        return Ok(String::new());
    }
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

impl Editor for AxEditor {
    type Target = Cf;

    fn begin_operation(&mut self) {
        self.lease = None;
    }

    fn snapshot(&mut self) -> io::Result<Snapshot<Cf>> {
        if !self.quiet() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let target = self.read(&self.system, &self.focus_attribute)?;
        let role = string(self.read(&target, &self.role)?.get())?;
        let subrole = self
            .read(&target, &self.subrole)
            .and_then(|value| string(value.get()))
            .unwrap_or_default();
        if !matches!(
            role.as_str(),
            "AXTextField" | "AXTextArea" | "AXSearchField"
        ) || subrole == "AXSecureTextField"
        {
            return Err(unsupported());
        }
        if !self.can_set(&target, &self.selection) && !self.can_set(&target, &self.range) {
            return Err(unsupported());
        }
        let document = units(self.read(&target, &self.value)?.get())?;
        let range = self.read(&target, &self.range)?;
        let mut value = CfRange::default();
        if unsafe {
            CFGetTypeID(range.get()) != AXValueGetTypeID()
                || AXValueGetValue(range.get(), 4, (&mut value as *mut CfRange).cast()) == 0
        } || value.location < 0
            || value.length < 0
        {
            return Err(unsupported());
        }
        let start = value.location as usize;
        let end = start
            .checked_add(value.length as usize)
            .ok_or_else(unsupported)?;
        let selection = start..end;
        if end > document.len() || self.read(&self.system, &self.focus_attribute)? != target {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(Snapshot {
            target,
            document,
            selection,
        })
    }

    fn replace(
        &mut self,
        expected: &Snapshot<Cf>,
        range: Range<usize>,
        replacement: &[u16],
    ) -> io::Result<()> {
        if self.snapshot()? != *expected {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let writes_selection = self.can_set(&expected.target, &self.selection);
        let events = if writes_selection {
            None
        } else {
            Some(input::replacement_events(replacement)?)
        };
        let multi_event = events.as_ref().is_some_and(|events| events.len() > 1);
        if multi_event && !range.is_empty() {
            return Err(io::Error::other(
                "This field cannot safely replace the selection with a long snippet. Clear the selection or insert the snippet at the cursor.",
            ));
        }
        let moved = range != expected.selection;
        if self.guard.is_some() {
            self.lease = Some(input::EditLease::acquire()?);
        } else if moved {
            return Err(unsupported());
        }
        let result = (|| {
            if self.snapshot()? != *expected
                || !self.lease.as_ref().is_none_or(input::EditLease::quiet)
            {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut selected = expected.clone();
            selected.selection = range.clone();
            if moved {
                self.set_range(&expected.target, range.clone())?;
            }
            if let Some(events) = events {
                self.wait_for_edit(&selected, expected)?;
                let pid = self.pid()?;
                let mut target_pid = 0;
                status(unsafe { AXUIElementGetPid(expected.target.get(), &mut target_pid) })?;
                if target_pid != pid {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let mut recovery = None;
                let result = (|| {
                    for event in events {
                        if self.snapshot()? != selected
                            || !input::paste_modifiers_released()
                            || !self.lease.as_ref().is_none_or(input::EditLease::quiet)
                        {
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                        let mut after = selected.clone();
                        after
                            .document
                            .splice(selected.selection.clone(), event.text.iter().copied());
                        let caret = selected.selection.start + event.text.len();
                        after.selection = caret..caret;
                        if multi_event {
                            recovery = Some(InterruptedInsertion {
                                start: range.start,
                                confirmed: selected.clone(),
                                sent: after.clone(),
                            });
                        }
                        event.post(pid);
                        self.wait_for_edit(&after, &selected)?;
                        selected = after;
                    }
                    Ok(())
                })();
                if result.is_err()
                    && let Some(recovery) = recovery
                {
                    self.interrupted_insertion = Some(recovery);
                    return Err(io::Error::other(
                        "Snippet insertion stopped. Return to the original field and use Typlo Undo to remove the inserted part.",
                    ));
                }
                result
            } else {
                if self.snapshot()? != selected
                    || !self.lease.as_ref().is_none_or(input::EditLease::quiet)
                {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let value = Cf::take(unsafe {
                    CFStringCreateWithCharacters(
                        NULL,
                        replacement.as_ptr(),
                        replacement.len() as isize,
                    )
                })?;
                status(unsafe {
                    AXUIElementSetAttributeValue(
                        expected.target.get(),
                        self.selection.get(),
                        value.get(),
                    )
                })
            }
        })();
        if result.is_ok()
            && expected.document.get(range.clone()) != Some(replacement)
            && self
                .interrupted_insertion
                .as_ref()
                .is_some_and(|recovery| recovery.confirmed.target == expected.target)
        {
            self.interrupted_insertion = None;
        }
        if result.is_err()
            && moved
            && self.snapshot().is_ok_and(|snapshot| {
                snapshot.target == expected.target
                    && snapshot.document == expected.document
                    && snapshot.selection == range
            })
        {
            let _ = self.set_range(&expected.target, expected.selection.clone());
        }
        result
    }

    fn recent_range(&self, expected: &Snapshot<Cf>) -> Option<Range<usize>> {
        crate::typing::verified_recent_word(
            &expected.document,
            expected.selection.end,
            self.recent.as_deref()?,
        )
    }

    fn move_caret(&mut self, expected: &Snapshot<Cf>, caret: usize) -> io::Result<()> {
        if self.snapshot()? != *expected || self.lease.is_none() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.set_range(&expected.target, caret..caret)
    }
}

pub fn convert(profile: &Path, requested: &str) -> io::Result<()> {
    let keyboard = Keyboard::load()?;
    let settings = config::load(profile)?;
    let groups: Vec<_> = settings
        .cycle
        .iter()
        .copied()
        .filter(|language| {
            keyboard
                .groups
                .iter()
                .any(|(_, _, installed)| installed == language)
        })
        .collect();
    let mut editor = AxEditor::new()?;
    let mut session = Session::default();
    let current = keyboard.current();
    let language = if requested == "toggle" {
        session.convert(&mut editor, &groups, current)?
    } else {
        session.convert_to(&mut editor, target(requested, &groups, current)?, current)?
    };
    if settings.switch_layout
        && let Some(language) = language
    {
        keyboard.select(language)?;
    }
    Ok(())
}

pub fn run(profile: &Path) -> io::Result<()> {
    run_managed(profile, None)
}

pub fn run_managed(profile: &Path, ready: Option<&Path>) -> io::Result<()> {
    crate::runtime_log::initialize(profile, "resident");
    let instance = crate::unix_desktop::instance(profile)?;
    input::run(profile, ready, instance.signal.clone())
}

pub(crate) fn frontmost_process() -> io::Result<String> {
    let app = objc2_app_kit::NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .ok_or_else(|| io::Error::other("No foreground application"))?;
    process_name(app.processIdentifier())
}

pub(crate) fn saved_screenshot_folder() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Pictures").join("Typlo"))
        .ok_or_else(|| io::Error::other("Home directory unavailable"))
}

pub(crate) fn latest_saved_screenshot() -> io::Result<Option<PathBuf>> {
    let entries = match std::fs::read_dir(saved_screenshot_folder()?) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut latest = None;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_file()
            && name.to_str().is_some_and(|name| {
                name.strip_prefix("Typlo-")
                    .and_then(|name| name.strip_suffix(".jpg"))
                    .is_some_and(|stamp| {
                        stamp.len() == 32 && stamp.bytes().all(|byte| byte.is_ascii_digit())
                    })
            })
            && latest.as_ref().is_none_or(|(previous, _)| &name > previous)
        {
            latest = Some((name, entry.path()));
        }
    }
    Ok(latest.map(|(_, path)| path))
}

pub(crate) fn history_origin() -> Option<[u32; 2]> {
    let app = objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication()?;
    let pid = u32::try_from(app.processIdentifier()).ok()?;
    (pid != 0 && pid != std::process::id()).then_some([pid, pid])
}

fn status(value: i32) -> io::Result<()> {
    match value {
        0 => Ok(()),
        -25205 | -25206 | -25208 | -25211 | -25212 => Err(unsupported()),
        _ => Err(io::Error::other(format!(
            "macOS Accessibility returned {value}"
        ))),
    }
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "The current macOS input source or field does not support this operation",
    )
}

#[cfg(test)]
#[test]
fn resolves_default_correction_languages_to_installed_mac_layouts() {
    let english = Language::mac("com.apple.keylayout.ABC", 0x0409);
    let russian = Language::mac("com.apple.keylayout.Russian", 0x0419);
    let keyboard = Keyboard {
        sources: Cf::string("unused by installed_cycle").unwrap(),
        groups: vec![
            (0, "com.apple.keylayout.ABC".into(), english),
            (1, "com.apple.keylayout.Russian".into(), russian),
        ],
    };
    assert_eq!(
        keyboard.installed_cycle(&[Language::En, Language::Ru, Language::Uk, russian]),
        [english, russian],
    );
}

#[cfg(test)]
#[test]
fn interrupted_insertion_undo_uses_the_recorded_prefix_after_a_click() {
    let state = |target, text: &str, selection| Snapshot {
        target,
        document: text.encode_utf16().collect(),
        selection,
    };
    let recovery = InterruptedInsertion {
        start: 5,
        confirmed: state(1, "keep first tail", 10..10),
        sent: state(1, "keep first second tail", 17..17),
    };
    for (saved, end) in [(&recovery.confirmed, 10), (&recovery.sent, 17)] {
        for selection in [0..0, end..end, (end + 3)..(end + 3), 1..4] {
            let current = Snapshot {
                selection,
                ..saved.clone()
            };
            let range = recovery.inserted_range(&current).unwrap();
            assert_eq!(range, 5..end);
            let mut restored = current.document.clone();
            restored.drain(range);
            assert_eq!(String::from_utf16(&restored).unwrap(), "keep  tail");
        }
    }
    assert_eq!(
        recovery.inserted_range(&state(2, "keep first tail", 10..10)),
        None
    );
    assert!(
        recovery
            .inserted_range(&state(1, "keep first tail!", 10..10))
            .is_none()
    );

    let no_edit = state(1, "keep  tail", 5..5);
    let waiting = InterruptedInsertion {
        start: 5,
        confirmed: no_edit.clone(),
        sent: recovery.confirmed,
    };
    assert_eq!(waiting.inserted_range(&no_edit), Some(5..5));
}

#[cfg(test)]
#[test]
fn stale_snippet_recovery_yields_to_newer_undo_and_is_only_reported_once() {
    struct TestEditor(Snapshot<u8>);

    impl Editor for TestEditor {
        type Target = u8;

        fn snapshot(&mut self) -> io::Result<Snapshot<u8>> {
            Ok(self.0.clone())
        }

        fn replace(
            &mut self,
            expected: &Snapshot<u8>,
            range: Range<usize>,
            replacement: &[u16],
        ) -> io::Result<()> {
            assert_eq!(&self.0, expected);
            let caret = range.start + replacement.len();
            self.0.document.splice(range, replacement.iter().copied());
            self.0.selection = caret..caret;
            Ok(())
        }
    }

    let snap = |target, text: &str, selection| Snapshot {
        target,
        document: text.encode_utf16().collect(),
        selection,
    };
    let recovery = || {
        Some(InterruptedInsertion {
            start: 5,
            confirmed: snap(1, "keep first tail", 10..10),
            sent: snap(1, "keep first second tail", 17..17),
        })
    };

    let mut session = Session::default();
    let mut editor = TestEditor(snap(1, "keep first tail", 5..10));
    let mut pending = recovery();
    let before = editor.0.document.clone();
    session
        .transform(&mut editor, |text, _| Some((text.to_uppercase(), None)))
        .unwrap();
    assert_ne!(editor.0.document, before);
    InterruptedInsertion::undo(&mut editor, &mut session, &mut pending).unwrap();
    assert!(pending.is_none());
    assert_eq!(editor.0.document, before);
    InterruptedInsertion::undo(&mut editor, &mut session, &mut pending).unwrap();
    assert_eq!(editor.0.document, before);

    let mut pending = recovery();
    editor.0 = snap(2, "different field", 0..0);
    InterruptedInsertion::undo(&mut editor, &mut session, &mut pending).unwrap();
    assert!(pending.is_some());

    editor.0 = snap(1, "keep first tail edited by hand", 10..10);
    let modified = editor.0.clone();
    assert!(InterruptedInsertion::undo(&mut editor, &mut session, &mut pending).is_err());
    assert!(pending.is_none());
    InterruptedInsertion::undo(&mut editor, &mut session, &mut pending).unwrap();
    assert_eq!(editor.0, modified);
}
