# Lite Recorder

A lightweight Windows recording workspace built in Rust.

## Current build

Build revision: December 26, 2026.
- Dark, multi-page recording workspace with Home, Sources, Recording, Recordings, Settings, and Keybinds.
- App-window discovery through the Windows EnumWindows API, with automatic refresh every 3 seconds.
- Full virtual-desktop capture, including monitors arranged left/right/above the primary display.
- F9 starts/stops: records the selected app, or the desktop when no app is selected. F10 stops and finalises the MP4.
- FFmpeg logs are saved beside the recording when a capture fails.
- 30 FPS / 60 FPS controls, cursor toggle, and offline Lanczos resize after capture.
- GitHub Actions stages the recorder and FFmpeg files directly into one artifact. GitHub downloads artifacts as a ZIP, but there is no extra ZIP nested inside.

## Known limitations
- Capture currently uses FFmpeg gdigrab and CPU x264 ultrafast. It is a compatibility implementation, not OBS-level Windows Graphics Capture.
- Desktop audio loopback, microphone input, Quick Sync hardware encoding, custom-editable hotkeys, and live preview are not implemented.
- Some protected or exclusive-fullscreen app windows may not expose a normal window title. Desktop capture remains available regardless of app detection.
- No zero-FPS-loss guarantee is possible; the capture and CPU encoder consume system resources.
- Lanczos resize changes output dimensions but cannot recreate missing source detail.

## Install
Download the LiteRecorder-Windows-x64 artifact from the latest successful run in the Actions tab. Extract it once and run litecapture.exe. Keep the FFmpeg files in the same folder. Rust is not required on your PC.

## Build locally
Requires Rust stable and FFmpeg on PATH. Run cargo run --release.
