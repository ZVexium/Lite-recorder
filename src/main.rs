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
    io::Write,
    os::windows::process::CommandExt,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, PartialEq)]
enum Page { Home, Sources, Recording, Files, Settings, Keybinds }

#[derive(Clone)]
struct RunningApp { title: String, process: String, pid: u32 }


#[cfg(windows)]
mod win_windows {
    use super::RunningApp;
    use std::{ffi::c_void, path::Path};

    type Hwnd = *mut c_void;
    type Bool = i32;
    type Lparam = isize;

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(callback: Option<unsafe extern "system" fn(Hwnd, Lparam) -> Bool>, lparam: Lparam) -> Bool;
        fn IsWindowVisible(hwnd: Hwnd) -> Bool;
        fn GetWindowTextW(hwnd: Hwnd, text: *mut u16, max_count: i32) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, process_id: *mut u32) -> u32;
        fn GetSystemMetrics(index: i32) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: Bool, process_id: u32) -> Hwnd;
        fn QueryFullProcessImageNameW(process: Hwnd, flags: u32, exe_name: *mut u16, size: *mut u32) -> Bool;
        fn CloseHandle(handle: Hwnd) -> Bool;
    }

    fn process_name(pid: u32) -> String {
        unsafe {
            let handle = OpenProcess(0x1000, 0, pid);
            if handle.is_null() { return format!("PID {pid}"); }
            let mut buffer = vec![0u16; 32768];
            let mut size = buffer.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size);
            let _ = CloseHandle(handle);
            if ok == 0 { return format!("PID {pid}"); }
            let full = String::from_utf16_lossy(&buffer[..size as usize]);
            Path::new(&full).file_stem().and_then(|v| v.to_str())
                .unwrap_or("Application").to_string()
        }
    }

    unsafe extern "system" fn enum_window(hwnd: Hwnd, data_ptr: Lparam) -> Bool {
        if unsafe { IsWindowVisible(hwnd) } == 0 { return 1; }
        let mut title_buffer = [0u16; 1024];
        let length = unsafe { GetWindowTextW(hwnd, title_buffer.as_mut_ptr(), title_buffer.len() as i32) };
        if length <= 0 { return 1; }
        let title = String::from_utf16_lossy(&title_buffer[..length as usize]).trim().to_string();
        if title.is_empty() { return 1; }

        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid); }
        if pid == 0 { return 1; }

        let apps = unsafe { &mut *(data_ptr as *mut Vec<RunningApp>) };
        apps.push(RunningApp { title, process: process_name(pid), pid });
        1
    }

    pub fn list_windows() -> Vec<RunningApp> {
        let mut apps = Vec::<RunningApp>::new();
        unsafe { EnumWindows(Some(enum_window), &mut apps as *mut Vec<RunningApp> as Lparam); }
        apps.sort_by(|a, b| a.process.to_lowercase().cmp(&b.process.to_lowercase()));
        apps.dedup_by(|a, b| a.pid == b.pid && a.title == b.title);
        apps
    }

    pub fn virtual_screen() -> (i32, i32, u32, u32) {
        unsafe {
            let x = GetSystemMetrics(76);
            let y = GetSystemMetrics(77);
            let mut width = GetSystemMetrics(78);
            let mut height = GetSystemMetrics(79);
            if width <= 0 { width = GetSystemMetrics(0); }
            if height <= 0 { height = GetSystemMetrics(1); }
            (x, y, width.max(1) as u32, height.max(1) as u32)
        }
    }
}

struct LiteCapture {
    page: Page,
    apps: Vec<RunningApp>,
    selected: Option<usize>,
    fps: u32,
    output_dir: PathBuf,
    ffmpeg: String,
    status: String,
    recording: Option<Child>,
    hotkeys: Option<Receiver<GlobalHotKeyEvent>>,
    _hotkey_manager: Option<GlobalHotKeyManager>,
    f9_id: u32,
    f10_id: u32,
    last_file: Option<PathBuf>,
    last_log: Option<PathBuf>,
    last_app_refresh: Instant,
    files: Vec<PathBuf>,
    audio_enabled: bool,
    show_cursor: bool,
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
                GlobalHotKeyEvent::set_event_handler(Some(move |event| { let _ = tx.send(event); }));
                manager = Some(m);
            }
        }

        let base = std::env::current_exe().ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let ffmpeg = base.join("ffmpeg.exe");
        let mut app = Self {
            page: Page::Home,
            apps: Vec::new(),
            selected: None,
            fps: 60,
            output_dir: base.join("Recordings"),
            ffmpeg: if ffmpeg.exists() { ffmpeg.to_string_lossy().into_owned() } else { "ffmpeg.exe".into() },
            status: "Ready — choose an app or capture the desktop.".into(),
            recording: None,
            hotkeys: Some(rx),
            _hotkey_manager: manager,
            f9_id, f10_id,
            last_file: None,
            last_log: None,
            last_app_refresh: Instant::now(),
            files: Vec::new(),
            audio_enabled: false,
            show_cursor: true,
        };
        let _ = std::fs::create_dir_all(&app.output_dir);
        app.refresh_apps();
        app.refresh_files();
        app
    }

    fn refresh_apps(&mut self) {
        let previous_pid = self.selected.and_then(|i| self.apps.get(i).map(|a| a.pid));
        #[cfg(windows)]
        let found = win_windows::list_windows();
        #[cfg(not(windows))]
        let found: Vec<RunningApp> = Vec::new();

        self.apps = found;
        self.selected = previous_pid.and_then(|pid| self.apps.iter().position(|a| a.pid == pid))
            .or_else(|| if self.apps.is_empty() { None } else { Some(0) });
        self.last_app_refresh = Instant::now();
        if self.recording.is_none() {
            self.status = if self.apps.is_empty() {
                "No titled app windows found. Desktop capture is still available.".into()
            } else {
                format!("Detected {} open window(s).", self.apps.len())
            };
        }
    }

    fn refresh_files(&mut self) {
        self.files = std::fs::read_dir(&self.output_dir).ok().into_iter().flatten()
            .filter_map(Result::ok).map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()).map(|s| s.eq_ignore_ascii_case("mp4")).unwrap_or(false))
            .collect();
        self.files.sort_by(|a,b| b.file_name().cmp(&a.file_name()));
    }

    fn output_file(&self) -> PathBuf {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        self.output_dir.join(format!("LiteRecorder_{stamp}.mp4"))
    }

    fn start(&mut self, desktop: bool) {
        if self.recording.is_some() { return; }

        let target = if desktop {
            "desktop".to_string()
        } else if let Some(i) = self.selected {
            self.apps.get(i).map(|a| format!("title={}", a.title)).unwrap_or_default()
        } else {
            String::new()
        };

        if target.is_empty() {
            self.status = "No app window is selected. Choose Desktop Capture or select a window below.".into();
            self.page = Page::Sources;
            return;
        }

        let _ = std::fs::create_dir_all(&self.output_dir);
        let output = self.output_file();
        let log_path = output.with_extension("log");
        let log_file = match std::fs::File::create(&log_path) {
            Ok(file) => file,
            Err(e) => {
                self.status = format!("Cannot create recording log in {}: {e}", self.output_dir.display());
                return;
            }
        };

        let mut cmd = Command::new(&self.ffmpeg);
        cmd.creation_flags(0x08000000);
        cmd.args([
            "-hide_banner", "-loglevel", "info", "-y",
            "-f", "gdigrab",
            "-framerate", if self.fps == 60 { "60" } else { "30" },
            "-draw_mouse", if self.show_cursor { "1" } else { "0" },
        ]);

        // For desktop mode explicitly capture the full virtual desktop, including
        // monitors arranged to the left or above the primary display.
        if desktop {
            #[cfg(windows)]
            let (x, y, width, height) = win_windows::virtual_screen();
            #[cfg(not(windows))]
            let (x, y, width, height) = (0, 0, 1920, 1080);

            cmd.arg("-offset_x").arg(x.to_string())
                .arg("-offset_y").arg(y.to_string())
                .arg("-video_size").arg(format!("{width}x{height}"));
        }

        cmd.arg("-i").arg(&target)
            .args([
                "-an", "-c:v", "libx264", "-preset", "ultrafast",
                "-tune", "zerolatency", "-pix_fmt", "yuv420p",
                "-movflags", "+faststart",
            ])
            .arg(&output)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));

        match cmd.spawn() {
            Ok(child) => {
                self.last_file = Some(output.clone());
                self.last_log = Some(log_path);
                self.recording = Some(child);
                self.status = if desktop {
                    format!("Starting full desktop capture ({})…", output.file_name().unwrap_or_default().to_string_lossy())
                } else {
                    format!("Starting {}…", self.apps.get(self.selected.unwrap_or(usize::MAX))
                        .map(|a| a.title.as_str()).unwrap_or("selected window"))
                };
                self.page = Page::Recording;
            }
            Err(e) => self.status = format!("Could not launch FFmpeg at '{}': {e}", self.ffmpeg),
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.recording.take() {
            if let Some(mut input) = child.stdin.take() { let _ = input.write_all(b"q\n"); let _ = input.flush(); }
            match child.wait() {
                Ok(status) if status.success() => self.status = "Recording saved and MP4 finalised successfully.".into(),
                Ok(status) => self.status = format!("FFmpeg exited with {status}. Check the .log file beside the recording."),
                Err(e) => self.status = format!("Could not finish recording: {e}"),
            }
            self.refresh_files();
        }
    }

    fn resize_last(&mut self, width: u32, height: u32) {
        let Some(input) = self.last_file.clone() else { self.status = "Record a video first.".into(); return; };
        if !input.exists() { self.status = "Recording file not found.".into(); return; }
        let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("recording");
        let output = input.with_file_name(format!("{stem}_{width}x{height}.mp4"));
        let filter = format!("scale={width}:{height}:flags=lanczos");
        let result = Command::new(&self.ffmpeg).args(["-hide_banner","-y","-i"])
            .arg(&input).args(["-vf",&filter,"-c:v","libx264","-preset","ultrafast","-crf","18"])
            .arg(&output).stdout(Stdio::null()).stderr(Stdio::null()).status();
        self.status = match result { Ok(s) if s.success() => format!("Created {}", output.display()), _ => "Resize failed.".into() };
        self.refresh_files();
    }

    fn nav_button(ui: &mut egui::Ui, selected: bool, icon: &str, label: &str) -> bool {
        ui.selectable_label(selected, format!("{icon}   {label}")).clicked()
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
            if self.recording.is_some() {
                self.stop();
            } else if self.selected.is_some() {
                self.start(false);
            } else {
                self.start(true);
            }
        }
        if stop_now { self.stop(); }
        if self.last_app_refresh.elapsed() >= Duration::from_secs(3) {
            let active_status = self.recording.is_some();
            self.refresh_apps();
            if active_status { self.status = "Recording in progress.".into(); }
        }
        if let Some(child) = self.recording.as_mut() {
            if let Ok(Some(exit)) = child.try_wait() {
                self.recording = None;
                let detail = self.last_log.as_ref().and_then(|p| std::fs::read_to_string(p).ok())
                    .map(|v| v.lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"))
                    .filter(|v| !v.trim().is_empty());
                self.status = detail.map(|v| format!("FFmpeg stopped ({exit}). Details: {v}"))
                    .unwrap_or_else(|| format!("FFmpeg stopped unexpectedly ({exit}). Check the recording log."));
                self.refresh_files();
            }
        }

        egui::TopBottomPanel::top("topbar").frame(egui::Frame::default().fill(egui::Color32::from_rgb(20, 25, 38)).inner_margin(egui::Margin::same(14.0))).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("◉ LITE RECORDER");
                ui.separator();
                if self.recording.is_some() {
                    ui.colored_label(egui::Color32::LIGHT_RED, "● RECORDING");
                } else { ui.label("Ready"); }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label("Windows • Desktop capture");
                });
            });
        });

        egui::SidePanel::left("sidebar").exact_width(190.0).frame(egui::Frame::default().fill(egui::Color32::from_rgb(24, 29, 43)).inner_margin(egui::Margin::same(14.0))).show(ctx, |ui| {
            ui.add_space(12.0);
            ui.label("WORKSPACE");
            ui.add_space(6.0);
            for (page, icon, name) in [
                (Page::Home,"⌂","Home"),(Page::Sources,"▣","Sources"),
                (Page::Recording,"◉","Recording"),(Page::Files,"▤","Recordings"),
            ] {
                if Self::nav_button(ui, self.page == page, icon, name) { self.page = page; }
            }
            ui.add_space(18.0);
            ui.label("PREFERENCES");
            if Self::nav_button(ui,self.page==Page::Settings,"⚙","Settings") { self.page=Page::Settings; }
            if Self::nav_button(ui,self.page==Page::Keybinds,"⌨","Keybinds") { self.page=Page::Keybinds; }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.separator();
                ui.small("Lite Recorder • Early build");
                ui.small("F9  Start / stop");
                ui.small("F10  Stop");
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            match self.page {
                Page::Home => {
                    ui.heading("Welcome to Lite Recorder");
                    ui.label("Your lightweight recording workspace");
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label("RECORDING STATUS");
                            ui.heading(if self.recording.is_some() { "Recording" } else { "Ready to record" });
                            ui.label(&self.status);
                            ui.add_space(8.0);
                            if self.recording.is_some() {
                                if ui.button("■  Stop recording").clicked() { self.stop(); }
                            } else {
                                if ui.button("●  Start desktop recording").clicked() { self.start(true); }
                                if ui.button("Choose an app to record").clicked() { self.page=Page::Sources; }
                            }
                        });
                    });
                    ui.add_space(24.0);
                    ui.heading("Quick actions");
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("＋ Refresh app list").clicked() { self.refresh_apps(); }
                        if ui.button("Open recordings").clicked() { self.page=Page::Files; self.refresh_files(); }
                        if ui.button("Recording settings").clicked() { self.page=Page::Settings; }
                    });
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        ui.group(|ui| { ui.strong(format!("{}", self.apps.len())); ui.label("Open app windows"); });
                        ui.group(|ui| { ui.strong(format!("{}", self.files.len())); ui.label("Saved recordings"); });
                    });
                    ui.add_space(12.0);
                    ui.heading("Recently recorded");
                    for path in self.files.iter().take(4) { ui.label(path.file_name().unwrap_or_default().to_string_lossy()); }
                    if self.files.is_empty() { ui.weak("Your recordings will appear here."); }
                }
                Page::Sources => {
                    ui.heading("Sources");
                    ui.label("Choose an open application window. This list refreshes automatically every 3 seconds.");
                    ui.horizontal(|ui| {
                        if ui.button("↻ Refresh running apps").clicked() { self.refresh_apps(); }
                        if ui.button("Capture entire desktop").clicked() { self.start(true); }
                    });
                    ui.add_space(12.0);
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for (i, app) in self.apps.iter().enumerate() {
                            let selected = self.selected == Some(i);
                            let text = format!("▣  {}     {}   •   PID {}", app.process, app.title, app.pid);
                            if ui.selectable_label(selected, text).clicked() { self.selected=Some(i); }
                        }
                    });
                    ui.add_space(12.0);
                    if let Some(i)=self.selected {
                        if let Some(app)=self.apps.get(i) {
                            ui.label(format!("Selected: {} — {}",app.process,app.title));
                            if ui.button("●  Record selected app").clicked() { self.start(false); }
                        }
                    } else { ui.label("No visible application windows detected. Refresh after opening a game or app."); }
                }
                Page::Recording => {
                    ui.heading("Recording");
                    ui.label("Control your current capture");
                    ui.add_space(18.0);
                    if self.recording.is_some() {
                        ui.colored_label(egui::Color32::LIGHT_RED,"● RECORDING IN PROGRESS");
                        if ui.button("■  Stop recording  (F10)").clicked() { self.stop(); }
                    } else {
                        ui.label("Nothing is recording right now.");
                        if ui.button("Select an app").clicked() { self.page=Page::Sources; }
                    }
                    ui.separator();
                    ui.label("F9 — Start / stop   •   F10 — Stop");
                    ui.label(&self.status);
                    ui.add_space(16.0);
                    ui.heading("Post-processing");
                    ui.horizontal(|ui| {
                        if ui.button("Resize to 1080p").clicked() { self.resize_last(1920,1080); }
                        if ui.button("Resize to 1440p").clicked() { self.resize_last(2560,1440); }
                        if ui.button("Resize to 4K").clicked() { self.resize_last(3840,2160); }
                    });
                    ui.small("Lanczos resizing changes dimensions; it cannot recreate detail missing from the source.");
                }
                Page::Files => {
                    ui.heading("Recordings");
                    ui.horizontal(|ui| {
                        ui.label(self.output_dir.display().to_string());
                        if ui.button("Change folder").clicked() {
                            if let Some(p)=rfd::FileDialog::new().pick_folder() { self.output_dir=p; self.refresh_files(); }
                        }
                        if ui.button("Refresh").clicked() { self.refresh_files(); }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical().show(ui,|ui| {
                        for path in &self.files {
                            ui.horizontal(|ui| {
                                ui.label("▤");
                                ui.label(path.file_name().unwrap_or_default().to_string_lossy());
                                if ui.button("Show in folder").clicked() {
                                    let _=Command::new("explorer.exe").arg("/select,").arg(path).spawn();
                                }
                            });
                        }
                    });
                    if self.files.is_empty() { ui.label("No MP4 recordings found in this folder yet."); }
                }
                Page::Settings => {
                    ui.heading("Settings");
                    ui.label("Capture");
                    ui.horizontal(|ui| {
                        ui.label("Frame rate");
                        ui.selectable_value(&mut self.fps,30,"30 FPS");
                        ui.selectable_value(&mut self.fps,60,"60 FPS");
                    });
                    ui.checkbox(&mut self.show_cursor,"Capture mouse cursor");
                    ui.checkbox(&mut self.audio_enabled,"Record desktop audio (not implemented yet)");
                    ui.separator();
                    ui.label("Output");
                    ui.horizontal(|ui| {
                        ui.label(self.output_dir.display().to_string());
                        if ui.button("Browse…").clicked() {
                            if let Some(p)=rfd::FileDialog::new().pick_folder() { self.output_dir=p; let _=std::fs::create_dir_all(&self.output_dir); self.refresh_files(); }
                        }
                    });
                    ui.separator();
                    ui.label("Encoder: CPU x264 ultrafast (prototype)");
                    ui.label("Capture backend: FFmpeg gdigrab (prototype)");
                    ui.label("Hardware encoding and Windows Graphics Capture are planned improvements.");
                }
                Page::Keybinds => {
                    ui.heading("Keybinds");
                    ui.label("Global shortcuts");
                    ui.separator();
                    ui.horizontal(|ui| { ui.label("Start / Stop toggle"); ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{ui.strong("F9");}); });
                    ui.horizontal(|ui| { ui.label("Stop recording"); ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{ui.strong("F10");}); });
                    ui.separator();
                    ui.label("F9 starts or stops the selected capture. F10 safely finalises and stops it.");
                }
            }
        });
        ctx.request_repaint_after(std::time::Duration::from_millis(150));
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1000.0,700.0])
            .with_min_inner_size([820.0,580.0]),
        ..Default::default()
    };
    eframe::run_native("Lite Recorder",options,Box::new(|cc| {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = egui::Color32::from_rgb(17, 22, 34);
        visuals.window_fill = egui::Color32::from_rgb(23, 29, 44);
        visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(35, 44, 63);
        visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(49, 76, 112);
        visuals.widgets.active.bg_fill = egui::Color32::from_rgb(42, 112, 174);
        visuals.selection.bg_fill = egui::Color32::from_rgb(35, 116, 190);
        cc.egui_ctx.set_visuals(visuals);
        Ok(Box::new(LiteCapture::new()))
    }))
}
