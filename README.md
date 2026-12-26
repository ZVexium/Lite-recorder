# Lite Recorder

A lightweight Windows recording app written in Rust.

## Capture engine
- App-window and primary-display capture use Windows Graphics Capture (WGC), not the older GDI/FFmpeg window grabber.
- Frames are passed from the capture surface to the Windows Media Foundation H.264 encoder.
- Cursor capture is off by default to reduce visible cursor compositing flicker; enable it in Settings if needed.
- The Recording page shows a measured frame-delivery rate beside the selected capture target.
- Capture targets: 30, 60, or 120 FPS. The actual delivered rate depends on the display refresh, application output, driver, and system load. A 120 FPS setting cannot make a 60 FPS game produce 120 unique frames.

## Offline enhancement
- Output sizes: 1080p, 1440p, 4K, and 8K (7680×4320).
- Output frame rates: 60, 120, 144, 165, and 240 FPS.
- When output FPS exceeds capture FPS, FFmpeg motion-compensated interpolation estimates additional frames. These are generated frames, not real frames captured from the game.
- Lanczos resizing changes pixel dimensions but cannot restore missing source detail.
- Exports run in the background and try Intel Quick Sync where available. 4K/8K software fallback uses HEVC to reduce file size.
- 8K/240 FPS interpolation is an extreme offline workload and may take a very long time or create very large files on integrated-graphics laptops. Keep the recording at 1080p/60 FPS for normal use and experiment with enhancement on a short test clip first.

## Playback finalisation
After recording, Lite Recorder attempts a stream-copy remux with MP4 fast-start metadata. This can reduce player startup delays; it does not re-encode the video.

## Known limitations
- Some protected content or games using exclusive fullscreen may still block app-window capture. Switch the game to borderless/windowed mode, or use desktop capture.
- Desktop capture currently targets the primary display, not a stitched multi-monitor canvas.
- Desktop audio loopback and microphone capture are not implemented.
- Hardware encoding depends on Windows Media Foundation and the Intel driver; the app cannot guarantee a specific hardware encoder.
- No zero-FPS-loss or fixed-FPS guarantee is possible.

## Download
Open the Actions tab and download the LiteRecorder-Windows-x64 artifact from the latest successful Build Windows app run. Extract the GitHub artifact ZIP once and run litecapture.exe. Keep the FFmpeg files in the same folder for offline exports and MP4 fast-start finalisation. Rust is not required on your PC.

## Local development
Requires Rust stable and Windows 10/11. Run `cargo build --release`.
