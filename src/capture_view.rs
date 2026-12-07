use crate::locale::text as tr;
use crate::{
    capture::{self, MAX_POINTS, Point, Stroke, Tool},
    config::CaptureShape,
};
use eframe::egui::{self, Color32, Pos2, Rect, TextureHandle, Vec2};
use image::RgbaImage;
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::Arc,
    time::Duration,
};

#[cfg(target_os = "macos")]
#[path = "capture_view/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "capture_view/windows.rs"]
mod platform;
#[cfg(target_os = "macos")]
pub use platform::open_clipboard_images;
use platform::{History, OriginalClip, Window, load_history_image};

fn open_history(profile: &Path) -> io::Result<History> {
    #[cfg(all(test, target_os = "macos"))]
    return History::open_test(profile);
    #[cfg(not(all(test, target_os = "macos")))]
    History::open(profile)
}

type AppResult = Result<(), Box<dyn std::error::Error>>;

pub const CAPTURE_CANCELED: i32 = 2;
pub const RETAKE_PROBE_ARG: &str = "--retake-probe";

#[derive(Clone, Copy)]
pub enum CaptureSource {
    Desktop,
    CachedProbe,
}

pub fn run_capture(
    profile: PathBuf,
    destination: &str,
    shape: CaptureShape,
    source: CaptureSource,
) -> io::Result<bool> {
    let to_file = match destination {
        "file" => true,
        "clipboard" => false,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unknown screenshot destination",
            ));
        }
    };
    let image = match source {
        CaptureSource::Desktop => platform::select_capture(shape)?,
        // An inactive Windows test desktop cannot capture screen pixels.
        CaptureSource::CachedProbe => Some(capture::load_last(&profile)?),
    };
    let Some(image) = image else {
        return Ok(false);
    };
    let export = if to_file {
        let Some(path) = platform::save_path(platform::NO_WINDOW)? else {
            return Ok(false);
        };
        capture::write_jpeg(&image, &path)
    } else {
        platform::publish_image(platform::NO_WINDOW, &image)
    };
    finish_capture(&profile, &image, export)
}

fn finish_capture(profile: &Path, image: &RgbaImage, export: io::Result<()>) -> io::Result<bool> {
    export?;
    if let Err(error) = capture::remember(image, profile) {
        crate::runtime_log::write(
            "WARN",
            format_args!("Could not cache the exported screenshot for editing: {error}"),
        );
    }
    Ok(true)
}

pub fn run_editor(profile: &Path, for_save: bool, source: CaptureSource) -> AppResult {
    let image = capture::load_last(profile);
    #[cfg(target_os = "macos")]
    let image = image.or_else(|error| {
        if error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
        if let Some(path) = crate::macos::latest_saved_screenshot()? {
            return crate::unix_history_view::image(&std::fs::read(path)?);
        }
        Err(error)
    });
    let image = image?;
    let gallery = screenshot_gallery(profile, &image);
    run_image_editor(
        profile,
        for_save,
        image,
        String::new(),
        gallery,
        true,
        source,
    )
}

/// The new screenshot first, then the images in clipboard history, so the
/// arrows also browse earlier screenshots. The screenshot is usually already
/// the newest history image (it was copied); that copy is left out.
fn screenshot_gallery(profile: &Path, screenshot: &RgbaImage) -> Option<Gallery> {
    let store = open_history(profile).ok()?;
    let mut ids = store.image_ids().ok()?;
    if let Some(&newest) = ids.first()
        && load_history_image(&store, newest).is_ok_and(|(image, _)| image == *screenshot)
    {
        ids.remove(0);
    }
    Some(Gallery {
        store,
        ids: std::iter::once(Entry::Capture)
            .chain(ids.into_iter().map(Entry::History))
            .collect(),
        position: 0,
        original: None,
        capture: Some(screenshot.clone()),
        annotations: HashMap::new(),
        #[cfg(windows)]
        origin: None,
    })
}

pub fn run_clipboard_images(profile: &Path, origin: usize, selected: Option<i64>) -> AppResult {
    #[cfg(target_os = "macos")]
    let _ = origin;
    let store = open_history(profile)?;
    let ids = store.image_ids()?;
    let initial = if let Some(id) = selected {
        let position = ids.iter().position(|&entry| entry == id);
        position.and_then(|index| {
            load_history_image(&store, id)
                .ok()
                .map(|image| (index, image))
        })
    } else {
        ids.iter().enumerate().find_map(|(index, &id)| {
            load_history_image(&store, id)
                .ok()
                .map(|image| (index, image))
        })
    };
    let Some((position, (image, original))) = initial else {
        crate::locale::load(profile);
        let message = tr(
            "rust.clipboardImages.empty",
            "No viewable image found in clipboard history.",
        );
        platform::notify(message);
        return Ok(());
    };
    let caption = platform::caption(&original);
    let gallery = Gallery {
        store,
        ids: ids.into_iter().map(Entry::History).collect(),
        position,
        original: Some(original),
        capture: None,
        annotations: HashMap::new(),
        #[cfg(windows)]
        origin: (origin != 0).then_some(origin),
    };
    run_image_editor(
        profile,
        false,
        image,
        caption,
        Some(gallery),
        false,
        CaptureSource::Desktop,
    )
}

fn run_image_editor(
    profile: &Path,
    for_save: bool,
    image: RgbaImage,
    caption: String,
    gallery: Option<Gallery>,
    screenshot: bool,
    capture_source: CaptureSource,
) -> AppResult {
    let appearance = crate::locale::load(profile);
    let title = if screenshot {
        tr("paint.title", "Screenshot editor")
    } else {
        tr("rust.clipboardImages.title", "Clipboard images")
    };
    let profile = profile.to_owned();
    let options = eframe::NativeOptions {
        viewport: crate::appearance::window()
            .with_inner_size([1100., 760.])
            .with_min_inner_size([760., 520.]),
        centered: true,
        #[cfg(target_os = "macos")]
        event_loop_builder: Some(Box::new(|builder| {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
            builder
                .with_activation_policy(ActivationPolicy::Accessory)
                .with_activate_ignoring_other_apps(true);
        })),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        &format!("Typlo — {title}"),
        options,
        Box::new(move |creation| {
            #[cfg(windows)]
            platform::mark_window(creation, screenshot);
            crate::appearance::configure(&creation.egui_ctx);
            crate::locale::theme(&creation.egui_ctx, appearance.ui_theme);
            crate::locale::fonts(&creation.egui_ctx, &appearance.ui_language);
            Ok(Box::new(Editor {
                texture: texture(&creation.egui_ctx, &image, "latest-screenshot"),
                profile,
                for_save,
                capture_source,
                retake: None,
                gallery,
                image,
                caption,
                history: vec![Vec::new()],
                index: 0,
                draft: None,
                tool: Tool::Pen,
                width: 5.,
                color: [239, 68, 68],
                status: if !screenshot {
                    ""
                } else if for_save {
                    tr(
                        "paint.ready",
                        "Draw on the image, then save as JPEG or copy.",
                    )
                } else {
                    tr(
                        "paint.clipboard",
                        "Original copied. Copy again after drawing to update the clipboard.",
                    )
                }
                .into(),
                typing: false,
                view: View::default(),
                screenshot,
            }))
        }),
    )?;
    Ok(())
}

type UndoHistory = Vec<Vec<Arc<Stroke>>>;

/// One image the arrows can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Entry {
    /// The screenshot just taken, which may not be in history yet.
    Capture,
    History(i64),
}

struct Gallery {
    store: History,
    ids: Vec<Entry>,
    position: usize,
    /// The clip of the shown history image, copied as it was when nothing
    /// is drawn on it; `None` for the new screenshot.
    original: Option<OriginalClip>,
    /// The new screenshot, for [`Entry::Capture`].
    capture: Option<RgbaImage>,
    annotations: HashMap<Entry, (UndoHistory, usize)>,
    #[cfg(windows)]
    origin: Option<usize>,
}

impl Gallery {
    fn load(&self, entry: Entry) -> io::Result<(RgbaImage, Option<OriginalClip>)> {
        match entry {
            Entry::Capture => self
                .capture
                .clone()
                .map(|image| (image, None))
                .ok_or_else(|| io::ErrorKind::NotFound.into()),
            Entry::History(id) => {
                load_history_image(&self.store, id).map(|(image, clip)| (image, Some(clip)))
            }
        }
    }
}

struct Editor {
    profile: PathBuf,
    for_save: bool,
    capture_source: CaptureSource,
    retake: Option<Child>,
    gallery: Option<Gallery>,
    image: RgbaImage,
    caption: String,
    texture: TextureHandle,
    history: UndoHistory,
    index: usize,
    draft: Option<Stroke>,
    tool: Tool,
    width: f32,
    color: [u8; 3],
    status: String,
    /// A text field (a line width being typed) had focus at the end of the
    /// last frame. egui drops that focus on Esc before the next frame runs,
    /// so this is how Esc knows it belonged to the field.
    typing: bool,
    /// Zoom and position of the image, reset for each image.
    view: View,
    /// Opened after a capture: offers a new capture and says what was copied.
    screenshot: bool,
}

impl Editor {
    fn navigate(&mut self, context: &egui::Context, direction: isize) {
        let Some(gallery) = &mut self.gallery else {
            return;
        };
        let mut position = gallery.position;
        while let Some(next) = position.checked_add_signed(direction) {
            let Some(&id) = gallery.ids.get(next) else {
                break;
            };
            position = next;
            let Ok((image, original)) = gallery.load(id) else {
                continue;
            };
            let outgoing = gallery.ids[gallery.position];
            let (history, index) = gallery
                .annotations
                .remove(&id)
                .unwrap_or_else(|| (vec![vec![]], 0));
            if self.history.len() > 1 {
                gallery.annotations.insert(
                    outgoing,
                    (std::mem::replace(&mut self.history, history), self.index),
                );
            } else {
                self.history = history;
            }
            self.index = index;
            gallery.position = position;
            self.texture = texture(context, &image, "clipboard-image");
            self.image = image;
            self.caption = original.as_ref().map(platform::caption).unwrap_or_default();
            gallery.original = original;
            self.status.clear();
            self.view = View::default();
            return;
        }
    }

    fn commit(&mut self, strokes: Vec<Arc<Stroke>>) {
        self.history.truncate(self.index + 1);
        self.history.push(strokes);
        if self.history.len() > 101 {
            self.history.remove(0);
        }
        self.index = self.history.len() - 1;
        self.status = tr("paint.changed", "Changes ready · Copy or save to export.").into();
    }

    fn original_for_copy(&self) -> Option<&OriginalClip> {
        self.gallery
            .as_ref()
            .filter(|_| self.history[self.index].is_empty())
            .and_then(|gallery| gallery.original.as_ref())
    }

    fn copy(&self, window: Window) -> io::Result<()> {
        if let Some(clip) = self.original_for_copy() {
            return platform::publish_original(window, clip, &self.image);
        }
        platform::publish_image(window, &self.rendered())
    }

    fn rendered(&self) -> RgbaImage {
        let mut output = self.image.clone();
        for stroke in &self.history[self.index] {
            stroke.draw(&mut output);
        }
        output
    }

    fn start_retake(
        &mut self,
        frame: &eframe::Frame,
        context: &egui::Context,
        shape: CaptureShape,
    ) -> io::Result<()> {
        let window = frame
            .winit_window()
            .ok_or_else(|| io::Error::other("Screenshot editor window unavailable"))?;
        let executable = std::env::current_exe()?;
        window.set_visible(false);
        let mut command = Command::new(executable);
        command
            .arg("--capture")
            .arg(&self.profile)
            .arg(if self.for_save { "file" } else { "clipboard" })
            .arg(shape.arg())
            .arg("--report-cancel");
        if matches!(self.capture_source, CaptureSource::CachedProbe) {
            command.arg(RETAKE_PROBE_ARG);
        }
        let child = command
            .spawn()
            .inspect_err(|_| restore_editor_window(frame))?;
        self.retake = Some(child);
        context.request_repaint_after(Duration::from_millis(50));
        Ok(())
    }

    fn complete_retake(
        &mut self,
        context: &egui::Context,
        result: io::Result<bool>,
        restore: impl FnOnce(),
    ) {
        match result {
            Ok(true) => context.send_viewport_cmd(egui::ViewportCommand::Close),
            result => {
                if let Err(error) = result {
                    self.status = error.to_string();
                }
                restore();
            }
        }
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        if let Some(mut child) = self.retake.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn restore_editor_window(frame: &eframe::Frame) {
    if let Some(window) = frame.winit_window() {
        window.set_visible(true);
        window.focus_window();
    }
}

fn retake_result(exit_code: Option<i32>) -> io::Result<bool> {
    match exit_code {
        Some(0) => Ok(true),
        Some(CAPTURE_CANCELED) => Ok(false),
        _ => Err(io::Error::other(tr(
            "capture.failed",
            "Could not capture the screen",
        ))),
    }
}

/// Room on each side of a gallery image for the previous and next arrows.
const GALLERY_GUTTER: f32 = 64.;

#[derive(Default)]
struct ToolbarActions {
    copy: bool,
    save: bool,
    undo: bool,
    redo: bool,
    clear: bool,
    /// Where the line width field is, for tests that type into it.
    #[cfg_attr(not(test), allow(dead_code))]
    width_field: Option<Rect>,
}

const TOOLS: [(Tool, &str, &str, &str); 4] = [
    (Tool::Pen, "✎", "paint.pen", "Pen"),
    (Tool::Marker, "▰", "paint.marker", "Marker"),
    (Tool::Arrow, "↗", "paint.arrow", "Arrow"),
    (Tool::Rectangle, "□", "paint.rectangle", "Frame"),
];

const COLORS: [(u32, &str, &str); 8] = [
    (0xef4444, "paint.red", "Red"),
    (0xf97316, "paint.orange", "Orange"),
    (0xfacc15, "paint.yellow", "Yellow"),
    (0x22c55e, "paint.green", "Green"),
    (0x38bdf8, "paint.blue", "Blue"),
    (0xa78bfa, "paint.purple", "Purple"),
    (0xffffff, "paint.white", "White"),
    (0x151922, "paint.black", "Black"),
];

impl Editor {
    /// What Esc does this frame: `None` when it was not pressed or a text
    /// field (the line width being typed) takes it to cancel the typing;
    /// `Some(false)` when it dropped the stroke being drawn; `Some(true)` when
    /// the window should close.
    fn escape(&mut self, context: &egui::Context) -> Option<bool> {
        if self.typing
            || context.text_edit_focused()
            || !context.input(|input| input.key_pressed(egui::Key::Escape))
        {
            return None;
        }
        Some(self.draft.take().is_none())
    }

    /// Wheel (or pinch) zooms around the pointer, the right or middle button
    /// drags the zoomed image, a double click fits it to the window again.
    fn zoom_and_pan(&mut self, ui: &egui::Ui, response: &egui::Response, area: Rect) {
        if let Some(pointer) = response.hover_pos() {
            let options = ui.ctx().options(|options| options.input_options);
            let factor = ui.input(|input| image_zoom_factor(input, options));
            if factor != 1. {
                self.view.zoom_at(area, &self.image, pointer, factor);
                ui.ctx().request_repaint();
            }
        }
        if response.dragged_by(egui::PointerButton::Secondary)
            || response.dragged_by(egui::PointerButton::Middle)
        {
            self.view.pan(area, &self.image, response.drag_delta());
        }
        if response.double_clicked() {
            self.view = View::default();
        }
    }

    /// The image with its drawings, zoom and pan, and the previous/next
    /// arrows beside it.
    fn canvas(&mut self, ui: &mut egui::Ui, context: &egui::Context) {
        let backdrop = ui.available_rect_before_wrap();
        ui.painter()
            .rect_filled(backdrop, 0, crate::appearance::rgb(0x181d27));
        let image_area = backdrop.shrink2(egui::vec2(GALLERY_GUTTER, 12.));
        let response = ui.interact(
            image_area,
            ui.id().with("annotations"),
            egui::Sense::click_and_drag(),
        );
        // Resizing changes the allowed center even without zoom or pan input.
        self.view.clamp(image_area, &self.image);
        self.zoom_and_pan(ui, &response, image_area);
        let rect = self.view.rect(image_area, &self.image);
        let painter = ui.painter_at(image_area);
        paint_image(&painter, &self.texture, rect);
        let visible = rect.intersect(image_area);
        let panning = response.dragged_by(egui::PointerButton::Secondary)
            || response.dragged_by(egui::PointerButton::Middle);
        if panning {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if response
            .hover_pos()
            .is_some_and(|position| visible.contains(position))
        {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
        if response.drag_started_by(egui::PointerButton::Primary)
            && self.history[self.index].len() < 512
            && let Some(start) = ui.input(|input| input.pointer.press_origin())
            && visible.contains(start)
        {
            self.draft = Some(Stroke {
                tool: self.tool,
                color: self.color,
                width: self.width,
                points: vec![to_pixel(start, rect, &self.image)],
            });
        }
        if (response.dragged_by(egui::PointerButton::Primary)
            || response.drag_stopped_by(egui::PointerButton::Primary))
            && let Some(stroke) = &mut self.draft
            && let Some(position) = ui.input(|input| input.pointer.latest_pos())
        {
            add_point(
                &mut stroke.points,
                to_pixel(position, rect, &self.image),
                matches!(stroke.tool, Tool::Arrow | Tool::Rectangle),
            );
        }
        if response.drag_stopped_by(egui::PointerButton::Primary)
            && let Some(stroke) = self.draft.take()
        {
            let mut strokes = self.history[self.index].clone();
            strokes.push(Arc::new(stroke));
            self.commit(strokes);
        }
        for stroke in self.history[self.index]
            .iter()
            .map(Arc::as_ref)
            .chain(self.draft.iter())
        {
            let [r, g, b] = stroke.color;
            let style = egui::Stroke::new(
                stroke.width * rect.width() / self.image.width() as f32,
                Color32::from_rgba_unmultiplied(r, g, b, stroke.alpha()),
            );
            for path in stroke.paths() {
                painter.add(egui::Shape::line(
                    path.into_iter()
                        .map(|point| from_pixel(point, rect, &self.image))
                        .collect(),
                    style,
                ));
            }
        }
        if let Some(gallery) = &self.gallery
            && self.draft.is_none()
        {
            let (position, count) = (gallery.position, gallery.ids.len());
            let y = backdrop.center().y;
            let previous = gallery_arrow(
                ui,
                egui::pos2(backdrop.left() + GALLERY_GUTTER / 2., y),
                false,
                position > 0,
                tr("rust.clipboardImages.previous", "Previous image"),
            );
            let next = gallery_arrow(
                ui,
                egui::pos2(backdrop.right() - GALLERY_GUTTER / 2., y),
                true,
                position + 1 < count,
                tr("rust.clipboardImages.next", "Next image"),
            );
            if let Some(direction) = previous.then_some(-1).or(next.then_some(1)) {
                self.navigate(context, direction);
                context.request_repaint();
            }
        }
    }

    /// Called at the end of every frame; see [`Editor::typing`].
    fn remember_typing(&mut self, context: &egui::Context) {
        self.typing = context.text_edit_focused();
    }

    /// Left/Right browse the gallery, except while a text field (the line
    /// width being typed) has focus: there they move the text cursor.
    fn gallery_key_navigation(&self, context: &egui::Context) -> Option<isize> {
        use egui::{Key, Modifiers};
        if self.gallery.is_none() || self.draft.is_some() || context.text_edit_focused() {
            return None;
        }
        let key = |key| {
            context.input_mut(|input| {
                crate::appearance::consume_shortcut_key(input, Modifiers::NONE, key)
            })
        };
        if key(Key::ArrowLeft) {
            Some(-1)
        } else if key(Key::ArrowRight) {
            Some(1)
        } else {
            None
        }
    }

    /// Clipboard images: one compact row with drawing tools on the left and
    /// Copy and Save on the right, so the image gets the height.
    fn gallery_toolbar(&mut self, ui: &mut egui::Ui) -> ToolbarActions {
        let mut actions = ToolbarActions::default();
        egui::Panel::top("gallery-toolbar")
            .frame(egui::Frame::new().fill(ui.visuals().panel_fill))
            .show_separator_line(true)
            .show_inside(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        // The drawing tools wrap into the room left of Copy
                        // and Save (measured on the previous frame) instead of
                        // running under them in a narrow window.
                        let actions_id = ui.id().with("gallery-actions-width");
                        let actions_width = ui
                            .ctx()
                            .data(|data| data.get_temp::<f32>(actions_id))
                            .unwrap_or(260.);
                        ui.horizontal_top(|ui| {
                            let tools_width =
                                (ui.available_width() - actions_width - 16.).max(160.);
                            ui.allocate_ui_with_layout(
                                egui::vec2(tools_width, 0.),
                                egui::Layout::left_to_right(egui::Align::Center)
                                    .with_main_wrap(true),
                                |ui| self.gallery_tools(ui, &mut actions),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                let width = ui
                                    .horizontal(|ui| {
                                        actions.copy = ui
                                            .add(crate::appearance::primary_button(tr(
                                                "capture.copy",
                                                "Copy",
                                            )))
                                            .on_hover_text("Ctrl+C")
                                            .clicked();
                                        actions.save = ui
                                            .button(tr("capture.save", "Save JPEG…"))
                                            .on_hover_text("Ctrl+S")
                                            .clicked();
                                    })
                                    .response
                                    .rect
                                    .width();
                                ui.ctx()
                                    .data_mut(|data| data.insert_temp(actions_id, width));
                            });
                        });
                    });
            });
        actions
    }

    fn gallery_tools(&mut self, ui: &mut egui::Ui, actions: &mut ToolbarActions) {
        ui.spacing_mut().item_spacing.x = 4.;
        for (tool, symbol, key, fallback) in TOOLS {
            ui.selectable_value(&mut self.tool, tool, egui::RichText::new(symbol).size(16.))
                .on_hover_text(tr(key, fallback));
        }
        ui.separator();
        for (rgb, key, fallback) in COLORS {
            if color_dot(ui, rgb, self.color)
                .on_hover_text(tr(key, fallback))
                .clicked()
            {
                self.color = rgb_bytes(rgb);
            }
        }
        ui.separator();
        actions.width_field = ui
            .add(
                egui::DragValue::new(&mut self.width)
                    .range(1.0..=32.0)
                    .speed(0.2)
                    .fixed_decimals(0)
                    .suffix(" px")
                    // A typed width applies on Enter; Esc cancels it.
                    .update_while_editing(false),
            )
            .on_hover_text(tr("paint.width", "Width"))
            .rect
            .into();
        ui.separator();
        actions.undo = ui
            .add_enabled(self.index > 0, egui::Button::new("↶"))
            .on_hover_text(format!("{} · Ctrl+Z", tr("paint.undo", "Undo")))
            .clicked();
        actions.redo = ui
            .add_enabled(self.index + 1 < self.history.len(), egui::Button::new("↷"))
            .on_hover_text(format!("{} · Ctrl+Y", tr("paint.redo", "Redo")))
            .clicked();
        actions.clear = ui
            .add_enabled(!self.history[self.index].is_empty(), egui::Button::new("✖"))
            .on_hover_text(tr("paint.clear", "Clear drawings"))
            .clicked();
    }

    /// One thin row: new capture buttons (after a screenshot), caption or
    /// status on the left; position, size and zoom on the right.
    fn gallery_footer(&self, ui: &mut egui::Ui) -> Option<CaptureShape> {
        let mut retake = None;
        let position = self
            .gallery
            .as_ref()
            .map(|gallery| format!("{} / {}  ·  ", gallery.position + 1, gallery.ids.len()))
            .unwrap_or_default();
        egui::Panel::bottom("gallery-footer")
            .frame(egui::Frame::new().fill(ui.visuals().panel_fill))
            .show_separator_line(true)
            .show_inside(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(14, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let muted = ui.visuals().weak_text_color();
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{position}{} × {} px{}",
                                            self.image.width(),
                                            self.image.height(),
                                            if self.view.is_zoomed() {
                                                format!(
                                                    "  ·  {:.0}%",
                                                    self.view.zoom * 100.
                                                )
                                            } else {
                                                String::new()
                                            },
                                        ))
                                        .size(12.)
                                        .color(muted),
                                    )
                                    .on_hover_text(format!(
                                        "{}\n{}",
                                        tr(
                                            "rust.clipboardImages.zoomHint",
                                            "Wheel to zoom · drag with the right button to move · double-click to fit",
                                        ),
                                        tr(
                                            "paint.keys",
                                            "Ctrl+Z undo · Ctrl+Y redo · Esc close",
                                        )
                                    ));
                                    ui.with_layout(
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            if self.screenshot {
                                                for &shape in platform::CAPTURE_SHAPES {
                                                    let label = match shape {
                                                        CaptureShape::Rectangle => tr("capture.rectangle", "Rectangle"),
                                                        CaptureShape::Free => tr("capture.freehand", "Freehand"),
                                                    };
                                                    if ui
                                                        .small_button(label)
                                                        .on_hover_text(tr(
                                                            "paint.retake",
                                                            "New capture",
                                                        ))
                                                        .clicked()
                                                    {
                                                        retake = Some(shape);
                                                    }
                                                }
                                                ui.add_space(8.);
                                            }
                                            if !self.status.is_empty() {
                                                ui.label(
                                                    egui::RichText::new(&self.status)
                                                        .size(12.)
                                                        .color(ui.visuals().selection.stroke.color),
                                                );
                                            } else if !self.caption.is_empty() {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(
                                                            self.caption
                                                                .lines()
                                                                .next()
                                                                .unwrap_or_default(),
                                                        )
                                                        .size(12.),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(&self.caption);
                                            }
                                        },
                                    );
                                },
                            );
                        });
                    });
            });
        retake
    }
}

fn rgb_bytes(rgb: u32) -> [u8; 3] {
    let color = crate::appearance::rgb(rgb);
    [color.r(), color.g(), color.b()]
}

/// A round colour swatch; the chosen colour gets an accent ring.
fn color_dot(ui: &mut egui::Ui, rgb: u32, chosen: [u8; 3]) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(22.), egui::Sense::click());
    let selected = chosen == rgb_bytes(rgb);
    let painter = ui.painter();
    let center = rect.center();
    if selected {
        painter.circle_stroke(
            center,
            10.,
            egui::Stroke::new(2_f32, ui.visuals().selection.stroke.color),
        );
    }
    painter.circle(
        center,
        if selected { 6.5 } else { 8. },
        crate::appearance::rgb(rgb),
        egui::Stroke::new(
            1_f32,
            if response.hovered() {
                ui.visuals().strong_text_color()
            } else {
                Color32::from_gray(120)
            },
        ),
    );
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// A large round previous/next button beside a gallery image. Returns
/// whether it was clicked.
fn gallery_arrow(
    ui: &mut egui::Ui,
    center: Pos2,
    forward: bool,
    enabled: bool,
    label: &str,
) -> bool {
    let rect = Rect::from_center_size(center, egui::Vec2::splat(44.));
    let response = ui.interact(
        rect,
        ui.id().with(("gallery-arrow", forward)),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    let hovered = enabled && response.hovered();
    let painter = ui.painter();
    painter.circle_filled(
        center,
        22.,
        Color32::from_white_alpha(if hovered {
            46
        } else if enabled {
            24
        } else {
            8
        }),
    );
    let ink = Color32::from_white_alpha(if hovered {
        255
    } else if enabled {
        210
    } else {
        60
    });
    let side = if forward { -1. } else { 1. };
    painter.add(egui::Shape::line(
        vec![
            center + egui::vec2(5. * side, -10.),
            center + egui::vec2(-5. * side, 0.),
            center + egui::vec2(5. * side, 10.),
        ],
        egui::Stroke::new(3_f32, ink),
    ));
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_text(label).clicked()
}

impl eframe::App for Editor {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn logic(&mut self, context: &egui::Context, frame: &mut eframe::Frame) {
        let Some(child) = &mut self.retake else {
            return;
        };
        let result = match child.try_wait() {
            Ok(Some(status)) => retake_result(status.code()),
            Ok(None) => {
                context.request_repaint_after(Duration::from_millis(50));
                return;
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        };
        self.retake = None;
        self.complete_retake(context, result, || restore_editor_window(frame));
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        use egui::{Key, Modifiers};
        if self.retake.is_some() {
            return;
        }
        #[cfg(windows)]
        if let Some(origin) = self
            .gallery
            .as_mut()
            .and_then(|gallery| gallery.origin.take())
        {
            platform::focus_gallery(platform::window(frame), origin);
        }
        let context = ui.ctx().clone();
        let key = |modifiers, key| {
            context
                .input_mut(|input| crate::appearance::consume_shortcut_key(input, modifiers, key))
        };
        let ctrl = |button| key(Modifiers::CTRL, button);
        if let Some(close) = self.escape(&context) {
            if close {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }
        let navigate = self.gallery_key_navigation(&context);
        let mut copy_clicked = false;
        let mut save_clicked = false;
        let mut undo = false;
        let mut redo = false;
        let mut clear = false;
        let actions = self.gallery_toolbar(ui);
        copy_clicked |= actions.copy;
        save_clicked |= actions.save;
        undo |= actions.undo;
        redo |= actions.redo;
        clear |= actions.clear;
        let retake = self.gallery_footer(ui);
        if self.draft.is_none() {
            let shift_redo = key(Modifiers::CTRL | Modifiers::SHIFT, Key::Z);
            if (redo || shift_redo || ctrl(Key::Y)) && self.index + 1 < self.history.len() {
                self.index += 1;
            } else if (undo || ctrl(Key::Z)) && self.index > 0 {
                self.index -= 1;
            }
            if clear {
                self.commit(Vec::new());
            }
            if copy_clicked || ctrl(Key::C) {
                self.status = match self.copy(platform::window(frame)) {
                    Ok(()) => tr("capture.copied", "Screenshot copied").into(),
                    Err(error) => error.to_string(),
                };
            }
            if save_clicked || ctrl(Key::S) {
                match platform::save_path(platform::window(frame)).and_then(|path| {
                    path.map(|path| capture::write_jpeg(&self.rendered(), &path))
                        .transpose()
                }) {
                    Ok(Some(())) => self.status = tr("capture.saved", "JPEG saved").into(),
                    Ok(None) => {}
                    Err(error) => self.status = error.to_string(),
                }
            }
            if let Some(shape) = retake {
                match self.start_retake(frame, &context, shape) {
                    Ok(()) => return,
                    Err(error) => self.status = error.to_string(),
                }
            }
        }
        if self.draft.is_none()
            && let Some(direction) = navigate
        {
            self.navigate(&context, direction);
            context.request_repaint();
        }
        self.canvas(ui, &context);
        self.remember_typing(&context);
    }
}

/// Zoom per point of unmodified wheel scroll.
const WHEEL_ZOOM: f32 = 0.003;

/// Only use this frame's events. egui's smoothed wheel delta can outlive the
/// image that was under the pointer when the wheel moved.
fn image_zoom_factor(input: &egui::InputState, options: egui::InputOptions) -> f32 {
    if let Some(touch) = input.multi_touch() {
        return touch.zoom_delta;
    }

    let mut wheel = 0.;
    let mut modified_wheel = 0.;
    let mut pinch = 1.;
    for event in &input.events {
        match *event {
            egui::Event::MouseWheel {
                unit,
                delta,
                phase: egui::TouchPhase::Move,
                modifiers,
            } => {
                let points = match unit {
                    egui::MouseWheelUnit::Point => 1.,
                    egui::MouseWheelUnit::Line => options.line_scroll_speed,
                    egui::MouseWheelUnit::Page => input.viewport_rect().height(),
                };
                if modifiers.matches_any(options.zoom_modifier) {
                    modified_wheel += (delta.x + delta.y) * points;
                } else {
                    let horizontal = modifiers.matches_any(options.horizontal_scroll_modifier);
                    let vertical = modifiers.matches_any(options.vertical_scroll_modifier);
                    if !horizontal || vertical {
                        wheel += if vertical && !horizontal {
                            (delta.x + delta.y) * points
                        } else {
                            delta.y * points
                        };
                    }
                }
            }
            egui::Event::Zoom(factor) => pinch *= factor,
            _ => {}
        }
    }

    let explicit_zoom = pinch * (modified_wheel * options.scroll_zoom_speed).exp();
    if explicit_zoom != 1. {
        explicit_zoom
    } else {
        (wheel * WHEEL_ZOOM).exp()
    }
}
/// The closest zoom, relative to the image fitted in the window.
const MAX_ZOOM: f32 = 32.;

/// How the image sits in its area: `zoom` 1 fits it, and `center` is the
/// image point (0..1 on both axes) shown at the middle of the area.
#[derive(Clone, Copy, Debug, PartialEq)]
struct View {
    zoom: f32,
    center: Vec2,
}

impl Default for View {
    fn default() -> Self {
        Self {
            zoom: 1.,
            center: Vec2::splat(0.5),
        }
    }
}

impl View {
    fn is_zoomed(&self) -> bool {
        self.zoom > 1.001
    }

    fn size(&self, area: Rect, image: &RgbaImage) -> Vec2 {
        fit(area, image).size() * self.zoom
    }

    /// Where the whole image is painted; parts outside `area` are clipped.
    fn rect(&self, area: Rect, image: &RgbaImage) -> Rect {
        let size = self.size(area, image);
        Rect::from_min_size(area.center() - self.center * size, size)
    }

    /// Keeps the image over the whole area on an axis where it is larger,
    /// and centred on an axis where it is smaller.
    fn clamp(&mut self, area: Rect, image: &RgbaImage) {
        let size = self.size(area, image);
        let half = area.size() / (size * 2.);
        for axis in 0..2 {
            self.center[axis] = if half[axis] >= 0.5 {
                0.5
            } else {
                self.center[axis].clamp(half[axis], 1. - half[axis])
            };
        }
    }

    /// Zooms by `factor`, keeping the image point under `pointer` in place.
    fn zoom_at(&mut self, area: Rect, image: &RgbaImage, pointer: Pos2, factor: f32) {
        let rect = self.rect(area, image);
        let point = (pointer - rect.min) / rect.size();
        self.zoom = (self.zoom * factor).clamp(1., MAX_ZOOM);
        let size = self.size(area, image);
        let min = pointer - point * size;
        self.center = (area.center() - min) / size;
        self.clamp(area, image);
    }

    /// Moves the image with the pointer by `delta` screen points.
    fn pan(&mut self, area: Rect, image: &RgbaImage, delta: Vec2) {
        self.center -= delta / self.size(area, image);
        self.clamp(area, image);
    }
}

fn add_point(points: &mut Vec<Point>, point: Point, two: bool) {
    if (two && points.len() == 2) || points.len() == MAX_POINTS {
        if let Some(last) = points.last_mut() {
            *last = point;
        }
    } else if points.last() != Some(&point) {
        points.push(point);
    }
}

fn texture(context: &egui::Context, image: &RgbaImage, label: &str) -> TextureHandle {
    context.load_texture(
        label,
        egui::ColorImage::from_rgba_unmultiplied(
            [image.width() as usize, image.height() as usize],
            image.as_raw(),
        ),
        egui::TextureOptions::LINEAR,
    )
}

fn fit(bounds: Rect, image: &RgbaImage) -> Rect {
    let scale =
        (bounds.width() / image.width() as f32).min(bounds.height() / image.height() as f32);
    Rect::from_center_size(
        bounds.center(),
        Vec2::new(image.width() as f32, image.height() as f32) * scale,
    )
}

fn paint_image(painter: &egui::Painter, texture: &TextureHandle, rect: Rect) {
    painter.image(
        texture.id(),
        rect,
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1., 1.)),
        Color32::WHITE,
    );
}

fn to_pixel(position: Pos2, rect: Rect, image: &RgbaImage) -> Point {
    Point {
        x: ((position.x - rect.left()) / rect.width()).clamp(0., 1.) * image.width() as f32,
        y: ((position.y - rect.top()) / rect.height()).clamp(0., 1.) * image.height() as f32,
    }
}

fn from_pixel(point: Point, rect: Rect, image: &RgbaImage) -> Pos2 {
    Pos2::new(
        rect.left() + point.x * rect.width() / image.width() as f32,
        rect.top() + point.y * rect.height() / image.height() as f32,
    )
}

#[cfg(test)]
mod capture_export_tests {
    use super::*;

    #[test]
    fn jpeg_export_succeeds_when_the_cache_cannot_be_written() {
        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("unavailable-profile");
        // A file in place of the profile makes the cache write fail on both platforms.
        std::fs::write(&profile, b"").unwrap();
        let image = RgbaImage::from_pixel(3, 2, image::Rgba([10, 40, 99, 255]));
        assert!(capture::remember(&image, &profile).is_err());

        let jpeg = directory.path().join("screenshot.jpg");
        assert!(finish_capture(&profile, &image, capture::write_jpeg(&image, &jpeg)).unwrap());
        assert_eq!(image::open(jpeg).unwrap().into_rgba8().dimensions(), (3, 2));
    }

    #[test]
    fn failed_export_keeps_the_previous_screenshot_available_for_editing() {
        let profile = tempfile::tempdir().unwrap();
        let previous = RgbaImage::from_pixel(2, 1, image::Rgba([44, 55, 66, 255]));
        capture::remember(&previous, profile.path()).unwrap();
        let image = RgbaImage::from_pixel(1, 2, image::Rgba([11, 22, 33, 255]));
        let missing_parent = profile.path().join("missing").join("screenshot.jpg");

        let result = finish_capture(
            profile.path(),
            &image,
            capture::write_jpeg(&image, &missing_parent),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(capture::load_last(profile.path()).unwrap(), previous);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::windows::history::Limits;

    #[test]
    fn copying_open_image_keeps_original_formats_and_caption_after_history_removal() {
        let make_clip = |color, caption: &str| {
            let image = RgbaImage::from_pixel(2, 2, image::Rgba(color));
            let mut png = io::Cursor::new(Vec::new());
            image.write_to(&mut png, image::ImageFormat::Png).unwrap();
            let caption: Vec<u8> = caption
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect();
            serde_json::from_value::<OriginalClip>(serde_json::json!({
                "kind": "Image",
                "formats": [["Png", png.into_inner()], ["Text", caption]]
            }))
            .unwrap()
        };
        let first = make_clip([255, 0, 0, 255], "Red");
        let second = make_clip([0, 255, 0, 255], "Green\n");
        let third = make_clip([0, 0, 255, 255], "Blue");
        let profile = tempfile::tempdir().unwrap();
        let mut writer = History::open(profile.path()).unwrap();
        let mut limits = Limits::from_config(&crate::config::Config::default());
        writer.store(&first, limits).unwrap();
        writer.store(&second, limits).unwrap();

        let store = History::open(profile.path()).unwrap();
        let ids = store.image_ids().unwrap();
        assert_eq!(ids.len(), 2);
        let (current, next) = (ids[0], ids[1]);
        let (image, original) = load_history_image(&store, current).unwrap();
        let context = egui::Context::default();
        let mut editor = Editor {
            profile: profile.path().to_owned(),
            for_save: false,
            capture_source: CaptureSource::Desktop,
            retake: None,
            gallery: Some(Gallery {
                store,
                ids: ids.into_iter().map(Entry::History).collect(),
                position: 0,
                original: Some(original),
                capture: None,
                annotations: HashMap::new(),
                #[cfg(windows)]
                origin: None,
            }),
            texture: texture(&context, &image, "test"),
            image,
            caption: "Green\n".into(),
            history: vec![vec![]],
            index: 0,
            draft: None,
            tool: Tool::Pen,
            width: 5.,
            color: [255, 0, 0],
            status: String::new(),
            typing: false,
            view: View::default(),
            screenshot: false,
        };

        writer.remove(current).unwrap();
        assert!(writer.load(current).unwrap().is_none());
        let original = editor.original_for_copy().unwrap();
        assert_eq!(original.editable_text(), "Green\n");
        assert_eq!(
            serde_json::to_value(original).unwrap(),
            serde_json::to_value(second).unwrap()
        );

        editor.navigate(&context, 1);
        limits.max_items = 1;
        writer.store(&third, limits).unwrap();
        assert!(writer.load(next).unwrap().is_none());
        let original = editor.original_for_copy().unwrap();
        assert_eq!(original.editable_text(), "Red");
        assert_eq!(
            serde_json::to_value(original).unwrap(),
            serde_json::to_value(first).unwrap()
        );
    }
}

#[cfg(test)]
mod gallery_arrow_tests {
    use super::*;

    /// Clicks at `point` and reports what the arrow returned on release.
    fn click(enabled: bool, point: Pos2) -> bool {
        let context = egui::Context::default();
        let center = egui::pos2(50., 200.);
        let mut clicked = false;
        for events in [
            vec![egui::Event::PointerMoved(point)],
            vec![egui::Event::PointerButton {
                pos: point,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }],
            vec![egui::Event::PointerButton {
                pos: point,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        ] {
            let _ = context.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| clicked |= gallery_arrow(ui, center, true, enabled, "Next image"),
            );
        }
        clicked
    }

    #[test]
    fn gallery_arrows_respond_to_clicks_only_when_there_is_an_image_that_way() {
        assert!(
            click(true, egui::pos2(50., 200.)),
            "a click on the arrow moves"
        );
        assert!(
            click(true, egui::pos2(68., 216.)),
            "the whole round target counts"
        );
        assert!(
            !click(true, egui::pos2(120., 200.)),
            "a click beside it does not"
        );
        assert!(
            !click(false, egui::pos2(50., 200.)),
            "a dimmed arrow does nothing"
        );
    }
}

#[cfg(test)]
mod width_field_tests {
    use super::*;
    #[cfg(windows)]
    use crate::windows::history::Limits;

    fn gallery_editor(profile: &Path, context: &egui::Context) -> Editor {
        let mut writer = open_history(profile).unwrap();
        #[cfg(windows)]
        let limits = Limits::from_config(&crate::config::Config::default());
        for color in [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]] {
            let mut png = io::Cursor::new(Vec::new());
            RgbaImage::from_pixel(2, 2, image::Rgba(color))
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            #[cfg(windows)]
            let clip = serde_json::from_value::<OriginalClip>(serde_json::json!({
                "kind": "Image",
                "formats": [["Png", png.into_inner()]]
            }))
            .unwrap();
            #[cfg(windows)]
            writer.store(&clip, limits).unwrap();
            #[cfg(target_os = "macos")]
            writer
                .store(
                    &OriginalClip::Image(png.into_inner()),
                    &crate::config::Config::default(),
                )
                .unwrap();
        }
        let store = open_history(profile).unwrap();
        let ids = store.image_ids().unwrap();
        let (image, original) = load_history_image(&store, ids[1]).unwrap();
        Editor {
            profile: profile.to_owned(),
            for_save: false,
            capture_source: CaptureSource::Desktop,
            retake: None,
            gallery: Some(Gallery {
                store,
                ids: ids.into_iter().map(Entry::History).collect(),
                position: 1,
                original: Some(original),
                capture: None,
                annotations: HashMap::new(),
                #[cfg(windows)]
                origin: None,
            }),
            texture: texture(context, &image, "test"),
            image,
            caption: String::new(),
            history: vec![vec![]],
            index: 0,
            draft: None,
            tool: Tool::Pen,
            width: 5.,
            color: [255, 0, 0],
            status: String::new(),
            typing: false,
            view: View::default(),
            screenshot: false,
        }
    }

    #[test]
    fn canceled_retake_restores_editor_with_its_annotations() {
        let profile = tempfile::tempdir().unwrap();
        let context = egui::Context::default();
        let mut editor = gallery_editor(profile.path(), &context);
        let original = editor.image.clone();
        editor.commit(vec![Arc::new(Stroke {
            tool: Tool::Pen,
            color: [21, 50, 79],
            width: 2.,
            points: vec![Point { x: 0., y: 0. }],
        })]);
        let rendered = editor.rendered();
        assert_ne!(rendered, original);

        for exit in [Some(CAPTURE_CANCELED), Some(1), None] {
            let mut restored = false;
            let output = context.run_ui(egui::RawInput::default(), |_| {
                editor.complete_retake(&context, retake_result(exit), || restored = true);
            });
            let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
            assert!(restored);
            assert!(!commands.contains(&egui::ViewportCommand::Close));
            assert_eq!(editor.rendered(), rendered);
            assert_eq!(editor.image, original);
            assert_eq!(editor.index, 1);
        }

        let output = context.run_ui(egui::RawInput::default(), |_| {
            editor.complete_retake(&context, retake_result(Some(0)), || {
                panic!("a completed capture must close the editor")
            });
        });
        assert!(
            output.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .contains(&egui::ViewportCommand::Close)
        );
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }
    }

    fn click(point: Pos2) -> Vec<Vec<egui::Event>> {
        let button = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        vec![
            vec![egui::Event::PointerMoved(point)],
            vec![button(true)],
            vec![button(false)],
        ]
    }

    /// One frame as the window runs it: Esc first (it ends the frame when
    /// it acts), then the arrows, then the toolbar. Returns what Esc did
    /// and the arrow navigation.
    fn run(
        editor: &mut Editor,
        context: &egui::Context,
        events: Vec<egui::Event>,
    ) -> (Option<bool>, Option<isize>) {
        let (mut escape, mut navigate) = (None, None);
        let _ = context.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100., 760.))),
                events,
                ..Default::default()
            },
            |ui| {
                escape = editor.escape(ui.ctx());
                if escape.is_some() {
                    return;
                }
                navigate = editor.gallery_key_navigation(ui.ctx());
                editor.gallery_toolbar(ui);
                editor.remember_typing(ui.ctx());
            },
        );
        if let Some(direction) = navigate {
            editor.navigate(context, direction);
        }
        (escape, navigate)
    }

    fn frame(
        editor: &mut Editor,
        context: &egui::Context,
        events: Vec<egui::Event>,
    ) -> Option<isize> {
        let (escape, navigate) = run(editor, context, events);
        assert_eq!(escape, None, "no Esc in this frame");
        navigate
    }

    fn width_field(editor: &mut Editor, context: &egui::Context) -> Rect {
        let mut field = None;
        let _ = context.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100., 760.))),
                ..Default::default()
            },
            |ui| field = editor.gallery_toolbar(ui).width_field,
        );
        field.expect("the toolbar shows the width field")
    }

    #[test]
    fn arrow_keys_edit_the_width_field_instead_of_switching_images() {
        let profile = tempfile::tempdir().unwrap();
        let context = egui::Context::default();
        let mut editor = gallery_editor(profile.path(), &context);
        let position = |editor: &Editor| editor.gallery.as_ref().unwrap().position;

        // Without a field in focus, the arrows browse.
        assert_eq!(
            frame(&mut editor, &context, vec![key(egui::Key::ArrowRight)]),
            Some(1)
        );
        assert_eq!(position(&editor), 2);
        assert_eq!(
            frame(&mut editor, &context, vec![key(egui::Key::ArrowLeft)]),
            Some(-1)
        );
        assert_eq!(position(&editor), 1);

        // Click the width field to type into it.
        let field = width_field(&mut editor, &context);
        for events in click(field.center()) {
            frame(&mut editor, &context, events);
        }
        frame(&mut editor, &context, vec![]);
        assert!(
            context.text_edit_focused(),
            "the click starts typing a width"
        );

        for arrow in [
            egui::Key::ArrowLeft,
            egui::Key::ArrowRight,
            egui::Key::ArrowLeft,
        ] {
            assert_eq!(frame(&mut editor, &context, vec![key(arrow)]), None);
            assert_eq!(position(&editor), 1, "the image stays while typing");
            assert!(
                context.text_edit_focused(),
                "the field keeps the arrow keys"
            );
        }

        // Enter finishes typing; the arrows browse again.
        frame(&mut editor, &context, vec![key(egui::Key::Enter)]);
        frame(&mut editor, &context, vec![]);
        assert!(!context.text_edit_focused());
        assert_eq!(
            frame(&mut editor, &context, vec![key(egui::Key::ArrowLeft)]),
            Some(-1)
        );
        assert_eq!(position(&editor), 0);
    }

    #[test]
    fn esc_cancels_typing_a_width_and_only_then_closes_the_gallery() {
        let profile = tempfile::tempdir().unwrap();
        let context = egui::Context::default();
        let mut editor = gallery_editor(profile.path(), &context);
        // A drawing that Esc must not throw away with the window.
        editor.commit(vec![Arc::new(Stroke {
            tool: Tool::Pen,
            color: [255, 0, 0],
            width: 5.,
            points: vec![Point { x: 0., y: 0. }, Point { x: 1., y: 1. }],
        })]);

        let field = width_field(&mut editor, &context);
        for events in click(field.center()) {
            frame(&mut editor, &context, events);
        }
        frame(&mut editor, &context, vec![]);
        assert!(
            context.text_edit_focused(),
            "the click starts typing a width"
        );
        frame(&mut editor, &context, vec![egui::Event::Text("12".into())]);

        let (escape, _) = run(&mut editor, &context, vec![key(egui::Key::Escape)]);
        assert_eq!(
            escape, None,
            "Esc goes to the field, the gallery stays open"
        );
        frame(&mut editor, &context, vec![]);
        assert!(!context.text_edit_focused(), "Esc ends typing");
        assert_eq!(editor.width, 5., "the typed width is cancelled");
        assert_eq!(editor.history[editor.index].len(), 1, "the drawing is kept");

        let (escape, _) = run(&mut editor, &context, vec![key(egui::Key::Escape)]);
        assert_eq!(escape, Some(true), "a second Esc closes the gallery");
    }

    #[test]
    fn enter_applies_a_typed_width() {
        let profile = tempfile::tempdir().unwrap();
        let context = egui::Context::default();
        let mut editor = gallery_editor(profile.path(), &context);
        let field = width_field(&mut editor, &context);
        for events in click(field.center()) {
            frame(&mut editor, &context, events);
        }
        frame(&mut editor, &context, vec![]);
        frame(&mut editor, &context, vec![egui::Event::Text("12".into())]);
        frame(&mut editor, &context, vec![key(egui::Key::Enter)]);
        frame(&mut editor, &context, vec![]);
        assert_eq!(editor.width, 12.);
    }

    /// Frames of the image area alone, at 60 fps, with these events.
    fn canvas_frames(editor: &mut Editor, context: &egui::Context, frames: Vec<Vec<egui::Event>>) {
        for events in frames {
            let time = context.input(|input| input.time) + 1. / 60.;
            let _ = context.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100., 760.))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| editor.canvas(ui, context),
            );
        }
    }

    fn drag(button: egui::PointerButton, from: Pos2, to: Pos2) -> Vec<Vec<egui::Event>> {
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Default::default(),
        };
        let mut frames = vec![
            vec![egui::Event::PointerMoved(from)],
            vec![press(from, true)],
        ];
        for step in 1..=10 {
            frames.push(vec![egui::Event::PointerMoved(
                from.lerp(to, step as f32 / 10.),
            )]);
        }
        frames.push(vec![press(to, false)]);
        frames.push(vec![]);
        frames
    }

    #[test]
    fn zooming_keeps_the_point_under_the_pointer_and_stays_in_bounds() {
        let image = RgbaImage::new(200, 100);
        let area = Rect::from_min_size(Pos2::ZERO, egui::vec2(1000., 500.));
        let mut view = View::default();
        assert_eq!(view.rect(area, &image), area, "zoom 1 fits the image");

        let pointer = egui::pos2(250., 125.);
        view.zoom_at(area, &image, pointer, 2.);
        let rect = view.rect(area, &image);
        assert_eq!(view.zoom, 2.);
        let under = (pointer - rect.min) / rect.size();
        assert!(
            (under - egui::vec2(0.25, 0.25)).length() < 1e-4,
            "{under:?}"
        );

        view.pan(area, &image, egui::vec2(5000., 0.));
        assert_eq!(
            view.rect(area, &image).left(),
            area.left(),
            "no gap on the left"
        );
        view.pan(area, &image, egui::vec2(-5000., -5000.));
        let rect = view.rect(area, &image);
        assert_eq!((rect.right(), rect.bottom()), (area.right(), area.bottom()));

        view.zoom_at(area, &image, pointer, 1000.);
        assert_eq!(view.zoom, MAX_ZOOM);
        view.zoom_at(area, &image, pointer, 0.0001);
        assert_eq!(view, View::default(), "zooming out ends fitted and centred");
    }

    #[test]
    fn wheel_zooms_right_drag_pans_left_drag_draws_double_click_fits() {
        let profile = tempfile::tempdir().unwrap();
        let context = egui::Context::default();
        let mut editor = gallery_editor(profile.path(), &context);
        let center = egui::pos2(550., 380.);
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0., 3.),
            phase: egui::TouchPhase::Move,
            modifiers: Default::default(),
        };
        let mut frames = vec![vec![egui::Event::PointerMoved(center)], vec![wheel]];
        frames.extend((0..40).map(|_| vec![]));
        canvas_frames(&mut editor, &context, frames);
        assert!(
            editor.view.zoom > 1.2,
            "the wheel zooms in: {:?}",
            editor.view
        );

        let before = editor.view;
        canvas_frames(
            &mut editor,
            &context,
            drag(
                egui::PointerButton::Secondary,
                center,
                center + egui::vec2(120., 60.),
            ),
        );
        assert_ne!(
            editor.view.center, before.center,
            "the right button moves the image"
        );
        assert_eq!(editor.view.zoom, before.zoom);
        assert!(
            editor.history[editor.index].is_empty(),
            "moving does not draw"
        );
        assert!(editor.draft.is_none(), "moving does not start a stroke");

        let before = editor.view;
        canvas_frames(
            &mut editor,
            &context,
            drag(
                egui::PointerButton::Primary,
                center,
                center + egui::vec2(80., 0.),
            ),
        );
        assert_eq!(
            editor.history[editor.index].len(),
            1,
            "the left button draws"
        );
        assert_eq!(editor.view, before, "drawing does not move the image");

        let click = |pressed| {
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            }]
        };
        canvas_frames(
            &mut editor,
            &context,
            vec![click(true), click(false), click(true), click(false), vec![]],
        );
        assert_eq!(
            editor.view,
            View::default(),
            "double-click fits the image again"
        );
        assert_eq!(editor.history[editor.index].len(), 1, "clicks do not draw");
    }

    #[test]
    fn widening_the_canvas_keeps_the_panned_image_over_the_right_edge() {
        let profile = tempfile::tempdir().unwrap();
        let context = egui::Context::default();
        let mut editor = gallery_editor(profile.path(), &context);
        editor.image = RgbaImage::new(200, 100);
        editor.texture = texture(&context, &editor.image, "resize-test");

        for (width, start_panned) in [(1128., true), (1728., false)] {
            let _ = context.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, 524.))),
                    ..Default::default()
                },
                |ui| {
                    let area = ui
                        .available_rect_before_wrap()
                        .shrink2(egui::vec2(GALLERY_GUTTER, 12.));
                    if start_panned {
                        editor.view.zoom_at(area, &editor.image, area.center(), 2.);
                        editor.view.pan(area, &editor.image, egui::vec2(-5000., 0.));
                    }

                    // Only the window size changes; no wheel or drag event clamps the view.
                    editor.canvas(ui, &context);
                    let rect = editor.view.rect(area, &editor.image);
                    assert_eq!(editor.view.zoom, 2.);
                    assert!(rect.width() > area.width());
                    assert!(
                        (rect.right() - area.right()).abs() < 0.01,
                        "the panned image should stay at the right edge: {rect:?}, {area:?}"
                    );
                },
            );
        }
    }

    #[test]
    fn the_next_image_does_not_inherit_the_previous_images_wheel_input() {
        let profile = tempfile::tempdir().unwrap();
        let context = egui::Context::default();
        let mut editor = gallery_editor(profile.path(), &context);
        let wheel = || egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0., 3.),
            phase: egui::TouchPhase::Move,
            modifiers: Default::default(),
        };
        let render = |editor: &mut Editor, events| {
            let time = context.input(|input| input.time) + 1. / 60.;
            let _ = context.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100., 760.))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    if let Some(direction) = editor.gallery_key_navigation(&context) {
                        editor.navigate(&context, direction);
                    }
                    editor.canvas(ui, &context);
                },
            );
        };

        render(
            &mut editor,
            vec![egui::Event::PointerMoved(egui::pos2(550., 380.))],
        );
        render(&mut editor, vec![wheel()]);
        assert!(editor.view.is_zoomed());
        render(&mut editor, vec![key(egui::Key::ArrowRight)]);
        assert_eq!(editor.gallery.as_ref().unwrap().position, 2);
        assert_eq!(editor.view, View::default());
        for _ in 0..10 {
            render(&mut editor, vec![]);
            assert_eq!(editor.view, View::default());
        }

        render(&mut editor, vec![wheel()]);
        let line_speed = context.options(|options| options.input_options.line_scroll_speed);
        let expected = (3. * line_speed * WHEEL_ZOOM).exp();
        assert!((editor.view.zoom - expected).abs() < 1e-4);
    }

    #[test]
    fn switching_images_resets_the_zoom() {
        let profile = tempfile::tempdir().unwrap();
        let context = egui::Context::default();
        let mut editor = gallery_editor(profile.path(), &context);
        let area = Rect::from_min_size(Pos2::ZERO, egui::vec2(800., 600.));
        editor.view.zoom_at(area, &editor.image, area.center(), 4.);
        editor.navigate(&context, 1);
        assert_eq!(editor.view, View::default());
    }

    #[test]
    fn the_screenshot_editor_browses_history_after_the_new_screenshot() {
        let profile = tempfile::tempdir().unwrap();
        let context = egui::Context::default();
        // History: red, green, blue; blue is the newest and is the screenshot
        // that was just copied.
        let editor = gallery_editor(profile.path(), &context);
        drop(editor);
        let blue = RgbaImage::from_pixel(2, 2, image::Rgba([0, 0, 255, 255]));
        let gallery = screenshot_gallery(profile.path(), &blue).unwrap();
        assert_eq!(
            gallery.ids.len(),
            3,
            "the copied screenshot is not shown twice"
        );
        assert_eq!(gallery.ids[0], Entry::Capture);

        let fresh = RgbaImage::from_pixel(3, 1, image::Rgba([9, 9, 9, 255]));
        let gallery = screenshot_gallery(profile.path(), &fresh).unwrap();
        assert_eq!(
            gallery.ids.len(),
            4,
            "a screenshot not in history yet comes first"
        );

        let mut editor = gallery_editor(profile.path(), &context);
        editor.gallery = Some(gallery);
        editor.image = fresh.clone();
        editor.navigate(&context, 1);
        assert_eq!(
            editor.image,
            RgbaImage::from_pixel(2, 2, image::Rgba([0, 0, 255, 255]))
        );
        assert!(
            editor.original_for_copy().is_some(),
            "history images copy their clip"
        );
        editor.navigate(&context, -1);
        assert_eq!(editor.image, fresh, "back to the new screenshot");
        assert!(
            editor.original_for_copy().is_none(),
            "the new screenshot is copied as an image"
        );
    }
}
