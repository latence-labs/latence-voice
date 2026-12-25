# Benchmarks

All numbers below were measured directly on the reference Windows 11 system on **December 25, 2026**. The script used to reproduce the latency, offline CPU, and live `audiodg.exe` tests is in [`scripts/benchmark_ab.py`](scripts/benchmark_ab.py).

## Test Bench

| Component | Specification |
|---|---|
| CPU | Intel Core i9-10850K (10C/20T, AVX2 + FMA3) |
| GPU | NVIDIA RTX 4070 Ti |
| Motherboard | MSI MPG Z490 GAMING PLUS |
| OS | Windows 11 Pro (build 26100) |
| Microphone | FIFINE AmpliGame AM8 USB (`VID_3142&PID_A010`), 48 kHz 24-bit mono |
| Host | Equalizer APO 1.4.2 |
| Baseline plugin | `werman/noise-suppression-for-voice` v1.22 (`rnnoise_mono.dll`) |
| Date | December 25, 2026 |

---

## Binary Footprint

| Artifact | Size (bytes) | Size (MB) | Relative |
|---|---:|---:|---:|
| `latence_voice_vst.dll` | 1,216,512 | 1.16 MB | **4.17x smaller** than `werman` |
| `werman/rnnoise_mono.dll` | 5,076,480 | 4.84 MB | Baseline |
| `latence-voice.exe` (self-contained with embedded DLL) | 2,789,888 | 2.66 MB | Single-file installer + CLI |

Zero JUCE dependency, zero runtime installer dependencies, 0% GPU/VRAM usage.

---

## 1. Sample-Exact Latency Probe

Measured with a 48 kHz mono aperiodic voice-band chirp run through Equalizer APO `Benchmark.exe --batchsize 480` (matching Windows' standard 10 ms WASAPI shared-mode tick) and `--batchsize 528` (misaligned buffer fallback). Both envelope cross-correlation group delay and signal onset delay are reported.

| Configuration | Envelope xcorr lag | Onset delay |
|---|---:|---:|
| Equalizer APO passthrough (`bs=480`) | `0 samples (0.00 ms)` | `18 smp (0.38 ms)` |
| `werman` v1.22 JUCE (`bs=480`, VAD 0% & VAD 80%) | `1,440 samples (30.00 ms)` | `1,470 smp (30.62 ms)` |
| `latence-voice` (`bs=480`, VAD 0%) | **`480 samples (10.00 ms)`** | `515 smp (10.73 ms)` |
| `latence-voice` (`bs=480`, VAD 80%) | **`480 samples (10.00 ms)`** | `601 smp (12.52 ms)` |
| `latence-voice` misaligned fallback (`bs=528`) | `960 samples (20.00 ms)` | `1,081 smp (22.52 ms)` |

**Result:** **3.0x lower group delay (`-20.00 ms` saved)** than `werman` on standard 10 ms Windows WASAPI buffers. Because `VoiceProcessor::process_raw` takes a zero-buffer 480-sample direct fast-path whenever `pos == 0 && remaining >= 480`, aligned ticks sit directly on RNNoise's theoretical 1-frame (10.0 ms) STFT floor.

---

## 2. Offline CPU Benchmark (5-Pass Interleaved, 60 s Audio)

Command: `Benchmark.exe -c 1 -r 48000 -l 60 --batchsize 480` (6,000 frames of 10 ms). Passes are interleaved to cancel thermal drift and background OS noise.

| Implementation | Median (min–max) | Time / 10 ms frame | % of 1 CPU core | Speedup |
|---|---:|---:|---:|---:|
| `werman` v1.22 JUCE + 80 Hz HPF | `0.5015 s` (`0.4930`–`0.5033`) | `83.6 us/frame` | `0.836%` | Baseline |
| Vanilla Rust `nnnoiseless` (scalar / auto-vec) | `0.2178 s` (`0.2172`–`0.2206`) | `36.3 us/frame` | `0.363%` | 2.30x vs `werman` |
| **`latence-voice`** (AVX2+FMA3 + integrated 80 Hz HPF + soft limiter) | **`0.1501 s`** (`0.1496`–`0.1505`) | **`25.0 us/frame`** | **`0.250%`** | **3.34x vs `werman`**, **1.45x vs `nnnoiseless`** |

---

## 3. Built-In Standalone DSP Microbenchmark (`latence-voice bench`)

60 seconds of synthetic 48 kHz mono audio (6,000 frames of 10 ms), comparing the portable scalar/SSE2 path against the runtime-dispatched AVX2+FMA3 kernels inside the exact same binary.

| Code path | Elapsed (60 s audio) | Time / 10 ms frame | % of 1 CPU core | Checksum |
|---|---:|---:|---:|---:|
| Scalar / SSE2 fallback | `0.419 s` | `69.8 us/frame` | `0.70%` | `chk=5995.6` |
| AVX2 + FMA3 hand-tuned | `0.216 s` | `36.0 us/frame` | `0.36%` | `chk=5995.6` |

**Result:** **1.94x SIMD speedup** with an identical floating-point VAD checksum (`5995.6`).

*(Note: `latence-voice bench` synthesizes active voiced harmonics on every frame so the RNN runs continuously on all 6,000 frames, whereas the Equalizer APO offline sweep includes non-voiced/high-frequency regions where RNNoise skips quiet frames.)*

---

## 4. Live `audiodg.exe` CPU Usage (3-Pass Interleaved)

Real Windows 11 WASAPI capture via `QueryProcessCycleTime` on `audiodg.exe`, FIFINE AmpliGame AM8 at 48 kHz mono, Windows "Listen to this device" OFF.

| Configuration | Median | Individual runs | Delta vs bare |
|---|---:|---|---:|
| Bare Windows passthrough | `89.4 Mcycles/s` | `[89.4, 90.5, 87.2]` | — |
| Equalizer APO + 80 Hz HPF only | `90.5 Mcycles/s` | `[96.9, 90.5, 64.5]` | `+1.1 Mc/s` |
| `werman` v1.22 JUCE + 80 Hz HPF | `137.5 Mcycles/s` | `[137.5, 91.0, 137.8]` | `+48.1 Mc/s` |
| **`latence-voice` (`latence_voice_vst.dll`)** | **`106.0 Mcycles/s`** | `[106.0, 94.9, 122.4]` | **`+16.6 Mc/s`** |

**Result:** **2.90x less live plugin CPU** inside `audiodg.exe` than `werman` (`+16.6 Mc/s` vs `+48.1 Mc/s`), and **0.00% CPU when idle** (no capture stream open, no background daemon).

---

## 5. FIFINE AmpliGame AM8 Acoustic Diagnostic

Measured on the untreated desk setup (FFT spectral analysis):

- **Raw ambient floor:** `-59.9 dBFS` RMS (peaks `-42.3 dBFS`).
- **Dominant noise sources:** low-frequency fan/desk spikes at `75 / 113 / 171 / 233 Hz`, plus a `433 Hz` whine with harmonics at `866 / 1302 / 2149 Hz`.
- **Processed silence floor (with `latence-voice` active):** **`-96.7 dBFS`** (>35 dB noise reduction during pauses).

---

## Reproducing

```powershell
# Offline latency + 5-pass 60 s CPU comparison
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

You can also run the built-in DSP microbenchmark directly without Equalizer APO:

```powershell
.\latence-voice.exe bench
```
