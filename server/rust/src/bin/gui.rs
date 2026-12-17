//! Tiny native dialog used by the OpenCode brokers.
//!
//! Built on eframe/egui (winit + glow), so it doesn't depend on GTK/Qt runtime
//! libraries. Uses Wayland or X11 depending on the session environment.
//!
//! Usage:
//!   opencode-gui approval --title TITLE --text TEXT
//!       prints approve | deny | accept10 on stdout
//!   opencode-gui password --title TITLE --prompt PROMPT
//!       prints the password on stdout (exit 1 if cancelled)
//!
//! Exit codes: 0 success, 1 cancelled (password), 2 unavailable (no display or
//! window creation failed).
use std::env;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

fn arg_value(args: &[String], name: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            return args.get(i + 1).cloned();
        }
        if let Some(value) = args[i].strip_prefix(&format!("{name}=")) {
            return Some(value.to_string());
        }
        i += 1;
    }
    None
}

fn has_display() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|name| env::var_os(name).is_some_and(|value| !value.is_empty()))
}

struct ApprovalApp {
    text: String,
    decision: Arc<Mutex<Option<String>>>,
}

impl eframe::App for ApprovalApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(4.0);
            let max_height = (ui.available_height() - 48.0).max(120.0);
            egui::ScrollArea::vertical()
                .max_height(max_height)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&self.text).monospace())
                            .wrap(),
                    );
                });
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Deny").clicked() {
                    if let Ok(mut d) = self.decision.lock() {
                        *d = Some("deny".to_string());
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button("Accept for 10 min").clicked() {
                    if let Ok(mut d) = self.decision.lock() {
                        *d = Some("accept10".to_string());
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button("Approve once").clicked() {
                    if let Ok(mut d) = self.decision.lock() {
                        *d = Some("approve".to_string());
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }
}

struct PasswordState {
    done: bool,
    cancelled: bool,
    password: String,
}

struct PasswordApp {
    prompt: String,
    input: String,
    focused: bool,
    state: Arc<Mutex<PasswordState>>,
}

impl eframe::App for PasswordApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(4.0);
            ui.add(egui::Label::new(&self.prompt).wrap());
            ui.add_space(6.0);
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.input)
                    .password(true)
                    .desired_width(f32::INFINITY),
            );
            if !self.focused {
                response.request_focus();
                self.focused = true;
            }
            ui.add_space(6.0);
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    if let Ok(mut state) = self.state.lock() {
                        state.done = true;
                        state.cancelled = true;
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button("OK").clicked() || (enter && response.has_focus()) {
                    if let Ok(mut state) = self.state.lock() {
                        state.done = true;
                        state.password = self.input.clone();
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }
}

fn run_approval(title: &str, text: &str) -> ExitCode {
    let decision: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([760.0, 420.0])
            .with_min_inner_size([520.0, 260.0]),
        ..Default::default()
    };
    let decision_for_app = Arc::clone(&decision);
    let text_owned = text.to_string();
    let result = eframe::run_native(
        "OpenCode approval",
        options,
        Box::new(move |_cc| {
            Ok(Box::new(ApprovalApp {
                text: text_owned,
                decision: decision_for_app,
            }))
        }),
    );
    match result {
        Ok(()) => {
            let value = decision
                .lock()
                .ok()
                .and_then(|d| d.clone())
                .unwrap_or_else(|| "deny".to_string());
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("opencode-gui: cannot open dialog: {err}");
            ExitCode::from(2)
        }
    }
}

fn run_password(title: &str, prompt: &str) -> ExitCode {
    let state = Arc::new(Mutex::new(PasswordState {
        done: false,
        cancelled: true,
        password: String::new(),
    }));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([480.0, 180.0])
            .with_min_inner_size([360.0, 150.0]),
        ..Default::default()
    };
    let state_for_app = Arc::clone(&state);
    let prompt_owned = prompt.to_string();
    let result = eframe::run_native(
        "OpenCode password",
        options,
        Box::new(move |_cc| {
            Ok(Box::new(PasswordApp {
                prompt: prompt_owned,
                input: String::new(),
                focused: false,
                state: state_for_app,
            }))
        }),
    );
    match result {
        Ok(()) => {
            let (done, cancelled, password) = match state.lock() {
                Ok(s) => (s.done, s.cancelled, s.password.clone()),
                Err(_) => (false, true, String::new()),
            };
            if done && !cancelled {
                println!("{password}");
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(err) => {
            eprintln!("opencode-gui: cannot open password dialog: {err}");
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(mode) = args.first().map(|s| s.as_str()) else {
        eprintln!("opencode-gui: usage: approval|password [--title ...] [--text|--prompt ...]");
        return ExitCode::from(2);
    };
    if !has_display() {
        eprintln!("opencode-gui: no DISPLAY/WAYLAND_DISPLAY");
        return ExitCode::from(2);
    }
    let title = arg_value(&args, "--title").unwrap_or_else(|| "OpenCode".to_string());
    match mode {
        "approval" => {
            let text = arg_value(&args, "--text").unwrap_or_default();
            run_approval(&title, &text)
        }
        "password" => {
            let prompt = arg_value(&args, "--prompt").unwrap_or_else(|| "Password:".to_string());
            run_password(&title, &prompt)
        }
        other => {
            eprintln!("opencode-gui: unknown mode {other}");
            ExitCode::from(2)
        }
    }
}
