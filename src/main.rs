#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager,
    hotkey::{Code, HotKey},
};
use std::{
    error::Error,
    ffi::c_void,
    path::PathBuf,
    io::Read,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
    os::windows::process::CommandExt,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_capture::{
    capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
    encoder::{
        AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder,
        VideoSettingsBuilder, VideoSettingsSubType,
    },
    frame::Frame,
    graphics_capture_api::InternalCaptureControl,
    monitor::Monitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
    window::Window,
};

#[derive(Clone, Copy, PartialEq)]
enum Page { Home, Sources, Recording, Editor, Files, Settings, Keybinds }

#[derive(Clone)]
struct RunningApp { title: String, process: String, pid: u32, hwnd: usize }


type CaptureError = Box<dyn Error + Send + Sync>;
type CaptureSession = CaptureControl<RecorderCapture, CaptureError>;

struct CaptureFlags {
    output: PathBuf,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    frame_counter: Arc<AtomicU64>,
    frame_interval_ticks: i64,
}

struct RecorderCapture {
    encoder: Option<VideoEncoder>,
    frame_counter: Arc<AtomicU64>,
    frame_interval_ticks: i64,
    last_encoded_timestamp: Option<i64>,
}

impl RecorderCapture {
    fn finish_encoder(&mut self) -> Result<(), CaptureError> {
        if let Some(encoder) = self.encoder.take() {
            encoder.finish()?;
        }
        Ok(())
    }
}

impl GraphicsCaptureApiHandler for RecorderCapture {
    type Flags = CaptureFlags;
    type Error = CaptureError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        // Capture frames stay on the Direct3D path and are handed directly to
        // the Windows Media Foundation encoder rather than copied through
        // CPU raw frames and encoded with x264.
        let video = VideoSettingsBuilder::new(ctx.flags.width, ctx.flags.height)
            .frame_rate(ctx.flags.fps)
            .sub_type(VideoSettingsSubType::H264)
            .bitrate(ctx.flags.bitrate);
        let audio = AudioSettingsBuilder::new().disabled(true);
        let container = ContainerSettingsBuilder::new();
        let encoder = VideoEncoder::new(video, audio, container, &ctx.flags.output)?;
        Ok(Self {
            encoder: Some(encoder),
            frame_counter: ctx.flags.frame_counter.clone(),
            frame_interval_ticks: ctx.flags.frame_interval_ticks,
            last_encoded_timestamp: None,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if let Some(encoder) = self.encoder.as_mut() {
            let timestamp = frame.timestamp()?.Duration;
            if let Some(previous) = self.last_encoded_timestamp {
                // Windows may deliver more updates than the chosen output FPS.
                // Keep a stable maximum cadence while preserving real capture timestamps.
                if timestamp.saturating_sub(previous) < self.frame_interval_ticks {
                    return Ok(());
                }
            }
            encoder.send_frame(frame)?;
            self.last_encoded_timestamp = Some(timestamp);
            self.frame_counter.fetch_add(1, Ordering::Relaxed);
        } else {
            capture_control.stop();
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.finish_encoder()
    }
}

struct LiteCapture {
    page: Page,
    apps: Vec<RunningApp>,
    selected: Option<usize>,
    fps: u32,
    recording_preset: usize,
    output_dir: PathBuf,
    ffmpeg: String,
    status: String,
    recording: Option<CaptureSession>,
    hotkeys: Option<Receiver<GlobalHotKeyEvent>>,
    _hotkey_manager: Option<GlobalHotKeyManager>,
    f9_id: u32,
    f10_id: u32,
    last_file: Option<PathBuf>,
    last_app_refresh: Instant,
    export_fps: u32,
    export_rx: Option<Receiver<Result<PathBuf, String>>>,
    export_running: bool,
    capture_frames: Option<Arc<AtomicU64>>,
    sampled_frame_count: u64,
    actual_capture_fps: u32,
    last_capture_fps: u32,
    capture_started_at: Option<Instant>,
    fps_sample_time: Instant,
    final_height: u32,
    files: Vec<PathBuf>,
    audio_enabled: bool,
    show_cursor: bool,
    video2x_path: Option<PathBuf>,
    ai_install_rx: Option<Receiver<Result<PathBuf, String>>>,
    ai_installing: bool,
    ai_install_status: String,
    ai_model: usize,
    asphalt_caption: String,
    player_rx: Option<Receiver<Vec<u8>>>,
    player_stop: Option<Arc<AtomicU64>>,
    player_texture: Option<egui::TextureHandle>,
    editor_clip_start: f64, editor_clip_end: f64,
    editor_music_start: f64, editor_music_end: f64,
    editor_music_path: Option<PathBuf>, editor_output_name: String,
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
        let video2x_path = Self::discover_video2x(&base);
        let ai_install_status = video2x_path.as_ref()
            .map(|p| format!("AI engine ready: {}", p.display()))
            .unwrap_or_else(|| "Optional AI upscaling engine is not installed.".into());
        let mut app = Self {
            page: Page::Home,
            apps: Vec::new(),
            selected: None,
            fps: 30,
            recording_preset: 0,
            output_dir: base.join("Recordings"),
            ffmpeg: if ffmpeg.exists() { ffmpeg.to_string_lossy().into_owned() } else { "ffmpeg.exe".into() },
            status: "Ready — choose an app or capture the desktop.".into(),
            recording: None,
            hotkeys: Some(rx),
            _hotkey_manager: manager,
            f9_id, f10_id,
            last_file: None,
            last_app_refresh: Instant::now(),
            export_fps: 60,
            export_rx: None,
            export_running: false,
            capture_frames: None,
            sampled_frame_count: 0,
            actual_capture_fps: 0,
            last_capture_fps: 0,
            capture_started_at: None,
            fps_sample_time: Instant::now(),
            final_height: 0,
            files: Vec::new(),
            audio_enabled: false,
            show_cursor: false,
            video2x_path,
            ai_install_rx: None,
            ai_installing: false,
            ai_install_status,
            ai_model: 0,
            asphalt_caption: String::new(),
            player_rx: None,
            player_stop: None,
            player_texture: None,
            editor_clip_start: 0.0, editor_clip_end: 30.0,
            editor_music_start: 0.0, editor_music_end: 30.0,
            editor_music_path: None, editor_output_name: "Edited_video.mp4".into(),
        };
        let _ = std::fs::create_dir_all(&app.output_dir);
        app.refresh_apps();
        app.refresh_files();
        app
    }

    fn video2x_install_root(base: &PathBuf) -> PathBuf {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            PathBuf::from(local).join("Programs").join("LiteRecorder").join("Video2X")
        } else {
            base.join("AI").join("Video2X")
        }
    }

    fn discover_video2x(base: &PathBuf) -> Option<PathBuf> {
        let mut roots = vec![
            Self::video2x_install_root(base),
            base.join("Video2X"),
            base.join("AI").join("Video2X"),
        ];
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let local = PathBuf::from(local);
            roots.push(local.join("Programs").join("video2x"));
        }

        for root in roots {
            let marker = root.join("video2x-path.txt");
            if let Ok(saved_path) = std::fs::read_to_string(&marker) {
                let candidate = PathBuf::from(saved_path.trim());
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
            let direct = root.join("video2x.exe");
            if direct.is_file() {
                return Some(direct);
            }
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let nested = entry.path().join("video2x.exe");
                    if nested.is_file() {
                        return Some(nested);
                    }
                }
            }
        }
        None
    }

    fn install_ai_engine(&mut self) {
        if self.ai_installing || self.video2x_path.as_ref().map(|p| p.is_file()).unwrap_or(false) {
            return;
        }

        let base = std::env::current_exe().ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let install_root = Self::video2x_install_root(&base);
        let (tx, rx) = mpsc::channel();
        self.ai_install_rx = Some(rx);
        self.ai_installing = true;
        self.ai_install_status = "Downloading Video2X 6.4.0 (~197 MB) and extracting the AI models…".into();

        thread::spawn(move || {
            let script = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$install = Join-Path $env:LOCALAPPDATA 'Programs\LiteRecorder\Video2X'
New-Item -ItemType Directory -Force -Path $install | Out-Null
$archive = Join-Path $env:TEMP 'LiteRecorder-Video2X-6.4.0.zip'
$url = 'https://github.com/k4yt3x/video2x/releases/download/6.4.0/video2x-windows-amd64.zip'
Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $archive
Expand-Archive -LiteralPath $archive -DestinationPath $install -Force
Remove-Item -LiteralPath $archive -Force
$exe = Get-ChildItem -LiteralPath $install -Filter 'video2x.exe' -Recurse -File | Select-Object -First 1
if (-not $exe) { throw 'The Video2X archive did not contain video2x.exe.' }
Set-Content -LiteralPath (Join-Path $install 'video2x-path.txt') -Value $exe.FullName
Write-Output $exe.FullName
"#;
            let result = Command::new("powershell.exe")
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script])
                .creation_flags(0x08000000)
                .output();

            let outcome = match result {
                Ok(output) if output.status.success() => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let exe = stdout.lines()
                        .map(str::trim)
                        .rev()
                        .find(|line| line.to_ascii_lowercase().ends_with("video2x.exe"))
                        .map(PathBuf::from)
                        .or_else(|| {
                            let marker = install_root.join("video2x-path.txt");
                            std::fs::read_to_string(marker).ok().map(|p| PathBuf::from(p.trim()))
                        });
                    match exe.filter(|p| p.is_file()) {
                        Some(path) => Ok(path),
                        None => Err("Video2X downloaded, but its executable could not be located.".into()),
                    }
                }
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let detail = stderr.lines().last().unwrap_or("PowerShell could not install Video2X.");
                    Err(detail.to_string())
                }
                Err(e) => Err(format!("Could not start the Video2X installer: {e}")),
            };
            let _ = tx.send(outcome);
        });
    }

    fn check_ai_install(&mut self) {
        let result = self.ai_install_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(result) = result {
            self.ai_install_rx = None;
            self.ai_installing = false;
            match result {
                Ok(path) => {
                    self.video2x_path = Some(path.clone());
                    self.ai_install_status = format!("AI engine ready: {}", path.display());
                }
                Err(error) => {
                    self.ai_install_status = format!("AI engine setup failed: {error}");
                }
            }
        }
    }

    fn start_ai_upscale(&mut self) {
        if self.recording.is_some() || self.export_running {
            self.ai_install_status = "Stop recording and finish other exports before AI processing.".into();
            return;
        }
        let Some(input) = self.last_file.clone().filter(|p| p.is_file()) else {
            self.ai_install_status = "Record a video first.".into();
            return;
        };
        let base = std::env::current_exe().ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let engine = self.video2x_path.clone()
            .filter(|p| p.is_file())
            .or_else(|| Self::discover_video2x(&base));
        let Some(engine) = engine else {
            self.ai_install_status = "Install the AI engine first.".into();
            return;
        };
        self.video2x_path = Some(engine.clone());

        // Interpolate at the original resolution first. Running optical-flow
        // analysis after a 4x upscale needlessly multiplies the workload and
        // can amplify invented texture around moving HUD elements.
        let capture_fps = self.last_capture_fps.max(1);
        let target_fps = self.export_fps.max(1);
        let run_rife = target_fps > capture_fps;
        let rife_multiplier = if target_fps as f64 / capture_fps as f64 <= 2.0 { 2u32 } else { 4u32 };
        let rife_output_fps = capture_fps.saturating_mul(rife_multiplier);
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        let stem = input.file_stem().and_then(|v| v.to_str()).unwrap_or("recording");
        let interpolated = input.with_file_name(format!("{stem}_RIFE_{stamp}.mp4"));
        let upscaled = input.with_file_name(format!("{stem}_AI_upscaled_{stamp}.mp4"));
        let output = if self.final_height > 0 {
            input.with_file_name(format!("{stem}_AI_{}p_{}fps_{stamp}.mp4", self.final_height, target_fps))
        } else {
            input.with_file_name(format!("{stem}_AI_{}fps_{stamp}.mp4", target_fps))
        };
        let final_height = self.final_height;
        let ffmpeg = self.ffmpeg.clone();
        let (tx, rx) = mpsc::channel();
        self.export_rx = Some(rx);
        self.export_running = true;
        self.ai_install_status = if run_rife {
            format!("Stage 1/3: RIFE {rife_multiplier}× at source resolution → Real-ESRGAN 4× → {target_fps} FPS…")
        } else {
            "Stage 1/2: Real-ESRGAN 4× → playback-ready MP4…".into()
        };

        thread::spawn(move || {
            let engine_dir = engine.parent().unwrap_or_else(|| std::path::Path::new("."));
            let mut stage_input = input.clone();

            // RIFE runs before spatial upscaling so it processes the original
            // motion and does not spend GPU time analysing enlarged pixels.
            if run_rife {
                let rife = Command::new(&engine)
                    .args(["--no-progress", "-i"])
                    .arg(&input)
                    .arg("-o")
                    .arg(&interpolated)
                    .args([
                        "-p", "rife",
                        "--rife-model", "rife-v4.26",
                        "-m",
                    ])
                    .arg(rife_multiplier.to_string())
                    .args([
                        "--thread-count", "2",
                        "-c", "libx264",
                        "-e", "preset=ultrafast",
                        "-e", "crf=18",
                    ])
                    .current_dir(engine_dir)
                    .output();

                match rife {
                    Ok(result) if result.status.success() && interpolated.is_file() => {
                        stage_input = interpolated.clone();
                    }
                    Ok(result) => {
                        let detail = String::from_utf8_lossy(&result.stderr);
                        let stdout = String::from_utf8_lossy(&result.stdout);
                        let line = detail.lines().last().or_else(|| stdout.lines().last())
                            .unwrap_or("RIFE failed. The original recording has been kept.");
                        let _ = std::fs::remove_file(&interpolated);
                        let _ = tx.send(Err(format!("Frame interpolation failed: {line}")));
                        return;
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("Could not start RIFE: {e}")));
                        return;
                    }
                }
            }

            // Spatial enhancement is a separate pass, after temporal work.
            let upscale = Command::new(&engine)
                .args(["--no-progress", "-i"])
                .arg(&stage_input)
                .arg("-o")
                .arg(&upscaled)
                .args([
                    "-p", "realesrgan",
                    "-s", "4",
                    "--realesrgan-model", "realesrgan-plus",
                    "--thread-count", "2",
                    "-c", "libx264",
                    "-e", "preset=ultrafast",
                    "-e", "crf=18",
                ])
                .current_dir(engine_dir)
                .output();

            match upscale {
                Ok(result) if result.status.success() && upscaled.is_file() => {}
                Ok(result) => {
                    let detail = String::from_utf8_lossy(&result.stderr);
                    let stdout = String::from_utf8_lossy(&result.stdout);
                    let line = detail.lines().last().or_else(|| stdout.lines().last())
                        .unwrap_or("Real-ESRGAN failed. The original recording has been kept.");
                    let _ = std::fs::remove_file(&upscaled);
                    let _ = std::fs::remove_file(&interpolated);
                    let _ = tx.send(Err(format!("AI upscaling failed: {line}")));
                    return;
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&interpolated);
                    let _ = tx.send(Err(format!("Could not start Real-ESRGAN: {e}")));
                    return;
                }
            }

            // Never use a plain fps conversion to invent missing frames.
            // If RIFE's 2x/4x output is still below the requested cadence,
            // use motion-compensated interpolation; otherwise only downsample.
            let effective_fps = if run_rife { rife_output_fps } else { capture_fps };
            let cadence_filter = if target_fps > effective_fps {
                format!("minterpolate=fps={target_fps}:mi_mode=mci:mc_mode=aobmc:me_mode=bidir:vsbmc=1")
            } else {
                format!("fps={target_fps}")
            };
            let mut filters = vec![cadence_filter];
            if final_height > 0 {
                filters.push(format!("scale=-2:{final_height}:flags=lanczos"));
            }
            let filter = filters.join(",");
            let encode = Command::new(&ffmpeg)
                .creation_flags(0x08000000)
                .args(["-hide_banner", "-y", "-i"])
                .arg(&upscaled)
                .args([
                    "-map", "0:v:0",
                    "-map", "0:a?",
                    "-vf", &filter,
                    "-fps_mode", "cfr",
                    "-c:v", "libx264",
                    "-preset", "ultrafast",
                    "-crf", "18",
                    "-threads", "2",
                    "-c:a", "copy",
                    "-movflags", "+faststart",
                ])
                .arg(&output)
                .output();

            let outcome = match encode {
                Ok(result) if result.status.success() && output.is_file() => Ok(output.clone()),
                Ok(result) => {
                    let _ = std::fs::remove_file(&output);
                    let detail = String::from_utf8_lossy(&result.stderr);
                    let line = detail.lines().last().unwrap_or("Final video assembly failed.");
                    Err(format!("AI processing finished, but MP4 assembly failed: {line}"))
                }
                Err(e) => Err(format!("AI processing finished, but FFmpeg could not assemble the MP4: {e}")),
            };

            let _ = std::fs::remove_file(&upscaled);
            let _ = std::fs::remove_file(&interpolated);
            let _ = tx.send(outcome);
        });
    }

    fn refresh_apps(&mut self) {
        let previous_hwnd = self.selected.and_then(|i| self.apps.get(i).map(|a| a.hwnd));
        let mut found = Vec::new();

        match Window::enumerate() {
            Ok(windows) => {
                for window in windows {
                    if !window.is_valid() { continue; }
                    let title = window.title().unwrap_or_default().trim().to_string();
                    if title.is_empty() { continue; }
                    let pid = window.process_id().unwrap_or(0);
                    if pid == 0 || pid == std::process::id() { continue; }
                    let process = window.process_name().unwrap_or_else(|_| format!("PID {pid}"));
                    let hwnd = window.as_raw_hwnd() as usize;
                    found.push(RunningApp { title, process, pid, hwnd });
                }
            }
            Err(e) => {
                self.status = format!("Windows could not enumerate capturable windows: {e}");
            }
        }

        found.sort_by(|a,b| a.process.to_lowercase().cmp(&b.process.to_lowercase()));
        found.dedup_by(|a,b| a.hwnd == b.hwnd);
        self.apps = found;
        self.selected = previous_hwnd.and_then(|hwnd| self.apps.iter().position(|a| a.hwnd == hwnd));
        self.last_app_refresh = Instant::now();
        if self.recording.is_none() {
            self.status = if self.apps.is_empty() {
                "No capturable app windows found. Desktop capture remains available.".into()
            } else {
                format!("Detected {} capturable app window(s).", self.apps.len())
            };
        }
    }

    fn stop_preview(&mut self) {
        if let Some(stop) = self.player_stop.take() {
            stop.store(1, Ordering::Relaxed);
        }
        self.player_rx = None;
        self.player_texture = None;
    }

    fn play_preview(&mut self, path: PathBuf) {
        self.stop_preview();
        let ffmpeg = self.ffmpeg.clone();
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(2);
        let stop = Arc::new(AtomicU64::new(0));
        let thread_stop = stop.clone();
        let preview_name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        thread::spawn(move || {
            const W: usize = 480;
            const H: usize = 270;
            const FRAME_BYTES: usize = W * H * 3;
            let mut child = match Command::new(ffmpeg)
                .creation_flags(0x08000000)
                .args(["-hide_banner", "-loglevel", "error", "-hwaccel", "auto", "-re", "-i"])
                .arg(&path)
                .args(["-an", "-vf", "fps=24,scale=480:270:force_original_aspect_ratio=decrease,pad=480:270:(ow-iw)/2:(oh-ih)/2", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(_) => return,
            };
            if let Some(mut stdout) = child.stdout.take() {
                let mut frame = vec![0u8; FRAME_BYTES];
                while thread_stop.load(Ordering::Relaxed) == 0 {
                    match stdout.read_exact(&mut frame) {
                        Ok(()) => {
                            if tx.try_send(frame.clone()).is_err() {
                                // Drop an old preview frame rather than queueing
                                // seconds of latency behind the UI.
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        });
        self.player_stop = Some(stop);
        self.player_rx = Some(rx);
        self.player_texture = None;
        self.status = format!("Playing preview: {}", preview_name);
    }

    fn update_preview(&mut self, ctx: &egui::Context) {
        let mut newest = None;
        if let Some(rx) = &self.player_rx {
            while let Ok(frame) = rx.try_recv() {
                newest = Some(frame);
            }
        }
        if let Some(frame) = newest {
            let image = egui::ColorImage::from_rgb([480, 270], &frame);
            if let Some(texture) = self.player_texture.as_mut() {
                texture.set(image, egui::TextureOptions::LINEAR);
            } else {
                self.player_texture = Some(ctx.load_texture("video-preview", image, egui::TextureOptions::LINEAR));
            }
        }
        if self.player_rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn start_editor_export(&mut self) {
        let Some(input) = self.last_file.clone().filter(|p| p.is_file()) else { self.status = "Import or select a video first.".into(); return; };
        if self.export_running || self.recording.is_some() { self.status = "Stop recording and finish the current export first.".into(); return; }
        let start = self.editor_clip_start.max(0.0);
        let end = self.editor_clip_end;
        if !start.is_finite() || !end.is_finite() || end <= start { self.status = "Clip end must be greater than clip start.".into(); return; }
        let duration = end - start;
        let music = self.editor_music_path.clone().filter(|p| p.is_file());
        let music_start = self.editor_music_start.max(0.0);
        let music_end = self.editor_music_end;
        if music.is_some() && (!music_end.is_finite() || music_end <= music_start) { self.status = "Music end must be greater than music start.".into(); return; }
        let mut name = self.editor_output_name.trim().to_string();
        if name.is_empty() { name = "Edited_video.mp4".into(); }
        if !name.to_ascii_lowercase().ends_with(".mp4") { name.push_str(".mp4"); }
        let output = input.parent().unwrap_or_else(|| std::path::Path::new(".")).join(name);
        if output == input { self.status = "Choose another output filename to protect the original.".into(); return; }
        let ffmpeg = self.ffmpeg.clone();
        let (tx, rx) = mpsc::channel();
        self.export_rx = Some(rx); self.export_running = true;
        self.status = "Exporting your edit to a playback-friendly MP4…".into();
        thread::spawn(move || {
            let mut cmd = Command::new(&ffmpeg);
            cmd.creation_flags(0x08000000).args(["-hide_banner","-y","-ss"]).arg(format!("{start:.3}")).arg("-i").arg(&input);
            if let Some(music_path) = music.as_ref() {
                let music_duration = (music_end - music_start).min(duration);
                cmd.arg("-ss").arg(format!("{music_start:.3}")).arg("-t").arg(format!("{music_duration:.3}")).arg("-i").arg(music_path)
                    .args(["-map","0:v:0","-map","1:a:0"]);
            } else { cmd.args(["-map","0:v:0","-map","0:a?"]); }
            cmd.arg("-t").arg(format!("{duration:.3}"));
            let result = cmd.args(["-c:v","libx264","-preset","ultrafast","-crf","20","-pix_fmt","yuv420p","-c:a","aac","-b:a","160k","-movflags","+faststart"]).arg(&output).output();
            let outcome = match result {
                Ok(r) if r.status.success() && output.is_file() => Ok(output.clone()),
                Ok(r) => { let d=String::from_utf8_lossy(&r.stderr); Err(format!("Editor export failed: {}",d.lines().rev().find(|x|!x.trim().is_empty()).unwrap_or("FFmpeg failed."))) },
                Err(e) => Err(format!("Could not start FFmpeg: {e}")),
            };
            let _=tx.send(outcome);
        });
    }

    fn refresh_files(&mut self) {
        self.files = std::fs::read_dir(&self.output_dir).ok().into_iter().flatten()
            .filter_map(Result::ok).map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str())
                .map(|s| ["mp4", "mkv", "mov", "webm", "avi"].iter().any(|ext| s.eq_ignore_ascii_case(ext)))
                .unwrap_or(false))
            .collect();
        self.files.sort_by(|a,b| b.file_name().cmp(&a.file_name()));
    }

    fn output_file(&self) -> PathBuf {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        self.output_dir.join(format!("LiteRecorder_{stamp}.mp4"))
    }

    fn finish_capture_rate(&mut self) {
        let count = self.capture_frames.as_ref()
            .map(|counter| counter.load(Ordering::Relaxed))
            .unwrap_or(0);
        if let Some(started) = self.capture_started_at.take() {
            let elapsed = started.elapsed().as_secs_f64();
            if elapsed > 0.0 && count > 0 {
                self.last_capture_fps = (count as f64 / elapsed).round().max(1.0) as u32;
            } else {
                self.last_capture_fps = self.actual_capture_fps.max(1);
            }
        }
    }

    fn begin_capture<T>(
        &mut self,
        item: T,
        width: u32,
        height: u32,
        target: String,
    )
    where
        T: TryInto<GraphicsCaptureItemType> + Send + 'static,
    {
        let output = self.output_file();
        let _ = std::fs::create_dir_all(&self.output_dir);
        let width = width.max(2) & !1;
        let height = height.max(2) & !1;
        // Presets tune capture cadence and bitrate. FPS/resolution dominate
        // encoder work; bitrate mainly affects quality and file size.
        let bitrate = match self.recording_preset {
            0 => if width >= 3840 { 10_000_000 } else if width >= 2560 { 6_000_000 } else { 4_000_000 },
            1 => if width >= 3840 { 18_000_000 } else if width >= 2560 { 10_000_000 } else { 6_000_000 },
            _ => if width >= 3840 { 28_000_000 } else if width >= 2560 { 16_000_000 } else { 10_000_000 },
        };

        let target_fps = self.fps.max(1);
        // Request updates only as often as the selected recording cadence. The
        // previous 2x request needlessly woke the capture callback between frames.
        let update_interval = Duration::from_nanos(1_000_000_000u64 / target_fps as u64);
        let frame_interval_ticks = 10_000_000i64 / target_fps as i64;

        let frame_counter = Arc::new(AtomicU64::new(0));
        let flags = CaptureFlags {
            output: output.clone(),
            width,
            height,
            fps: target_fps,
            bitrate,
            frame_counter: frame_counter.clone(),
            frame_interval_ticks,
        };
        let cursor = if self.show_cursor {
            CursorCaptureSettings::WithCursor
        } else {
            CursorCaptureSettings::WithoutCursor
        };

        let settings = Settings::new(
            item,
            cursor,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(update_interval),
            DirtyRegionSettings::Default,
            ColorFormat::Rgba8,
            flags,
        );

        match RecorderCapture::start_free_threaded(settings) {
            Ok(control) => {
                self.last_file = Some(output.clone());
                self.capture_frames = Some(frame_counter);
                self.sampled_frame_count = 0;
                self.actual_capture_fps = 0;
                self.last_capture_fps = 0;
                self.capture_started_at = Some(Instant::now());
                self.fps_sample_time = Instant::now();
                self.recording = Some(control);
                self.status = format!(
                    "Recording {target} at up to {} FPS — {}",
                    self.fps,
                    output.file_name().unwrap_or_default().to_string_lossy()
                );
                self.page = Page::Recording;
            }
            Err(e) => {
                self.status = format!("Windows Graphics Capture could not start: {e}");
            }
        }
    }

    fn start(&mut self, desktop: bool) {
        if self.recording.is_some() { return; }

        if desktop {
            match Monitor::primary() {
                Ok(monitor) => {
                    let width = monitor.width().unwrap_or(0).max(2) as u32;
                    let height = monitor.height().unwrap_or(0).max(2) as u32;
                    self.begin_capture(monitor, width, height, "primary desktop".into());
                }
                Err(e) => self.status = format!("Could not open the primary display: {e}"),
            }
            return;
        }

        self.refresh_apps();
        let Some(index) = self.selected else {
            self.status = "Select an app window first, or choose Record entire desktop.".into();
            self.page = Page::Sources;
            return;
        };
        let Some(app) = self.apps.get(index).cloned() else {
            self.status = "That app window is no longer available. Scan again.".into();
            self.page = Page::Sources;
            return;
        };

        let window = Window::from_raw_hwnd(app.hwnd as *mut c_void);
        if !window.is_valid() {
            self.status = "That window cannot be captured. Restore it and scan again.".into();
            self.page = Page::Sources;
            return;
        }

        let width = window.width().unwrap_or(0).max(2) as u32;
        let height = window.height().unwrap_or(0).max(2) as u32;
        self.begin_capture(window, width, height, format!("{} ({})", app.title, app.process));
    }

    fn stop(&mut self) {
        if let Some(control) = self.recording.take() {
            // CaptureControl::stop consumes the control and joins/stops capture.
            // The capture handler's on_closed callback finalizes the encoder.
            let stop_result = control.stop();
            self.finish_capture_rate();
            self.capture_frames = None;
            self.refresh_files();
            match stop_result {
                Ok(()) => {
                    self.status = self.last_file.as_ref()
                        .map(|p| format!("Original recording saved: {}", p.file_name().unwrap_or_default().to_string_lossy()))
                        .unwrap_or_else(|| "Recording stopped. Check the library for the saved file.".into());
                }
                Err(e) => self.status = format!("Capture stop reported an error; check the original file: {e}"),
            }
        }
    }

    fn export_asphalt_preset(&mut self) {
        let Some(input) = self.last_file.clone().filter(|p| p.is_file()) else {
            self.status = "Record a video first, then apply the Asphalt Preset.".into();
            return;
        };
        if self.export_running || self.recording.is_some() {
            self.status = "Stop recording and finish the current export first.".into();
            return;
        }
        let caption = self.asphalt_caption.trim().to_string();
        let safe_caption = caption
            .replace('\\', "\\\\")
            .replace(':', "\\:")
            .replace('\'', "\\'")
            .replace('%', "\\%")
            .replace(',', "\\,")
            .replace('[', "\\[")
            .replace(']', "\\]");
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        let stem = input.file_stem().and_then(|v| v.to_str()).unwrap_or("recording");
        let output = input.with_file_name(format!("{stem}_Asphalt-Short_{stamp}.mp4"));
        let ffmpeg = self.ffmpeg.clone();
        let (tx, rx) = mpsc::channel();
        self.export_rx = Some(rx);
        self.export_running = true;
        self.status = "Rendering Asphalt Preset • vertical Shorts layout • 1080×1920…".into();

        thread::spawn(move || {
            let caption_filter = if safe_caption.is_empty() {
                String::new()
            } else {
                format!(",drawtext=fontfile='C\\:/Windows/Fonts/arialbd.ttf':text='{safe_caption}':fontcolor=white:fontsize=82:borderw=8:bordercolor=black:x=(w-text_w)/2:y=(430-text_h)/2")
            };
            let filter = format!(
                "[0:v]split=2[game_src][lower_src];[game_src]scale=1080:1000:force_original_aspect_ratio=increase,crop=1080:1000,setsar=1[game];[lower_src]scale=1080:490:force_original_aspect_ratio=increase,crop=1080:490,boxblur=28:8,eq=brightness=-0.12[lower];color=c=black:s=1080x1920:r=30[canvas];[canvas][lower]overlay=0:1430[bg];[bg][game]overlay=0:430[layout];[layout]drawbox=x=0:y=1426:w=1080:h=4:color=white@0.65:t=fill{caption_filter}[v]"
            );
            let result = Command::new(&ffmpeg)
                .creation_flags(0x08000000)
                .args(["-hide_banner", "-y", "-i"])
                .arg(&input)
                .args([
                    "-filter_complex", &filter,
                    "-map", "[v]",
                    "-map", "0:a?",
                    "-r", "30",
                    "-c:v", "libx264",
                    "-preset", "veryfast",
                    "-crf", "19",
                    "-pix_fmt", "yuv420p",
                    "-c:a", "aac",
                    "-b:a", "160k",
                    "-movflags", "+faststart",
                ])
                .arg(&output)
                .output();

            let outcome = match result {
                Ok(r) if r.status.success() && output.is_file() => Ok(output.clone()),
                Ok(r) => {
                    let detail = String::from_utf8_lossy(&r.stderr);
                    let line = detail.lines().last().unwrap_or("FFmpeg could not render the Asphalt layout.");
                    Err(format!("Asphalt Preset export failed: {line}"))
                }
                Err(e) => Err(format!("Could not start FFmpeg for Asphalt Preset: {e}")),
            };
            let _ = tx.send(outcome);
        });
    }

    fn resize_last(&mut self, width: u32, height: u32) {
        let Some(input) = self.last_file.clone() else {
            self.status = "Record a video first.".into();
            return;
        };
        if !input.exists() {
            self.status = "Recording file not found.".into();
            return;
        }
        if self.export_running {
            self.status = "An export is already running.".into();
            return;
        }

        let stem = input.file_stem().and_then(|s| s.to_str()).unwrap_or("recording");
        let output = input.with_file_name(format!("{stem}_{width}x{height}_{}fps.mp4", self.export_fps));
        let ffmpeg = self.ffmpeg.clone();
        let source_fps = self.last_capture_fps.max(1);
        let output_fps = self.export_fps;
        let (tx, rx) = mpsc::channel();
        self.export_rx = Some(rx);
        self.export_running = true;
        self.status = format!("Exporting {}x{} at {} FPS in the background…", width, height, output_fps);

        thread::spawn(move || {
            let scale = format!("scale={width}:{height}:flags=lanczos");
            // Interpolate at source resolution first, then scale. This avoids
            // doing optical-flow estimation on 4K/8K pixels for every generated frame.
            let filter = if output_fps > source_fps {
                format!("minterpolate=fps={output_fps}:mi_mode=mci:mc_mode=aobmc:me_mode=bidir:vsbmc=1,{scale}")
            } else if output_fps < source_fps {
                format!("fps={output_fps},{scale}")
            } else {
                scale
            };

            // Prefer Intel Quick Sync for export encoding when this FFmpeg build
            // exposes it. Fall back to x264 if the hardware path rejects the job.
            let encoder_list = Command::new(&ffmpeg)
                .creation_flags(0x08000000)
                .args(["-hide_banner", "-encoders"])
                .output()
                .ok()
                .map(|o| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
                .unwrap_or_default();

            let qsv_codec = if width >= 3840 && encoder_list.contains("hevc_qsv") {
                Some("hevc_qsv")
            } else if encoder_list.contains("h264_qsv") {
                Some("h264_qsv")
            } else {
                None
            };
            let software_codec = if width >= 3840 { "libx265" } else { "libx264" };

            let run_export = |codec: &str, qsv: bool, destination: &PathBuf| {
                let mut command = Command::new(&ffmpeg);
                command.creation_flags(0x08000000);
                command.args(["-hide_banner", "-y", "-i"])
                    .arg(&input)
                    .args(["-vf", &filter, "-fps_mode", "cfr", "-c:v", codec]);

                if qsv {
                    command.args(["-preset", "veryfast", "-global_quality", "25"]);
                } else if width >= 3840 {
                    command.args(["-preset", "ultrafast", "-crf", "28", "-threads", "2"]);
                } else {
                    command.args(["-preset", "ultrafast", "-crf", "21"]);
                }
                if width >= 7680 || output_fps >= 240 {
                    command.args(["-filter_threads", "2"]);
                }

                command.args(["-pix_fmt", "yuv420p", "-movflags", "+faststart"])
                    .arg(destination)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                command.status()
            };

            let result = if let Some(codec) = qsv_codec {
                let temporary = output.with_extension("qsv_tmp.mp4");
                match run_export(codec, true, &temporary) {
                    Ok(status) if status.success() => {
                        let _ = std::fs::rename(&temporary, &output);
                        if output.exists() { Ok(output.clone()) } else { Err("Quick Sync export completed but the output could not be moved.".into()) }
                    }
                    _ => {
                        let _ = std::fs::remove_file(&temporary);
                        match run_export(software_codec, false, &output) {
                            Ok(status) if status.success() => Ok(output.clone()),
                            Ok(status) => Err(format!("Hardware export and software fallback both failed ({status}).")),
                            Err(e) => Err(format!("Could not launch FFmpeg: {e}")),
                        }
                    }
                }
            } else {
                match run_export(software_codec, false, &output) {
                    Ok(status) if status.success() => Ok(output.clone()),
                    Ok(status) => Err(format!("FFmpeg export failed ({status}).")),
                    Err(e) => Err(format!("Could not launch FFmpeg: {e}")),
                }
            };
            let _ = tx.send(result);
        });
    }

    fn check_export(&mut self) {
        let result = self.export_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(result) = result {
            let was_ai_export = self.ai_install_status.starts_with("AI upscaling with ");
            self.export_rx = None;
            self.export_running = false;
            match result {
                Ok(path) => {
                    self.last_file = Some(path.clone());
                    let filename = path.file_name().unwrap_or_default().to_string_lossy();
                    self.status = format!("Finished and saved: {filename}");
                    if was_ai_export {
                        self.ai_install_status = format!("AI upscale complete: {filename}");
                    }
                }
                Err(error) => {
                    if was_ai_export {
                        self.ai_install_status = format!("AI upscale failed: {error}");
                    }
                    self.status = error;
                }
            }
            self.refresh_files();
        }
    }

    fn nav_button(ui: &mut egui::Ui, selected: bool, icon: &str, label: &str) -> bool {
        let response = ui.allocate_response(
            egui::vec2(ui.available_width(), 42.0),
            egui::Sense::click()
        );
        let hover = ui.ctx().animate_bool(
            egui::Id::new(("nav-hover", label)),
            response.hovered(),
        );
        let selected_mix = if selected { 1.0 } else { 0.0 };
        let hover_mix = (hover * 0.42).max(selected_mix);
        let base = egui::Color32::from_rgb(14, 21, 34);
        let accent = egui::Color32::from_rgb(31, 83, 119);
        let hovered = egui::Color32::from_rgb(35, 53, 76);
        let mix = |a: egui::Color32, b: egui::Color32, t: f32| {
            let t = t.clamp(0.0, 1.0);
            egui::Color32::from_rgb(
                (a.r() as f32 + (b.r() as f32 - a.r() as f32) * t) as u8,
                (a.g() as f32 + (b.g() as f32 - a.g() as f32) * t) as u8,
                (a.b() as f32 + (b.b() as f32 - a.b() as f32) * t) as u8,
            )
        };
        let fill = mix(base, accent, selected_mix);
        let fill = mix(fill, hovered, if selected { 0.0 } else { hover_mix });
        let painter = ui.painter();
        painter.rect_filled(response.rect, egui::Rounding::same(9.0), fill);
        if selected {
            painter.rect_filled(
                egui::Rect::from_min_size(response.rect.min, egui::vec2(3.0, response.rect.height())),
                egui::Rounding::same(2.0),
                egui::Color32::from_rgb(75, 185, 255)
            );
            painter.rect_stroke(
                response.rect,
                egui::Rounding::same(9.0),
                egui::Stroke::new(1.0, egui::Color32::from_rgb(54, 143, 202))
            );
        }
        let text_color = if selected || response.hovered() {
            egui::Color32::from_rgb(245, 249, 255)
        } else {
            egui::Color32::from_rgb(164, 179, 202)
        };
        painter.text(
            response.rect.left_center() + egui::vec2(14.0, 0.0),
            egui::Align2::LEFT_CENTER,
            format!("{icon}    {label}"),
            egui::FontId::proportional(14.0),
            text_color
        );
        response.clicked()
    }
}

impl eframe::App for LiteCapture {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if let Some(path)=dropped.iter().find_map(|f|f.path.clone()) {
            if path.is_file() && path.extension().and_then(|e|e.to_str()).map(|e|["mp4","mkv","mov","webm","avi"].iter().any(|x|e.eq_ignore_ascii_case(x))).unwrap_or(false) {
                self.last_file=Some(path.clone()); self.page=Page::Editor;
                self.status=format!("Imported by drag and drop: {}",path.file_name().unwrap_or_default().to_string_lossy());
            }
        }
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
        let capture_finished = self.recording.as_ref().map(|capture| capture.is_finished()).unwrap_or(false);
        if capture_finished {
            if let Some(capture) = self.recording.take() {
                self.finish_capture_rate();
                self.capture_frames = None;
                self.status = match capture.wait() {
                    Ok(()) => "Capture finished and the MP4 was saved.".into(),
                    Err(e) => format!("Capture ended with an error: {e}"),
                };
                self.refresh_files();
            }
        }
        self.check_export();
        self.check_ai_install();
        self.update_preview(ctx);

        if self.recording.is_some() {
            if let Some(counter) = &self.capture_frames {
                let elapsed = self.fps_sample_time.elapsed();
                if elapsed >= Duration::from_secs(1) {
                    let count = counter.load(Ordering::Relaxed);
                    let delta = count.saturating_sub(self.sampled_frame_count);
                    self.actual_capture_fps = (delta as f64 / elapsed.as_secs_f64()).round() as u32;
                    self.sampled_frame_count = count;
                    self.fps_sample_time = Instant::now();
                }
            }
        }

        egui::TopBottomPanel::top("topbar")
            .frame(egui::Frame::none().fill(egui::Color32::from_rgb(10, 15, 26))
                .inner_margin(egui::Margin::symmetric(22.0, 13.0)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("◈").size(25.0).strong()
                        .color(egui::Color32::from_rgb(69, 178, 255)));
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new("LITE RECORDER").size(15.0).strong()
                            .color(egui::Color32::from_rgb(239, 245, 255)));
                        ui.label(egui::RichText::new("CAPTURE STUDIO").size(9.0).strong()
                            .color(egui::Color32::from_rgb(105, 130, 161)));
                    });
                    ui.add_space(18.0);
                    ui.separator();
                    ui.add_space(10.0);
                    if self.recording.is_some() {
                        let pulse = ((ctx.input(|i| i.time) * 3.6).sin() * 0.5 + 0.5) as f32;
                        let alpha = (150.0 + pulse * 105.0) as u8;
                        ui.label(egui::RichText::new("●  RECORDING").strong()
                            .color(egui::Color32::from_rgba_unmultiplied(255, 103, 123, alpha)));
                    } else {
                        ui.label(egui::RichText::new("●  SYSTEM READY").strong()
                            .color(egui::Color32::from_rgb(88, 211, 164)));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new("F9  START / STOP     F10  STOP")
                            .small().color(egui::Color32::from_rgb(117, 139, 166)));
                        ui.add_space(12.0);
                        ui.label(egui::RichText::new("WINDOWS").small().strong()
                            .color(egui::Color32::from_rgb(92, 160, 211)));
                    });
                });
            });

        egui::SidePanel::left("sidebar").exact_width(218.0)
            .frame(egui::Frame::none().fill(egui::Color32::from_rgb(14, 21, 34))
                .inner_margin(egui::Margin { left: 14.0, right: 14.0, top: 22.0, bottom: 14.0 }))
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("MAIN MENU").size(10.0).strong()
                    .color(egui::Color32::from_rgb(102, 127, 157)));
                ui.add_space(10.0);
                for (page, icon, name) in [
                    (Page::Home,"⌂","Overview"),(Page::Sources,"▣","Capture sources"),
                    (Page::Recording,"◉","Studio"),(Page::Editor,"✦","Video editor"),(Page::Files,"▤","Recordings"),
                ] {
                    if Self::nav_button(ui, self.page == page, icon, name) { self.page = page; }
                    ui.add_space(4.0);
                }
                ui.add_space(22.0);
                ui.label(egui::RichText::new("CONFIGURATION").size(10.0).strong()
                    .color(egui::Color32::from_rgb(102, 127, 157)));
                ui.add_space(10.0);
                if Self::nav_button(ui,self.page==Page::Settings,"⚙","Settings") { self.page=Page::Settings; }
                ui.add_space(4.0);
                if Self::nav_button(ui,self.page==Page::Keybinds,"⌨","Keyboard shortcuts") { self.page=Page::Keybinds; }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    egui::Frame::group(ui.style())
                        .fill(egui::Color32::from_rgb(19, 31, 48))
                        .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(35, 54, 77)))
                        .rounding(egui::Rounding::same(10.0))
                        .inner_margin(egui::Margin::same(12.0))
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("LIGHTWEIGHT BY DESIGN").size(9.0).strong()
                                .color(egui::Color32::from_rgb(83, 177, 237)));
                            ui.add_space(4.0);
                            ui.label(egui::RichText::new("Fast capture. Simple workflow.")
                                .small().color(egui::Color32::from_rgb(155, 174, 199)));
                        });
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
                                ui.label("Capture the full primary display using Windows Graphics Capture.");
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
                                ui.label(format!("Measured capture: {} FPS  •  Target: {} FPS",
                                    self.actual_capture_fps, self.fps));
                                ui.label("Measured FPS counts frames delivered to the encoder, not the game's internal FPS.");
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
                    ui.heading("Offline video enhancement");
                    ui.label("These are manual actions only. Stopping a recording never starts an export, and the original file is kept unchanged.");
                    ui.horizontal(|ui| {
                        ui.label("Export frame rate");
                        egui::ComboBox::from_id_source("export_fps")
                            .selected_text(format!("{} FPS", self.export_fps))
                            .show_ui(ui, |ui| {
                                for value in [60u32, 120, 144, 165, 240] {
                                    ui.selectable_value(&mut self.export_fps, value, format!("{value} FPS"));
                                }
                            });
                    });
                    ui.label("Rates above the recording FPS use motion-compensated interpolation: extra frames are generated estimates, not frames originally captured from the game.");
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui.add_enabled(!self.export_running && self.recording.is_none(), egui::Button::new("1080p")).clicked() { self.resize_last(1920,1080); }
                        if ui.add_enabled(!self.export_running && self.recording.is_none(), egui::Button::new("1440p")).clicked() { self.resize_last(2560,1440); }
                        if ui.add_enabled(!self.export_running && self.recording.is_none(), egui::Button::new("4K")).clicked() { self.resize_last(3840,2160); }
                        if ui.add_enabled(!self.export_running && self.recording.is_none(), egui::Button::new("8K • 7680×4320")).clicked() { self.resize_last(7680,4320); }
                    });
                    if self.export_running {
                        ui.colored_label(egui::Color32::from_rgb(255, 194, 92), "Export / playback optimisation is running in the background…");
                    }
                    ui.small("Lanczos resizing increases pixel dimensions but cannot restore detail absent from the source. 8K at 240 FPS is extremely demanding and may take a very long time on an integrated-GPU laptop.");
                    ui.add_space(18.0);
                    ui.heading("AI video upscaling");
                    ui.label("Optional Video2X engine • neural Real-ESRGAN models • Vulkan GPU processing");
                    if self.video2x_path.as_ref().map(|p| p.is_file()).unwrap_or(false) {
                        ui.horizontal(|ui| {
                            ui.label("AI enhancement pipeline");
                            ui.strong("Real-ESRGAN Plus 4×  →  RIFE v4.26");
                        });
                        let has_recording = self.last_file.as_ref().map(|p| p.is_file()).unwrap_or(false);
                        if ui.add_enabled(
                            has_recording && !self.export_running && self.recording.is_none(),
                            egui::Button::new("✦  AI upscale last recording")
                        ).clicked() {
                            self.start_ai_upscale();
                        }
                        ui.small("One click runs both stages sequentially: Real-ESRGAN Plus 4× improves spatial detail, then RIFE v4.26 generates intermediate frames when export FPS is higher than capture FPS. Very demanding on Intel UHD; keep the original recording as the source.");
                    } else if self.ai_installing {
                        ui.colored_label(egui::Color32::from_rgb(255, 194, 92), &self.ai_install_status);
                    } else {
                        ui.label("The AI engine is an optional one-time download; it is not bundled in the recorder.");
                        if ui.add_enabled(!self.export_running, egui::Button::new("Download AI upscaler • Video2X 6.4.0 (~197 MB)")).clicked() {
                            self.install_ai_engine();
                        }
                    }
                    ui.small(&self.ai_install_status);
                }
                Page::Editor => {
                    ui.label(egui::RichText::new("VIDEO EDITOR • TIMELINE WORKSPACE").small().strong().color(egui::Color32::from_rgb(91,190,255)));
                    ui.heading(egui::RichText::new("Edit your video").size(26.0));
                    ui.horizontal(|ui| {
                        if ui.button("＋ Add video").clicked() {
                            if let Some(p)=rfd::FileDialog::new().add_filter("Video files",&["mp4","mkv","mov","webm","avi"]).pick_file() {
                                self.last_file=Some(p); self.editor_clip_start=0.0; self.editor_clip_end=30.0;
                            }
                        }
                        if ui.button("Choose music").clicked() {
                            if let Some(p)=rfd::FileDialog::new().add_filter("Audio files",&["mp3","wav","m4a","aac","ogg","flac"]).pick_file() { self.editor_music_path=Some(p); }
                        }
                        if ui.button("Clear music").clicked() { self.editor_music_path=None; }
                    });
                    if let Some(p)=self.last_file.as_ref() { ui.label(egui::RichText::new(p.display().to_string()).small().weak()); }
                    else { ui.label("Add a video here, choose one from Recordings, or drag a video onto this window."); }
                    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(14.0)).show(ui,|ui| {
                        ui.horizontal(|ui| {
                            ui.strong("PREVIEW");
                            if let Some(p)=self.last_file.clone() {
                                if ui.button("▶ Play").clicked() { self.play_preview(p); }
                                if ui.button("■ Stop").clicked() { self.stop_preview(); }
                            }
                        });
                        if let Some(t)=&self.player_texture {
                            let w=ui.available_width().min(720.0); ui.image((t.id(),egui::vec2(w,w*9.0/16.0)));
                        } else {
                            ui.allocate_ui_with_layout(egui::vec2(ui.available_width(),180.0),egui::Layout::centered_and_justified(egui::Direction::LeftToRight),|ui|{ui.label(egui::RichText::new("VIDEO PREVIEW").color(egui::Color32::GRAY).strong());});
                        }
                        ui.small("Lightweight 480×270 / 24 FPS preview with automatic hardware decoding where supported. Export keeps the source dimensions.");
                    });
                    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(14.0)).show(ui,|ui| {
                        ui.horizontal(|ui| {ui.strong("VIDEO TRACK");ui.label("Trim the clip");});
                        ui.horizontal(|ui| {
                            ui.label("Clip in (sec)"); ui.add(egui::DragValue::new(&mut self.editor_clip_start).speed(0.1).clamp_range(0.0..=86400.0));
                            ui.label("Clip out (sec)"); ui.add(egui::DragValue::new(&mut self.editor_clip_end).speed(0.1).clamp_range(0.1..=86400.0));
                        });
                        ui.label(format!("Selected range: {:.1}s → {:.1}s  •  {:.1}s duration",self.editor_clip_start,self.editor_clip_end,(self.editor_clip_end-self.editor_clip_start).max(0.0)));
                        let (r,_)=ui.allocate_exact_size(egui::vec2(ui.available_width(),22.0),egui::Sense::hover());
                        ui.painter().rect_filled(r,4.0,egui::Color32::from_rgb(42,52,68));
                        ui.painter().rect_filled(egui::Rect::from_min_max(r.left_top()+egui::vec2(3.0,3.0),r.right_bottom()-egui::vec2(3.0,3.0)),3.0,egui::Color32::from_rgb(43,143,207));
                    });
                    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(14.0)).show(ui,|ui| {
                        ui.horizontal(|ui| {ui.strong("MUSIC TRACK");ui.label("Use audio you own or are licensed to use");});
                        if let Some(p)=self.editor_music_path.as_ref() {ui.label(format!("♪ {}",p.file_name().unwrap_or_default().to_string_lossy()));}
                        else {ui.label("No music selected. Choose an audio file from your device.");}
                        ui.horizontal(|ui| {
                            ui.label("Song in (sec)");ui.add(egui::DragValue::new(&mut self.editor_music_start).speed(0.1).clamp_range(0.0..=86400.0));
                            ui.label("Song out (sec)");ui.add(egui::DragValue::new(&mut self.editor_music_end).speed(0.1).clamp_range(0.1..=86400.0));
                        });
                        ui.small("Set the source start and end of the music segment. Spotify's full catalogue cannot be embedded or downloaded as editable tracks; use licensed audio files.");
                        let music_dir = self.output_dir.join("Music");
                        let _ = std::fs::create_dir_all(&music_dir);
                        if ui.button("＋ Add track to my music library").clicked() {
                            if let Some(source) = rfd::FileDialog::new().add_filter("Audio files", &["mp3","wav","m4a","aac","ogg","flac"]).pick_file() {
                                let destination = music_dir.join(source.file_name().unwrap_or_default());
                                let chosen = if source == destination { Some(destination) } else if std::fs::copy(&source, &destination).is_ok() { Some(destination) } else { None };
                                if let Some(path) = chosen { self.editor_music_path = Some(path); }
                            }
                        }
                        ui.strong("MY MUSIC LIBRARY");
                        let tracks: Vec<PathBuf> = std::fs::read_dir(&music_dir).ok().into_iter().flatten()
                            .filter_map(Result::ok).map(|e| e.path())
                            .filter(|p| p.extension().and_then(|x| x.to_str()).map(|x| ["mp3","wav","m4a","aac","ogg","flac"].iter().any(|v| x.eq_ignore_ascii_case(v))).unwrap_or(false))
                            .collect();
                        if tracks.is_empty() { ui.small("Your library is empty. Add licensed music files to see them listed here."); }
                        for track in tracks {
                            let selected = self.editor_music_path.as_ref() == Some(&track);
                            if ui.selectable_label(selected, format!("♪  {}", track.file_name().unwrap_or_default().to_string_lossy())).clicked() {
                                self.editor_music_path = Some(track);
                            }
                        }
                        ui.horizontal(|ui| {
                            if ui.button("YouTube Audio Library").clicked(){let _=Command::new("cmd").args(["/C","start","","https://www.youtube.com/audiolibrary"]).creation_flags(0x08000000).spawn();}
                            if ui.button("Pixabay Music").clicked(){let _=Command::new("cmd").args(["/C","start","","https://pixabay.com/music/"]).creation_flags(0x08000000).spawn();}
                        });
                    });
                    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(14.0)).show(ui,|ui| {
                        ui.strong("EXPORT");
                        ui.horizontal(|ui| {ui.label("Filename");ui.add(egui::TextEdit::singleline(&mut self.editor_output_name).desired_width(260.0));});
                        ui.label("MP4 • H.264 • AAC • fast-start metadata. Creates a new file; original stays untouched.");
                        let can=self.last_file.as_ref().map(|p|p.is_file()).unwrap_or(false)&&!self.export_running&&self.recording.is_none();
                        if ui.add_enabled(can,egui::Button::new("Export edited video").min_size(egui::vec2(210.0,40.0))).clicked(){self.start_editor_export();}
                    });
                    ui.label(&self.status);
                    ui.small("The Asphalt Shorts layout remains an optional preset in Studio, not the default editing workflow.");
                }
                Page::Files => {
                    ui.label(egui::RichText::new("VIDEO LIBRARY").small().strong()
                        .color(egui::Color32::from_rgb(91, 190, 255)));
                    ui.heading(egui::RichText::new("Your recordings").size(26.0));
                    ui.horizontal(|ui| {
                        if ui.button("＋ Import video").clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("Video files", &["mp4", "mkv", "mov", "webm", "avi"])
                                .pick_file() {
                                self.last_file = Some(path.clone());
                                if !self.files.contains(&path) { self.files.insert(0, path); }
                                self.status = "Video added to the library. Choose Edit to work on a separate copy.".into();
                            }
                        }
                        if ui.button("Refresh").clicked() { self.refresh_files(); }
                        if ui.button("Open folder").clicked() {
                            let _ = Command::new("explorer.exe").arg(&self.output_dir).creation_flags(0x08000000).spawn();
                        }
                        if ui.button("Change folder").clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_folder() { self.output_dir = p; self.refresh_files(); }
                        }
                    });
                    ui.label(egui::RichText::new(self.output_dir.display().to_string()).small().weak());
                    ui.separator();
                    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.strong("IN-APP PLAYER");
                            if let Some(path) = self.last_file.clone() {
                                if ui.button("▶ Play selected").clicked() { self.play_preview(path); }
                                if ui.button("■ Stop").clicked() { self.stop_preview(); }
                            } else {
                                ui.label("Select a video below to preview it here.");
                            }
                        });
                        if let Some(texture) = &self.player_texture {
                            let available = ui.available_width().min(720.0);
                            ui.image((texture.id(), egui::vec2(available, available * 9.0 / 16.0)));
                        } else {
                            ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 180.0),
                                egui::Layout::centered_and_justified(egui::Direction::LeftToRight), |ui| {
                                    ui.label(egui::RichText::new("VIDEO PREVIEW").color(egui::Color32::GRAY).strong());
                                });
                        }
                        ui.small("Preview uses FFmpeg automatic hardware decoding where available and a 480×270 / 24 FPS lightweight stream. Audio is not included in this preview yet.");
                    });
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for path in self.files.clone() {
                            let selected = self.last_file.as_ref() == Some(&path);
                            egui::Frame::group(ui.style())
                                .fill(if selected { egui::Color32::from_rgb(27, 48, 69) } else { egui::Color32::from_rgb(20, 29, 43) })
                                .inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.strong(path.file_name().unwrap_or_default().to_string_lossy());
                                        ui.label(egui::RichText::new(path.display().to_string()).small().weak());
                                    });
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.button("Show in folder").clicked() {
                                            let _ = Command::new("explorer.exe").arg("/select,").arg(&path).creation_flags(0x08000000).spawn();
                                        }
                                        if ui.button("▶ Preview").clicked() {
                                            self.last_file = Some(path.clone());
                                            self.play_preview(path.clone());
                                        }
                                        if ui.button("Edit").clicked() {
                                            self.last_file = Some(path.clone());
                                            self.page = Page::Editor;
                                        }
                                        if ui.button(if selected { "Selected" } else { "Select" }).clicked() {
                                            self.last_file = Some(path.clone());
                                        }
                                    });
                                });
                            });
                        }
                        if self.files.is_empty() {
                            ui.label("No videos in this folder yet. Import a video or start a recording.");
                        }
                    });
                    ui.small("Original recordings are never overwritten by editor exports. Play opens your Windows default video player; embedded playback is not available in this build.");
                }
                Page::Settings => {
                    ui.label(egui::RichText::new("PREFERENCES").small().strong()
                        .color(egui::Color32::from_rgb(91, 190, 255)));
                    ui.heading(egui::RichText::new("Recording settings").size(26.0));
                    ui.add_space(12.0);
                    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(16.0)).show(ui, |ui| {
                        ui.heading("Video");
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Recording preset");
                            if ui.selectable_label(self.recording_preset == 0, "Lowest impact").clicked() {
                                self.recording_preset = 0;
                                self.fps = 30;
                            }
                            if ui.selectable_label(self.recording_preset == 1, "Balanced").clicked() {
                                self.recording_preset = 1;
                                self.fps = 60;
                            }
                            if ui.selectable_label(self.recording_preset == 2, "Higher quality").clicked() {
                                self.recording_preset = 2;
                                self.fps = 60;
                            }
                        });
                        ui.small(match self.recording_preset {
                            0 => "30 FPS target • conservative bitrate • best starting point for reducing recorder overhead.",
                            1 => "60 FPS target • moderate bitrate • use only if the game remains smooth.",
                            _ => "60 FPS target • higher bitrate • larger files; this does not improve the game's frame rate.",
                        });
                        ui.horizontal(|ui| {
                            ui.label("Capture rate (manual override)");
                            ui.selectable_value(&mut self.fps, 30, "30 FPS");
                            ui.selectable_value(&mut self.fps, 60, "60 FPS");
                            ui.selectable_value(&mut self.fps, 120, "120 FPS");
                        });
                        ui.checkbox(&mut self.show_cursor, "Capture mouse cursor (off by default to avoid cursor flicker)");
                        ui.horizontal(|ui| {
                            ui.label("Saved video resolution");
                            egui::ComboBox::from_id_source("final_height")
                                .selected_text(match self.final_height {
                                    480 => "480p",
                                    720 => "720p",
                                    1080 => "1080p",
                                    1440 => "1440p",
                                    _ => "Source / Native",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.final_height, 0, "Source / Native");
                                    ui.selectable_value(&mut self.final_height, 480, "480p");
                                    ui.selectable_value(&mut self.final_height, 720, "720p");
                                    ui.selectable_value(&mut self.final_height, 1080, "1080p");
                                    ui.selectable_value(&mut self.final_height, 1440, "1440p");
                                });
                        });
                        ui.small("Recording always saves the untouched source. Resizing is an explicit editor action and creates a separate copy.");
                        ui.add_enabled(false, egui::Checkbox::new(&mut self.audio_enabled, "Desktop audio loopback (coming soon)"));
                        ui.label("Recommended for Asphalt on Intel UHD: 30 FPS capture. This reduces capture/encoder work while leaving the game free to render at its normal FPS. Choose 60/120 only if the recorder stays stable.");
                        ui.label("Capture FPS is a target; the measured rate depends on the game's frame updates, display, and encoder.");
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
                        ui.heading("Capture encoder");
                        ui.label("Auto • Windows Media Foundation H.264 • hardware acceleration enabled");
                        ui.label("Windows selects a compatible hardware encoder when available (for example, Intel Quick Sync on supported Intel systems). This capture backend does not expose reliable per-vendor NVENC / AMF / QSV forcing. The app keeps frames on the Direct3D surface path instead of copying every frame through CPU memory.");
                        ui.label("For the lowest game impact, use Lowest impact at 30 FPS and reduce the capture resolution if needed. Bitrate mostly changes file size and image quality; capture FPS and resolution have the largest effect on processing load.");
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
        // Keep the recording indicator smoothly pulsing only while capturing.
        // egui's animate_bool handles short hover transitions without a busy loop.
        ctx.request_repaint_after(if self.recording.is_some() {
            std::time::Duration::from_millis(33)
        } else {
            std::time::Duration::from_millis(150)
        });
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
        visuals.panel_fill = egui::Color32::from_rgb(17, 25, 40);
        visuals.extreme_bg_color = egui::Color32::from_rgb(12, 18, 30);
        visuals.window_fill = egui::Color32::from_rgb(20, 29, 45);
        visuals.faint_bg_color = egui::Color32::from_rgb(23, 34, 52);
        visuals.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(21, 31, 48);
        visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(31, 44, 64);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(218, 230, 246));
        visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(42, 78, 111);
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
        visuals.widgets.active.bg_fill = egui::Color32::from_rgb(30, 127, 190);
        visuals.selection.bg_fill = egui::Color32::from_rgb(35, 116, 190);
        visuals.window_rounding = egui::Rounding::same(12.0);
        visuals.widgets.noninteractive.rounding = egui::Rounding::same(9.0);
        visuals.widgets.inactive.rounding = egui::Rounding::same(8.0);
        visuals.widgets.hovered.rounding = egui::Rounding::same(8.0);
        visuals.widgets.active.rounding = egui::Rounding::same(8.0);
        visuals.widgets.open.rounding = egui::Rounding::same(8.0);
        cc.egui_ctx.set_visuals(visuals);
        let mut style = (*cc.egui_ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.button_padding = egui::vec2(13.0, 8.0);
        style.spacing.indent = 18.0;
        cc.egui_ctx.set_style(style);
        Ok(Box::new(LiteCapture::new()))
    }))
}
