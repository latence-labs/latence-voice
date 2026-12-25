#!/usr/bin/env python3
"""Reproducible A/B benchmark suite for latence-voice vs werman/noise-suppression-for-voice.

Tests:
  1. Sample-exact latency probe using an aperiodic voice-band chirp
     (Equalizer APO Benchmark.exe, --batchsize 480 and --batchsize 528).
  2. Interleaved N-pass 60-second offline CPU benchmark
     (Benchmark.exe -c 1 -r 48000 -l 60 --batchsize 480).
  3. Optional live audiodg.exe QueryProcessCycleTime comparison on a real
     Windows WASAPI capture endpoint (requires Administrator + active mic stream).

Equalizer APO's Benchmark.exe reads <eqapo-dir>\\config\\config.txt directly.
This script saves a full byte-for-byte backup in memory and in a temporary file
and restores config.txt inside a try/finally block on exit or interruption.
"""

from __future__ import annotations

import argparse
import ctypes
from ctypes import wintypes
import math
import os
from pathlib import Path
import re
import statistics
import struct
import subprocess
import sys
import tempfile
import time
import wave

SAMPLE_RATE = 48_000
CHIRP_DURATION_S = 2.0
CHIRP_LEAD_SILENCE_S = 0.50
CHIRP_ACTIVE_S = 0.40
OFFLINE_SECONDS = 60
OFFLINE_FRAMES = OFFLINE_SECONDS * 100  # 10 ms frames @ 48 kHz

PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
TH32CS_SNAPPROCESS = 0x00000002


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("cntUsage", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD),
        ("th32DefaultHeapID", ctypes.POINTER(ctypes.c_ulong)),
        ("th32ModuleID", wintypes.DWORD),
        ("cntThreads", wintypes.DWORD),
        ("th32ParentProcessID", wintypes.DWORD),
        ("pcPriClassBase", ctypes.c_long),
        ("dwFlags", wintypes.DWORD),
        ("szExeFile", wintypes.WCHAR * 260),
    ]


def write_aperiodic_chirp_wav(path: Path, sample_rate: int = SAMPLE_RATE) -> int:
    """Generate a mono 16-bit PCM aperiodic voice-band chirp and return onset sample index."""
    total = int(sample_rate * CHIRP_DURATION_S)
    onset = int(sample_rate * CHIRP_LEAD_SILENCE_S)
    active = int(sample_rate * CHIRP_ACTIVE_S)

    samples = [0] * total
    f0 = 160.0
    f1 = 1_850.0
    phase1 = 0.0
    phase2 = 0.0

    for i in range(active):
        t = i / sample_rate
        u = i / active
        # Exponential sweep + subtle inharmonic modulation avoids periodic xcorr aliases.
        inst_f = f0 * ((f1 / f0) ** u) + 37.0 * math.sin(2.0 * math.pi * 11.3 * t)
        phase1 += 2.0 * math.pi * inst_f / sample_rate
        phase2 += 2.0 * math.pi * (2.03 * inst_f) / sample_rate
        # Smooth Hann-like ramp over first/last 5 ms to keep onset sharp without DC click.
        env = 1.0
        fade = int(0.005 * sample_rate)
        if i < fade:
            env = 0.5 * (1.0 - math.cos(math.pi * i / fade))
        elif i >= active - fade:
            k = active - 1 - i
            env = 0.5 * (1.0 - math.cos(math.pi * k / fade))
        amp_mod = 0.72 + 0.28 * math.sin(2.0 * math.pi * 7.1 * t)
        val = env * amp_mod * (0.60 * math.sin(phase1) + 0.25 * math.sin(phase2))
        s = max(-1.0, min(1.0, val * 0.55))
        samples[onset + i] = int(round(s * 32767.0))

    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sample_rate)
        wf.writeframes(struct.pack(f"<{total}h", *samples))

    return onset


def read_mono_wav_float(path: Path) -> list[float]:
    """Read mono 16-bit, 24-bit, or 32-bit PCM/float WAV into [-1.0, 1.0] floats."""
    with open(path, "rb") as f:
        data = f.read()

    if data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        raise ValueError(f"Not a valid RIFF/WAVE file: {path}")

    pos = 12
    audio_format = 1
    channels = 1
    sample_width = 2
    pcm_bytes = b""

    while pos + 8 <= len(data):
        chunk_id = data[pos : pos + 4]
        chunk_size = struct.unpack_from("<I", data, pos + 4)[0]
        payload = data[pos + 8 : pos + 8 + chunk_size]
        if chunk_id == b"fmt ":
            audio_format, channels, _, _, _, bits_per_sample = struct.unpack_from(
                "<HHIIHH", payload, 0
            )
            sample_width = bits_per_sample // 8
        elif chunk_id == b"data":
            pcm_bytes = payload
            break
        pos += 8 + chunk_size + (chunk_size & 1)

    if not pcm_bytes:
        raise ValueError(f"No data chunk found in WAV: {path}")

    out: list[float] = []
    frame_size = channels * sample_width
    for off in range(0, len(pcm_bytes) - frame_size + 1, frame_size):
        raw = pcm_bytes[off : off + sample_width]
        if audio_format == 3 and sample_width == 4:
            val = struct.unpack("<f", raw)[0]
        elif sample_width == 2:
            val = struct.unpack("<h", raw)[0] / 32768.0
        elif sample_width == 3:
            b = raw + (b"\xff" if raw[2] & 0x80 else b"\x00")
            val = struct.unpack("<i", b)[0] / 8388608.0
        elif sample_width == 4:
            val = struct.unpack("<i", raw)[0] / 2147483648.0
        else:
            raise ValueError(f"Unsupported WAV format={audio_format}, width={sample_width}")
        out.append(val)
    return out


def compute_envelope(samples: list[float], win: int = 24) -> list[float]:
    """Compute a short-window RMS envelope for robust group-delay cross-correlation."""
    n = len(samples)
    if n < win:
        return [abs(x) for x in samples]
    sq_prefix = [0.0] * (n + 1)
    acc = 0.0
    for i, x in enumerate(samples):
        acc += x * x
        sq_prefix[i + 1] = acc
    env = [0.0] * n
    half = win // 2
    for i in range(n):
        a = max(0, i - half)
        b = min(n, a + win)
        env[i] = math.sqrt((sq_prefix[b] - sq_prefix[a]) / max(1, b - a))
    return env


def measure_latency_samples(
    ref: list[float],
    proc: list[float],
    onset_idx: int,
    max_lag: int = 3_000,
    onset_threshold: float = 0.015,
) -> tuple[int, int]:
    """Return (envelope_xcorr_lag_samples, onset_delay_samples)."""
    ref_env = compute_envelope(ref)
    proc_env = compute_envelope(proc)

    # Search around the active chirp region for maximum envelope cross-correlation.
    start = max(0, onset_idx - 200)
    end = min(len(ref_env) - max_lag - 1, onset_idx + int(CHIRP_ACTIVE_S * SAMPLE_RATE) + 200)
    step = 1  # Sample-exact resolution.

    best_lag = 0
    best_corr = -1.0
    # Coarse search (step 16) then exact refinement (+/- 24 samples).
    coarse_best = 0
    coarse_corr = -1.0
    for lag in range(0, max_lag + 1, 16):
        s = 0.0
        for i in range(start, end, 4):
            s += ref_env[i] * proc_env[i + lag]
        if s > coarse_corr:
            coarse_corr = s
            coarse_best = lag

    lo = max(0, coarse_best - 24)
    hi = min(max_lag, coarse_best + 24)
    for lag in range(lo, hi + 1, step):
        s = 0.0
        for i in range(start, end, 2):
            s += ref_env[i] * proc_env[i + lag]
        if s > best_corr:
            best_corr = s
            best_lag = lag

    peak = max((abs(x) for x in proc[onset_idx : onset_idx + int(0.8 * SAMPLE_RATE)]), default=1.0)
    thresh = max(onset_threshold, 0.05 * peak)
    first_idx = onset_idx
    for i in range(onset_idx, len(proc)):
        if abs(proc[i]) >= thresh:
            first_idx = i
            break
    onset_delay = first_idx - onset_idx
    return best_lag, onset_delay


def parse_benchmark_seconds(stdout: str, fallback: float) -> float:
    patterns = [
        r"Processing took\s+([0-9]+(?:\.[0-9]+)?)\s*(?:s|sec|seconds)",
        r"Time needed:\s+([0-9]+(?:\.[0-9]+)?)\s*(?:s|sec|seconds)",
        r"([0-9]+(?:\.[0-9]+)?)\s*seconds",
    ]
    for pat in patterns:
        m = re.search(pat, stdout, re.IGNORECASE)
        if m:
            return float(m.group(1))
    return fallback


def run_eqapo_benchmark(
    benchmark_exe: Path,
    config_txt: Path,
    config_body: str,
    batchsize: int,
    in_wav: Path | None = None,
    out_wav: Path | None = None,
    length_s: float = OFFLINE_SECONDS,
    guid: str | None = None,
) -> tuple[float, str]:
    config_txt.write_text(config_body, encoding="utf-8")
    cmd = [
        str(benchmark_exe),
        "-c",
        "1",
        "-r",
        str(SAMPLE_RATE),
        "--batchsize",
        str(batchsize),
        "--nopause",
    ]
    if in_wav is not None:
        cmd.extend(["-i", str(in_wav)])
    else:
        cmd.extend(["-l", str(length_s)])
    if out_wav is not None:
        cmd.extend(["-o", str(out_wav)])
    if guid:
        cmd.extend(["--guid", guid])

    t0 = time.perf_counter()
    res = subprocess.run(cmd, capture_output=True, text=True, check=True)
    wall = time.perf_counter() - t0
    combined = (res.stdout or "") + "\n" + (res.stderr or "")
    elapsed = parse_benchmark_seconds(combined, wall)
    return elapsed, combined


def find_pid_by_name(exe_name: str) -> int | None:
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap == wintypes.HANDLE(-1).value:
        return None
    try:
        entry = PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        ok = kernel32.Process32FirstW(snap, ctypes.byref(entry))
        target = exe_name.lower()
        while ok:
            if entry.szExeFile.lower() == target:
                return int(entry.th32ProcessID)
            ok = kernel32.Process32NextW(snap, ctypes.byref(entry))
        return None
    finally:
        kernel32.CloseHandle(snap)


def query_process_cycles(pid: int) -> int:
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    hproc = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not hproc:
        err = ctypes.get_last_error()
        raise PermissionError(
            f"OpenProcess(audiodg.exe, pid={pid}) failed (WinError {err}). Run as Administrator."
        )
    try:
        cycles = ctypes.c_uint64(0)
        ok = kernel32.QueryProcessCycleTime(hproc, ctypes.byref(cycles))
        if not ok:
            raise OSError(f"QueryProcessCycleTime failed (WinError {ctypes.get_last_error()})")
        return int(cycles.value)
    finally:
        kernel32.CloseHandle(hproc)


def measure_audiodg_mcycles_per_sec(duration_s: float, settle_s: float = 1.5) -> float:
    pid = find_pid_by_name("audiodg.exe")
    if pid is None:
        raise RuntimeError("audiodg.exe is not running. Ensure an audio capture stream is active.")
    time.sleep(settle_s)
    c0 = query_process_cycles(pid)
    t0 = time.perf_counter()
    time.sleep(duration_s)
    c1 = query_process_cycles(pid)
    t1 = time.perf_counter()
    if c1 < c0:
        raise RuntimeError("audiodg.exe restarted during measurement window.")
    return (c1 - c0) / (t1 - t0) / 1_000_000.0


def cfg_passthrough() -> str:
    return "Device: all\n"


def cfg_hpf_only() -> str:
    return "Device: all\nFilter: ON HP Fc 80 Hz\n"


def cfg_werman(dll_path: Path, vad_pct: float) -> str:
    vad_norm = vad_pct / 100.0
    return (
        "Device: all\n"
        "Filter: ON HP Fc 80 Hz\n"
        f'VSTPlugin: Library "{dll_path}" "VAD Threshold" {vad_norm:.3f} "VAD Grace Period (ms)" 0.400 "Retroactive VAD Grace (ms)" 0.000\n'
    )


def cfg_latence(dll_path: Path, vad_pct: float, grace_ms: float = 200.0, hpf_hz: float = 80.0, gain_db: float = 4.0) -> str:
    return (
        "Device: all\n"
        f'VSTPlugin: Library "{dll_path}" '
        f'"VAD Threshold" {vad_pct / 100.0:.3f} '
        f'"Grace Period" {grace_ms / 500.0:.3f} '
        f'"HPF Cutoff" {hpf_hz / 200.0:.3f} '
        f'"Output Gain" {gain_db / 12.0:.3f}\n'
    )


def cfg_live_scoped(mic_guid: str, body_without_device: str) -> str:
    return f"Device: {mic_guid}\nStage: capture\n{body_without_device}Device: all\n"


def resolve_default_latence_dll(eqapo_dir: Path) -> Path | None:
    repo_root = Path(__file__).resolve().parent.parent
    candidates = [
        repo_root / "target" / "release" / "latence_voice_vst.dll",
        repo_root / "dist" / "latence_voice_vst.dll",
        eqapo_dir / "VSTPlugins" / "latence_voice_vst.dll",
    ]
    return next((p for p in candidates if p.exists()), None)


def resolve_default_werman_dll(eqapo_dir: Path) -> Path | None:
    candidates = [
        eqapo_dir / "VSTPlugins" / "rnnoise_mono.dll",
        eqapo_dir / "VSTPlugins" / "librnnoise_vst.dll",
    ]
    return next((p for p in candidates if p.exists()), None)


def run_latency_suite(
    benchmark_exe: Path,
    config_txt: Path,
    workdir: Path,
    latence_dll: Path,
    werman_dll: Path | None,
) -> None:
    print("\n=== Test 1: Sample-exact latency probe (48 kHz mono aperiodic voice-band chirp) ===")
    in_wav = workdir / "probe_chirp_in.wav"
    onset = write_aperiodic_chirp_wav(in_wav)
    ref = read_mono_wav_float(in_wav)

    cases: list[tuple[str, str, int]] = [
        ("Equalizer APO passthrough (bs=480)", cfg_passthrough(), 480),
    ]
    if werman_dll is not None:
        cases.extend(
            [
                ("werman v1.22 JUCE (bs=480, VAD 0%)", cfg_werman(werman_dll, 0.0), 480),
                ("werman v1.22 JUCE (bs=480, VAD 80%)", cfg_werman(werman_dll, 80.0), 480),
            ]
        )
    cases.extend(
        [
            ("latence-voice (bs=480, VAD 0%)", cfg_latence(latence_dll, 0.0), 480),
            ("latence-voice (bs=480, VAD 80%)", cfg_latence(latence_dll, 80.0), 480),
            ("latence-voice misaligned (bs=528)", cfg_latence(latence_dll, 0.0), 528),
        ]
    )

    print(f"{'Configuration':<38} | {'Envelope xcorr':>22} | {'Onset delay':>18}")
    print("-" * 84)
    for idx, (label, cfg, bs) in enumerate(cases):
        out_wav = workdir / f"probe_out_{idx}.wav"
        run_eqapo_benchmark(benchmark_exe, config_txt, cfg, batchsize=bs, in_wav=in_wav, out_wav=out_wav)
        proc = read_mono_wav_float(out_wav)
        xcorr_smp, onset_smp = measure_latency_samples(ref, proc, onset)
        print(
            f"{label:<38} | {xcorr_smp:>6} smp ({xcorr_smp / 48.0:>5.2f} ms) | "
            f"{onset_smp:>5} smp ({onset_smp / 48.0:>5.2f} ms)"
        )


def run_offline_cpu_suite(
    benchmark_exe: Path,
    config_txt: Path,
    latence_dll: Path,
    werman_dll: Path | None,
    passes: int,
) -> None:
    print(f"\n=== Test 2: {passes}-pass interleaved 60 s offline CPU (Benchmark.exe --batchsize 480) ===")
    candidates: list[tuple[str, str]] = []
    if werman_dll is not None:
        candidates.append(("werman v1.22 JUCE + 80 Hz HPF", cfg_werman(werman_dll, 80.0)))
    candidates.append(("latence-voice (AVX2+FMA3, fused HPF)", cfg_latence(latence_dll, 80.0)))

    results: dict[str, list[float]] = {name: [] for name, _ in candidates}
    for p in range(passes):
        order = candidates if p % 2 == 0 else list(reversed(candidates))
        for name, cfg in order:
            elapsed, _ = run_eqapo_benchmark(
                benchmark_exe,
                config_txt,
                cfg,
                batchsize=480,
                length_s=OFFLINE_SECONDS,
            )
            results[name].append(elapsed)
            print(f"  Pass {p + 1}/{passes} | {name:<38}: {elapsed:.4f} s")

    print("\nSummary:")
    print(f"{'Plugin':<38} | {'Median (min-max)':>24} | {'us/frame':>9} | {'% of 1 core':>11}")
    print("-" * 92)
    for name, vals in results.items():
        med = statistics.median(vals)
        us_per_frame = (med * 1e6) / OFFLINE_FRAMES
        pct_core = (med / OFFLINE_SECONDS) * 100.0
        print(
            f"{name:<38} | {med:.4f} s ({min(vals):.4f}-{max(vals):.4f}) | "
            f"{us_per_frame:>9.1f} | {pct_core:>10.3f}%"
        )


def run_live_audiodg_suite(
    config_txt: Path,
    mic_guid: str,
    latence_dll: Path,
    werman_dll: Path | None,
    passes: int,
    duration_s: float,
) -> None:
    print(
        f"\n=== Test 3: {passes}-pass interleaved live audiodg.exe QueryProcessCycleTime "
        f"({duration_s:.1f} s/sample) ==="
    )
    print("  Prerequisite: keep your capture endpoint actively streaming (e.g. Discord/OBS/test meter).")

    stages: list[tuple[str, str]] = [
        ("Bare Windows passthrough", cfg_passthrough()),
        ("Equalizer APO + 80 Hz HPF only", cfg_live_scoped(mic_guid, "Filter: ON HP Fc 80 Hz\n")),
    ]
    if werman_dll is not None:
        werman_inner = (
            "Filter: ON HP Fc 80 Hz\n"
            f'VSTPlugin: Library "{werman_dll}" "VAD Threshold" 0.800 "VAD Grace Period (ms)" 0.400 "Retroactive VAD Grace (ms)" 0.000\n'
        )
        stages.append(("werman v1.22 JUCE + 80 Hz HPF", cfg_live_scoped(mic_guid, werman_inner)))

    latence_inner = (
        f'VSTPlugin: Library "{latence_dll}" '
        '"VAD Threshold" 0.800 "Grace Period" 0.400 "HPF Cutoff" 0.400 "Output Gain" 0.333\n'
    )
    stages.append(("latence-voice (latence_voice_vst.dll)", cfg_live_scoped(mic_guid, latence_inner)))

    results: dict[str, list[float]] = {name: [] for name, _ in stages}
    for p in range(passes):
        order = stages if p % 2 == 0 else list(reversed(stages))
        for name, cfg in order:
            config_txt.write_text(cfg, encoding="utf-8")
            mcps = measure_audiodg_mcycles_per_sec(duration_s)
            results[name].append(mcps)
            print(f"  Pass {p + 1}/{passes} | {name:<38}: {mcps:.1f} Mcycles/s")

    baseline = statistics.median(results["Bare Windows passthrough"])
    print("\nSummary:")
    print(f"{'Configuration':<38} | {'Median':>12} | {'Delta vs bare':>14} | Runs")
    print("-" * 92)
    for name, vals in results.items():
        med = statistics.median(vals)
        delta = med - baseline
        runs_str = ", ".join(f"{v:.1f}" for v in vals)
        print(f"{name:<38} | {med:>8.1f} Mc/s | {delta:>+10.1f} Mc/s | [{runs_str}]")


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Reproducible A/B latency and CPU benchmark for latence-voice."
    )
    parser.add_argument(
        "--eqapo-dir",
        type=Path,
        default=Path(r"C:\Program Files\EqualizerAPO"),
        help="Equalizer APO installation directory (default: C:\\Program Files\\EqualizerAPO).",
    )
    parser.add_argument(
        "--latence-dll",
        type=Path,
        default=None,
        help="Path to latence_voice_vst.dll (auto-detected from target/release, dist, or VSTPlugins).",
    )
    parser.add_argument(
        "--werman-dll",
        type=Path,
        default=None,
        help="Optional path to werman/noise-suppression-for-voice rnnoise_mono.dll.",
    )
    parser.add_argument(
        "--mic-guid",
        type=str,
        default=None,
        help="Windows Capture endpoint GUID (e.g. {xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}) for --live-audiodg.",
    )
    parser.add_argument(
        "--passes",
        type=int,
        default=5,
        help="Number of interleaved passes for the 60 s offline CPU benchmark (default: 5).",
    )
    parser.add_argument(
        "--skip-latency",
        action="store_true",
        help="Skip the sample-exact chirp latency probe.",
    )
    parser.add_argument(
        "--skip-offline",
        action="store_true",
        help="Skip the 60 s offline Benchmark.exe CPU test.",
    )
    parser.add_argument(
        "--live-audiodg",
        action="store_true",
        help="Also run the live audiodg.exe QueryProcessCycleTime test (requires Admin + --mic-guid).",
    )
    parser.add_argument(
        "--live-passes",
        type=int,
        default=3,
        help="Number of interleaved passes for --live-audiodg (default: 3).",
    )
    parser.add_argument(
        "--live-seconds",
        type=float,
        default=10.0,
        help="Sampling duration in seconds per live audiodg.exe run (default: 10.0).",
    )
    return parser.parse_args()


def main() -> int:
    if sys.platform != "win32":
        print("Error: this benchmark requires Windows and Equalizer APO Benchmark.exe.", file=sys.stderr)
        return 1

    args = parse_args()
    eqapo_dir: Path = args.eqapo_dir
    benchmark_exe = eqapo_dir / "Benchmark.exe"
    config_txt = eqapo_dir / "config" / "config.txt"

    if not benchmark_exe.exists():
        print(f"Error: Benchmark.exe not found at {benchmark_exe}", file=sys.stderr)
        return 1

    latence_dll = args.latence_dll or resolve_default_latence_dll(eqapo_dir)
    if latence_dll is None or not latence_dll.exists():
        print(
            "Error: latence_voice_vst.dll not found. Build it or pass --latence-dll <path>.",
            file=sys.stderr,
        )
        return 1

    werman_dll = args.werman_dll or resolve_default_werman_dll(eqapo_dir)
    if werman_dll is not None and not werman_dll.exists():
        print(f"Warning: --werman-dll not found at {werman_dll}; skipping werman comparison.")
        werman_dll = None

    if args.live_audiodg and not args.mic_guid:
        print("Error: --live-audiodg requires --mic-guid {xxxxxxxx-...}.", file=sys.stderr)
        return 1

    orig_existed = config_txt.exists()
    orig_bytes = config_txt.read_bytes() if orig_existed else b""

    with tempfile.TemporaryDirectory(prefix="latence-voice-bench-") as tmp:
        workdir = Path(tmp)
        backup_copy = workdir / "config.txt.bak"
        if orig_existed:
            backup_copy.write_bytes(orig_bytes)

        print(f"Equalizer APO : {eqapo_dir}")
        print(f"latence-voice : {latence_dll} ({latence_dll.stat().st_size:,} bytes)")
        if werman_dll is not None:
            print(f"werman RNNoise: {werman_dll} ({werman_dll.stat().st_size:,} bytes)")
        else:
            print("werman RNNoise: not provided (running latence-voice only)")

        try:
            config_txt.parent.mkdir(parents=True, exist_ok=True)
            if not args.skip_latency:
                run_latency_suite(benchmark_exe, config_txt, workdir, latence_dll, werman_dll)
            if not args.skip_offline:
                run_offline_cpu_suite(benchmark_exe, config_txt, latence_dll, werman_dll, args.passes)
            if args.live_audiodg:
                run_live_audiodg_suite(
                    config_txt,
                    args.mic_guid,
                    latence_dll,
                    werman_dll,
                    args.live_passes,
                    args.live_seconds,
                )
        finally:
            try:
                if orig_existed:
                    config_txt.write_bytes(orig_bytes)
                elif config_txt.exists():
                    config_txt.unlink()
            except OSError as exc:
                print(
                    f"CRITICAL: could not restore {config_txt} ({exc}). "
                    f"Original backup saved at {backup_copy}.",
                    file=sys.stderr,
                )
                return 2

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
