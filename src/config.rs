use crate::hotkeys::{Action, Chord, DrawingShortcut, Hotkeys};
use crate::layout::Language;
use crate::snippets::{Snippet, Snippets};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub const UI_LANGUAGES: [&str; 10] = ["en", "ru", "uk", "de", "es", "pt", "fr", "it", "zh", "ja"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiTheme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub ui_language: String,
    pub ui_theme: UiTheme,
    pub cycle: Vec<Language>,
    pub switch_layout: bool,
    pub convert_last_word: bool,
    pub snippets: Vec<Snippet>,
    pub snippets_enabled: bool,
    pub auto_correct: bool,
    pub protect_technical: bool,
    pub capture_shape: CaptureShape,
    pub capture_editor_after_copy: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mac_screenshot_shortcut_migrated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mac_popup_shortcuts_migrated: bool,
    #[cfg(windows)]
    #[serde(default)]
    pub windows_drawing_shortcut_migrated: bool,
    pub history_enabled: bool,
    pub history_move_to_top: bool,
    pub history_items: u32,
    pub history_total_mib: u32,
    pub history_image_mib: u32,
    pub history_text_kib: u32,
    pub history_excluded_apps: Vec<String>,
    pub start_with_windows: bool,
    pub keep_screen_on: bool,
    pub applications: Vec<ApplicationRule>,
    pub hotkeys: Hotkeys,
    pub drawing_shortcut: DrawingShortcut,
    pub layout_hotkeys: Vec<LayoutShortcut>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayoutShortcut {
    pub layout: Language,
    pub hotkey: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureShape {
    #[default]
    Rectangle,
    Free,
}

impl CaptureShape {
    pub fn arg(self) -> &'static str {
        match self {
            Self::Rectangle => "rectangle",
            Self::Free => "free",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ApplicationRule {
    pub process: String,
    pub cycle: Vec<Language>,
    pub snippets: Option<bool>,
    pub auto_correct: Option<bool>,
    pub enabled: bool,
}

impl Default for ApplicationRule {
    fn default() -> Self {
        Self {
            process: String::new(),
            cycle: Vec::new(),
            snippets: None,
            auto_correct: None,
            enabled: true,
        }
    }
}

impl Config {
    #[cfg(target_os = "macos")]
    fn migrate_mac_screenshot_shortcut(&mut self) {
        self.mac_screenshot_shortcut_migrated = true;
        if !Chord::parse(&self.hotkeys.capture_copy).is_some_and(Chord::screen_capture) {
            return;
        }
        let previous = std::mem::replace(&mut self.hotkeys.capture_copy, "Fn+Shift+S".into());
        if self
            .hotkeys
            .bindings()
            .and_then(|bindings| self.direct_bindings(&bindings))
            .is_err()
        {
            self.hotkeys.capture_copy = previous;
        }
    }

    pub(crate) fn direct_bindings(
        &self,
        other: &[(Action, Chord)],
    ) -> io::Result<Vec<(Language, Chord)>> {
        let mut result = Vec::new();
        let mut languages = std::collections::HashSet::new();
        if self.layout_hotkeys.len() > 128 {
            return Err(io::Error::other("Too many layout shortcuts"));
        }
        for setting in &self.layout_hotkeys {
            if !languages.insert(setting.layout) {
                return Err(io::Error::other("A keyboard layout has multiple shortcuts"));
            }
            if setting.hotkey.trim().is_empty() {
                continue;
            }
            let chord = Chord::parse(&setting.hotkey)
                .filter(|chord| !chord.intercepted())
                .ok_or_else(|| {
                    io::Error::other(format!("Invalid layout shortcut {}", setting.hotkey))
                })?;
            if result.iter().any(|&(_, existing)| existing == chord)
                || other.iter().any(|&(_, existing)| existing == chord)
            {
                return Err(io::Error::other(format!(
                    "Shortcut is already assigned {}",
                    setting.hotkey
                )));
            }
            result.push((setting.layout, chord));
        }
        Ok(result)
    }

    pub fn application_cycle(&self, process: &str) -> Option<&[Language]> {
        self.application_rule(process)
            .and_then(|rule| (!rule.cycle.is_empty()).then_some(rule.cycle.as_slice()))
    }

    fn application_rule(&self, process: &str) -> Option<&ApplicationRule> {
        let process = process_key(process);
        self.applications
            .iter()
            .find(|rule| rule.enabled && process_key(&rule.process) == process)
    }

    pub fn snippets_for(&self, process: &str) -> bool {
        self.application_rule(process)
            .and_then(|rule| rule.snippets)
            .unwrap_or(self.snippets_enabled)
    }

    pub fn auto_correct_for(&self, process: &str) -> bool {
        self.application_rule(process)
            .and_then(|rule| rule.auto_correct)
            .unwrap_or_else(|| {
                self.auto_correct
                    && (!self.protect_technical
                        || !matches!(
                            process_key(process).as_str(),
                            "cmd"
                                | "powershell"
                                | "powershell_ise"
                                | "pwsh"
                                | "windowsterminal"
                                | "windowsterminalpreview"
                                | "bash"
                                | "zsh"
                                | "fish"
                                | "sh"
                                | "terminal"
                                | "gnome-terminal-server"
                                | "konsole"
                                | "alacritty"
                                | "kitty"
                                | "wezterm-gui"
                                | "iterm2"
                        ))
            })
    }

    pub fn history_allowed(&self, process: &str) -> bool {
        let process = process_key(process);
        self.history_enabled
            && !process.is_empty()
            && !self
                .history_excluded_apps
                .iter()
                .any(|excluded| process_key(excluded) == process)
    }

    pub fn cycle_for(&self, process: &str) -> &[Language] {
        self.application_cycle(process).unwrap_or(&self.cycle)
    }

    pub fn layout_on_entry(&self, process: &str, active: Option<Language>) -> Option<Language> {
        let cycle = self.application_cycle(process)?;
        if active.is_some_and(|language| cycle.contains(&language)) {
            return None;
        }
        cycle
            .iter()
            .copied()
            .find(|layout| layout.dictionary_index() == Some(0))
            .or_else(|| cycle.first().copied())
    }
}

fn process_key(value: &str) -> String {
    let name = value
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.trim_suffix(".exe").to_owned()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ui_language: "en".into(),
            ui_theme: UiTheme::default(),
            cycle: Language::ALL.to_vec(),
            switch_layout: true,
            convert_last_word: true,
            snippets: Vec::new(),
            snippets_enabled: true,
            auto_correct: true,
            protect_technical: true,
            capture_shape: CaptureShape::Rectangle,
            capture_editor_after_copy: false,
            mac_screenshot_shortcut_migrated: cfg!(target_os = "macos"),
            mac_popup_shortcuts_migrated: cfg!(target_os = "macos"),
            #[cfg(windows)]
            windows_drawing_shortcut_migrated: true,
            history_enabled: true,
            history_move_to_top: true,
            history_items: 500,
            history_total_mib: 200,
            history_image_mib: 20,
            history_text_kib: 1024,
            history_excluded_apps: ["KeePass", "KeePassXC", "1Password", "Bitwarden"]
                .map(str::to_owned)
                .into(),
            start_with_windows: false,
            keep_screen_on: false,
            applications: Vec::new(),
            hotkeys: Hotkeys::default(),
            drawing_shortcut: DrawingShortcut::default(),
            layout_hotkeys: Vec::new(),
        }
    }
}

#[cfg(windows)]
pub fn profile() -> PathBuf {
    std::env::current_exe()
        .and_then(|exe| crate::windows::update::installation_root_for(&exe))
        .expect("Windows executable path must identify the Typlo installation")
        .join("data")
}

#[cfg(not(windows))]
pub fn profile() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| {
                let home = PathBuf::from(home);
                if cfg!(target_os = "macos") {
                    home.join("Library").join("Application Support")
                } else {
                    home.join(".config")
                }
            })
        })
        .unwrap_or_else(std::env::temp_dir)
        .join("Typlo-Rust")
}

pub fn load(directory: &Path) -> io::Result<Config> {
    let Some((mut settings, _data)) = read_saved(directory)? else {
        return Ok(first_run());
    };
    #[cfg(windows)]
    add_windows_hotkey_defaults(&mut settings, &_data)?;
    resolve_saved_layouts(&mut settings);
    validate(&settings)?;
    Ok(settings)
}

/// A part of the saved settings that failed validation and was reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repaired {
    Language,
    Shortcuts,
    Drawing,
    Snippets,
    Layouts,
    History,
    Applications,
}

impl Repaired {
    pub fn label(self) -> &'static str {
        use crate::locale::text as tr;
        match self {
            Self::Language => tr("settings.language", "Interface language"),
            Self::Shortcuts => tr("rust.tabs.shortcuts", "Shortcuts"),
            Self::Drawing => DrawingShortcut::label(),
            Self::Snippets => tr("rust.tabs.snippets", "Snippets"),
            Self::Layouts => tr("rust.layouts.cycle", "Layout cycle"),
            Self::History => tr("rust.tabs.clipboard", "Clipboard"),
            Self::Applications => tr("rust.tabs.apps", "Apps"),
        }
    }
}

/// Loads the settings for running Typlo. One invalid part (a snippet, a
/// shortcut, a limit) falls back to its default and is reported, instead of
/// leaving the whole application unable to start.
pub fn load_repaired(directory: &Path) -> io::Result<(Config, Vec<Repaired>)> {
    let Some((mut settings, _data)) = read_saved(directory)? else {
        return Ok((first_run(), Vec::new()));
    };
    resolve_saved_layouts(&mut settings);
    let repaired = repair(&mut settings);
    #[cfg(windows)]
    add_windows_hotkey_defaults(&mut settings, &_data)?;
    validate(&settings)?;
    Ok((settings, repaired))
}

fn read_saved(directory: &Path) -> io::Result<Option<(Config, Vec<u8>)>> {
    let dictionary = crate::dictionary::Dictionary::new(directory);
    let read_snapshot = || -> io::Result<Option<(Config, Vec<u8>, bool)>> {
        let stored = dictionary.read_settings()?;
        let from_database = stored.is_some();
        let data = match stored {
            Some(data) => data,
            None => match fs::read(directory.join("settings.json")) {
                Ok(data) => data,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            },
        };
        let settings = serde_json::from_slice(&data).map_err(io::Error::other)?;
        Ok(Some((settings, data, from_database)))
    };
    let snapshot = read_snapshot()?;
    #[cfg(any(windows, target_os = "macos"))]
    let mut snapshot = snapshot;
    #[cfg(any(windows, target_os = "macos"))]
    while let Some((settings, data, from_database)) = &mut snapshot {
        #[cfg(windows)]
        let complete = settings.windows_drawing_shortcut_migrated;
        #[cfg(target_os = "macos")]
        let complete =
            settings.mac_screenshot_shortcut_migrated && settings.mac_popup_shortcuts_migrated;
        if complete {
            break;
        }
        let mut migrated_settings = settings.clone();
        // Preserve unrelated settings, including keys this version does not understand.
        let mut document: serde_json::Value =
            serde_json::from_slice(data).map_err(io::Error::other)?;
        let document = document.as_object_mut().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "Expected a settings object")
        })?;
        #[cfg(windows)]
        migrate_windows_drawing(&mut migrated_settings, document);
        #[cfg(target_os = "macos")]
        migrate_mac_shortcuts(&mut migrated_settings, document);
        document.insert(
            "drawing_shortcut".into(),
            serde_json::to_value(migrated_settings.drawing_shortcut).map_err(io::Error::other)?,
        );
        let migrated = serde_json::to_vec(&document).map_err(io::Error::other)?;
        let previous = from_database.then_some(data.as_slice());
        match dictionary.write_migrated_settings(previous, &migrated) {
            Ok(true) => {
                *settings = migrated_settings;
                *data = migrated;
                break;
            }
            Ok(false) => match read_snapshot() {
                Ok(next) => snapshot = next,
                Err(error) if crate::dictionary::is_busy(&error) => break,
                Err(error) => return Err(error),
            },
            Err(error) if crate::dictionary::is_busy(&error) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(snapshot.map(|(settings, data, _)| (settings, data)))
}

#[cfg(windows)]
fn migrate_windows_drawing(
    settings: &mut Config,
    document: &mut serde_json::Map<String, serde_json::Value>,
) {
    // Older profiles used Alt+Left as the drawing default.
    if settings.drawing_shortcut.modifiers == 1
        && settings.drawing_shortcut.button == crate::hotkeys::DrawingButton::Left
    {
        settings.drawing_shortcut = DrawingShortcut::default();
    }
    settings.windows_drawing_shortcut_migrated = true;
    document.insert("windows_drawing_shortcut_migrated".into(), true.into());
}

#[cfg(target_os = "macos")]
fn migrate_mac_shortcuts(
    migrated_settings: &mut Config,
    document: &mut serde_json::Map<String, serde_json::Value>,
) {
    if !migrated_settings.mac_screenshot_shortcut_migrated {
        migrated_settings.migrate_mac_screenshot_shortcut();
    }
    if !migrated_settings.mac_popup_shortcuts_migrated {
        migrated_settings.mac_popup_shortcuts_migrated = true;
        if migrated_settings.drawing_shortcut.modifiers == 1
            && migrated_settings.drawing_shortcut.button == crate::hotkeys::DrawingButton::Left
        {
            migrated_settings.drawing_shortcut = DrawingShortcut::default();
        }
        let defaults = Hotkeys::default();
        let direct: Vec<_> = migrated_settings
            .layout_hotkeys
            .iter()
            .filter_map(|item| crate::hotkeys::Chord::parse(&item.hotkey))
            .collect();
        use crate::hotkeys::Action;
        let keys = &mut migrated_settings.hotkeys;
        let claimed = |keys: &mut Hotkeys, action, default: &str| {
            let Some(chord) = crate::hotkeys::Chord::parse(default) else {
                return true;
            };
            direct.contains(&chord) || keys.entries_mut().into_iter().any(|(other, value)| {
                other != action && crate::hotkeys::Chord::parse(value) == Some(chord)
                    // The newly available defaults may need to yield to an existing shortcut.
                    && !matches!(other, Action::SnippetMenu | Action::ClipboardImages | Action::ClearDrawing)
            })
        };
        if keys.capture_edit == "Ctrl+Shift+["
            && (keys.snippet_menu.is_empty() || keys.snippet_menu == defaults.snippet_menu)
            && !claimed(keys, Action::CaptureEdit, &defaults.capture_edit)
        {
            keys.capture_edit = defaults.capture_edit.clone();
        }
        for (action, default) in [
            (Action::ClipboardImages, defaults.clipboard_images),
            (Action::SnippetMenu, defaults.snippet_menu),
            (Action::ClearDrawing, defaults.clear_drawing),
        ] {
            let taken = claimed(keys, action, &default);
            if let Some((_, binding)) = keys
                .entries_mut()
                .into_iter()
                .find(|(entry, _)| *entry == action)
                && (binding.is_empty() || *binding == default)
            {
                *binding = if taken { String::new() } else { default };
            }
        }
    }
    document.insert("mac_screenshot_shortcut_migrated".into(), true.into());
    document.insert("mac_popup_shortcuts_migrated".into(), true.into());
    if let Some(hotkeys) = document
        .get_mut("hotkeys")
        .and_then(serde_json::Value::as_object_mut)
    {
        for (name, value) in [
            ("capture_copy", &migrated_settings.hotkeys.capture_copy),
            ("capture_edit", &migrated_settings.hotkeys.capture_edit),
            (
                "clipboard_images",
                &migrated_settings.hotkeys.clipboard_images,
            ),
            ("snippet_menu", &migrated_settings.hotkeys.snippet_menu),
            ("clear_drawing", &migrated_settings.hotkeys.clear_drawing),
        ] {
            hotkeys.insert(name.into(), value.clone().into());
        }
    }
}

fn first_run() -> Config {
    let mut settings = Config::default();
    let available = available_layouts();
    if !available.is_empty() {
        settings.layout_hotkeys = available
            .iter()
            .copied()
            .take(3)
            .enumerate()
            .map(|(index, layout)| LayoutShortcut {
                layout,
                hotkey: format!("Ctrl+Alt+Shift+{}", index + 1),
            })
            .collect();
        settings.cycle = available;
    }
    settings
}

fn repair(settings: &mut Config) -> Vec<Repaired> {
    let mut repaired = Vec::new();
    if !UI_LANGUAGES.contains(&settings.ui_language.as_str()) {
        settings.ui_language = Config::default().ui_language;
        repaired.push(Repaired::Language);
    }
    let shortcuts_valid = |settings: &Config| {
        settings
            .hotkeys
            .bindings()
            .and_then(|bindings| settings.direct_bindings(&bindings))
            .is_ok()
    };
    if !shortcuts_valid(settings) {
        // Keep as much as possible: first only the per-layout shortcuts go,
        // then the command shortcuts return to their defaults.
        let layout_hotkeys = std::mem::take(&mut settings.layout_hotkeys);
        if !shortcuts_valid(settings) {
            settings.hotkeys = Hotkeys::default();
            settings.layout_hotkeys = layout_hotkeys;
            if !shortcuts_valid(settings) {
                settings.layout_hotkeys.clear();
            }
        }
        repaired.push(Repaired::Shortcuts);
    }
    if settings.drawing_shortcut.validate().is_err() {
        settings.drawing_shortcut = DrawingShortcut::default();
        repaired.push(Repaired::Drawing);
    }
    let layouts = available_layouts();
    if Snippets::compile_for(&settings.snippets, &layouts).is_err() {
        let mut kept = Vec::with_capacity(settings.snippets.len());
        for snippet in std::mem::take(&mut settings.snippets) {
            kept.push(snippet);
            if Snippets::compile_for(&kept, &layouts).is_err() {
                kept.pop();
            }
        }
        settings.snippets = kept;
        repaired.push(Repaired::Snippets);
    }
    let remove_duplicates = |cycle: &mut Vec<Language>| {
        let before = cycle.len();
        let mut seen = std::collections::HashSet::new();
        cycle.retain(|layout| seen.insert(*layout));
        cycle.len() != before
    };
    let mut layouts_changed = remove_duplicates(&mut settings.cycle);
    if settings.cycle.is_empty() {
        settings.cycle = if layouts.is_empty() {
            Config::default().cycle
        } else {
            layouts
        };
        layouts_changed = true;
    }
    if layouts_changed {
        repaired.push(Repaired::Layouts);
    }
    let limits = [
        (&mut settings.history_items, 10_000),
        (&mut settings.history_total_mib, 4096),
        (&mut settings.history_image_mib, 128),
        (&mut settings.history_text_kib, 8192),
    ];
    // The resident applies repaired limits before the user saves them, and
    // history trimming deletes entries over the limits. An invalid limit must
    // therefore become the largest allowed value, never a small one: a damaged
    // `0` repaired to `1` would delete almost all unpinned history.
    let mut history_changed = false;
    for (value, maximum) in limits {
        if !(1..=maximum).contains(value) {
            *value = maximum;
            history_changed = true;
        }
    }
    if history_changed {
        repaired.push(Repaired::History);
    }
    let rules = settings.applications.len();
    let mut processes = std::collections::HashSet::new();
    settings.applications.retain(|rule| {
        let process = process_key(&rule.process);
        !process.is_empty() && processes.insert(process)
    });
    let mut applications_changed = settings.applications.len() != rules;
    for rule in &mut settings.applications {
        applications_changed |= remove_duplicates(&mut rule.cycle);
    }
    if applications_changed {
        repaired.push(Repaired::Applications);
    }
    repaired
}

#[cfg(windows)]
fn add_windows_hotkey_defaults(settings: &mut Config, data: &[u8]) -> io::Result<()> {
    if !settings.hotkeys.snippet_menu.is_empty() && !settings.hotkeys.clear_drawing.is_empty() {
        return Ok(());
    }
    let stored: serde_json::Value = serde_json::from_slice(data).map_err(io::Error::other)?;
    let defaults = Hotkeys::default();
    let bindings = settings.hotkeys.bindings()?;
    let direct = settings.direct_bindings(&bindings)?;
    let free = |value: &str| {
        Chord::parse(value).is_some_and(|chord| {
            bindings.iter().all(|&(_, used)| used != chord)
                && direct.iter().all(|&(_, used)| used != chord)
        })
    };
    if stored["hotkeys"].get("snippet_menu").is_none() && free(&defaults.snippet_menu) {
        settings.hotkeys.snippet_menu = defaults.snippet_menu;
    }
    if stored["hotkeys"].get("clear_drawing").is_none() && free(&defaults.clear_drawing) {
        settings.hotkeys.clear_drawing = defaults.clear_drawing;
    }
    Ok(())
}

pub fn available_layouts() -> Vec<Language> {
    detected_layouts().unwrap_or_else(|| Language::ALL.to_vec())
}

pub(crate) fn detected_layouts() -> Option<Vec<Language>> {
    #[cfg(windows)]
    return Some(crate::windows::available_layouts());
    #[cfg(target_os = "linux")]
    return crate::linux::available_layouts().ok();
    #[cfg(target_os = "macos")]
    return crate::macos::available_layouts().ok();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    None
}

pub(crate) fn resolve_saved_layouts(settings: &mut Config) {
    let available = available_layouts();
    let resolve = |layout: &mut Language| {
        *layout = installed_layout(*layout, &available).unwrap_or(*layout);
    };
    for cycle in std::iter::once(&mut settings.cycle)
        .chain(settings.applications.iter_mut().map(|rule| &mut rule.cycle))
    {
        for layout in cycle.iter_mut() {
            resolve(layout);
        }
        let mut seen = std::collections::HashSet::new();
        cycle.retain(|layout| seen.insert(*layout));
    }
    for binding in &mut settings.layout_hotkeys {
        resolve(&mut binding.layout);
    }
}

pub(crate) fn restrict_imported_layouts(settings: &mut Config, available: &[Language]) {
    if available.is_empty() {
        return;
    }
    let resolve_cycle = |cycle: &[Language]| {
        let mut seen = std::collections::HashSet::new();
        cycle
            .iter()
            .map(|&layout| installed_layout(layout, available))
            .filter(|item| item.is_none_or(|layout| seen.insert(layout)))
            .collect::<Option<Vec<_>>>()
    };
    settings.cycle = settings
        .cycle
        .iter()
        .filter_map(|&layout| installed_layout(layout, available))
        .collect();
    if settings.cycle.is_empty() {
        settings.cycle.extend_from_slice(available);
    }
    let mut seen = std::collections::HashSet::new();
    settings.cycle.retain(|layout| seen.insert(*layout));
    settings.applications.retain_mut(|rule| {
        // An empty cycle intentionally inherits the global cycle. Dropping
        // missing layouts must never turn a restricted rule into that policy.
        if let Some(cycle) = resolve_cycle(&rule.cycle) {
            rule.cycle = cycle;
            true
        } else {
            false
        }
    });
    let mut seen = std::collections::HashSet::new();
    settings.layout_hotkeys.retain_mut(|binding| {
        if let Some(layout) = installed_layout(binding.layout, available)
            && seen.insert(layout)
        {
            binding.layout = layout;
            true
        } else {
            false
        }
    });
}

fn installed_layout(layout: Language, available: &[Language]) -> Option<Language> {
    available
        .iter()
        .copied()
        .find(|&native| native == layout)
        .or_else(|| {
            if matches!(layout, Language::En | Language::Ru | Language::Uk) {
                available
                    .iter()
                    .copied()
                    .find(|native| native.dictionary_index() == layout.dictionary_index())
            } else {
                None
            }
        })
}

pub fn save(directory: &Path, config: &Config) -> io::Result<()> {
    validate(config)?;
    #[cfg(windows)]
    let updated = Config {
        windows_drawing_shortcut_migrated: true,
        ..config.clone()
    };
    #[cfg(windows)]
    let config = &updated;
    let data = serde_json::to_vec(config).map_err(io::Error::other)?;
    crate::dictionary::Dictionary::new(directory).write_settings(&data)
}

pub(crate) fn validate(settings: &Config) -> io::Result<()> {
    if !UI_LANGUAGES.contains(&settings.ui_language.as_str()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unsupported interface language",
        ));
    }
    settings.direct_bindings(&settings.hotkeys.bindings()?)?;
    settings.drawing_shortcut.validate()?;
    Snippets::compile_for(&settings.snippets, &available_layouts())?;
    if settings.cycle.is_empty() || has_duplicates(&settings.cycle) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Choose at least one layout and remove duplicates",
        ));
    }
    if !(1..=10_000).contains(&settings.history_items)
        || !(1..=4096).contains(&settings.history_total_mib)
        || !(1..=128).contains(&settings.history_image_mib)
        || !(1..=8192).contains(&settings.history_text_kib)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Clipboard history limits are out of range",
        ));
    }
    let mut processes = std::collections::HashSet::new();
    for rule in &settings.applications {
        let process = process_key(&rule.process);
        if process.is_empty() || !processes.insert(process) || has_duplicates(&rule.cycle) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Application rules need distinct process names and layouts",
            ));
        }
    }
    Ok(())
}

fn has_duplicates(cycle: &[Language]) -> bool {
    cycle
        .iter()
        .enumerate()
        .any(|(index, lang)| cycle[..index].contains(lang))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_drawing_migrates_the_old_default_once_and_preserves_other_bindings() {
        use crate::hotkeys::DrawingButton;

        for button in [
            DrawingButton::Left,
            DrawingButton::Right,
            DrawingButton::Off,
        ] {
            let profile = tempfile::tempdir().unwrap();
            let db = crate::dictionary::Dictionary::new(profile.path());
            let mut document = serde_json::to_value(Config::default()).unwrap();
            document
                .as_object_mut()
                .unwrap()
                .remove("windows_drawing_shortcut_migrated");
            let old = DrawingShortcut {
                modifiers: 1,
                button,
            };
            document["drawing_shortcut"] = serde_json::to_value(old).unwrap();
            db.write_settings(&serde_json::to_vec(&document).unwrap())
                .unwrap();

            let mut settings = load(profile.path()).unwrap();
            let expected = if button == DrawingButton::Left {
                DrawingShortcut::default()
            } else {
                old
            };
            assert_eq!(settings.drawing_shortcut, expected);
            assert_eq!(load(profile.path()).unwrap().drawing_shortcut, expected);

            settings.drawing_shortcut = old;
            save(profile.path(), &settings).unwrap();
            assert_eq!(load(profile.path()).unwrap().drawing_shortcut, old);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_popup_migration_preserves_custom_bindings_and_a_later_disabled_shortcut() {
        let profile = tempfile::tempdir().unwrap();
        let mut document = serde_json::to_value(Config::default()).unwrap();
        document
            .as_object_mut()
            .unwrap()
            .remove("mac_popup_shortcuts_migrated");
        document["drawing_shortcut"]["modifiers"] = 1.into();
        document["hotkeys"]["snippet_menu"] = "".into();
        document["hotkeys"]["clipboard_images"] = "".into();
        document["hotkeys"]["capture_edit"] = "Ctrl+Shift+[".into();
        document["hotkeys"]["undo"] = "Ctrl+Shift+]".into();
        let db = crate::dictionary::Dictionary::new(profile.path());
        db.write_settings(&serde_json::to_vec(&document).unwrap())
            .unwrap();

        let mut settings = load(profile.path()).unwrap();
        assert_eq!(settings.drawing_shortcut.modifiers, 2);
        assert_eq!(settings.hotkeys.capture_edit, "Ctrl+Alt+Shift+[");
        assert_eq!(settings.hotkeys.snippet_menu, "Ctrl+Shift+[");
        assert_eq!(settings.hotkeys.undo, "Ctrl+Shift+]");
        assert!(settings.hotkeys.clipboard_images.is_empty());
        settings.hotkeys.snippet_menu.clear();
        save(profile.path(), &settings).unwrap();
        assert!(
            load(profile.path())
                .unwrap()
                .hotkeys
                .snippet_menu
                .is_empty()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn migrates_the_legacy_screenshot_binding_and_keeps_a_new_command_binding() {
        let profile = tempfile::tempdir().unwrap();
        let dictionary = crate::dictionary::Dictionary::new(profile.path());
        fs::write(
            profile.path().join("settings.json"),
            br#"{"hotkeys":{"capture_copy":"Shift+Win+S"},"unrelated_setting":42}"#,
        )
        .unwrap();

        let mut settings = load(profile.path()).unwrap();
        assert_eq!(settings.hotkeys.capture_copy, "Fn+Shift+S");
        let stored = dictionary.read_settings().unwrap().unwrap();
        let stored: serde_json::Value = serde_json::from_slice(&stored).unwrap();
        assert_eq!(stored["mac_screenshot_shortcut_migrated"], true);
        assert_eq!(stored["unrelated_setting"], 42);
        assert_eq!(stored["hotkeys"]["capture_copy"], "Fn+Shift+S");

        // The shortcut recorder represents Command using the same Win token as legacy profiles.
        settings.hotkeys.capture_copy = "Shift+Win+S".into();
        save(profile.path(), &settings).unwrap();
        assert!(!dictionary.write_migrated_settings(None, b"stale").unwrap());
        assert!(
            !dictionary
                .write_migrated_settings(Some(b"stale"), b"stale")
                .unwrap()
        );
        let restarted = load(profile.path()).unwrap();
        assert_eq!(restarted.hotkeys.capture_copy, "Shift+Win+S");
        assert_eq!(
            load_repaired(profile.path())
                .unwrap()
                .0
                .hotkeys
                .capture_copy,
            "Shift+Win+S"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn conflicting_and_custom_shortcuts_are_preserved_on_mac_migration() {
        let profile = tempfile::tempdir().unwrap();
        let dictionary = crate::dictionary::Dictionary::new(profile.path());
        dictionary
            .write_settings(br#"{"hotkeys":{"capture_copy":"Win+Shift+S","history":"Fn+Shift+S"}}"#)
            .unwrap();
        let mut settings = load(profile.path()).unwrap();
        assert_eq!(settings.hotkeys.capture_copy, "Win+Shift+S");
        settings.hotkeys.history = "Ctrl+Shift+V".into();
        save(profile.path(), &settings).unwrap();
        assert_eq!(
            load(profile.path()).unwrap().hotkeys.capture_copy,
            "Win+Shift+S"
        );

        for shortcut in ["Win+Shift+A", ""] {
            let document = serde_json::json!({"hotkeys":{"capture_copy": shortcut}});
            dictionary
                .write_settings(&serde_json::to_vec(&document).unwrap())
                .unwrap();
            assert_eq!(load(profile.path()).unwrap().hotkeys.capture_copy, shortcut);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn loads_the_legacy_profile_while_a_writer_holds_the_database() {
        let profile = tempfile::tempdir().unwrap();
        let dictionary = crate::dictionary::Dictionary::new(profile.path());
        let saved = br#"{"hotkeys":{"capture_copy":"Win+Shift+S"},"history_items":73}"#;
        dictionary.write_settings(saved).unwrap();
        let writer =
            rusqlite::Connection::open(profile.path().join("personal-words.sqlite3")).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();

        let pending = load(profile.path()).unwrap();
        assert_eq!(pending.hotkeys.capture_copy, "Win+Shift+S");
        assert_eq!(pending.history_items, 73);
        assert!(!pending.mac_screenshot_shortcut_migrated);
        assert_eq!(
            dictionary.read_settings().unwrap().as_deref(),
            Some(saved.as_slice())
        );

        writer.execute_batch("ROLLBACK").unwrap();
        let migrated = load(profile.path()).unwrap();
        assert_eq!(migrated.hotkeys.capture_copy, "Fn+Shift+S");
        assert!(migrated.mac_screenshot_shortcut_migrated);
        assert_ne!(
            dictionary.read_settings().unwrap().as_deref(),
            Some(saved.as_slice())
        );
    }

    #[cfg(windows)]
    #[test]
    fn added_hotkeys_preserve_existing_bindings_and_explicit_disabling() {
        let legacy = br#"{"hotkeys":{"case":"Ctrl+Alt+Shift+S","clear_drawing":""}}"#;
        let mut settings: Config = serde_json::from_slice(legacy).unwrap();
        add_windows_hotkey_defaults(&mut settings, legacy).unwrap();
        assert_eq!(settings.hotkeys.case, "Ctrl+Alt+Shift+S");
        assert!(settings.hotkeys.snippet_menu.is_empty());
        assert!(settings.hotkeys.clear_drawing.is_empty());
        let legacy = br#"{"hotkeys":{"case":"Ctrl+Alt+Shift+C"}}"#;
        let mut settings: Config = serde_json::from_slice(legacy).unwrap();
        add_windows_hotkey_defaults(&mut settings, legacy).unwrap();
        assert_eq!(settings.hotkeys.snippet_menu, "Ctrl+Alt+Shift+S");
        assert_eq!(settings.hotkeys.clear_drawing, "Ctrl+Alt+Shift+X");
    }

    #[test]
    fn an_invalid_part_is_reset_while_the_other_settings_survive() {
        assert!(repair(&mut Config::default()).is_empty());
        let snippet = |trigger: &str| Snippet {
            trigger: trigger.into(),
            text: "text".into(),
            ..Default::default()
        };
        let rule = |process: &str| ApplicationRule {
            process: process.into(),
            ..Default::default()
        };
        let mut settings = Config {
            ui_language: "xx".into(),
            cycle: vec![Language::Ru, Language::En, Language::Ru],
            snippets: vec![snippet(";sig"), snippet("two words"), snippet(";SIG")],
            history_items: 0,
            history_image_mib: 100_000,
            applications: vec![rule("Teams.exe"), rule("teams"), rule(" ")],
            keep_screen_on: true,
            ..Config::default()
        };
        settings.hotkeys.undo = "not a shortcut".into();
        settings.hotkeys.history = "Ctrl+Alt+H".into();
        settings.drawing_shortcut.modifiers = 0;
        assert!(validate(&settings).is_err());

        assert_eq!(
            repair(&mut settings),
            [
                Repaired::Language,
                Repaired::Shortcuts,
                Repaired::Drawing,
                Repaired::Snippets,
                Repaired::Layouts,
                Repaired::History,
                Repaired::Applications,
            ]
        );
        validate(&settings).unwrap();
        assert_eq!(settings.ui_language, "en");
        assert_eq!(settings.hotkeys.undo, Hotkeys::default().undo);
        assert_eq!(settings.cycle, [Language::Ru, Language::En]);
        assert_eq!(settings.snippets.len(), 1);
        assert_eq!(settings.snippets[0].trigger, ";sig");
        assert_eq!(
            (settings.history_items, settings.history_image_mib),
            (10_000, 128)
        );
        assert_eq!(settings.applications.len(), 1);
        assert!(settings.keep_screen_on);
        assert!(repair(&mut settings).is_empty());
    }

    #[test]
    fn a_conflicting_layout_shortcut_does_not_reset_command_shortcuts() {
        let mut settings = Config::default();
        settings.hotkeys.history = "Ctrl+Alt+H".into();
        settings.layout_hotkeys = vec![LayoutShortcut {
            layout: Language::En,
            hotkey: "Ctrl+Alt+H".into(),
        }];
        assert_eq!(repair(&mut settings), [Repaired::Shortcuts]);
        assert_eq!(settings.hotkeys.history, "Ctrl+Alt+H");
        assert!(settings.layout_hotkeys.is_empty());
    }

    #[test]
    fn a_profile_with_an_invalid_snippet_still_loads_for_running() {
        let profile = tempfile::tempdir().unwrap();
        let saved = br#"{"ui_language":"ru","history_items":73,"snippets":[{"trigger":"x","text":"too short"},{"trigger":";ok","text":"kept"}]}"#;
        crate::dictionary::Dictionary::new(profile.path())
            .write_settings(saved)
            .unwrap();
        assert!(load(profile.path()).is_err());
        let (settings, repaired) = load_repaired(profile.path()).unwrap();
        assert_eq!(repaired, [Repaired::Snippets]);
        assert_eq!(settings.ui_language, "ru");
        assert_eq!(settings.history_items, 73);
        assert_eq!(settings.snippets.len(), 1);
        assert_eq!(settings.snippets[0].trigger, ";ok");
    }

    #[test]
    fn layouts_can_bind_independently_and_detect_conflicts_with_commands() {
        let mut settings = Config {
            layout_hotkeys: vec![
                LayoutShortcut {
                    layout: Language::Windows(0x040c040c),
                    hotkey: "Ctrl+Alt+Shift+1".into(),
                },
                LayoutShortcut {
                    layout: Language::Windows(0x04160416),
                    hotkey: String::new(),
                },
            ],
            ..Config::default()
        };
        let static_keys = settings.hotkeys.bindings().unwrap();
        assert_eq!(settings.direct_bindings(&static_keys).unwrap().len(), 1);
        settings.layout_hotkeys[1].hotkey = settings.hotkeys.convert.clone();
        assert!(settings.direct_bindings(&static_keys).is_err());
    }

    #[test]
    fn restricted_profiles_preserve_allowed_language_and_choose_english_first() {
        let mut config = Config::default();
        config.applications.push(ApplicationRule {
            process: "Teams.exe".into(),
            cycle: vec![Language::Uk, Language::En],
            ..Default::default()
        });
        config.applications.push(ApplicationRule {
            process: "pwsh".into(),
            cycle: vec![Language::En],
            ..Default::default()
        });
        config.applications.push(ApplicationRule {
            process: "chrome".into(),
            cycle: vec![],
            ..Default::default()
        });
        assert_eq!(
            config.cycle_for(r"C:\Apps\TEAMS.EXE"),
            &[Language::Uk, Language::En]
        );
        assert_eq!(
            config.layout_on_entry("teams", Some(Language::Ru)),
            Some(Language::En)
        );
        assert_eq!(config.layout_on_entry("teams", Some(Language::Uk)), None);
        assert_eq!(
            config.layout_on_entry("pwsh.exe", Some(Language::Ru)),
            Some(Language::En)
        );
        assert_eq!(config.cycle_for("chrome.exe"), &Language::ALL);
        assert_eq!(config.layout_on_entry("chrome", Some(Language::Ru)), None);
    }
}
