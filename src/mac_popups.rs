use crate::{locale::text as tr, snippets::Snippet};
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

pub fn run_snippets(profile: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let settings = crate::locale::load(&profile);
    let origin = serde_json::from_reader(io::stdin().lock().take(256))?;
    eframe::run_native(
        tr("rust.snippet.menu", "Open snippet menu"),
        eframe::NativeOptions {
            renderer: eframe::Renderer::Glow,
            viewport: crate::appearance::window()
                .with_inner_size([440., 340.])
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
            Ok(Box::new(Snippets {
                snippets: settings.snippets,
                origin,
                query: String::new(),
                parameters: None,
                error: String::new(),
                focus: true,
            }))
        }),
    )?;
    Ok(())
}

fn close_on_escape(ui: &egui::Ui) {
    if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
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
