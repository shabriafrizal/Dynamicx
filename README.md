<p align="center">
  <img src="res/logo.png" alt="Dynamicx" width="420" />
</p>

<p align="center">A fast, low-idle-RAM microphone booster, AI denoiser &amp; parametric EQ written in Rust</p>

## Features
- **Zero-OpenGL Poppins UI (`winit` + `softbuffer` + `fontdue`):** tactile studio layout with embedded **Poppins** typography, crisp anti-aliased vector icons, guided `MIC → OUTPUT` routing bar, quick gain chips (`0`, `+6`, `+12`, `+18`, `+24`), rounded RTA spectrum bars, frequency zone labels (`Bass`, `Warmth`, `Voice`, `Presence`, `Air`), numbered EQ band nodes with floating readouts, live signal-flow strip, and **5 switchable themes** (`Neutral Dark`, `Neutral Light`, `Gothic`, `Matcha`, `Warm Stone`).
- **Ultra-low idle RAM (<20 MB target — ~0.9 MB measured in tray):** NO browser engine and NO OpenGL/`wgpu` GPU drivers loaded. Hiding to the system tray destroys the OS window, framebuffer, and cached fonts, delays startup update checks until the window opens, and trims the Windows working set.
- **Full real-time DSP chain (`cpal` + `realfft` + `nnnoiseless` + lazy `DeepFilterNet3`):**
  - **Software Amplifier:** `-30 dB` to `+50 dB` gain (unlockable up to `+100 dB`) with click-free ramping.
  - **Parametric EQ:** up to 16 bands (`Peak`, `Low Shelf`, `High Shelf`, `High Pass`, `Low Pass`) with real RBJ biquad response curve, dashed master-gain reference line, and live 2048-pt RTA spectrum.
  - **Noise Removal:** choose `Light` (spectral), `Balanced` (RNNoise), or `Studio AI` (lazy-loaded DeepFilterNet3) with a live `Voice Detected` indicator.
  - **Silence Gate:** 1-click toggle, hysteresis + hold (no word-ending chatter), live detector level bar, white threshold marker, and `OPEN` / `CLOSED` / `OFF` badge.
  - **Voice Leveler & Look-Ahead Limiter:** smooth speech leveling with live reduction meter and configurable ceiling (`-12.0` to `-0.1 dB`).
- **Presets & device profiles:** built-in and user presets with unsaved-change protection (`*` marker, revert, overwrite warnings), plus saved input/output device pairs.
- **System tray & autostart:** left-click tray icon to show/hide, right-click for full quick controls (Boost, Noise Suppression, Gain, Presets, Profiles, Input/Output Devices) even while the window is destroyed, plus `--minimized` startup support.
- **Auto-update checker & migration:** checks GitHub Releases when the UI opens (or on demand in Settings) and non-destructively copies existing Easy MIC Booster settings, presets, and profiles on first launch.

## Supported Platforms
| OS | Support |
| ------------- |:-------:|
| Windows | ✅ |
| Linux | 🆗 |
| macOS | 🆗 |

✅ = Tested and working &nbsp; 🆗 = Supported by backend (working-set trim & Registry autostart are Windows-only; `DeepFilterNet3` is excluded on ARM64 Windows)

## DSP Processing Chain
Processed on the capture thread in 480-sample (10 ms) blocks at 48 kHz mono:

| Stage | Module | Purpose | Resource Profile |
| ----- | ------ | ------- | ---------------- |
| 1 | **Noise Removal** | Removes fans, hum, keystrokes & background noise | `Light` ≈ minimal CPU · `Balanced` (RNNoise) ≈ low · `Studio AI` (DeepFilterNet3) ≈ lazy-loaded (~25 MB while active) |
| 2 | **Voice Tone (EQ)** | Up to 16 biquad bands (`f64` state for stability) | Negligible CPU, zero idle overhead |
| 3 | **Gain** | Software mic boost (`-30` to `+50` / `+100 dB`) | Smoothed per block, no zipper noise |
| 4 | **Silence Gate** | Hysteresis + 120 ms hold to mute room noise | Negligible CPU |
| 5 | **Voice Leveler** | Balances quiet and loud speech | Negligible CPU |
| 6 | **Limiter** | Look-ahead peak cap below chosen ceiling | Prevents clipping at high gain |

## Virtual Microphone Routing
Route processed audio to any virtual microphone so Discord, OBS, Zoom, or games receive the cleaned and boosted signal:

- **Windows:** install [VB-CABLE](https://vb-audio.com/Cable/), select **VB-CABLE Input** as **Output** in Dynamicx, and pick **VB-CABLE Output** as your microphone in your voice app.
- **macOS:** install [BlackHole](https://existential.audio/blackhole/), select it as **Output**, and choose BlackHole as your input device.
- **Linux (PipeWire / PulseAudio):** create a virtual sink and route Dynamicx into it:
  ```bash
  pactl load-module module-null-sink sink_name=Dynamicx
  PULSE_SINK=Dynamicx ./dynamicx
  ```

## Controls & Shortcuts
| Control | Action |
| ------- | ------ |
| **Double-click EQ plot** | Add a peaking band at cursor frequency & gain (up to 16 bands) |
| **Drag EQ node** | Adjust band frequency & gain (shows live tooltip readout) |
| **Scroll over EQ node** | Adjust band Q factor smoothly |
| **Right-click / Delete** | Remove hovered or selected EQ band |
| **Drag `GAIN` handle** | Adjust master gain directly on the graph |
| **Double-click any slider** | Reset slider to its default value (`0 dB`, `100%`, `Off`, `50%`, `-1 dB`, etc.) |
| **Left-click tray icon** | Show / hide main window (destroys window & trims RAM when hidden) |
| **Right-click tray icon** | Quick-switch Boost, Noise Suppression, Gain, Presets, Profiles & Devices |
| **`Ctrl+V` / `Enter` / `Esc`** | Paste, submit, or dismiss inside preset/profile modals |

## Security & Windows Trust
Dynamicx runs completely offline except for optional GitHub Releases update checks when the window is opened. It uses passive native OS audio APIs (no keyboard hooks, no browser runtime, no GPU shaders) and keeps all settings, presets, and profiles locally as plain JSON.

## Building & Testing
Requires stable Rust (2021 edition, 1.85+). On Windows, install Visual Studio Build Tools with *Desktop development with C++*.

```shell
cargo test
cargo build --release
```

Launch straight into the system tray:

```powershell
target\release\dynamicx.exe --minimized
```

Use a custom config directory (portable mode or testing):

```powershell
target\release\dynamicx.exe --config-dir .\portable-config
```

Config, presets, and device profiles are stored in `%APPDATA%\Dynamicx` on Windows (and the platform config directory elsewhere). Existing Easy MIC Booster (`EasyMICBooster`) configs, presets, and profiles migrate automatically on first launch.

## License & Credits
Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).

- Architecture, UI engine & visual identity modeled after [Harmonyx](https://github.com/shabriafrizal/Harmonyx).
- DSP & routing backend originally forked from [Easy MIC Booster](https://github.com/SeiyaFunaokaJP/Easy-MIC-Booster).
- Powered by [`winit`](https://github.com/rust-windowing/winit), [`softbuffer`](https://github.com/rust-windowing/softbuffer), [`fontdue`](https://github.com/mooman219/fontdue), [`cpal`](https://github.com/RustAudio/cpal), [`nnnoiseless`](https://github.com/jneem/nnnoiseless), [`DeepFilterNet`](https://github.com/Rikorose/DeepFilterNet), and [`tray-icon`](https://github.com/tauri-apps/tray-icon).
