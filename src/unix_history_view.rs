use crate::locale::text as tr;
#[cfg(target_os = "macos")]
use crate::unix_clipboard::HistoryPasteRequest;
use crate::unix_history::{Clip, Entry, History};
#[cfg(target_os = "linux")]
use arboard::SetExtLinux;
use eframe::egui;
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Cursor, Read},
    path::PathBuf,
    sync::mpsc,
};

#[cfg(target_os = "macos")]
type ClipboardVersion = isize;
#[cfg(target_os = "linux")]
type ClipboardVersion = ();

#[cfg(target_os = "macos")]
fn write_mac_clipboard(
    board: &objc2_app_kit::NSPasteboard,
    value: Clip,
    plain: bool,
) -> io::Result<ClipboardVersion> {
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{
        NSPasteboardItem, NSPasteboardTypeFileURL, NSPasteboardTypeHTML, NSPasteboardTypeString,
        NSPasteboardTypeTIFF,
    };
    use objc2_foundation::{NSArray, NSData, NSString, NSURL, ns_string};

    let write_error = || io::Error::other("Could not write clipboard history item");
    let mut items = Vec::new();
    match value {
        Clip::Text { text, html } => {
            let item = NSPasteboardItem::new();
            if !item.setString_forType(&NSString::from_str(&text), unsafe {
                NSPasteboardTypeString
            }) {
                return Err(write_error());
            }
            if let Some(html) = html.filter(|_| !plain) {
                let html = format!(
                    r#"<html><head><meta http-equiv="content-type" content="text/html; charset=utf-8"></head><body>{html}</body></html>"#
                );
                if !item
                    .setString_forType(&NSString::from_str(&html), unsafe { NSPasteboardTypeHTML })
                {
                    return Err(write_error());
                }
            }
            items.push(item);
        }
        Clip::Files(paths) => {
            for path in paths.iter().filter_map(|path| path.canonicalize().ok()) {
                let Some(path) = path.to_str() else {
                    continue;
                };
                let url = NSURL::fileURLWithPath(&NSString::from_str(path));
                let url = url.absoluteString().ok_or_else(write_error)?;
                let item = NSPasteboardItem::new();
                if !item.setString_forType(&url, unsafe { NSPasteboardTypeFileURL }) {
                    return Err(write_error());
                }
                items.push(item);
            }
        }
        Clip::Image(bytes) => {
            let mut tiff = Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(image(&bytes)?)
                .write_to(&mut tiff, image::ImageFormat::Tiff)
                .map_err(io::Error::other)?;
            let item = NSPasteboardItem::new();
            if !item.setData_forType(&NSData::from_vec(tiff.into_inner()), unsafe {
                NSPasteboardTypeTIFF
            }) {
                return Err(write_error());
            }
            items.push(item);
        }
    }
    let first = items.first().ok_or_else(write_error)?;
    if !first.setString_forType(ns_string!(""), ns_string!("org.nspasteboard.ConcealedType")) {
        return Err(write_error());
    }
    let objects: Vec<_> = items
        .into_iter()
        .map(ProtocolObject::from_retained)
        .collect();
    let objects = NSArray::from_retained_slice(&objects);
    let version = board.clearContents();
    if !board.writeObjects(&objects) {
        return Err(write_error());
    }
    crate::edit::paste_if_clipboard_unchanged(version, || board.changeCount(), || Ok(()))?;
    Ok(version)
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn history_write_provides_its_pasteboard_version() {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeHTML, NSPasteboardTypeString};
    use objc2_foundation::NSString;

    let board = NSPasteboard::pasteboardWithUniqueName();
    let version = write_mac_clipboard(
        &board,
        Clip::Text {
            text: "selected history".into(),
            html: Some("<b>selected history</b>".into()),
        },
        false,
    )
    .unwrap();
    assert_eq!(board.changeCount(), version);
    assert_eq!(
        board
            .stringForType(unsafe { NSPasteboardTypeString })
            .unwrap()
            .to_string(),
        "selected history"
    );
    assert!(
        board
            .stringForType(unsafe { NSPasteboardTypeHTML })
            .is_some()
    );
    assert!(
        crate::edit::paste_if_clipboard_unchanged(version, || board.changeCount(), || Ok(()))
            .is_ok()
    );
    board.clearContents();
    assert!(
        board.setString_forType(&NSString::from_str("later copy"), unsafe {
            NSPasteboardTypeString
        })
    );
    assert!(
        crate::edit::paste_if_clipboard_unchanged(
            version,
            || board.changeCount(),
            || panic!("paste would use the later copy"),
        )
        .is_err()
    );
    board.clearContents();
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn guarded_mac_write_preserves_plain_text_file_lists_and_images() {
    use objc2_app_kit::{
        NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardTypeHTML, NSPasteboardTypeTIFF,
    };

    let board = NSPasteboard::pasteboardWithUniqueName();
    let text = Clip::Text {
        text: "plain copy".into(),
        html: Some("<b>plain copy</b>".into()),
    };
    write_mac_clipboard(&board, text, true).unwrap();
    assert!(
        board
            .stringForType(unsafe { NSPasteboardTypeHTML })
            .is_none()
    );

    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("one file.txt");
    let second = directory.path().join("другой.txt");
    std::fs::write(&first, b"one").unwrap();
    std::fs::write(&second, b"two").unwrap();
    write_mac_clipboard(&board, Clip::Files(vec![first, second]), false).unwrap();
    let items = board.pasteboardItems().unwrap();
    assert_eq!(items.count(), 2);
    assert!(items.iter().all(|item| {
        item.stringForType(unsafe { NSPasteboardTypeFileURL })
            .is_some()
    }));

    let picture = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        2,
        2,
        image::Rgba([7, 8, 9, 255]),
    ));
    let mut png = Cursor::new(Vec::new());
    picture.write_to(&mut png, image::ImageFormat::Png).unwrap();
    write_mac_clipboard(&board, Clip::Image(png.into_inner()), false).unwrap();
    assert!(board.dataForType(unsafe { NSPasteboardTypeTIFF }).is_some());
    board.clearContents();
}

pub fn run(profile: PathBuf, origin: Option<[u32; 2]>) -> Result<(), Box<dyn std::error::Error>> {
    let store = History::open(&profile)?;
    let appearance = crate::locale::load(&profile);
    let move_up = appearance.history_move_to_top;
    #[cfg(target_os = "linux")]
    let clipboard = arboard::Clipboard::new()?;
    eframe::run_native(
        tr("history.title", "История буфера Typlo"),
        eframe::NativeOptions {
            renderer: eframe::Renderer::Glow,
            viewport: crate::appearance::window()
                .with_inner_size([460., 560.])
                .with_resizable(false)
                .with_decorations(false)
                .with_taskbar(false)
                .with_active(true)
                .with_transparent(true)
                .with_always_on_top(),
            #[cfg(target_os = "macos")]
            event_loop_builder: Some(Box::new(|builder| {
                use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
                builder
                    .with_activation_policy(ActivationPolicy::Accessory)
                    .with_activate_ignoring_other_apps(true);
            })),
            ..Default::default()
        },
        Box::new(move |creation| {
            #[cfg(target_os = "macos")]
            focus_history(&creation.egui_ctx);
            crate::appearance::configure(&creation.egui_ctx);
            crate::locale::theme(&creation.egui_ctx, appearance.ui_theme);
            crate::locale::fonts(&creation.egui_ctx, &appearance.ui_language);
            let (signal, commands) = mpsc::channel();
            let gui = creation.egui_ctx.clone();
            std::thread::spawn(move || {
                let mut stdin = io::stdin().lock();
                let mut message = [0; 8];
                while stdin.read_exact(&mut message).is_ok() {
                    #[cfg(target_os = "macos")]
                    if message == crate::unix_clipboard::DISMISS_HISTORY {
                        gui.send_viewport_cmd(egui::ViewportCommand::Close);
                        gui.request_repaint();
                        break;
                    }
                    let window = u32::from_le_bytes(message[..4].try_into().unwrap());
                    let pid = u32::from_le_bytes(message[4..].try_into().unwrap());
                    #[cfg(target_os = "macos")]
                    if window == crate::unix_clipboard::HISTORY_PASTE_PREPARED {
                        if signal.send(HistoryMessage::PastePrepared(pid)).is_err() {
                            break;
                        }
                        gui.request_repaint();
                        continue;
                    }
                    #[cfg(target_os = "macos")]
                    if window == crate::unix_clipboard::HISTORY_PASTE_COPIED_ONLY {
                        if signal.send(HistoryMessage::PasteCopiedOnly(pid)).is_err() {
                            break;
                        }
                        gui.request_repaint();
                        continue;
                    }
                    #[cfg(target_os = "macos")]
                    if window == crate::unix_clipboard::HISTORY_PASTE_REPLY {
                        let length = pid as usize;
                        if length > 2048 {
                            break;
                        }
                        let mut text = vec![0; length];
                        if stdin.read_exact(&mut text).is_err() {
                            break;
                        }
                        let outcome = if text.is_empty() {
                            Ok(())
                        } else {
                            Err(io::Error::other(
                                String::from_utf8_lossy(&text).into_owned(),
                            ))
                        };
                        if signal.send(HistoryMessage::PasteResult(outcome)).is_err() {
                            break;
                        }
                        gui.request_repaint();
                        continue;
                    }
                    if signal
                        .send(HistoryMessage::Open(
                            (window != 0 && (cfg!(target_os = "macos") || pid != 0))
                                .then_some([window, pid]),
                        ))
                        .is_err()
                    {
                        break;
                    }
                    gui.request_repaint();
                }
                #[cfg(target_os = "macos")]
                if signal
                    .send(HistoryMessage::PasteResult(Err(io::Error::from(
                        io::ErrorKind::BrokenPipe,
                    ))))
                    .is_ok()
                {
                    gui.request_repaint();
                }
            });
            Ok(Box::new(View {
                profile,
                store,
                #[cfg(target_os = "linux")]
                clipboard,
                commands,
                origin,
                #[cfg(target_os = "macos")]
                paste_result: None,
                #[cfg(target_os = "macos")]
                focus_seen: false,
                move_up,
                entries: Vec::new(),
                viewer: None,
                selected: 0,
                focus_search: true,
                search: None,
                thumbnails: HashMap::new(),
                thumbnail_order: VecDeque::new(),
                thumbnail_job: None,
                #[cfg(target_os = "linux")]
                ocr: None,
                #[cfg(target_os = "linux")]
                ocr_available: linux_ocr::available(),
                query: String::new(),
                page: 0,
                refresh: true,
                status: String::new(),
            }))
        }),
    )?;
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn mac_history_closes_only_after_paste_succeeds() {
    let profile = tempfile::tempdir().unwrap();
    let (_send, commands) = mpsc::channel();
    let store = History::open_test(profile.path()).unwrap();
    let mut history = View {
        profile: profile.path().into(),
        store,
        commands,
        origin: Some([1, 2]),
        paste_result: Some(PendingPaste {
            id: 1,
            generation: 1,
            pid: 2,
            handoff: true,
        }),
        focus_seen: true,
        move_up: false,
        entries: Vec::new(),
        viewer: None,
        selected: 0,
        focus_search: false,
        search: None,
        thumbnails: HashMap::new(),
        thumbnail_order: VecDeque::new(),
        thumbnail_job: None,
        query: String::new(),
        page: 0,
        refresh: false,
        status: String::new(),
    };
    let ctx = egui::Context::default();
    let has_close = |output: egui::FullOutput| {
        output.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::Close)
    };
    assert!(!has_close(ctx.run_ui(egui::RawInput::default(), |ui| {
        history.finish_paste(Err(io::Error::other("test rejected paste")), ui.ctx());
    })));
    assert!(history.origin.is_some());
    history.paste_result = Some(PendingPaste {
        id: 1,
        generation: 1,
        pid: 2,
        handoff: true,
    });
    assert!(has_close(ctx.run_ui(egui::RawInput::default(), |ui| {
        history.finish_paste(Ok(()), ui.ctx());
    })));
    assert!(history.origin.is_none());
}

fn focus_history(ctx: &egui::Context) {
    #[cfg(target_os = "macos")]
    if let Some(main) = objc2::MainThreadMarker::new() {
        objc2_app_kit::NSApplication::sharedApplication(main).activate();
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
}

enum HistoryMessage {
    Open(Option<[u32; 2]>),
    #[cfg(target_os = "macos")]
    PastePrepared(u32),
    #[cfg(target_os = "macos")]
    PasteCopiedOnly(u32),
    #[cfg(target_os = "macos")]
    PasteResult(io::Result<()>),
}

#[cfg(target_os = "macos")]
struct PendingPaste {
    id: i64,
    generation: u32,
    pid: u32,
    handoff: bool,
}

struct View {
    profile: PathBuf,
    store: History,
    #[cfg(target_os = "linux")]
    clipboard: arboard::Clipboard,
    commands: mpsc::Receiver<HistoryMessage>,
    origin: Option<[u32; 2]>,
    #[cfg(target_os = "macos")]
    paste_result: Option<PendingPaste>,
    #[cfg(target_os = "macos")]
    focus_seen: bool,
    move_up: bool,
    entries: Vec<Entry>,
    viewer: Option<Viewer>,
    selected: usize,
    focus_search: bool,
    search: Option<mpsc::Receiver<io::Result<Vec<Entry>>>>,
    thumbnails: HashMap<i64, Option<egui::TextureHandle>>,
    thumbnail_order: VecDeque<i64>,
    thumbnail_job: Option<(i64, mpsc::Receiver<Option<image::RgbaImage>>)>,
    #[cfg(target_os = "linux")]
    ocr: Option<linux_ocr::Job>,
    #[cfg(target_os = "linux")]
    ocr_available: bool,
    query: String,
    page: usize,
    refresh: bool,
    status: String,
}

struct Viewer {
    id: i64,
    text: String,
    image: Option<egui::TextureHandle>,
}

#[derive(Clone, Copy)]
enum Action {
    Copy(i64),
    Paste(i64, bool),
    View(i64),
    Pin(i64, bool),
    Remove(i64),
    #[cfg(target_os = "linux")]
    Ocr(i64),
}

fn consume_paste_digit(input: &mut egui::InputState, digit: egui::Key) -> bool {
    use crate::appearance::consume_shortcut_key;
    use egui::Modifiers;

    consume_shortcut_key(input, Modifiers::CTRL, digit)
        || (cfg!(target_os = "macos") && consume_shortcut_key(input, Modifiers::COMMAND, digit))
}

#[cfg(target_os = "macos")]
#[cfg(test)]
#[test]
fn mac_history_paste_digits_accept_control_and_command_only() {
    use egui::{Event, Key, Modifiers};
    for (key, modifiers, expected) in [
        (Key::Num1, Modifiers::CTRL, true),
        (Key::Num2, Modifiers::MAC_CMD | Modifiers::COMMAND, true),
        (Key::Num2, Modifiers::NONE, false),
        (Key::Num1, Modifiers::CTRL | Modifiers::SHIFT, false),
    ] {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            events: vec![Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };
        let _ = ctx.run_ui(input, |ui| {
            assert_eq!(
                ui.input_mut(|input| consume_paste_digit(input, key)),
                expected
            );
        });
    }
}

impl View {
    fn write_clipboard(&mut self, id: i64, plain: bool) -> io::Result<ClipboardVersion> {
        let value = self.store.load(id)?.ok_or_else(|| {
            io::Error::other(tr("rust.errors.entryDeleted", "The entry was deleted"))
        })?;
        #[cfg(target_os = "macos")]
        {
            write_mac_clipboard(
                &objc2_app_kit::NSPasteboard::generalPasteboard(),
                value,
                plain,
            )
        }
        #[cfg(target_os = "linux")]
        {
            let target = self.clipboard.set().exclude_from_history();
            match value {
                Clip::Text {
                    text,
                    html: Some(html),
                } if !plain => target.html(html, Some(text)),
                Clip::Text { text, .. } => target.text(text),
                Clip::Files(paths) => target.file_list(&paths),
                Clip::Image(bytes) => {
                    let image = image(&bytes)?;
                    let (width, height) = image.dimensions();
                    target.image(arboard::ImageData {
                        width: width as usize,
                        height: height as usize,
                        bytes: image.into_raw().into(),
                    })
                }
            }
            .map_err(io::Error::other)
        }
    }

    fn paste(&mut self, id: i64, plain: bool, ui: &egui::Ui) -> io::Result<bool> {
        #[cfg(target_os = "macos")]
        if self.paste_result.is_some() {
            return Ok(true);
        }
        #[cfg(target_os = "macos")]
        let version = self.write_clipboard(id, plain)?;
        #[cfg(target_os = "linux")]
        self.write_clipboard(id, plain)?;
        #[cfg(target_os = "macos")]
        if let Some([generation, pid]) = self.origin.filter(|[_, pid]| *pid != std::process::id()) {
            HistoryPasteRequest::Prepare {
                generation,
                version,
            }
            .send()?;
            self.paste_result = Some(PendingPaste {
                id,
                generation,
                pid,
                handoff: false,
            });
            return Ok(true);
        }
        #[cfg(target_os = "linux")]
        if let Some([window, pid]) = self.origin {
            crate::linux::paste_history(window, pid)?;
            self.origin = None;
            // An X11 clipboard owner must remain alive until the target reads the data.
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.store.touch(id, self.move_up)?;
            return Ok(true);
        }
        let _ = ui;
        self.store.touch(id, self.move_up)?;
        Ok(false)
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        self.refresh = false;
        self.entries.clear();
        let open = self.store.background_reader(&self.profile);
        let query = self.query.clone();
        let offset = self.page * 50;
        let (send, receive) = mpsc::sync_channel(1);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = send.send(open().and_then(|store| store.list(&query, offset)));
            ctx.request_repaint();
        });
        self.search = Some(receive);
    }

    #[cfg(target_os = "macos")]
    fn activate_paste(&mut self, generation: u32, ui: &egui::Ui) {
        let Some(paste) = self
            .paste_result
            .as_mut()
            .filter(|pending| pending.generation == generation && !pending.handoff)
        else {
            return;
        };
        if !ui.input(|input| input.focused) {
            let _ = HistoryPasteRequest::Cancel { generation }.send();
            self.paste_result = None;
            self.origin = None;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        // The resident has recorded the input counter before we return focus.
        paste.handoff = true;
        let request = if crate::restore_edit_origin(paste.pid as usize).is_ok() {
            HistoryPasteRequest::Activated { generation }
        } else {
            HistoryPasteRequest::Cancel { generation }
        };
        if let Err(error) = request.send() {
            self.finish_paste(Err(error), ui.ctx());
        }
    }

    #[cfg(target_os = "macos")]
    fn finish_paste(&mut self, result: io::Result<()>, ctx: &egui::Context) {
        let Some(PendingPaste { id, .. }) = self.paste_result.take() else {
            return;
        };
        match result {
            Ok(()) => {
                self.origin = None;
                let _ = self.store.touch(id, self.move_up);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(error) => {
                crate::runtime_error!("Clipboard history could not paste: {error}");
                self.status = format!("Could not paste into the original app: {error}.");
                self.focus_seen = false;
                focus_history(ctx);
            }
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(search) = &self.search
            && let Ok(result) = search.try_recv()
        {
            self.search = None;
            match result {
                Ok(entries) => {
                    self.entries = entries;
                    self.selected = self
                        .selected
                        .min(self.entries.len().min(50).saturating_sub(1));
                }
                Err(error) => self.status = error.to_string(),
            }
        }
        if let Some((id, receive)) = &self.thumbnail_job
            && let Ok(image) = receive.try_recv()
        {
            let id = *id;
            self.thumbnail_job = None;
            if self.thumbnail_order.len() >= 32
                && let Some(oldest) = self.thumbnail_order.pop_front()
            {
                self.thumbnails.remove(&oldest);
            }
            self.thumbnail_order.push_back(id);
            self.thumbnails
                .insert(id, image.as_ref().map(|image| texture(ctx, image)));
        }
        #[cfg(target_os = "linux")]
        if let Some(job) = &self.ocr
            && let Ok(result) = job.result.try_recv()
        {
            self.ocr = None;
            self.status = match result {
                Ok(text) if text.is_empty() => tr("history.ocrNone", "No text found").into(),
                Ok(text) => match self.clipboard.set().exclude_from_history().text(text) {
                    Ok(()) => tr("history.ocrDone", "Text copied").into(),
                    Err(error) => error.to_string(),
                },
                Err(error) => error.to_string(),
            };
        }
    }

    fn thumbnail(&mut self, id: i64, ctx: &egui::Context) {
        if self.thumbnails.contains_key(&id) || self.thumbnail_job.is_some() {
            return;
        }
        let open = self.store.background_reader(&self.profile);
        let (send, receive) = mpsc::sync_channel(1);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let loaded = open().ok().and_then(|store| store.load(id).ok().flatten());
            let thumbnail = match loaded {
                Some(Clip::Image(bytes)) => image(&bytes).ok().map(|image| {
                    let (width, height) = image.dimensions();
                    image::DynamicImage::ImageRgba8(image)
                        .thumbnail(width.min(320), height.min(110))
                        .into_rgba8()
                }),
                _ => None,
            };
            let _ = send.send(thumbnail);
            ctx.request_repaint();
        });
        self.thumbnail_job = Some((id, receive));
    }

    fn action(&mut self, action: Action, ui: &egui::Ui) -> io::Result<()> {
        match action {
            Action::Copy(id) => {
                self.write_clipboard(id, false)?;
                self.store.touch(id, self.move_up)?;
                self.status = tr("rust.history.copied", "Copied to clipboard").into();
                self.refresh = true;
            }
            Action::Paste(id, plain) => {
                if !self.paste(id, plain, ui)? {
                    self.status = tr("rust.history.copied", "Copied to clipboard").into();
                }
                self.refresh = true;
            }
            Action::View(id) => {
                #[cfg(target_os = "macos")]
                if self
                    .entries
                    .iter()
                    .any(|entry| entry.id == id && entry.kind == 2)
                {
                    let mut editor =
                        crate::capture_view::open_clipboard_images(&self.profile, Some(id))?;
                    std::thread::spawn(move || {
                        let _ = editor.wait();
                    });
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    return Ok(());
                }
                let value = self.store.load(id)?.ok_or_else(|| {
                    io::Error::other(tr("history.notFound", "This item is no longer in history"))
                })?;
                let (text, image) = match value {
                    Clip::Image(bytes) => {
                        let image = image(&bytes)?;
                        (String::new(), Some(texture(ui.ctx(), &image)))
                    }
                    Clip::Text { text, .. } => (text, None),
                    Clip::Files(files) => (
                        files
                            .iter()
                            .map(|path| path.to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("\n"),
                        None,
                    ),
                };
                self.viewer = Some(Viewer { id, text, image });
            }
            Action::Pin(id, pinned) => {
                self.store.pin(id, pinned)?;
                self.refresh = true;
            }
            Action::Remove(id) => {
                self.store.remove(id)?;
                self.thumbnails.remove(&id);
                self.thumbnail_order.retain(|cached| *cached != id);
                self.refresh = true;
            }
            #[cfg(target_os = "linux")]
            Action::Ocr(id) if self.ocr.is_none() => {
                let open = self.store.background_reader(&self.profile);
                self.ocr = Some(linux_ocr::Job::start(
                    move || match open()?.load(id)? {
                        Some(Clip::Image(bytes)) => {
                            image_dimensions(&bytes)?;
                            Ok(bytes)
                        }
                        _ => Err(io::Error::other("Clipboard image is missing")),
                    },
                    ui.ctx().clone(),
                )?);
                self.status = tr("history.ocrBusy", "Reading text…").into();
            }
            #[cfg(target_os = "linux")]
            Action::Ocr(_) => {}
        }
        Ok(())
    }
}

fn image_dimensions(bytes: &[u8]) -> io::Result<(u32, u32)> {
    let (width, height) = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_dimensions()
        .map_err(io::Error::other)?;
    if u64::from(width) * u64::from(height) > crate::capture::MAX_PIXELS {
        return Err(io::Error::other(tr(
            "rust.errors.imageTooLarge",
            "The image exceeds the allowed size",
        )));
    }
    Ok((width, height))
}

pub(crate) fn image(bytes: &[u8]) -> io::Result<image::RgbaImage> {
    image_dimensions(bytes)?;
    Ok(image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .decode()
        .map_err(io::Error::other)?
        .into_rgba8())
}

fn texture(ctx: &egui::Context, image: &image::RgbaImage) -> egui::TextureHandle {
    ctx.load_texture(
        "clipboard-image",
        egui::ColorImage::from_rgba_unmultiplied(
            [image.width() as usize, image.height() as usize],
            image.as_raw(),
        ),
        egui::TextureOptions::LINEAR,
    )
}

impl eframe::App for View {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0.; 4]
    }
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        match self.commands.try_recv() {
            #[cfg(target_os = "macos")]
            Ok(HistoryMessage::PastePrepared(generation)) => self.activate_paste(generation, ui),
            #[cfg(target_os = "macos")]
            Ok(HistoryMessage::PasteCopiedOnly(generation)) => {
                if self
                    .paste_result
                    .as_ref()
                    .is_some_and(|pending| pending.generation == generation)
                {
                    let pending = self.paste_result.take().unwrap();
                    let _ = self.store.touch(pending.id, self.move_up);
                    self.status = tr("rust.history.copied", "Copied to clipboard").into();
                    if pending.handoff {
                        self.focus_seen = false;
                        focus_history(ui.ctx());
                    }
                }
            }
            #[cfg(target_os = "macos")]
            Ok(HistoryMessage::PasteResult(outcome)) => self.finish_paste(outcome, ui.ctx()),
            Ok(HistoryMessage::Open(command)) => {
                if let Some([window, pid]) = command
                    .filter(|[_, pid]| cfg!(target_os = "macos") || *pid != std::process::id())
                {
                    #[cfg(target_os = "macos")]
                    {
                        self.paste_result = None;
                        self.focus_seen = false;
                    }
                    self.origin = (pid != 0 && pid != std::process::id()).then_some([window, pid]);
                    self.focus_search = true;
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    focus_history(ui.ctx());
                    self.refresh = true;
                } else {
                    match self
                        .store
                        .previous()
                        .and_then(|id| id.map(|id| self.paste(id, false, ui)).transpose())
                    {
                        Ok(Some(true)) => self.status.clear(),
                        Ok(Some(false)) => {
                            self.status = tr(
                                "rust.history.previousCopied",
                                "Предыдущая запись скопирована",
                            )
                            .into()
                        }
                        Ok(None) => {
                            self.status = tr(
                                "rust.history.previousMissing",
                                "Предыдущая запись отсутствует",
                            )
                            .into()
                        }
                        Err(error) => self.status = error.to_string(),
                    }
                    self.refresh = true;
                }
            }
            Err(_) => {}
        }
        #[cfg(target_os = "macos")]
        {
            let focused = ui.input(|input| input.focused);
            // The deliberate focus hand-off during a paste must be allowed.
            // Any other switch risks reusing an origin from a different field.
            let handing_off = self
                .paste_result
                .as_ref()
                .is_some_and(|pending| pending.handoff);
            if self.focus_seen && !focused && !handing_off && self.viewer.is_none() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            self.focus_seen |= focused;
        }
        if self.refresh {
            self.refresh(ui.ctx());
        }
        self.poll(ui.ctx());
        #[cfg(target_os = "linux")]
        let ocr_pending = self.ocr.is_some();
        #[cfg(not(target_os = "linux"))]
        let ocr_pending = false;
        if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            if self.viewer.is_some() {
                self.viewer = None;
                self.focus_search = true;
            } else if !ocr_pending {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        let panel = ui.visuals().panel_fill;
        let border = ui.visuals().window_stroke;
        let muted = ui.visuals().weak_text_color();
        let mut operation = None;
        egui::Frame::new()
            .fill(panel)
            .stroke(border)
            .corner_radius(12)
            .inner_margin(10.)
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                if let Some(viewer) = &self.viewer {
                    egui::ScrollArea::both()
                        .max_height((ui.available_height() - 42.).max(32.))
                        .show(ui, |ui| {
                            if let Some(image) = &viewer.image {
                                ui.add(egui::Image::new(image).max_width(424.).max_height(440.));
                            } else {
                                let mut text = viewer.text.as_str();
                                ui.add(
                                    egui::TextEdit::multiline(&mut text)
                                        .desired_width(f32::INFINITY),
                                );
                            }
                        });
                    let id = viewer.id;
                    ui.horizontal(|ui| {
                        if ui.button(tr("history.ctx.paste", "Paste")).clicked() {
                            operation = Some(Action::Paste(id, false));
                        }
                        if ui.button(tr("rust.history.copy", "Copy")).clicked() {
                            operation = Some(Action::Copy(id));
                        }
                        if ui
                            .button(tr("rust.history.closePreview", "Close preview"))
                            .clicked()
                        {
                            self.viewer = None;
                            self.focus_search = true;
                        }
                    });
                    return;
                }
                let search = ui.add(
                    crate::appearance::text_input(&mut self.query)
                        .return_key(None)
                        .hint_text(tr("history.search", "Search clipboard"))
                        .desired_width(f32::INFINITY),
                );
                if std::mem::take(&mut self.focus_search) {
                    search.request_focus();
                }
                if search.changed() {
                    self.page = 0;
                    self.selected = 0;
                    self.refresh(ui.ctx());
                }
                let shown = self.entries.len().min(50);
                let mut scrolled = false;
                if shown > 0 {
                    use egui::{Key, Modifiers as M};
                    let key = |modifiers, key| {
                        ui.input_mut(|input| {
                            crate::appearance::consume_shortcut_key(input, modifiers, key)
                        })
                    };
                    if key(M::NONE, Key::ArrowDown) {
                        self.selected = (self.selected + 1).min(shown - 1);
                        scrolled = true;
                    } else if key(M::NONE, Key::ArrowUp) {
                        self.selected = self.selected.saturating_sub(1);
                        scrolled = true;
                    } else if key(M::NONE, Key::PageDown) {
                        self.selected = (self.selected + 5).min(shown - 1);
                        scrolled = true;
                    } else if key(M::NONE, Key::PageUp) {
                        self.selected = self.selected.saturating_sub(5);
                        scrolled = true;
                    }
                    let entry = &self.entries[self.selected.min(shown - 1)];
                    operation = if key(M::SHIFT, Key::Enter) {
                        Some(Action::Paste(entry.id, true))
                    } else if key(M::NONE, Key::Enter) {
                        Some(Action::Paste(entry.id, false))
                    } else if key(M::CTRL, Key::O) {
                        Some(Action::View(entry.id))
                    } else if key(M::CTRL, Key::P) {
                        Some(Action::Pin(entry.id, !entry.pinned))
                    } else if key(M::CTRL, Key::Delete)
                        || (self.query.is_empty() || !search.has_focus())
                            && key(M::NONE, Key::Delete)
                    {
                        Some(Action::Remove(entry.id))
                    } else {
                        [
                            Key::Num1,
                            Key::Num2,
                            Key::Num3,
                            Key::Num4,
                            Key::Num5,
                            Key::Num6,
                            Key::Num7,
                            Key::Num8,
                            Key::Num9,
                        ]
                        .into_iter()
                        .zip(&self.entries)
                        .find_map(|(digit, item)| {
                            ui.input_mut(|input| consume_paste_digit(input, digit))
                                .then_some(Action::Paste(item.id, false))
                        })
                    };
                    #[cfg(target_os = "linux")]
                    if operation.is_none()
                        && entry.kind == 2
                        && !ocr_pending
                        && self.ocr_available
                        && key(M::CTRL, Key::T)
                    {
                        operation = Some(Action::Ocr(entry.id));
                    }
                }
                if shown == 0 && self.search.is_none() {
                    ui.label(tr("history.empty", "Nothing yet — copy something"));
                }
                let list_height = (ui.available_height() - 85.).max(24.);
                egui::ScrollArea::vertical()
                    .max_height(list_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 8.;
                        let row_padding = egui::vec2(8., 7.);
                        let badge_size = 20.;
                        let preview_indent = 28.;
                        let preview_end_padding = 27.;
                        for index in 0..shown {
                            let entry = self.entries[index].clone();
                            let width = ui.available_width();
                            let content_width =
                                (width - row_padding.x - preview_indent - preview_end_padding)
                                    .max(1.);
                            let text_preview = (entry.kind != 2).then(|| {
                                let text = entry
                                    .preview
                                    .lines()
                                    .take(4)
                                    .map(|line| {
                                        if entry.kind == 3 {
                                            let name = std::path::Path::new(line)
                                                .file_name()
                                                .and_then(|name| name.to_str())
                                                .unwrap_or(line);
                                            format!("📄 {name}")
                                        } else {
                                            line.replace('\t', " ")
                                        }
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                let mut layout = egui::text::LayoutJob::simple(
                                    text,
                                    egui::FontId::proportional(13.5),
                                    ui.visuals().text_color(),
                                    content_width,
                                );
                                layout.wrap.max_rows = 4;
                                ui.fonts_mut(|fonts| fonts.layout_job(layout))
                            });
                            let image_preview =
                                self.thumbnails.get(&entry.id).and_then(Option::as_ref).map(
                                    |texture| {
                                        let source = egui::load::SizedTexture::from_handle(texture);
                                        let image = egui::Image::new(source)
                                            .max_height(110.)
                                            .max_width(content_width.min(360.))
                                            .corner_radius(5);
                                        let size = image.calc_size(
                                            egui::vec2(content_width, 110.),
                                            Some(texture.size_vec2()),
                                        );
                                        (image, size)
                                    },
                                );
                            let preview_height = text_preview.as_ref().map_or_else(
                                || {
                                    image_preview
                                        .as_ref()
                                        .map_or(badge_size, |(_, size)| size.y + 2.)
                                },
                                |text| text.size().y,
                            );
                            let (rect, row) = ui.allocate_exact_size(
                                egui::vec2(
                                    width,
                                    preview_height.max(badge_size) + 2. * row_padding.y,
                                ),
                                egui::Sense::click(),
                            );
                            if scrolled && index == self.selected {
                                row.scroll_to_me(None);
                            }
                            if !ui.is_rect_visible(rect) {
                                continue;
                            }
                            if row.clicked() || row.secondary_clicked() {
                                self.selected = index;
                            }
                            if row.double_clicked() {
                                operation = Some(Action::Paste(entry.id, false));
                            }
                            if self.selected == index {
                                ui.painter()
                                    .rect_filled(rect, 8, ui.visuals().selection.bg_fill);
                            }
                            let left = rect.left() + row_padding.x;
                            let top = rect.top() + row_padding.y;
                            if index < 9 {
                                let badge = egui::Rect::from_min_size(
                                    egui::pos2(left, top),
                                    egui::Vec2::splat(badge_size),
                                );
                                ui.painter().rect_filled(
                                    badge,
                                    5,
                                    ui.visuals().widgets.inactive.bg_fill,
                                );
                                ui.painter().text(
                                    badge.center(),
                                    egui::Align2::CENTER_CENTER,
                                    (index + 1).to_string(),
                                    egui::FontId::proportional(11.),
                                    ui.visuals().text_color(),
                                );
                            }
                            if entry.pinned {
                                ui.painter().text(
                                    egui::pos2(rect.right() - 7., top),
                                    egui::Align2::RIGHT_TOP,
                                    "📌",
                                    egui::FontId::proportional(13.),
                                    muted,
                                );
                            }
                            let content = egui::Rect::from_min_max(
                                egui::pos2(left + preview_indent, top),
                                egui::pos2(
                                    rect.right() - preview_end_padding,
                                    rect.bottom() - row_padding.y,
                                ),
                            );
                            if let Some(text) = text_preview {
                                ui.painter().with_clip_rect(content).galley(
                                    content.min,
                                    text,
                                    ui.visuals().text_color(),
                                );
                            } else {
                                if image_preview.is_none() {
                                    self.thumbnail(entry.id, ui.ctx());
                                }
                                let mut ui = ui.new_child(
                                    egui::UiBuilder::new().id_salt(entry.id).max_rect(content),
                                );
                                ui.set_clip_rect(ui.clip_rect().intersect(content));
                                if let Some((image, _)) = image_preview {
                                    egui::Frame::new()
                                        .stroke(border)
                                        .corner_radius(6)
                                        .show(&mut ui, |ui| ui.add(image));
                                } else if self.thumbnails.contains_key(&entry.id) {
                                    ui.add(
                                        egui::Label::new(tr(
                                            "history.loadFailed",
                                            "Image preview unavailable",
                                        ))
                                        .selectable(false),
                                    );
                                } else {
                                    ui.spinner();
                                }
                            }
                            row.context_menu(|ui| {
                                let mut command = |label, shortcut, action| {
                                    if ui
                                        .add(egui::Button::new(label).shortcut_text(shortcut))
                                        .clicked()
                                    {
                                        operation = Some(action);
                                        ui.close();
                                    }
                                };
                                command(
                                    tr("history.ctx.open", "Open"),
                                    "Ctrl+O",
                                    Action::View(entry.id),
                                );
                                command(
                                    tr("history.ctx.paste", "Paste"),
                                    "Enter",
                                    Action::Paste(entry.id, false),
                                );
                                if entry.kind == 1 {
                                    command(
                                        tr("history.ctx.plain", "Paste as plain text"),
                                        "Shift+Enter",
                                        Action::Paste(entry.id, true),
                                    );
                                }
                                command(
                                    tr("rust.history.copy", "Copy"),
                                    "",
                                    Action::Copy(entry.id),
                                );
                                #[cfg(target_os = "linux")]
                                if entry.kind == 2 && !ocr_pending && self.ocr_available {
                                    command(
                                        tr("history.ctx.ocr", "Copy text from image"),
                                        "Ctrl+T",
                                        Action::Ocr(entry.id),
                                    );
                                }
                                let pin = if entry.pinned {
                                    tr("history.ctx.unpin", "Unpin")
                                } else {
                                    tr("history.ctx.pin", "Pin")
                                };
                                command(pin, "Ctrl+P", Action::Pin(entry.id, !entry.pinned));
                                command(
                                    tr("history.ctx.delete", "Delete"),
                                    "Del",
                                    Action::Remove(entry.id),
                                );
                            });
                            if entry.kind != 2 {
                                row.on_hover_text(entry.preview);
                            }
                        }
                    });
                if self.page > 0 || self.entries.len() > 50 {
                    ui.horizontal(|ui| {
                        if self.page > 0
                            && ui.small_button(tr("rust.common.back", "Back")).clicked()
                        {
                            self.page -= 1;
                            self.selected = 0;
                            self.refresh = true;
                        }
                        if self.entries.len() > 50
                            && ui.small_button(tr("rust.common.next", "Next")).clicked()
                        {
                            self.page += 1;
                            self.selected = 0;
                            self.refresh = true;
                        }
                    });
                }
                ui.separator();
                ui.label(
                    egui::RichText::new(tr(
                        "history.hints",
                        "Enter paste · Ctrl+O open · Ctrl+P pin · Del delete",
                    ))
                    .size(11.5)
                    .color(muted),
                );
                if !self.status.is_empty() {
                    ui.label(egui::RichText::new(&self.status).size(11.5).color(muted));
                }
            });
        if let Some(operation) = operation
            && let Err(error) = self.action(operation, ui)
        {
            self.status = error.to_string();
        }
        if self.refresh {
            ui.ctx().request_repaint();
        }
    }
}

#[cfg(target_os = "linux")]
#[path = "linux/history_ocr.rs"]
mod linux_ocr;
