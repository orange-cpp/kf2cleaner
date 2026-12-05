#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::{
    io,
    path::PathBuf,
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use eframe::egui;

mod cleaner;
mod compression;
mod image;
mod pack;
mod pe;
mod signatures;

use compression::Operation;

const DEFAULT_GAME: &str = r"C:\Program Files (x86)\Steam\steamapps\common\killingfloor2";

#[derive(Clone, Copy)]
enum Action {
    Scan,
    Patch,
    Clean,
    Restore,
    Convert(Operation),
}

enum Message {
    Progress(usize, usize),
    Finished(io::Result<(String, cleaner::Scan)>),
}

struct App {
    folder: String,
    scan: Option<cleaner::Scan>,
    messages: Option<Receiver<Message>>,
    progress: Option<(usize, usize)>,
    status: String,
    error: bool,
    confirm_delete: bool,
}

impl App {
    fn new() -> Self {
        let mut app = Self {
            folder: DEFAULT_GAME.into(),
            scan: None,
            messages: None,
            progress: None,
            status: String::new(),
            error: false,
            confirm_delete: false,
        };
        app.run(Action::Scan);
        app
    }

    fn run(&mut self, action: Action) {
        let folder = PathBuf::from(self.folder.trim().trim_matches('"'));
        let (sender, receiver) = mpsc::channel();
        self.messages = Some(receiver);
        self.progress = None;
        self.error = false;
        self.confirm_delete = false;
        self.status = match action {
            Action::Scan => "Reading the installation…",
            Action::Patch => "Backing up and patching KFGame.exe…",
            Action::Clean => "Verifying and removing packages…",
            Action::Restore => "Restoring the original executable…",
            Action::Convert(Operation::Compress) => "Compressing and verifying LZ4 packages…",
            Action::Convert(Operation::Recompress) => "Recompressing packages with LZ4 HC level 9…",
            Action::Convert(Operation::Decompress) => "Decompressing and verifying packages…",
        }
        .into();
        thread::spawn(move || {
            let result = (|| {
                let message = match action {
                    Action::Scan => "Scan complete.".into(),
                    Action::Patch => {
                        cleaner::patch(&folder)?;
                        "Patched KFGame.exe and verified the original backup.".into()
                    }
                    Action::Restore => {
                        cleaner::restore(&folder)?;
                        "Restored KFGame.exe. Steam Verify can reinstall deleted packages.".into()
                    }
                    Action::Clean => {
                        let outcome = cleaner::clean(&folder, |done, total| {
                            let _ = sender.send(Message::Progress(done, total));
                        })?;
                        let mut summary = format!(
                            "Removed {} packages and reclaimed {:.2} GiB.",
                            outcome.files,
                            gib(outcome.bytes)
                        );
                        if !outcome.failures.is_empty() {
                            summary += &format!(
                                " {} files were skipped because verification or removal failed.",
                                outcome.failures.len()
                            );
                            for failure in outcome.failures.iter().take(3) {
                                summary += &format!("\n{failure}");
                            }
                        }
                        summary
                    }
                    Action::Convert(operation) => {
                        let result = cleaner::convert_assets(&folder, operation, |done, total| {
                            let _ = sender.send(Message::Progress(done, total));
                        })?;
                        let mut summary = match operation {
                            Operation::Decompress => format!("Decompressed {} packages.", result.files),
                            Operation::Compress => format!(
                                "Compressed {} packages and reclaimed {:.2} GiB.",
                                result.files,
                                gib(result.bytes)
                            ),
                            Operation::Recompress => format!(
                                "Recompressed {} packages and reclaimed {:.2} MiB.",
                                result.files,
                                result.bytes as f64 / (1_u64 << 20) as f64
                            ),
                        };
                        if result.already_checked != 0 {
                            summary += &format!(
                                " Skipped {} packages checked in an earlier pass.",
                                result.already_checked
                            );
                        }
                        if !result.errors.is_empty() {
                            summary += &format!(
                                " {} files failed verification or conversion.",
                                result.errors.len()
                            );
                            for error in result.errors.iter().take(3) {
                                summary += &format!("\n{error}");
                            }
                        }
                        summary
                    }
                };
                Ok((message, cleaner::scan(&folder)?))
            })();
            let _ = sender.send(Message::Finished(result));
        });
    }

    fn receive(&mut self) {
        if let Some(messages) = &self.messages {
            while let Ok(message) = messages.try_recv() {
                match message {
                    Message::Progress(done, total) => self.progress = Some((done, total)),
                    Message::Finished(result) => {
                        self.messages = None;
                        self.progress = None;
                        match result {
                            Ok((message, scan)) => {
                                self.status = message;
                                self.scan = Some(scan);
                            }
                            Err(error) => {
                                self.status = error.to_string();
                                self.error = true;
                                self.scan = None;
                            }
                        }
                        break;
                    }
                }
            }
        }
    }
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1_u64 << 30) as f64
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.receive();
        let working = self.messages.is_some();
        if working {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        let mut action = None;
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(12.0);
                ui.heading("KF2 Cleaner");
                ui.label("Steam v1150 · Weapon skins and character cosmetics");
                ui.add_space(12.0);
                ui.label("Killing Floor 2 installation folder");
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 70.0).max(120.0);
                    let response = ui.add_enabled(!working, egui::TextEdit::singleline(&mut self.folder).desired_width(width));
                    if response.changed() {
                        self.scan = None;
                        self.confirm_delete = false;
                    }
                    if ui.add_enabled(!working, egui::Button::new("Scan")).clicked() {
                        action = Some(Action::Scan);
                    }
                });
                ui.separator();

                if let Some(state) = &self.scan {
                    ui.label(if state.patched { "Executable patched" } else if state.upgrade_available { "Cleaner runtime upgrade available" } else if state.supported { "Original Steam v1150 executable" } else { "Unsupported executable" });
                    ui.label(if state.backup { "Original executable backup verified" } else { "Backup created when you patch" });
                    ui.heading(format!("{:.2} GiB eligible for verification", gib(state.bytes)));
                    ui.label(format!("{} present packages · {} already absent · {} altered or redirected", state.files, state.missing, state.changed));
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        let label = if state.upgrade_available { "Update runtime" } else { "Back up and patch" };
                        if ui.add_enabled(!working && state.supported && !state.patched, egui::Button::new(label)).clicked() {
                            action = Some(Action::Patch);
                        }
                        if ui.add_enabled(!working && state.backup && state.compression.packed == 0, egui::Button::new("Restore executable")).clicked() {
                            action = Some(Action::Restore);
                        }
                        if ui.add_enabled(!working && state.patched && state.files != 0, egui::Button::new("Delete tested packages…")).clicked() {
                            self.confirm_delete = true;
                        }
                    });
                    ui.separator();
                    ui.label(format!("{} LZ4 packages · {:.2} GiB below original sizes", state.compression.packed, gib(state.compression.saved)));
                    ui.horizontal_wrapped(|ui| {
                        if ui.add_enabled(!working && state.patched && state.compression.eligible != 0, egui::Button::new("Compress remaining packages")).clicked() {
                            action = Some(Action::Convert(Operation::Compress));
                        }
                        if ui.add_enabled(!working && state.patched && state.compression.packed != 0, egui::Button::new("Recompress with LZ4 HC level 9"))
                            .on_hover_text("Rechecks already-compressed packages and replaces them if they take up less space. This can take longer than the first pass.")
                            .clicked() {
                            action = Some(Action::Convert(Operation::Recompress));
                        }
                        if ui.add_enabled(!working && state.compression.packed != 0, egui::Button::new("Decompress packages")).clicked() {
                            action = Some(Action::Convert(Operation::Decompress));
                        }
                    });
                    if state.compression.packed != 0 {
                        ui.small("Decompress the packages before restoring KFGame.exe.");
                    }
                }
                if self.confirm_delete {
                    ui.separator();
                    ui.label("Deletion frees disk space immediately. Steam Verify can download the packages again.");
                    ui.horizontal(|ui| {
                        if ui.button("Delete verified packages").clicked() { action = Some(Action::Clean); }
                        if ui.button("Cancel").clicked() { self.confirm_delete = false; }
                    });
                }
                ui.add_space(8.0);
                ui.small("Removal tests covered the main menu and solo startup on Burning Paris, Santa’s Workshop, and Biolapse. Inventory and store previews were outside the test.");
                if let Some((done, total)) = self.progress {
                    ui.add(egui::ProgressBar::new(done as f32 / total as f32).text(format!("{done} / {total}")));
                }
                if self.error {
                    ui.colored_label(egui::Color32::LIGHT_RED, &self.status);
                } else {
                    ui.label(&self.status);
                }
            });
        });
        if let Some(action) = action {
            self.run(action);
        }
    }
}

fn main() -> eframe::Result<()> {
    eframe::run_native(
        "KF2 Cleaner",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([690.0, 430.0])
                .with_min_inner_size([440.0, 350.0]),
            ..Default::default()
        },
        Box::new(|cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(App::new()))
        }),
    )
}
