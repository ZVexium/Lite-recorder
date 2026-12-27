# Lite Recorder

A lightweight Windows recording app written in Rust.

## Capture engine
- App-window and primary-display capture use Windows Graphics Capture (WGC), not the older GDI/FFmpeg window grabber.
- Frames are passed from the capture surface to the Windows Media Foundation H.264 encoder.
- Stopping a recording only finalises the original capture. It does not launch an automatic resize, remux, preset render, or AI pass. All edits are explicit and create separate outputs.
- Cursor capture is off by default to reduce visible cursor compositing flicker; enable it in Settings if needed.
- The Recording page shows a measured frame-delivery rate beside the selected capture target.
- Capture targets: 30, 60, or 120 FPS. The actual delivered rate depends on the display refresh, application output, driver, and system load. A 120 FPS setting cannot make a 60 FPS game produce 120 unique frames.

## Offline enhancement
- Output sizes: 1080p, 1440p, 4K, and 8K (7680×4320).
- Output frame rates: 60, 120, 144, 165, and 240 FPS.
- AI frame processing runs RIFE at the original source resolution before spatial upscaling. If the selected target cadence is still above the generated cadence, FFmpeg motion-compensated interpolation fills the remaining gap; if it is lower, the output is downsampled rather than padded with repeated frames. Generated frames are estimates, not real frames captured from the game. Motion blur, scene cuts, HUD animation, and fast movement can still cause artifacts.
- Lanczos resizing changes pixel dimensions but cannot restore missing source detail.
- Exports run in the background and try Intel Quick Sync where available. 4K/8K software fallback uses HEVC to reduce file size.
- 8K/240 FPS interpolation is an extreme offline workload and may take a very long time or create very large files on integrated-graphics laptops. Keep the recording at 1080p/60 FPS for normal use and experiment with enhancement on a short test clip first.

## AI video upscaling
- The Recording page can optionally download the official Video2X 6.4.0 Windows CLI package on demand (about 197 MB). The package is not bundled with Lite Recorder; it is fetched from the upstream Video2X release.
- Real-ESRGAN Plus is offered for general/game footage at 4×. AnimeVideo v3 is offered at 2× for animation. The selected saved-video height is applied after the AI model pass when a specific height is selected.
- Video2X uses Vulkan and requires an AVX2-capable CPU plus a Vulkan-capable GPU. The upstream project lists Intel HD Graphics 4000 or newer as a supported baseline. Actual speed and compatibility depend on the installed graphics driver and memory. On integrated graphics, AI enhancement can be very slow; use it after recording, not during gameplay.
- Neural upscaling reconstructs or invents image texture. It can introduce artifacts and does not recover the exact original game-rendered detail.
- Video2X is a separate AGPL-3.0 project. Lite Recorder downloads its unmodified upstream package only when requested; see the [Video2X source and license](https://github.com/k4yt3x/video2x).

## Playback finalisation
Recordings are MP4/H.264 for broad Windows and web compatibility. Recording stop no longer performs an automatic FFmpeg remux or re-encode, avoiding the old post-stop replacement step that could leave a video unusable. MP4 fast-start optimisation can be run as a separate copy operation; changing the extension alone does not make decoding faster.

## Known limitations
- Some protected content or games using exclusive fullscreen may still block app-window capture. Switch the game to borderless/windowed mode, or use desktop capture.
- Desktop capture currently targets the primary display, not a stitched multi-monitor canvas.
- Desktop audio loopback and microphone capture are not implemented.
- The Library can import MP4, MKV, MOV, WebM, and AVI files. Play opens the Windows default media player; embedded in-app playback is not implemented yet.
- Hardware encoding depends on Windows Media Foundation and the Intel driver; the app cannot guarantee a specific hardware encoder.
- No zero-FPS-loss or fixed-FPS guarantee is possible.

## Download
Open the Actions tab and download the LiteRecorder-Windows-x64 artifact from the latest successful Build Windows app run. Extract the GitHub artifact ZIP once and run litecapture.exe. Keep the FFmpeg files in the same folder for offline exports and MP4 fast-start finalisation. Rust is not required on your PC.

## Local development
Requires Rust stable and Windows 10/11. Run `cargo build --release`.
