# latence-voice

Pure-Rust, zero-JUCE RNNoise voice denoiser for Windows: **10.0 ms group delay** on standard WASAPI ticks, **25 us/frame** AVX2+FMA3 inference, **1.16 MB** VST2 DLL, **0% GPU/VRAM**, and **0.00% CPU when idle**.

- **Downloads:**
  - Self-contained setup + CLI: [`latence-voice.exe`](https://github.com/latence-labs/latence-voice/releases/latest/download/latence-voice.exe)
  - Standalone VST2 plugin: [`latence_voice_vst.dll`](https://github.com/latence-labs/latence-voice/releases/latest/download/latence_voice_vst.dll)
  - Archive: [`latence-voice-v0.1.0-win64.zip`](https://github.com/latence-labs/latence-voice/releases/latest/download/latence-voice-v0.1.0-win64.zip)
- **Write-up:** [EN — latence.app/en/latence-voice-rust-mic-denoiser](https://latence.app/en/latence-voice-rust-mic-denoiser) | [FR — latence.app/latence-voice-micro-rust](https://latence.app/latence-voice-micro-rust)

---

## Architecture

No background app, no virtual audio cable, no GPU dependency. Processing runs directly inside Windows' native `audiodg.exe` capture pipeline via Equalizer APO (or standalone in OBS Studio / any 64-bit VST2 host).

```text
USB / XLR Microphone (48 kHz mono)
  |
  v
Windows WASAPI Capture (10 ms / 480-sample shared-mode tick)
  |
  v
audiodg.exe  --  Pre-Mix SFX APO (Equalizer APO)
  |
  v
latence_voice_vst.dll  (zero JUCE, zero heap allocs in audio loop)
  +-- 2nd-order Butterworth HPF (default 80 Hz)
  +-- RNNoise AVX2+FMA3 (zero-buffer 480-sample fast-path = 10.0 ms STFT floor)
  +-- Smooth VAD gate (2 ms attack / 25 ms release / configurable grace period)
  +-- Make-up gain (0..+12 dB) + transparent soft limiter (-3 dBFS knee, -1 dBFS ceiling)
  |
  v
Discord / OBS Studio / Games
  (0 background processes | 0 virtual cables | 0% GPU/VRAM | 0.00% CPU when idle)
```

---

## Benchmarks

Measured December 25, 2026 on Intel Core i9-10850K (AVX2+FMA3), RTX 4070 Ti, MSI MPG Z490 GAMING PLUS, Windows 11 Pro 26100, FIFINE AmpliGame AM8 USB (48 kHz 24-bit mono), Equalizer APO 1.4.2, vs `werman/noise-suppression-for-voice` v1.22 (`rnnoise_mono.dll`). Full methodology and raw runs are in [`BENCHMARKS.md`](BENCHMARKS.md).

### Footprint

| Binary | Size | Notes |
|---|---:|---|
| `latence_voice_vst.dll` | **1,216,512 bytes (1.16 MB)** | 4.17x smaller than `werman` |
| `werman/rnnoise_mono.dll` | 5,076,480 bytes (4.84 MB) | JUCE C++ baseline |
| `latence-voice.exe` | 2,789,888 bytes (2.66 MB) | Self-contained CLI with embedded DLL |

### Sample-Exact Latency (`Benchmark.exe`, 48 kHz mono chirp)

| Configuration | Envelope xcorr lag | Onset delay |
|---|---:|---:|
| Equalizer APO passthrough (`bs=480`) | `0 samples (0.00 ms)` | `18 smp (0.38 ms)` |
| `werman` v1.22 JUCE (`bs=480`, VAD 0% & 80%) | `1,440 samples (30.00 ms)` | `1,470 smp (30.62 ms)` |
| **`latence-voice` (`bs=480`, VAD 0%)** | **`480 samples (10.00 ms)`** | `515 smp (10.73 ms)` |
| **`latence-voice` (`bs=480`, VAD 80%)** | **`480 samples (10.00 ms)`** | `601 smp (12.52 ms)` |
| `latence-voice` misaligned fallback (`bs=528`) | `960 samples (20.00 ms)` | `1,081 smp (22.52 ms)` |

**3.0x lower group delay (`-20.00 ms` saved)** vs `werman` on standard 10 ms Windows WASAPI ticks.

### Offline CPU (5-pass interleaved, 60 s @ 48 kHz mono = 6,000 frames)

| Implementation | Median (min–max) | us / frame | % of 1 core |
|---|---:|---:|---:|
| `werman` v1.22 JUCE + 80 Hz HPF | `0.5015 s` (`0.4930`–`0.5033`) | `83.6 us` | `0.836%` |
| Vanilla Rust `nnnoiseless` | `0.2178 s` (`0.2172`–`0.2206`) | `36.3 us` | `0.363%` |
| **`latence-voice` (AVX2+FMA3 + HPF + limiter)** | **`0.1501 s`** (`0.1496`–`0.1505`) | **`25.0 us`** | **`0.250%`** |

3.34x faster than `werman`, 1.45x faster than vanilla `nnnoiseless`.

### Live `audiodg.exe` CPU (3-pass interleaved `QueryProcessCycleTime`)

| Configuration | Median | Delta vs bare |
|---|---:|---:|
| Bare Windows passthrough (`[89.4, 90.5, 87.2]`) | `89.4 Mcycles/s` | — |
| Equalizer APO + 80 Hz HPF only | `90.5 Mcycles/s` | `+1.1 Mc/s` |
| `werman` v1.22 JUCE + 80 Hz HPF | `137.5 Mcycles/s` | `+48.1 Mc/s` |
| **`latence-voice` (`latence_voice_vst.dll`)** | **`106.0 Mcycles/s`** | **`+16.6 Mc/s`** |

2.90x less live plugin CPU inside `audiodg.exe` than `werman`.

### Built-In SIMD Microbenchmark (`latence-voice bench`)

| Code path (60 s voiced synthetic audio) | Elapsed | us / frame | % of 1 core | Checksum |
|---|---:|---:|---:|---:|
| Scalar / SSE2 fallback | `0.419 s` | `69.8 us` | `0.70%` | `5995.6` |
| AVX2 + FMA3 hand-tuned | `0.216 s` | `36.0 us` | `0.36%` | `5995.6` |

1.94x SIMD speedup with identical output checksum.

---

## Quick Start (`latence-voice.exe`)

For system-wide Windows microphone denoising, install [Equalizer APO 1.4.2](https://sourceforge.net/projects/equalizerapo/) first. (You do not need to open Equalizer APO's Configurator manually — `latence-voice install` handles binding and rollback.)

Run `latence-voice.exe` with no arguments for the interactive menu, or use the CLI directly (run as Administrator for `install` and `restore`):

```powershell
# Inspect active microphones, outputs, Equalizer APO binding, and USB sidetone subunits
.\latence-voice.exe status

# Snapshot current state to %LOCALAPPDATA%\latence-voice\backup.json and install
.\latence-voice.exe install

# Non-interactive install with explicit tuning and hardware sidetone mute
.\latence-voice.exe install --vad 80 --grace 200 --hpf 80 --gain 4 --mute-sidetone --yes

# Control USB microphone hardware sidetone (FIFINE AM8 FU 8)
.\latence-voice.exe sidetone status
.\latence-voice.exe sidetone mute
.\latence-voice.exe sidetone unmute
.\latence-voice.exe sidetone dump

# Run the built-in AVX2 vs SSE2 DSP benchmark and onset latency check
.\latence-voice.exe bench

# Extract the standalone latence_voice_vst.dll (for OBS Studio, Reaper, etc.)
.\latence-voice.exe extract

# Full verified rollback to the exact pre-install Registry, config.txt, and sidetone state
.\latence-voice.exe restore
```

### Clean Registry Handling and Real Rollback

- **No ownership or ACL hacks:** Registry writes open `MMDevices` keys with minimal `KEY_SET_VALUE | KEY_QUERY_VALUE` flags (never taking ownership or rewriting registry ACLs). Only `icacls` read-execute (`RX`) is granted on the installed DLL so sandboxed `audiodg.exe` can load it.
- **Verified JSON snapshot:** Before the first modification, `latence-voice install` writes `%LOCALAPPDATA%\latence-voice\backup.json` capturing every touched `FxProperties` and `Properties` value (Capture and optional Render), `UserDuckingPreference`, `Child APOs` existence, the full original `config.txt`, and the prior USB sidetone mute state. Re-running `install` preserves that original baseline snapshot.
- **Scoped `config.txt` block:** Filters are wrapped in `# >>> latence-voice` / `# <<< latence-voice` fences scoped to your microphone's exact GUID, leaving any unrelated user EQ untouched.
- **Note:** Interactive CLI prompts and messages are currently printed in French.

---

## Standalone VST2 Usage (OBS Studio / Equalizer APO / DAW)

`latence_voice_vst.dll` is a standard 64-bit mono VST 2.4 effect (`unique_id = 'LV01'`, `initial_delay = 480`). It exposes 4 normalized `[0.0, 1.0]` parameters:

| Index | Name | Range | Default | Normalized value |
|---:|---|---|---:|---:|
| `0` | `VAD Threshold` | `0` – `100 %` | `80 %` | `0.800` |
| `1` | `Grace Period` | `0` – `500 ms` | `200 ms` | `0.400` |
| `2` | `HPF Cutoff` | `0` – `200 Hz` | `80 Hz` | `0.400` |
| `3` | `Output Gain` | `0` – `+12 dB` | `+4.0 dB` | `0.333` |

In **Equalizer APO**, load it explicitly on your capture device:

```text
Device: {your-mic-guid}
Stage: capture
VSTPlugin: Library "C:\Program Files\EqualizerAPO\VSTPlugins\latence_voice_vst.dll" "VAD Threshold" 0.800 "Grace Period" 0.400 "HPF Cutoff" 0.400 "Output Gain" 0.333
Device: all
```

In **OBS Studio**, add a **VST 2.x Plug-in** filter to your mic source and point it at `latence_voice_vst.dll` (no background daemon or Equalizer APO required).

---

## FIFINE AmpliGame AM8 (`VID_3142&PID_A010`) Hardware Sidetone & Settings

Many FIFINE AmpliGame AM8 owners hear constant low-level self-monitoring/hiss in the 3.5 mm headphone jack even with Windows "Listen to this device" turned off. Inspecting the AM8's UAC1 USB descriptors shows two separate paths:

```text
Capture path  : IT 4 (Mic) -> FU 5 -> OT 7 (USB Capture to Windows)
Sidetone path : FU 8 (Mic Monitor) -> MIXER 6 -> FU 2 (Headphones) -> OT 3 (3.5 mm jack)
```

Windows' `usbaudio.sys` driver splits Feature Unit `FU 8` into two Kernel Streaming subunits inside `IDeviceTopology`:
- `0x00020007` — `IAudioMute` (mute toggle)
- `0x00020008` — `IAudioVolumeLevel` (1-channel mono volume)

Because `FU 8` sits directly upstream of the headphone mixer in hardware, muting it eliminates analog/sidetone feedback in the AM8 jack without affecting USB capture to Windows:

```powershell
.\latence-voice.exe sidetone mute
```

### Tested AM8 Settings

| Setting | Value |
|---|---|
| Distance | 10–15 cm, dynamic capsule aimed at corner of mouth |
| Windows format | 48 kHz, 24-bit, 1 channel (mono) |
| Windows input volume | 100% |
| `HPF Cutoff` | `80 Hz` |
| `VAD Threshold` | `80 %` |
| `Grace Period` | `200 ms` |
| `Output Gain` | `+4 dB` (with built-in `-1 dBFS` soft limiter) |

Measured acoustic result on the test bench: raw ambient noise floor `-59.9 dBFS` RMS (peaks `-42.3 dBFS`, fan/desk spikes at `75 / 113 / 171 / 233 Hz`, `433 Hz` whine harmonics at `866 / 1302 / 2149 Hz`) drops to **`-96.7 dBFS`** during pauses (>35 dB reduction).

---

## Honest Trade-Offs & Limitations

- **Equalizer APO prerequisite:** System-wide capture processing across all Windows apps requires Equalizer APO 1.4.2 (this avoids shipping a custom kernel driver or virtual audio cable). If you only need OBS Studio or a DAW, use `latence_voice_vst.dll` directly.
- **Overlapping transients vs pauses:** RNNoise's 87 KB GRU model completely silences stationary background noise during pauses (`-59.9 dBFS -> -96.7 dBFS`). Loud mechanical clicks or impacts that overlap active speech are attenuated rather than fully erased.
- **Model comparison:**
  - **DeepFilterNet3:** stronger dereverberation and transient separation during active speech, at the cost of ~40 ms latency and ~19% of a CPU core.
  - **NVIDIA Broadcast:** strong separation on overlapping noises, but requires an RTX GPU and keeps resident GPU/VRAM overhead active.
  - **`latence-voice`:** best fit when minimal capture latency (`10.0 ms`), negligible CPU (`0.25%`–`0.36%` of 1 core), zero GPU/VRAM usage, and zero background processes matter most.
- **Sample rate:** RNNoise operates natively at 48 kHz mono (standard for USB mics, Discord, OBS, and Windows shared mode). Non-480-sample host blocks automatically fall back to a seamless ring buffer with 20.0 ms group delay.
- **Unsigned binaries:** Prebuilt release artifacts are not EV code-signed; you can inspect the source and build locally or via GitHub Actions CI.

---

## Building from Source

Requires Rust stable on Windows x64 (`msvc` toolchain).

Build `latence-voice-vst` **first** because `latence-voice-cli --features embed-vst` embeds `target/release/latence_voice_vst.dll` via `include_bytes!`:

```powershell
# Run tests (includes AVX2 vs scalar parity and 480-sample fast-path latency assertions)
cargo test --release --workspace

# 1. Build VST2 plugin DLL first
cargo build --release -p latence-voice-vst

# 2. Build self-contained CLI with embedded DLL
cargo build --release -p latence-voice-cli --features embed-vst
```

Outputs:
- `target\release\latence_voice_vst.dll`
- `target\release\latence-voice.exe`

---

## License & Attribution

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).

RNNoise network architecture and pretrained model weights (`crates/latence-voice-dsp/src/weights.rnn`) are derived from Xiph.Org Foundation's RNNoise and `nnnoiseless` under the BSD-3-Clause license. See [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) for full notices.
