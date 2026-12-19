use crate::{
    locale::text as tr,
    windows::{
        lan_clipboard::{self, pairing},
        lan_session, start_lan, stop_lan,
    },
};
use eframe::egui;
use std::{
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

#[derive(Clone, Copy)]
enum Action {
    Pair,
    Check,
    Message,
}

struct Task {
    action: Action,
    result: mpsc::Receiver<io::Result<String>>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Task {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub struct Settings {
    paired: bool,
    session: Option<usize>,
    address: String,
    code: String,
    local_code: Option<String>,
    message: String,
    status: String,
    task: Option<Task>,
}

impl Settings {
    pub fn new(profile: &Path) -> Self {
        let mut view = Self {
            paired: false,
            session: None,
            address: String::new(),
            code: String::new(),
            local_code: None,
            message: String::new(),
            status: String::new(),
            task: None,
        };
        view.refresh(profile);
        view
    }

    fn refresh(&mut self, profile: &Path) {
        match lan_clipboard::paired_address(profile) {
            Ok(pair) => {
                self.paired = pair.is_some();
                self.address = pair.unwrap_or_default();
                self.session = if self.paired { lan_session() } else { None };
            }
            Err(error) => self.status = error.to_string(),
        }
    }

    fn run(
        &mut self,
        ui: &egui::Ui,
        action: Action,
        work: impl FnOnce(&AtomicBool) -> io::Result<String> + Send + 'static,
    ) {
        let (sender, result) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let ctx = ui.ctx().clone();
        std::thread::spawn(move || {
            let _ = sender.send(work(&flag));
            ctx.request_repaint();
        });
        self.status = match action {
            Action::Check => tr("rust.lan.checking", "Checking connection…"),
            Action::Message => tr("rust.lan.sending", "Sending…"),
            Action::Pair => tr("rust.lan.waiting", "Waiting for confirmation…"),
        }
        .into();
        self.task = Some(Task {
            action,
            result,
            cancel,
        });
    }

    fn poll(&mut self, profile: &Path) {
        let Some(task) = &self.task else { return };
        let action = task.action;
        let result = match task.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(io::Error::other("LAN operation interrupted"))
            }
        };
        let cancelled = task.cancel.load(Ordering::Acquire);
        self.task = None;
        self.local_code = None;
        self.status = match result {
            Ok(report) => match action {
                Action::Pair => {
                    self.code.clear();
                    tr("rust.lan.paired", "A computer is paired").into()
                }
                Action::Message => {
                    self.message.clear();
                    tr("rust.lan.sent", "Saved to the other computer’s history").into()
                }
                Action::Check => report,
            },
            Err(_) if cancelled => String::new(),
            Err(error) => error.to_string(),
        };
        if matches!(action, Action::Pair) {
            self.refresh(profile);
        } else {
            self.session = lan_session();
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, profile: &Path) {
        self.poll(profile);
        if self.paired && self.local_code.is_none() {
            self.connection(ui, profile);
        } else {
            self.pairing(ui, profile);
        }
        if !self.status.is_empty() {
            ui.label(&self.status);
        }
        ui.separator();
        if ui
            .button(tr("rust.lan.received", "Open received files"))
            .clicked()
            && let Err(error) = lan_clipboard::open_received_folder(profile)
        {
            self.status = error.to_string();
        }
    }

    fn address(&mut self, ui: &mut egui::Ui) {
        ui.label(tr(
            "rust.lan.address",
            "Other computer’s IPv4 address (optional)",
        ));
        ui.add(
            egui::TextEdit::singleline(&mut self.address)
                .hint_text("192.168.1.20")
                .char_limit(15),
        );
    }

    fn show_code_button(&mut self, ui: &mut egui::Ui, profile: &Path) {
        let label = if self.paired {
            tr("rust.lan.repeatCode", "New code for the same computer")
        } else {
            tr("rust.lan.showCode", "Show pairing code")
        };
        if ui.button(label).clicked() {
            match pairing::Invitation::open() {
                Ok(invite) => {
                    self.local_code = Some(invite.code());
                    let profile = profile.to_owned();
                    self.run(ui, Action::Pair, move |cancel| {
                        invite.accept(&profile, cancel).map(|()| String::new())
                    });
                }
                Err(error) => self.status = error.to_string(),
            }
        }
    }

    fn pairing(&mut self, ui: &mut egui::Ui, profile: &Path) {
        ui.label(tr(
            "rust.lan.oneCode",
            "Show the code on one computer and enter it on the other within two minutes.",
        ));
        if let Some(code) = &self.local_code {
            ui.label(egui::RichText::new(code).monospace().strong().size(18.0));
            ui.horizontal_wrapped(|ui| {
                if ui.button(tr("rust.lan.copy", "Copy code")).clicked() {
                    ui.ctx().copy_text(code.clone());
                    self.status = tr("rust.lan.copied", "Pairing code copied").into();
                }
                if ui
                    .button(tr("rust.lan.hideCode", "Hide pairing code"))
                    .clicked()
                    && let Some(task) = &self.task
                {
                    task.cancel.store(true, Ordering::Release);
                }
            });
            return;
        }
        ui.add_enabled_ui(self.task.is_none(), |ui| {
            self.show_code_button(ui, profile);
            if self.local_code.is_some() {
                return;
            }
            ui.separator();
            ui.label(tr("rust.lan.otherCode", "Other computer’s code"));
            ui.add(
                crate::appearance::text_area(&mut self.code)
                    .font(egui::TextStyle::Monospace)
                    .clip_text(true)
                    .desired_rows(2)
                    .char_limit(8192)
                    .desired_width(f32::INFINITY),
            );
            self.address(ui);
            if ui
                .add_enabled(
                    !self.code.trim().is_empty(),
                    egui::Button::new(tr("rust.lan.pair", "Pair computer")),
                )
                .clicked()
            {
                let profile = profile.to_owned();
                let address = self.address.clone();
                let code = self.code.clone();
                self.run(ui, Action::Pair, move |cancel| {
                    if code.trim().starts_with("typlo1:") {
                        lan_clipboard::pair(&profile, &code, &address)?;
                    } else {
                        pairing::join(&profile, &code, &address, cancel)?;
                    }
                    Ok(String::new())
                });
            }
        });
    }

    fn connection(&mut self, ui: &mut egui::Ui, profile: &Path) {
        ui.label(tr("rust.lan.manual", "Click Connect on both computers after starting Typlo. Send items with ↗ in history. Disconnect keeps the pairing."));
        ui.horizontal_wrapped(|ui| {
            if let Some(session) = self.session {
                ui.strong(tr("rust.lan.ready", "Sharing enabled on this computer"));
                if ui.button(tr("rust.lan.disconnect", "Disconnect")).clicked() {
                    match stop_lan() {
                        Ok(()) => {
                            self.task = None;
                            self.session = None;
                            self.status.clear();
                        }
                        Err(error) => self.status = error.to_string(),
                    }
                } else if ui
                    .add_enabled(
                        self.task.is_none(),
                        egui::Button::new(tr("rust.lan.check", "Check connection")),
                    )
                    .clicked()
                {
                    self.check(ui, profile, session);
                }
            } else {
                ui.label(tr("rust.lan.off", "Paired · disconnected"));
                if ui.button(tr("rust.lan.connect", "Connect")).clicked() {
                    match start_lan() {
                        Ok(id) => {
                            self.session = Some(id);
                            self.check(ui, profile, id);
                        }
                        Err(error) => self.status = error.to_string(),
                    }
                }
            }
        });
        if let Some(id) = self.session {
            ui.add_enabled_ui(self.task.is_none(), |ui| {
                ui.add(
                    crate::appearance::text_area(&mut self.message)
                        .desired_rows(3)
                        .char_limit(16384)
                        .desired_width(f32::INFINITY),
                );
                if ui
                    .add_enabled(
                        !self.message.trim().is_empty(),
                        egui::Button::new(tr("rust.lan.sendMessage", "Send message")),
                    )
                    .clicked()
                {
                    let profile = profile.to_owned();
                    let message = self.message.clone();
                    self.run(ui, Action::Message, move |_| {
                        lan_clipboard::send_message(&profile, id, &message).map(|()| String::new())
                    });
                }
            });
        } else {
            self.address(ui);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button(tr("rust.lan.saveAddress", "Save address"))
                    .clicked()
                {
                    self.status = match lan_clipboard::set_address(profile, &self.address) {
                        Ok(()) => tr("rust.lan.addressSaved", "Address saved").into(),
                        Err(error) => error.to_string(),
                    };
                }
                self.show_code_button(ui, profile);
                if ui.button(tr("rust.lan.forget", "Unpair")).clicked() {
                    match lan_clipboard::unpair(profile) {
                        Ok(()) => {
                            self.message.clear();
                            self.status = tr("rust.lan.forgot", "Computer unpaired").into();
                            self.refresh(profile);
                        }
                        Err(error) => self.status = error.to_string(),
                    }
                }
            });
        }
    }

    fn check(&mut self, ui: &egui::Ui, profile: &Path, session: usize) {
        let profile = profile.to_owned();
        self.run(ui, Action::Check, move |_| {
            lan_clipboard::check_connection(&profile, session)
        });
    }
}
