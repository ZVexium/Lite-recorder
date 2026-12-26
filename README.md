# Lite Recorder

A lightweight Windows recording application written in Rust.

## Current recording engine
- App windows are enumerated with the Windows Capture library and captured through Windows Graphics Capture rather than FFmpeg gdigrab.
- The primary display is captured through the same Windows Graphics Capture / Direct3D 11 path.
- Frames are passed directly to the Windows Media Foundation H.264 encoder; hardware acceleration is used when Windows exposes a suitable encoder.
- Cursor visibility is controlled by the Windows Capture API.
- F9 starts/stops the selected window, or the primary display if no app is selected. F10 safely finalises the current MP4.
- The capture target can be configured for 30, 60, or 120 FPS. The real rate depends on the display/game update rate and system load.

## Offline exports
- Resolution presets include 1080p, 1440p, 4K, and 8K (7680×4320).
- Frame-rate export presets include 60, 120, and 240 FPS.
- Higher frame rates use FFmpeg motion-compensated interpolation; generated frames are not genuine game-captured frames.
- Scaling uses Lanczos. Upscaling adds pixels, not original detail.
- Export is run in the background and prefers Intel Quick Sync when the bundled FFmpeg build exposes a compatible encoder, with an x264 fallback.
- 8K/240 FPS conversion can be extremely slow and create very large files on integrated-graphics laptops. It is an offline operation and does not run during recording.

## Known limitations
- App/window capture support depends on the Windows Graphics Capture API and how the target application presents its window. Some protected or exclusive-fullscreen content may still not be capturable.
- Desktop capture currently targets the primary display, not a stitched multi-monitor canvas.
- Desktop audio loopback and microphone capture are not implemented.
- Quick Sync availability depends on the installed Intel graphics driver and the bundled FFmpeg build.
- No zero-FPS-loss or fixed-FPS guarantee is possible.

## Download
Open the Actions tab and download the LiteRecorder-Windows-x64 artifact from the latest successful Build Windows app run. Extract the GitHub artifact ZIP once and run litecapture.exe. Keep ffmpeg.exe and its bundled runtime files in the same folder for exports. Rust is not required on your PC.

## Local development
Requires Rust stable and Windows 10/11. Run cargo build --release.
