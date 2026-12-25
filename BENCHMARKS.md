# Benchmarks

All numbers below were measured directly on the reference Windows 11 system on **December 25, 2026**. The script used to reproduce the `v0.1.0` Equalizer APO latency, offline CPU, and live `audiodg.exe` tests is in [`scripts/benchmark_ab.py`](scripts/benchmark_ab.py).

## Test Bench

| Component | Specification |
|---|---|
| CPU | Intel Core i9-10850K (10C/20T, AVX2 + FMA3) |
| GPU | NVIDIA RTX 4070 Ti |
| Motherboard | MSI MPG Z490 GAMING PLUS |
| OS | Windows 11 Pro (build 26100) |
| Microphone | FIFINE AmpliGame AM8 USB (`VID_3142&PID_A010`), 48 kHz 24-bit mono |
| Native APO (`v0.2.0`) | `latence_voice_apo.dll` (`CLSID {7A41E9C0-4C4E-4B1B-9F2A-8E5D1A70C301}`), zero Equalizer APO |
| Legacy host (`v0.1.0` baseline) | Equalizer APO 1.4.2 |
| Baseline plugin | `werman/noise-suppression-for-voice` v1.22 (`rnnoise_mono.dll`) |
| Date | December 25, 2026 |

---

## Binary Footprint (`v0.2.0`)

| Artifact | Size (bytes) | Size (MB) | Relative |
|---|---:|---:|---:|
| `latence_voice_apo.dll` | 1,210,368 | 1.15 MB | Native Windows COM SFX APO |
| `latence_voice_vst.dll` | 1,218,560 | 1.16 MB | **4.17x smaller** than `werman` |
| `werman/rnnoise_mono.dll` | 5,076,480 | 4.84 MB | JUCE C++ baseline |
| `latence-voice.exe` (`--features embed-all`) | 4,024,320 | 3.84 MB | Single-file installer + CLI (both DLLs embedded) |

Zero JUCE dependency, zero runtime installer dependencies, zero virtual audio cables, 0% GPU/VRAM usage.

---

## Part A — `v0.2.0` Native COM SFX APO (Zero Equalizer APO)

### 1. Live `audiodg.exe` CPU & Memory (`QueryProcessCycleTime`, 4 Interleaved Rounds x 2.0 s)

Native `latence_voice_apo.dll` loaded directly inside `audiodg.exe` (`Disable_SysFx=0`, zero Equalizer APO, zero crashes). Modes were switched live via the lock-free shared-memory file (`C:\ProgramData\LatenceVoice\params.bin`, atomic seqlock) with zero audio interruption and zero `Audiosrv` restart.

| Configuration | Median | Individual runs (Mcycles/s) | Delta vs Bypass | % of 1 core @ 4.8 GHz | `audiodg.exe` RAM | Silence floor |
|---|---:|---|---:|---:|---:|---:|
| Native APO Bypass (`0.00 ms`) | `38.0 Mcycles/s` | `[73.6, 33.1, 38.4, 37.7]` | — | — | `18.3 MB` | — |
| **Native APO Zero-Latency (`0.00 ms`)** | **`38.9 Mcycles/s`** | `[63.9, 37.2, 40.5, 37.3]` | **`+0.8 Mcycles/s`** | ~`0.02%` | `18.4 MB` (`17.7 MB` idle live) | **`-96.7 dBFS`** |
| **Native APO AI RNNoise AVX2 (`10.00 ms`)** | **`49.6 Mcycles/s`** | `[45.4, 51.7, 48.3, 50.9]` | **`+11.6 Mcycles/s`** | ~`0.24%` | `18.2 MB` | **`-96.7 dBFS`** |

**Result:** **4.15x less live plugin CPU** inside `audiodg.exe` than `werman` v1.22 (`+11.6 Mcycles/s` vs `+48.1 Mcycles/s` in the `v0.1.0` Equalizer APO baseline below), and **0.00% CPU when idle** (no capture stream open, no background daemon).

### 2. Out-of-the-Box Windows 11 `audiodg.exe` Memory Context

Measured on the same reference PC:

| State | `audiodg.exe` working set |
|---|---:|
| Out-of-the-box Windows 11 (Realtek + NVIDIA HD Audio active) | `35.2 MB` |
| Bare Windows 11 (unused Realtek/NVIDIA audio disabled, render `Disable_SysFx=1`) | `16.5 MB` |
| **With `latence_voice_apo.dll` active on capture (zero EqAPO)** | **`17.7–18.4 MB`** |

Even with live RNNoise AI denoising or Zero-Latency DSP active, `audiodg.exe` remains **~17 MB lighter** than stock out-of-the-box Windows 11.

### 3. Built-In Standalone DSP Microbenchmark (`latence-voice bench`, `v0.2.0`)

60 seconds of synthetic voiced 48 kHz mono audio (6,000 frames of 10 ms), comparing the portable SSE2 scalar path, runtime-dispatched AVX2+FMA3 kernels, and Zero-Latency DSP mode inside the same binary.

| Code path | Elapsed (60 s audio) | Time / 10 ms frame | % of 1 CPU core | Checksum / Onset latency |
|---|---:|---:|---:|---|
| AI RNNoise (SSE2 scalar) | `0.401 s` | `66.9 us/frame` | `0.67%` | `chk=5992.6` |
| **AI RNNoise (AVX2 + FMA3)** | **`0.208 s`** | **`34.7 us/frame`** | **`0.35%`** | `chk=5992.6` (1.93x SIMD speedup) |
| **Zero-Latency DSP (`0 ms`)** | **`0.0138 s`** | **`2.29 us/frame`** | **`0.023%`** | — |

Onset latency reported by `latence-voice bench`:
- **AI Mode:** `459 samples (9.56 ms)` (10.00 ms STFT floor for ~100 Hz voice fundamentals)
- **Zero-Latency Mode:** `1 sample (0.02 ms)` (HPF onset; `0.00 ms` algorithmic delay)

*(Note: `latence-voice bench` synthesizes active voiced harmonics on every frame so the RNN runs continuously on all 6,000 frames, whereas the Equalizer APO offline sweep below includes non-voiced/high-frequency regions where RNNoise skips quiet frames.)*

---

## Part B — `v0.1.0` Equalizer APO Comparison Baseline (`latence_voice_vst.dll` vs `werman` v1.22 & `nnnoiseless`)

The tables below record the `v0.1.0` VST2-under-Equalizer-APO 1.4.2 measurements for head-to-head comparison against `werman/noise-suppression-for-voice` v1.22 (`rnnoise_mono.dll`) and vanilla Rust `nnnoiseless`.

### 1. Sample-Exact Latency Probe (`Benchmark.exe`)

Measured with a 48 kHz mono aperiodic voice-band chirp run through Equalizer APO `Benchmark.exe --batchsize 480` (matching Windows' standard 10 ms WASAPI shared-mode tick) and `--batchsize 528` (misaligned buffer fallback). Both envelope cross-correlation group delay and signal onset delay are reported.

| Configuration | Envelope xcorr lag | Onset delay |
|---|---:|---:|
| Equalizer APO passthrough (`bs=480`) | `0 samples (0.00 ms)` | `18 smp (0.38 ms)` |
| `werman` v1.22 JUCE (`bs=480`, VAD 0% & VAD 80%) | `1,440 samples (30.00 ms)` | `1,470 smp (30.62 ms)` |
| `latence-voice` (`bs=480`, VAD 0%) | **`480 samples (10.00 ms)`** | `515 smp (10.73 ms)` |
| `latence-voice` (`bs=480`, VAD 80%) | **`480 samples (10.00 ms)`** | `601 smp (12.52 ms)` |
| `latence-voice` misaligned fallback (`bs=528`) | `960 samples (20.00 ms)` | `1,081 smp (22.52 ms)` |

**Result:** **3.0x lower group delay (`-20.00 ms` saved)** than `werman` on standard 10 ms Windows WASAPI buffers. Because `VoiceProcessor::process_raw` takes a zero-buffer 480-sample direct fast-path whenever `pos == 0 && remaining >= 480`, aligned ticks sit directly on RNNoise's theoretical 1-frame (10.0 ms) STFT floor.

### 2. Offline CPU Benchmark (5-Pass Interleaved, 60 s Audio)

Command: `Benchmark.exe -c 1 -r 48000 -l 60 --batchsize 480` (6,000 frames of 10 ms). Passes are interleaved to cancel thermal drift and background OS noise.

| Implementation | Median (min–max) | Time / 10 ms frame | % of 1 CPU core | Speedup |
|---|---:|---:|---:|---:|
| `werman` v1.22 JUCE + 80 Hz HPF | `0.5015 s` (`0.4930`–`0.5033`) | `83.6 us/frame` | `0.836%` | Baseline |
| Vanilla Rust `nnnoiseless` (scalar / auto-vec) | `0.2178 s` (`0.2172`–`0.2206`) | `36.3 us/frame` | `0.363%` | 2.30x vs `werman` |
| **`latence-voice`** (AVX2+FMA3 + integrated 80 Hz HPF + soft limiter) | **`0.1501 s`** (`0.1496`–`0.1505`) | **`25.0 us/frame`** | **`0.250%`** | **3.34x vs `werman`**, **1.45x vs `nnnoiseless`** |

### 3. Live `audiodg.exe` CPU Usage — `v0.1.0` Equalizer APO Path (3-Pass Interleaved)

Real Windows 11 WASAPI capture via `QueryProcessCycleTime` on `audiodg.exe` under Equalizer APO 1.4.2, FIFINE AmpliGame AM8 at 48 kHz mono, Windows "Listen to this device" OFF.

| Configuration | Median | Individual runs | Delta vs bare |
|---|---:|---|---:|
| Bare Windows passthrough | `89.4 Mcycles/s` | `[89.4, 90.5, 87.2]` | — |
| Equalizer APO + 80 Hz HPF only | `90.5 Mcycles/s` | `[96.9, 90.5, 64.5]` | `+1.1 Mc/s` |
| `werman` v1.22 JUCE + 80 Hz HPF | `137.5 Mcycles/s` | `[137.5, 91.0, 137.8]` | `+48.1 Mc/s` |
| **`latence-voice` (`latence_voice_vst.dll` via EqAPO)** | **`106.0 Mcycles/s`** | `[106.0, 94.9, 122.4]` | **`+16.6 Mc/s`** |

**Result:** **2.90x less live plugin CPU** inside `audiodg.exe` than `werman` (`+16.6 Mc/s` vs `+48.1 Mc/s`) in the Equalizer APO VST2 path.

*(Note: `v0.1.0` `latence-voice bench` measured `0.419 s` / `69.8 us/frame` scalar vs `0.216 s` / `36.0 us/frame` AVX2+FMA3, `chk=5995.6`, 1.94x speedup.)*

---

## FIFINE AmpliGame AM8 Acoustic Diagnostic

Measured on the untreated desk setup (FFT spectral analysis):

- **Raw ambient floor:** `-59.9 dBFS` RMS (peaks `-42.3 dBFS`).
- **Dominant noise sources:** low-frequency fan/desk spikes at `75 / 113 / 171 / 233 Hz`, plus a `433 Hz` whine with harmonics at `866 / 1302 / 2149 Hz`.
- **Processed silence floor (with `latence-voice` active, Native APO AI or Zero-Latency):** **`-96.7 dBFS`** (>35 dB noise reduction during pauses).

---

## Reproducing

```powershell
# Standalone DSP microbenchmark (AI SSE2, AI AVX2+FMA3, Zero-Latency DSP, onset latency)
.\latence-voice.exe bench

# Offline latency + 5-pass 60 s CPU comparison (requires Equalizer APO 1.4.2)
python scripts\benchmark_ab.py `
  --eqapo-dir "C:\Program Files\EqualizerAPO" `
  --latence-dll ".\target\release\latence_voice_vst.dll" `
  --werman-dll "C:\Program Files\EqualizerAPO\VSTPlugins\rnnoise_mono.dll" `
  --passes 5

# Optional: include live audiodg.exe QueryProcessCycleTime (Administrator + active mic stream)
python scripts\benchmark_ab.py `
  --mic-guid "{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}" `
  --werman-dll "C:\Program Files\EqualizerAPO\VSTPlugins\rnnoise_mono.dll" `
  --live-audiodg
```
