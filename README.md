# latence-voice

Pure-Rust native Windows COM SFX APO and VST2 microphone denoiser (`v0.2.0`): **zero Equalizer APO required**, live lock-free hot-reload between **Zero-Latency DSP (`0.00 ms`)** and **AI RNNoise AVX2+FMA3 (`10.00 ms`)**, **1.15 MB** native APO DLL, **1.16 MB** VST2 DLL, **0% GPU/VRAM**, and **0.00% CPU when idle**.

- **Downloads (`v0.2.0`):**
  - Self-contained installer + CLI (embeds both DLLs): [`latence-voice.exe`](https://github.com/latence-labs/latence-voice/releases/latest/download/latence-voice.exe)
  - Native Windows COM SFX APO: [`latence_voice_apo.dll`](https://github.com/latence-labs/latence-voice/releases/latest/download/latence_voice_apo.dll)
  - Standalone 64-bit VST2 plugin: [`latence_voice_vst.dll`](https://github.com/latence-labs/latence-voice/releases/latest/download/latence_voice_vst.dll)
  - Archive: [`latence-voice-v0.2.0-win64.zip`](https://github.com/latence-labs/latence-voice/releases/latest/download/latence-voice-v0.2.0-win64.zip)
  - Checksums: [`SHA256SUMS.txt`](https://github.com/latence-labs/latence-voice/releases/latest/download/SHA256SUMS.txt)
- **Write-up:** [EN — latence.app/en/latence-voice-rust-mic-denoiser](https://latence.app/en/latence-voice-rust-mic-denoiser) | [FR — latence.app/latence-voice-micro-rust](https://latence.app/latence-voice-micro-rust)

---

## Architecture

No background daemon, no virtual audio cable, no GPU dependency, and **zero Equalizer APO required**. In `v0.2.0`, `latence_voice_apo.dll` registers as a native Windows COM SFX APO (`CLSID {7A41E9C0-4C4E-4B1B-9F2A-8E5D1A70C301}`) with full COM aggregation support (`IAudioProcessingObject`, `IAudioProcessingObjectConfiguration`, `IAudioProcessingObjectRT`, `IAudioSystemEffects`, `IAudioSystemEffects2`) and executes directly inside `audiodg.exe`.

Legacy Equalizer APO mode (`--eqapo`) and the standalone 64-bit VST2 plugin (`latence_voice_vst.dll` for OBS Studio / DAW) remain fully supported.

```text
USB / XLR Microphone (48 kHz mono)
  |
  v
Windows WASAPI Capture (10 ms / 480-sample shared-mode tick)
  |
  v
audiodg.exe  --  Native COM SFX APO (latence_voice_apo.dll)
  |              CLSID {7A41E9C0-4C4E-4B1B-9F2A-8E5D1A70C301}
  |              [Live hot-reload: C:\ProgramData\LatenceVoice\params.bin (atomic seqlock)]
  +-- Mode: zero   (0.00 ms algorithmic / 1-smp 0.02 ms HPF onset)
  |         80 Hz Butterworth HPF -> smooth RMS noise gate -> make-up gain -> soft limiter
  +-- Mode: ai     (10.00 ms STFT floor, 480-sample fast-path)
  |         80 Hz Butterworth HPF -> RNNoise AVX2+FMA3 GRU -> smooth VAD gate -> make-up gain -> soft limiter
  +-- Mode: bypass (0.00 ms transparent passthrough for instant live A/B comparison)
  |
  v
Discord / OBS Studio / Games
  (0 Equalizer APO | 0 background processes | 0 virtual cables | 0% GPU/VRAM | 0.00% CPU when idle)
```

### Live Hot-Reload Modes (No Restart, No Audio Drop)

Mode and tuning updates write to `C:\ProgramData\LatenceVoice\params.bin` via a lock-free atomic seqlock. `audiodg.exe` picks up changes live on the next audio tick with zero interruption and no `Audiosrv` restart (and no Administrator privileges required after initial install):

| Mode | Delay | Pipeline | Best for |
|---|---:|---|---|
| `zero` | `0.00 ms` algorithmic (`0.02 ms` / 1-sample HPF onset) | 2nd-order Butterworth HPF (80 Hz) + smooth RMS noise gate (attack/release/hold) + make-up gain + soft limiter (`-3 dBFS` knee, `-1 dBFS` ceiling) | Competitive FPS, zero-delay real-time monitoring |
| `ai` | `10.00 ms` STFT floor (480 samples) | Hand-tuned AVX2+FMA3 RNNoise GRU + HPF + smooth VAD gate + make-up gain + soft limiter | Eliminating stationary fans/hum even during active speech |
| `bypass` | `0.00 ms` | Transparent passthrough | Instant live A/B comparison |

---

## Benchmarks

Measured December 25, 2026 on Intel Core i9-10850K (AVX2+FMA3), RTX 4070 Ti, MSI MPG Z490 GAMING PLUS, Windows 11 Pro 26100, FIFINE AmpliGame AM8 USB (48 kHz 24-bit mono). Full methodology and raw runs are in [`BENCHMARKS.md`](BENCHMARKS.md).

### Footprint (`v0.2.0`)

| Binary | Size | Notes |
|---|---:|---|
| `latence_voice_apo.dll` | **1,210,368 bytes (1.15 MB)** | Native Windows COM SFX APO |
| `latence_voice_vst.dll` | **1,218,560 bytes (1.16 MB)** | Standalone 64-bit VST2 (4.17x smaller than `werman`) |
| `werman/rnnoise_mono.dll` | 5,076,480 bytes (4.84 MB) | JUCE C++ baseline |
| `latence-voice.exe` | 4,024,320 bytes (3.84 MB) | Self-contained installer + CLI (`--features embed-all`, both DLLs embedded) |

### Live `audiodg.exe` — Native APO (`v0.2.0`, Zero Equalizer APO)

4 interleaved rounds x 2.0 s via `QueryProcessCycleTime`, `Disable_SysFx=0`, zero crashes:

| Configuration | Median (runs) | Delta vs Bypass | `audiodg.exe` RAM | Silence floor |
|---|---:|---:|---:|---:|
| Native APO Bypass (`0.00 ms`) | `38.0 Mcycles/s` (`[73.6, 33.1, 38.4, 37.7]`) | — | `18.3 MB` | — |
| **Native APO Zero-Latency (`0.00 ms`)** | **`38.9 Mcycles/s`** (`[63.9, 37.2, 40.5, 37.3]`) | **`+0.8 Mc/s` (~`0.02%` core @ 4.8 GHz)** | `18.4 MB` (`17.7 MB` idle live) | **`-96.7 dBFS`** |
| **Native APO AI RNNoise AVX2 (`10.00 ms`)** | **`49.6 Mcycles/s`** (`[45.4, 51.7, 48.3, 50.9]`) | **`+11.6 Mc/s` (~`0.24%` core @ 4.8 GHz)** | `18.2 MB` | **`-96.7 dBFS`** |

**4.15x less live plugin CPU** inside `audiodg.exe` than `werman` v1.22 (`+48.1 Mcycles/s` in the v0.1.0 EqAPO baseline below).

**Out-of-the-box Windows 11 memory context (same PC):**
- Stock Windows 11 (Realtek + NVIDIA HD Audio active): `35.2 MB` `audiodg.exe` working set
- Bare Windows 11 (unused Realtek/NVIDIA audio disabled & render `Disable_SysFx=1`): `16.5 MB`
- With `latence_voice_apo.dll` active on capture (zero EqAPO): `17.7–18.4 MB` (**~17 MB lighter** than stock out-of-the-box Windows)

### Offline DSP Microbenchmark (`latence-voice bench`, `v0.2.0`)

60 s voiced synthetic audio @ 48 kHz mono (6,000 frames of 10 ms):

| Code path | Elapsed | us / frame | % of 1 core | Checksum / Onset |
|---|---:|---:|---:|---|
| AI RNNoise (SSE2 scalar) | `0.401 s` | `66.9 us` | `0.67%` | `chk=5992.6` |
| **AI RNNoise (AVX2 + FMA3)** | **`0.208 s`** | **`34.7 us`** | **`0.35%`** | `chk=5992.6` (1.93x SIMD speedup) \| onset `459 smp (9.56 ms)` |
| **Zero-Latency DSP (`0 ms`)** | **`0.0138 s`** | **`2.29 us`** | **`0.023%`** | onset `1 smp (0.02 ms)` |

### `v0.1.0` Equalizer APO Comparison Baseline (`Benchmark.exe` vs `werman` v1.22 & `nnnoiseless`)

Legacy VST2-under-Equalizer-APO 1.4.2 measurements for direct comparison against `werman/noise-suppression-for-voice` v1.22 (`rnnoise_mono.dll`) and vanilla Rust `nnnoiseless`:

#### Sample-Exact Latency (`Benchmark.exe`, 48 kHz mono chirp)

| Configuration | Envelope xcorr lag | Onset delay |
|---|---:|---:|
| Equalizer APO passthrough (`bs=480`) | `0 samples (0.00 ms)` | `18 smp (0.38 ms)` |
| `werman` v1.22 JUCE (`bs=480`, VAD 0% & 80%) | `1,440 samples (30.00 ms)` | `1,470 smp (30.62 ms)` |
| **`latence-voice` (`bs=480`, VAD 0%)** | **`480 samples (10.00 ms)`** | `515 smp (10.73 ms)` |
| **`latence-voice` (`bs=480`, VAD 80%)** | **`480 samples (10.00 ms)`** | `601 smp (12.52 ms)` |
| `latence-voice` misaligned fallback (`bs=528`) | `960 samples (20.00 ms)` | `1,081 smp (22.52 ms)` |

**3.0x lower group delay (`-20.00 ms` saved)** vs `werman` on standard 10 ms Windows WASAPI ticks.

#### Offline CPU (5-pass interleaved, 60 s @ 48 kHz mono = 6,000 frames)

| Implementation | Median (min–max) | us / frame | % of 1 core |
|---|---:|---:|---:|
| `werman` v1.22 JUCE + 80 Hz HPF | `0.5015 s` (`0.4930`–`0.5033`) | `83.6 us` | `0.836%` |
| Vanilla Rust `nnnoiseless` | `0.2178 s` (`0.2172`–`0.2206`) | `36.3 us` | `0.363%` |
| **`latence-voice` (AVX2+FMA3 + HPF + limiter)** | **`0.1501 s`** (`0.1496`–`0.1505`) | **`25.0 us`** | **`0.250%`** |

3.34x faster than `werman`, 1.45x faster than vanilla `nnnoiseless`.

#### Live `audiodg.exe` CPU — `v0.1.0` Equalizer APO Path (3-pass interleaved `QueryProcessCycleTime`)

| Configuration | Median | Delta vs bare |
|---|---:|---:|
| Bare Windows passthrough (`[89.4, 90.5, 87.2]`) | `89.4 Mcycles/s` | — |
| Equalizer APO + 80 Hz HPF only | `90.5 Mcycles/s` | `+1.1 Mc/s` |
| `werman` v1.22 JUCE + 80 Hz HPF | `137.5 Mcycles/s` | `+48.1 Mc/s` |
| **`latence-voice` (`latence_voice_vst.dll` via EqAPO)** | **`106.0 Mcycles/s`** | **`+16.6 Mc/s`** |

2.90x less live plugin CPU inside `audiodg.exe` than `werman` (under Equalizer APO).

---

## Quick Start (`latence-voice.exe`)

No prerequisite software is needed for native system-wide Windows microphone denoising. `latence-voice install` installs and registers `latence_voice_apo.dll` directly into `audiodg.exe` and performs a clean `Audiosrv` restart (`Stop-Service -Force` + `Start-Service Audiosrv`), so disabled OEM services like `RtkAudioUniversalService` never break installation.

Run `latence-voice.exe` with no arguments for the interactive menu, or use the CLI directly (run as Administrator for `install` and `restore`; `mode` and `tune` do not require Admin after install):

```powershell
# Inspect active microphones, outputs, APO/EqAPO binding, live mode, and USB sidetone subunits
.\latence-voice.exe status

# Snapshot current state to %LOCALAPPDATA%\latence-voice\backup.json and install Native APO
.\latence-voice.exe install

# Non-interactive install with explicit mode, tuning, and options
.\latence-voice.exe install --mode ai --vad 80 --grace 200 --hpf 80 --gain 4 --mute-sidetone --yes

# Optional flags: --no-render-opt (skip render SysFx optimization), --eqapo (legacy Equalizer APO mode)
.\latence-voice.exe install --mode zero --no-render-opt --yes
.\latence-voice.exe install --eqapo --yes

# Live hot-reload mode switch (zero interruption, no Audiosrv restart, no Admin needed)
.\latence-voice.exe mode ai
.\latence-voice.exe mode zero
.\latence-voice.exe mode bypass

# Live hot-reload parameter tuning (zero interruption)
.\latence-voice.exe tune --mode ai --vad 80 --grace 200 --hpf 80 --gain 4

# Control USB microphone hardware sidetone (FIFINE AM8 FU 8)
.\latence-voice.exe sidetone status
.\latence-voice.exe sidetone mute
.\latence-voice.exe sidetone unmute
.\latence-voice.exe sidetone dump

# Run the built-in AVX2 vs SSE2 vs Zero-Latency DSP benchmark and onset latency check
.\latence-voice.exe bench

# Extract the standalone latence_voice_vst.dll (for OBS Studio, Reaper, etc.)
.\latence-voice.exe extract
.\latence-voice.exe extract "C:\path\to\latence_voice_vst.dll"

# Full verified rollback to the exact pre-install Registry, config.txt, and sidetone state
.\latence-voice.exe restore
```

### Clean Registry Handling and Real Rollback

- **No ownership or ACL hacks:** Registry writes open `MMDevices` keys with minimal `KEY_SET_VALUE | KEY_QUERY_VALUE` flags (never taking ownership or rewriting registry ACLs). Only `icacls` read-execute (`RX`) is granted on the installed DLL so sandboxed `audiodg.exe` can load it.
- **Clean service restart:** `Audiosrv` is cycled with `Stop-Service -Force` + `Start-Service Audiosrv` rather than failing on disabled OEM audio helper services such as `RtkAudioUniversalService`.
- **Verified JSON snapshot:** Before the first modification, `latence-voice install` writes `%LOCALAPPDATA%\latence-voice\backup.json` capturing every touched `FxProperties` and `Properties` value (Capture and optional Render), `UserDuckingPreference`, `Child APOs` existence, the full original `config.txt` (if using `--eqapo`), and the prior USB sidetone mute state. Re-running `install` preserves that original baseline snapshot.
- **Scoped `config.txt` block (`--eqapo`):** In legacy Equalizer APO mode, filters are wrapped in `# >>> latence-voice` / `# <<< latence-voice` fences scoped to your microphone's exact GUID, leaving any unrelated user EQ untouched.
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

In **OBS Studio**, add a **VST 2.x Plug-in** filter to your mic source and point it at `latence_voice_vst.dll` (no background daemon or Equalizer APO required).

In legacy **Equalizer APO** mode (`--eqapo`), load it explicitly on your capture device:

```text
Device: {your-mic-guid}
Stage: capture
VSTPlugin: Library "C:\Program Files\EqualizerAPO\VSTPlugins\latence_voice_vst.dll" "VAD Threshold" 0.800 "Grace Period" 0.400 "HPF Cutoff" 0.400 "Output Gain" 0.333
Device: all
```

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

- **Zero-Latency vs AI RNNoise:** `zero` mode (`0.00 ms` algorithmic / `0.02 ms` HPF onset) adds no perceptible delay and gates noise during pauses, while `ai` mode (`10.00 ms` physical 480-sample STFT floor for ~100 Hz voice fundamentals) strips stationary fans and hum even while speaking. Switch live at any time with `latence-voice mode zero|ai|bypass`.
- **Overlapping transients vs pauses:** RNNoise's 87 KB GRU model completely silences stationary background noise during pauses (`-59.9 dBFS -> -96.7 dBFS`). Loud mechanical clicks or impacts that overlap active speech are attenuated rather than fully erased.
- **Model comparison:**
  - **DeepFilterNet3:** stronger dereverberation and transient separation during active speech, at the cost of ~40 ms latency and ~19% of a CPU core.
  - **NVIDIA Broadcast:** strong separation on overlapping noises, but requires an RTX GPU and keeps resident GPU/VRAM overhead active.
  - **`latence-voice`:** best fit when minimal capture latency (`0.00 ms` or `10.00 ms`), negligible CPU (`0.02%`–`0.24%` live in `audiodg.exe`), zero GPU/VRAM usage, and zero background processes matter most.
- **Sample rate:** RNNoise operates natively at 48 kHz mono (standard for USB mics, Discord, OBS, and Windows shared mode). Non-480-sample host blocks in the VST2 path automatically fall back to a seamless ring buffer with 20.0 ms group delay.
- **Unsigned binaries:** Prebuilt release artifacts are not EV code-signed; you can inspect the source and build locally or via GitHub Actions CI.

---

## Building from Source

Requires Rust stable on Windows x64 (`msvc` toolchain).

Build **both** DLLs (`latence-voice-apo` and `latence-voice-vst`) **first** because `latence-voice-cli --features embed-all` embeds both `target/release/latence_voice_apo.dll` and `target/release/latence_voice_vst.dll` via `include_bytes!`:

```powershell
# Run tests (includes AVX2 vs scalar parity and 480-sample fast-path latency assertions)
cargo test --release --workspace

# 1. Build Native APO and VST2 plugin DLLs first
cargo build --release -p latence-voice-apo -p latence-voice-vst

# 2. Build self-contained CLI with both DLLs embedded
cargo build --release -p latence-voice-cli --features embed-all
```

Outputs:
- `target\release\latence_voice_apo.dll`
- `target\release\latence_voice_vst.dll`
- `target\release\latence-voice.exe`

---

## License & Attribution

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).

RNNoise network architecture and pretrained model weights (`crates/latence-voice-dsp/src/weights.rnn`) are derived from Xiph.Org Foundation's RNNoise and `nnnoiseless` under the BSD-3-Clause license. See [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) for full notices.
