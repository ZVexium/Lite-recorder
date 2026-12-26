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
        if pid == 0 || pid == std::process::id() { return 1; }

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
        // Do not silently choose an arbitrary window. The user must pick an app;
        // otherwise the global start hotkey falls back to full-desktop capture.
        self.selected = previous_pid.and_then(|pid| self.apps.iter().position(|a| a.pid == pid));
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
        let mut desktop = desktop;
        if !desktop {
            self.refresh_apps();
            if self.selected.is_none() {
                // If the selected window closed between refreshes, do not fail
                // with "no app to record" — use the desktop capture source.
                desktop = true;
                self.status = "No app window selected; switching to full desktop capture.".into();
            }
        }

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

        egui::TopBottomPanel::top("topbar").frame(egui::Frame::default().fill(egui::Color32::from_rgb(13, 18, 29)).inner_margin(egui::Margin::same(16.0))).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.colored_label(egui::Color32::from_rgb(91, 190, 255), egui::RichText::new("◈ LITE").strong().size(19.0));
                ui.label(egui::RichText::new("RECORDER").strong().size(19.0));
                ui.separator();
                if self.recording.is_some() {
                    ui.colored_label(egui::Color32::LIGHT_RED, "● RECORDING");
                } else { ui.label("Ready"); }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label("Windows • Desktop capture");
                });
            });
        });

        egui::SidePanel::left("sidebar").exact_width(205.0).frame(egui::Frame::default().fill(egui::Color32::from_rgb(18, 24, 38)).inner_margin(egui::Margin::same(16.0))).show(ctx, |ui| {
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
                ui.small("LITE RECORDER  •  WINDOWS");
                ui.small("F9  Start / stop");
                ui.small("F10  Stop");
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(12.0);
            match self.page {
                Page::Home => {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new("YOUR CAPTURE STUDIO")
                                .small().strong().color(egui::Color32::from_rgb(91, 190, 255)));
                            ui.heading(egui::RichText::new("What are we recording today?").size(27.0).strong());
                            ui.label("Choose a screen or an open app. No window title typing.");
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (label, color) = if self.recording.is_some() {
                                ("● LIVE", egui::Color32::from_rgb(255, 91, 108))
                            } else {
                                ("● READY", egui::Color32::from_rgb(81, 204, 154))
                            };
                            ui.colored_label(color, egui::RichText::new(label).strong());
                        });
                    });

                    ui.add_space(20.0);
                    ui.columns(2, |columns| {
                        egui::Frame::group(columns[0].style())
                            .fill(egui::Color32::from_rgb(22, 43, 65))
                            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(43, 104, 151)))
                            .inner_margin(egui::Margin::same(18.0))
                            .show(&mut columns[0], |ui| {
                                ui.colored_label(egui::Color32::from_rgb(98, 199, 255), "DISPLAY CAPTURE");
                                ui.add_space(5.0);
                                ui.heading(egui::RichText::new("Entire desktop").size(22.0));
                                ui.label("Capture your full virtual desktop, including connected monitors.");
                                ui.add_space(14.0);
                                if ui.add_sized([ui.available_width(), 42.0],
                                    egui::Button::new(egui::RichText::new("●  Record entire desktop").strong())).clicked() {
                                    self.start(true);
                                }
                                ui.small("Works even when no app window is selected.");
                            });

                        egui::Frame::group(columns[1].style())
                            .fill(egui::Color32::from_rgb(35, 34, 64))
                            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(91, 82, 156)))
                            .inner_margin(egui::Margin::same(18.0))
                            .show(&mut columns[1], |ui| {
                                ui.colored_label(egui::Color32::from_rgb(174, 157, 255), "WINDOW CAPTURE");
                                ui.add_space(5.0);
                                ui.heading(egui::RichText::new("A running app").size(22.0));
                                ui.label(format!("{} visible app windows detected.", self.apps.len()));
                                ui.add_space(14.0);
                                if ui.add_sized([ui.available_width(), 42.0],
                                    egui::Button::new(egui::RichText::new("▣  Choose an app").strong())).clicked() {
                                    self.page = Page::Sources;
                                }
                                ui.small("Automatically lists open windows. No manual title entry.");
                            });
                    });

                    ui.add_space(20.0);
                    ui.columns(2, |columns| {
                        egui::Frame::group(columns[0].style())
                            .inner_margin(egui::Margin::same(15.0))
                            .show(&mut columns[0], |ui| {
                                ui.label(egui::RichText::new("SESSION STATUS").small().strong()
                                    .color(egui::Color32::from_rgb(153, 169, 192)));
                                ui.add_space(5.0);
                                ui.heading(if self.recording.is_some() { "Recording in progress" } else { "Ready when you are" });
                                ui.label(&self.status);
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    if self.recording.is_some() {
                                        if ui.button("■  Stop and save").clicked() { self.stop(); }
                                    } else {
                                        if ui.button("Open recording settings").clicked() { self.page = Page::Settings; }
                                        if ui.button("View recordings").clicked() { self.page = Page::Files; }
                                    }
                                });
                            });
                        egui::Frame::group(columns[1].style())
                            .inner_margin(egui::Margin::same(15.0))
                            .show(&mut columns[1], |ui| {
                                ui.label(egui::RichText::new("LIBRARY").small().strong()
                                    .color(egui::Color32::from_rgb(153, 169, 192)));
                                ui.add_space(5.0);
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.heading(egui::RichText::new(self.files.len().to_string()).size(28.0));
                                        ui.label("Saved videos");
                                    });
                                    ui.separator();
                                    ui.vertical(|ui| {
                                        ui.heading(egui::RichText::new(self.apps.len().to_string()).size(28.0));
                                        ui.label("Open windows");
                                    });
                                });
                                if ui.button("↗  Browse recording folder").clicked() {
                                    let _ = Command::new("explorer.exe").arg(&self.output_dir).creation_flags(0x08000000).spawn();
                                }
                            });
                    });

                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        ui.heading("Recent recordings");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.link("See all").clicked() { self.page = Page::Files; }
                        });
                    });
                    if self.files.is_empty() {
                        ui.label(egui::RichText::new("Your recorded videos will appear here.").weak());
                    } else {
                        for path in self.files.iter().take(3) {
                            ui.horizontal(|ui| {
                                ui.label("▤");
                                ui.label(path.file_name().unwrap_or_default().to_string_lossy());
                            });
                        }
                    }
                }
                Page::Sources => {
                    ui.label(egui::RichText::new("CAPTURE SOURCES").small().strong()
                        .color(egui::Color32::from_rgb(91, 190, 255)));
                    ui.heading(egui::RichText::new("Choose what to capture").size(26.0));
                    ui.label("Desktop capture is independent from the app list. It never requires a selected window.");
                    ui.add_space(14.0);
                    egui::Frame::group(ui.style())
                        .fill(egui::Color32::from_rgb(22, 43, 65))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(43, 104, 151)))
                        .inner_margin(egui::Margin::same(16.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.heading("Entire desktop");
                                    ui.label("All monitors in your Windows virtual desktop.");
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.button("●  Record desktop").clicked() { self.start(true); }
                                });
                            });
                        });

                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.heading("Open app windows");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("↻  Scan now").clicked() { self.refresh_apps(); }
                        });
                    });
                    ui.label(format!("{} window(s) found • list refreshes automatically", self.apps.len()));
                    ui.add_space(8.0);

                    egui::ScrollArea::vertical().max_height(330.0).show(ui, |ui| {
                        if self.apps.is_empty() {
                            egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(16.0)).show(ui, |ui| {
                                ui.heading("No titled app windows detected");
                                ui.label("Open a normal desktop app and press Scan now. Some exclusive-fullscreen games and protected windows may not expose a normal title.");
                                ui.label("You can still record the entire desktop using the button above.");
                            });
                        } else {
                            for i in 0..self.apps.len() {
                                let app = self.apps[i].clone();
                                let selected = self.selected == Some(i);
                                egui::Frame::group(ui.style())
                                    .fill(if selected { egui::Color32::from_rgb(27, 56, 78) } else { egui::Color32::from_rgb(25, 31, 46) })
                                    .inner_margin(egui::Margin::same(10.0))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.vertical(|ui| {
                                                ui.strong(&app.title);
                                                ui.label(egui::RichText::new(format!("{}  •  PID {}", app.process, app.pid)).small().weak());
                                            });
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                if ui.selectable_label(selected, if selected { "Selected" } else { "Select" }).clicked() {
                                                    self.selected = Some(i);
                                                }
                                            });
                                        });
                                    });
                            }
                        }
                    });

                    ui.add_space(12.0);
                    let selected_title = self.selected.and_then(|i| self.apps.get(i).map(|a| a.title.clone()));
                    if let Some(title) = selected_title {
                        ui.horizontal(|ui| {
                            ui.label(format!("Selected: {title}"));
                            if ui.button("●  Record selected window").clicked() { self.start(false); }
                        });
                    }
                }
                Page::Recording => {
                    ui.label(egui::RichText::new("SESSION CONTROL").small().strong()
                        .color(egui::Color32::from_rgb(91, 190, 255)));
                    ui.heading(egui::RichText::new("Recording").size(26.0));
                    ui.add_space(12.0);
                    egui::Frame::group(ui.style())
                        .fill(if self.recording.is_some() { egui::Color32::from_rgb(56, 29, 43) } else { egui::Color32::from_rgb(25, 34, 49) })
                        .inner_margin(egui::Margin::same(22.0))
                        .show(ui, |ui| {
                            if self.recording.is_some() {
                                ui.colored_label(egui::Color32::from_rgb(255, 106, 125), "●  CAPTURE ACTIVE");
                                ui.heading("Your recording is running");
                                ui.label("Press Stop and save to finalise the MP4.");
                                if ui.add_sized([220.0, 42.0], egui::Button::new("■  Stop and save")).clicked() { self.stop(); }
                            } else {
                                ui.colored_label(egui::Color32::from_rgb(91, 204, 154), "●  READY");
                                ui.heading("Nothing is recording");
                                ui.label("Choose an app or record the full desktop.");
                                ui.horizontal(|ui| {
                                    if ui.button("Record desktop").clicked() { self.start(true); }
                                    if ui.button("Choose app").clicked() { self.page = Page::Sources; }
                                });
                            }
                            ui.separator();
                            ui.label(&self.status);
                        });
                    ui.add_space(18.0);
                    ui.heading("Post-processing");
                    ui.label("Resize a completed recording after capture. This does not run while you record.");
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("1080p").clicked() { self.resize_last(1920,1080); }
                        if ui.button("1440p").clicked() { self.resize_last(2560,1440); }
                        if ui.button("4K").clicked() { self.resize_last(3840,2160); }
                    });
                    ui.small("Lanczos resizing changes dimensions; it cannot recreate detail missing from the source.");
                }
                Page::Files => {
                    ui.label(egui::RichText::new("VIDEO LIBRARY").small().strong()
                        .color(egui::Color32::from_rgb(91, 190, 255)));
                    ui.heading(egui::RichText::new("Your recordings").size(26.0));
                    ui.horizontal(|ui| {
                        ui.label(self.output_dir.display().to_string());
                        if ui.button("Change folder").clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_folder() { self.output_dir = p; self.refresh_files(); }
                        }
                        if ui.button("Refresh").clicked() { self.refresh_files(); }
                        if ui.button("Open folder").clicked() {
                            let _ = Command::new("explorer.exe").arg(&self.output_dir).creation_flags(0x08000000).spawn();
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for path in self.files.clone() {
                            egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(10.0)).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label("▤");
                                    ui.vertical(|ui| {
                                        ui.strong(path.file_name().unwrap_or_default().to_string_lossy());
                                        ui.label(egui::RichText::new(path.display().to_string()).small().weak());
                                    });
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.button("Show in folder").clicked() {
                                            let _ = Command::new("explorer.exe").arg("/select,").arg(&path).creation_flags(0x08000000).spawn();
                                        }
                                    });
                                });
                            });
                        }
                        if self.files.is_empty() { ui.label("No recordings found yet. Start a capture to build your library."); }
                    });
                }
                Page::Settings => {
                    ui.label(egui::RichText::new("PREFERENCES").small().strong()
                        .color(egui::Color32::from_rgb(91, 190, 255)));
                    ui.heading(egui::RichText::new("Recording settings").size(26.0));
                    ui.add_space(12.0);
                    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(16.0)).show(ui, |ui| {
                        ui.heading("Video");
                        ui.horizontal(|ui| {
                            ui.label("Frame rate");
                            ui.selectable_value(&mut self.fps, 30, "30 FPS");
                            ui.selectable_value(&mut self.fps, 60, "60 FPS");
                        });
                        ui.checkbox(&mut self.show_cursor, "Capture mouse cursor");
                        ui.add_enabled(false, egui::Checkbox::new(&mut self.audio_enabled, "Desktop audio loopback (coming soon)"));
                    });
                    ui.add_space(12.0);
                    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(16.0)).show(ui, |ui| {
                        ui.heading("Save location");
                        ui.label(self.output_dir.display().to_string());
                        if ui.button("Choose recording folder…").clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_folder() {
                                self.output_dir = p;
                                let _ = std::fs::create_dir_all(&self.output_dir);
                                self.refresh_files();
                            }
                        }
                    });
                    ui.add_space(12.0);
                    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(16.0)).show(ui, |ui| {
                        ui.heading("Capture engine");
                        ui.label("FFmpeg gdigrab • CPU x264 ultrafast");
                        ui.label("Compatibility capture path; hardware encoding and Windows Graphics Capture are not implemented yet.");
                    });
                }
                Page::Keybinds => {
                    ui.label(egui::RichText::new("SHORTCUTS").small().strong()
                        .color(egui::Color32::from_rgb(91, 190, 255)));
                    ui.heading(egui::RichText::new("Keyboard controls").size(26.0));
                    ui.add_space(12.0);
                    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(16.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| { ui.strong("Start / stop"); ui.label("Starts the selected window, or desktop when none is selected."); });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { ui.heading("F9"); });
                        });
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| { ui.strong("Stop and save"); ui.label("Finalises the current MP4 recording."); });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { ui.heading("F10"); });
                        });
                    });
                }
            }
            ui.add_space(18.0);
        });
        ctx.request_repaint_after(std::time::Duration::from_millis(150));
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0,780.0])
            .with_min_inner_size([940.0,640.0]),
        ..Default::default()
    };
    eframe::run_native("Lite Recorder",options,Box::new(|cc| {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = egui::Color32::from_rgb(15, 21, 33);
        visuals.extreme_bg_color = egui::Color32::from_rgb(11, 15, 25);
        visuals.window_fill = egui::Color32::from_rgb(23, 29, 44);
        visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(36, 47, 67);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(219, 230, 245));
        visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(48, 92, 132);
        visuals.widgets.active.bg_fill = egui::Color32::from_rgb(29, 136, 201);
        visuals.selection.bg_fill = egui::Color32::from_rgb(35, 116, 190);
        cc.egui_ctx.set_visuals(visuals);
        Ok(Box::new(LiteCapture::new()))
    }))
}
