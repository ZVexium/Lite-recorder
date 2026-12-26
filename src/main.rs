#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager,
    hotkey::{Code, HotKey},
};
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, PartialEq)]
enum CaptureMode { GameWindow, Desktop }

struct LiteCapture {
    mode: CaptureMode,
    window_title: String,
    fps: u32,
    audio: bool,
    output_dir: PathBuf,
    ffmpeg: String,
    status: String,
    recording: Option<Child>,
    hotkeys: Option<Receiver<GlobalHotKeyEvent>>,
    _hotkey_manager: Option<GlobalHotKeyManager>,
    f9_id: u32,
    f10_id: u32,
    last_file: Option<PathBuf>,
}

impl LiteCapture {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let mut manager = None;
        let mut f9_id = 0;
        let mut f10_id = 0;

        if let Ok(m) = GlobalHotKeyManager::new() {
            let f9 = HotKey::new(None, Code::F9);
            let f10 = HotKey::new(None, Code::F10);
            f9_id = f9.id();
            f10_id = f10.id();
            if m.register(f9).is_ok() && m.register(f10).is_ok() {
                GlobalHotKeyEvent::set_event_handler(Some(move |event| {
                    let _ = tx.send(event);
                }));
                manager = Some(m);
            }
        }

        Self {
            mode: CaptureMode::GameWindow,
            window_title: String::new(),
            fps: 30,
            audio: false,
            output_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            ffmpeg: "ffmpeg.exe".into(),
            status: "Ready. Select a capture mode and output folder.".into(),
            recording: None,
            hotkeys: Some(rx),
            _hotkey_manager: manager,
            f9_id, f10_id,
            last_file: None,
        }
    }

    fn output_file(&self) -> PathBuf {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        self.output_dir.join(format!("LiteRecorder_{stamp}.mp4"))
    }

    fn start(&mut self) {
        if self.recording.is_some() { return; }
        let target = match self.mode {
            CaptureMode::Desktop => "desktop".to_string(),
            CaptureMode::GameWindow => {
                let title = self.window_title.trim();
                if title.is_empty() {
                    self.status = "Enter the exact game window title first.".into();
                    return;
                }
                format!("title={title}")
            }
        };
        let output = self.output_file();
        let mut cmd = Command::new(&self.ffmpeg);
        cmd.args([
            "-hide_banner", "-y", "-f", "gdigrab",
            "-framerate", if self.fps == 60 { "60" } else { "30" },
            "-draw_mouse", "1", "-i", &target,
            "-an", "-c:v", "libx264", "-preset", "ultrafast",
            "-tune", "zerolatency", "-pix_fmt", "yuv420p",
            "-movflags", "+faststart",
        ]);
        cmd.arg(&output).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());

        match cmd.spawn() {
            Ok(child) => {
                self.last_file = Some(output);
                self.recording = Some(child);
                self.status = if self.audio {
                    "Recording video only. Desktop audio is not implemented in this prototype.".into()
                } else {
                    "Recording video. F9 toggles; F10 stops.".into()
                };
            }
            Err(e) => self.status = format!("Could not launch FFmpeg: {e}. Check the FFmpeg path."),
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.recording.take() {
            let _ = child.kill();
            let _ = child.wait();
            self.status = match &self.last_file {
                Some(p) => format!("Stopped. File: {}", p.display()),
                None => "Stopped.".into(),
            };
        }
    }

    fn upscale(&mut self, width: u32, height: u32) {
        let Some(input) = self.last_file.clone() else {
            self.status = "Record a video first, then upscale it.".into();
            return;
        };
        if !input.exists() {
            self.status = "The last recording file was not found.".into();
            return;
        }
        let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("recording");
        let output = input.with_file_name(format!("{stem}_{width}x{height}.mp4"));
        let filter = format!("scale={width}:{height}:flags=lanczos");
        let result = Command::new(&self.ffmpeg)
            .args(["-hide_banner", "-y", "-i"])
            .arg(&input)
            .args(["-vf", &filter, "-c:v", "libx264", "-preset", "ultrafast", "-crf", "18", "-c:a", "copy"])
            .arg(&output)
            .stdout(Stdio::null()).stderr(Stdio::null()).status();
        self.status = match result {
            Ok(s) if s.success() => format!("Resize complete: {}", output.display()),
            Ok(_) => "Resize failed. Check FFmpeg and the source file.".into(),
            Err(e) => format!("Could not run FFmpeg: {e}"),
        };
    }
}

impl eframe::App for LiteCapture {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mut toggle = false;
        let mut stop_now = false;
        if let Some(rx) = &self.hotkeys {
            while let Ok(event) = rx.try_recv() {
                if event.state == global_hotkey::HotKeyState::Pressed {
                    if event.id == self.f9_id { toggle = true; }
                    if event.id == self.f10_id { stop_now = true; }
                }
            }
        }
        if toggle {
            if self.recording.is_some() { self.stop(); } else { self.start(); }
        }
        if stop_now { self.stop(); }

        if let Some(child) = self.recording.as_mut() {
            if let Ok(Some(_)) = child.try_wait() {
                self.recording = None;
                self.status = "Recording process ended.".into();
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Lite Recorder");
            ui.label("Lightweight Windows recorder • Rust frontend");
            ui.separator();
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.mode, CaptureMode::GameWindow, "Game Capture");
                ui.selectable_value(&mut self.mode, CaptureMode::Desktop, "Desktop Capture");
            });
            if self.mode == CaptureMode::GameWindow {
                ui.label("Game window title (exact title):");
                ui.text_edit_singleline(&mut self.window_title);
            } else {
                ui.label("Captures the primary desktop display.");
            }
            ui.horizontal(|ui| {
                ui.label("Frame rate:");
                ui.selectable_value(&mut self.fps, 30, "30 FPS");
                ui.selectable_value(&mut self.fps, 60, "60 FPS");
            });
            ui.checkbox(&mut self.audio, "Record desktop audio (WASAPI loopback)");
            if self.audio {
                ui.colored_label(egui::Color32::YELLOW,
                    "Not active yet. This prototype records video only; no microphone is captured.");
            }
            ui.horizontal(|ui| {
                ui.label("FFmpeg executable:");
                ui.text_edit_singleline(&mut self.ffmpeg);
            });
            ui.horizontal(|ui| {
                ui.label(format!("Output: {}", self.output_dir.display()));
                if ui.button("Choose folder").clicked() {
                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                        self.output_dir = path;
                    }
                }
            });
            ui.separator();
            ui.horizontal(|ui| {
                let active = self.recording.is_some();
                if ui.add_enabled(!active, egui::Button::new("Start recording (F9)")).clicked() { self.start(); }
                if ui.add_enabled(active, egui::Button::new("Stop recording (F10)")).clicked() { self.stop(); }
            });
            ui.label("F9 = start/stop toggle • F10 = stop");
            ui.separator();
            ui.label("Offline resize after recording (does not affect gameplay):");
            ui.horizontal(|ui| {
                if ui.button("1080p").clicked() { self.upscale(1920, 1080); }
                if ui.button("1440p").clicked() { self.upscale(2560, 1440); }
                if ui.button("4K").clicked() { self.upscale(3840, 2160); }
            });
            ui.small("Lanczos resizing increases dimensions; it cannot restore detail missing from the source.");
            ui.separator();
            ui.label(format!("Status: {}", self.status));
            if self.recording.is_some() {
                ui.colored_label(egui::Color32::LIGHT_GREEN, "● RECORDING");
            }
        });
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([620.0, 560.0])
            .with_min_inner_size([560.0, 500.0]),
        ..Default::default()
    };
    eframe::run_native("Lite Recorder", options, Box::new(|_cc| Ok(Box::new(LiteCapture::new()))))
}
