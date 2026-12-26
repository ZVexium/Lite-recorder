# Lite Recorder

Windows desktop recording prototype written in Rust.

## Current prototype features
- Game-window capture (enter the exact window title) or primary-desktop capture.
- 30 FPS and 60 FPS options.
- Manual start/stop recording; F9 toggles and F10 stops.
- MP4 output.
- Optional-looking desktop-audio control is currently **not implemented** and is visibly marked inactive in the app. No microphone is captured.
- Offline Lanczos resizing to 1080p, 1440p, or 4K after recording.

## Important limitations
This is an early prototype, not yet a low-overhead production recorder:
- Video capture uses FFmpeg `gdigrab`, not the more efficient Windows Graphics Capture API.
- Encoding currently uses CPU x264 ultrafast; Intel Quick Sync is not wired in.
- Stopping currently terminates the FFmpeg process; a graceful stop/finalization path still needs work.
- Upscaling changes dimensions but cannot recreate detail absent from the original recording.
- Desktop audio loopback is not active yet.

Performance depends on the game, capture method, resolution, and encoder. No zero-FPS-loss guarantee is possible.

## Build
The GitHub Actions workflow builds on a hosted Windows runner. It installs Rust and FFmpeg there, builds the app, and publishes a ZIP artifact containing the app executable and FFmpeg executable. You do not need to install Rust or FFmpeg on your own PC to download and run that artifact.

The first workflow run starts automatically after this commit. Open the repository's **Actions** tab, select **Build Windows app**, and download the artifact from the completed run.

## Local development
Requires Rust stable and FFmpeg on PATH. Run `cargo run --release`.
