use crate::{
    locale::text as tr,
    snippets::Snippet,
    unix_history::{Clip, History},
};
use eframe::egui;
use std::{
    io::{self, Read, Write},
    path::PathBuf,
};

pub fn snippet_error(message: &str) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSAlert, NSApplication};
    use objc2_foundation::NSString;
    if let Some(main) = MainThreadMarker::new() {
        let app = NSApplication::sharedApplication(main);
        app.activate();
        let alert = NSAlert::new(main);
        alert.setMessageText(&NSString::from_str(tr(
            "rust.snippet.menu",
            "Open snippet menu",
        )));
        alert.setInformativeText(&NSString::from_str(message));
        alert.runModal();
    }
}

pub fn run(profile: PathBuf, mode: &str) -> Result<(), Box<dyn std::error::Error>> {
    let settings = crate::locale::load(&profile);
    let snippets = mode == "--snippet-menu";
    let (title, viewport) = if snippets {
        (tr("rust.snippet.menu", "Open snippet menu"), [440., 340.])
    } else {
        (
            tr("rust.clipboardImages.title", "Clipboard images"),
            [620., 460.],
        )
    };
    let origin = if snippets {
        serde_json::from_reader(io::stdin().lock().take(256))?
    } else {
        0
    };
    eframe::run_native(
        title,
        eframe::NativeOptions {
            renderer: eframe::Renderer::Glow,
            viewport: crate::appearance::window()
                .with_inner_size(viewport)
                .with_always_on_top()
                .with_taskbar(false),
            event_loop_builder: Some(Box::new(|builder| {
                use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
                builder
                    .with_activation_policy(ActivationPolicy::Accessory)
                    .with_activate_ignoring_other_apps(true);
            })),
            ..Default::default()
        },
        Box::new(move |creation| {
            crate::appearance::configure(&creation.egui_ctx);
            crate::locale::theme(&creation.egui_ctx, settings.ui_theme);
            crate::locale::fonts(&creation.egui_ctx, &settings.ui_language);
            if snippets {
                Ok(Box::new(Snippets {
                    snippets: settings.snippets.clone(),
                    origin,
                    query: String::new(),
                    parameters: None,
                    error: String::new(),
                    focus: true,
                }))
            } else {
                let store = History::open(&profile)?;
                let ids = store.image_ids()?;
                let mut gallery = Gallery {
                    store,
                    ids,
                    index: None,
                    image: None,
                };
                gallery.navigate(&creation.egui_ctx, 0, true);
                Ok(Box::new(gallery))
            }
        }),
    )?;
    Ok(())
}

struct Gallery {
    store: History,
    ids: Vec<i64>,
    index: Option<usize>,
    image: Option<egui::TextureHandle>,
}

impl Gallery {
    fn navigate(&mut self, ctx: &egui::Context, first: usize, forward: bool) {
        let mut index = first;
        while let Some(id) = self.ids.get(index) {
            if let Ok(Some(Clip::Image(bytes))) = self.store.load(*id)
                && let Ok(image) = crate::unix_history_view::image(&bytes)
            {
                self.index = Some(index);
                self.image = Some(ctx.load_texture(
                    "clipboard-preview",
                    egui::ColorImage::from_rgba_unmultiplied(
                        [image.width() as usize, image.height() as usize],
                        image.as_raw(),
                    ),
                    egui::TextureOptions::LINEAR,
                ));
                return;
            }
            if forward {
                index += 1;
            } else if let Some(previous) = index.checked_sub(1) {
                index = previous;
            } else {
                break;
            }
        }
    }
}

fn close_on_escape(ui: &egui::Ui) {
    if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

impl eframe::App for Gallery {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        crate::appearance::clear_color(visuals)
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        close_on_escape(ui);
        crate::appearance::page(ui, |ui| {
            if let Some(index) = self.index {
                let (previous, next) = ui
                    .horizontal(|ui| {
                        let previous = ui
                            .add_enabled(
                                index > 0,
                                egui::Button::new(tr(
                                    "rust.clipboardImages.previous",
                                    "Previous image",
                                )),
                            )
                            .clicked();
                        let next = ui
                            .add_enabled(
                                index + 1 < self.ids.len(),
                                egui::Button::new(tr("rust.clipboardImages.next", "Next image")),
                            )
                            .clicked();
                        (previous, next)
                    })
                    .inner;
                if index > 0
                    && (previous || ui.input(|input| input.key_pressed(egui::Key::ArrowLeft)))
                {
                    self.navigate(ui.ctx(), index - 1, false);
                }
                if next || ui.input(|input| input.key_pressed(egui::Key::ArrowRight)) {
                    self.navigate(ui.ctx(), index + 1, true);
                }
                if let Some(image) = &self.image {
                    ui.add(
                        egui::Image::new(image)
                            .max_size(ui.available_size())
                            .shrink_to_fit(),
                    );
                }
            } else {
                ui.label(tr(
                    "rust.clipboardImages.empty",
                    "No viewable image found in clipboard history.",
                ));
            }
        });
    }
}

struct Snippets {
    snippets: Vec<Snippet>,
    origin: usize,
    query: String,
    parameters: Option<(usize, Vec<(String, String)>)>,
    error: String,
    focus: bool,
}

impl Snippets {
    fn insert(&mut self, ui: &egui::Ui, index: usize, values: &[(String, String)]) {
        let result = (|| {
            let template = self.snippets[index].fill(values)?;
            crate::restore_edit_origin(self.origin)?;
            let mut stdout = io::stdout().lock();
            serde_json::to_writer(&mut stdout, &template).map_err(io::Error::other)?;
            stdout.flush()
        })();
        match result {
            Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
            Err(error) => self.error = error.to_string(),
        }
    }
}

impl eframe::App for Snippets {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        crate::appearance::clear_color(visuals)
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        close_on_escape(ui);
        crate::appearance::page(ui, |ui| {
            if let Some((index, mut values)) = self.parameters.take() {
                for (name, value) in &mut values {
                    ui.label(name.as_str());
                    ui.text_edit_singleline(value);
                }
                if ui
                    .button(tr("rust.snippet.insert", "Insert snippet"))
                    .clicked()
                {
                    self.insert(ui, index, &values);
                }
                self.parameters = Some((index, values));
            } else {
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.query)
                        .hint_text(tr("rust.snippets.search", "Search snippets")),
                );
                if std::mem::take(&mut self.focus) {
                    search.request_focus();
                }
                let query = self.query.to_lowercase();
                let mut picked = None;
                let mut first = None;
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for (index, snippet) in self.snippets.iter().enumerate() {
                        if !snippet.trigger.to_lowercase().contains(&query)
                            && !snippet.name.to_lowercase().contains(&query)
                        {
                            continue;
                        }
                        let label = if snippet.name.is_empty() {
                            &snippet.trigger
                        } else {
                            &snippet.name
                        };
                        first.get_or_insert(index);
                        if ui.button(label).clicked() {
                            picked = Some(index);
                        }
                    }
                });
                if let Some(index) = picked.or_else(|| {
                    (search.has_focus() || search.lost_focus())
                        .then(|| ui.input(|input| input.key_pressed(egui::Key::Enter)))
                        .filter(|pressed| *pressed)
                        .and(first)
                }) {
                    match self.snippets[index].parameter_names() {
                        Ok(names) if names.is_empty() => self.insert(ui, index, &[]),
                        Ok(names) => {
                            self.parameters = Some((
                                index,
                                names
                                    .into_iter()
                                    .map(|name| (name, String::new()))
                                    .collect(),
                            ))
                        }
                        Err(error) => self.error = error.to_string(),
                    }
                }
            }
            if !self.error.is_empty() {
                ui.label(&self.error);
            }
        });
    }
}
