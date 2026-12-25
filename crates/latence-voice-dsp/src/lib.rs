//! Ultra-low-latency pure-Rust RNNoise voice denoiser with runtime AVX2+FMA3 SIMD,
//! pre-planned FFT, zero-buffer 480-sample direct fast-path, fused 80 Hz HPF,
//! smooth VAD gate, make-up gain, and transparent soft limiter.

#![allow(clippy::needless_range_loop)]

mod features;
mod pitch;
mod rnn;
pub mod util;

use features::DenoiseFeatures;
use realfft::num_complex::Complex32;
use rnn::RnnState;
use std::sync::OnceLock;
use util::{soft_limit, FtzDazGuard, HighPass2};

pub const FRAME_SIZE_SHIFT: usize = 2;
pub const FRAME_SIZE: usize = 120 << FRAME_SIZE_SHIFT; // 480 samples = 10.0 ms @ 48 kHz
pub(crate) const WINDOW_SIZE: usize = 2 * FRAME_SIZE; // 960
pub const FREQ_SIZE: usize = FRAME_SIZE + 1; // 481

pub(crate) const PITCH_MIN_PERIOD: usize = 60;
pub(crate) const PITCH_MAX_PERIOD: usize = 768;
pub(crate) const PITCH_FRAME_SIZE: usize = 960;
pub(crate) const PITCH_BUF_SIZE: usize = PITCH_MAX_PERIOD + PITCH_FRAME_SIZE;

pub const NB_BANDS: usize = 22;
pub(crate) const CEPS_MEM: usize = 8;
pub(crate) const NB_DELTA_CEPS: usize = 6;
pub const NB_FEATURES: usize = NB_BANDS + 3 * NB_DELTA_CEPS + 2; // 42

pub const EBAND_5MS: [usize; 22] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 34, 40, 48, 60, 78, 100,
];

const PCM16_SCALE: f32 = 32768.0;
const INV_PCM16_SCALE: f32 = 1.0 / 32768.0;

pub(crate) struct CommonState {
    pub window: [f32; WINDOW_SIZE],
    pub dct_table: [f32; NB_BANDS * NB_BANDS],
    pub wnorm: f32,
}

static COMMON: OnceLock<CommonState> = OnceLock::new();

pub(crate) fn common() -> &'static CommonState {
    COMMON.get_or_init(|| {
        let pi = core::f64::consts::PI;
        let mut window = [0.0f32; WINDOW_SIZE];
        for i in 0..FRAME_SIZE {
            let s = (0.5 * pi * (i as f64 + 0.5) / FRAME_SIZE as f64).sin();
            let w = (0.5 * pi * s * s).sin() as f32;
            window[i] = w;
            window[WINDOW_SIZE - i - 1] = w;
        }
        let wnorm = 1.0f32 / window.iter().map(|x| x * x).sum::<f32>();

        let mut dct_table = [0.0f32; NB_BANDS * NB_BANDS];
        let scale = (2.0 / NB_BANDS as f64).sqrt();
        for i in 0..NB_BANDS {
            for j in 0..NB_BANDS {
                let mut v = ((i as f64 + 0.5) * j as f64 * pi / NB_BANDS as f64).cos() * scale;
                if j == 0 {
                    v *= 0.5f64.sqrt();
                }
                dct_table[i * NB_BANDS + j] = v as f32;
            }
        }
        CommonState {
            window,
            dct_table,
            wnorm,
        }
    })
}

#[inline]
pub(crate) fn compute_band_corr(out: &mut [f32; NB_BANDS], x: &[Complex32; FREQ_SIZE], p: &[Complex32; FREQ_SIZE]) {
    out.fill(0.0);
    for i in 0..(NB_BANDS - 1) {
        let band_size = (EBAND_5MS[i + 1] - EBAND_5MS[i]) << FRAME_SIZE_SHIFT;
        let inv_band = 1.0 / band_size as f32;
        let base = EBAND_5MS[i] << FRAME_SIZE_SHIFT;
        for j in 0..band_size {
            let frac = j as f32 * inv_band;
            let idx = base + j;
            let corr = x[idx].re * p[idx].re + x[idx].im * p[idx].im;
            out[i] += (1.0 - frac) * corr;
            out[i + 1] += frac * corr;
        }
    }
    out[0] *= 2.0;
    out[NB_BANDS - 1] *= 2.0;
}

#[inline]
pub(crate) fn interp_band_gain(out: &mut [f32; FREQ_SIZE], band_e: &[f32; NB_BANDS]) {
    out.fill(0.0);
    for i in 0..(NB_BANDS - 1) {
        let band_size = (EBAND_5MS[i + 1] - EBAND_5MS[i]) << FRAME_SIZE_SHIFT;
        let inv_band = 1.0 / band_size as f32;
        let base = EBAND_5MS[i] << FRAME_SIZE_SHIFT;
        let b0 = band_e[i];
        let db = band_e[i + 1] - b0;
        for j in 0..band_size {
            out[base + j] = b0 + (j as f32 * inv_band) * db;
        }
    }
}

#[inline]
pub(crate) fn dct(out: &mut [f32], x: &[f32; NB_BANDS]) {
    let c = common();
    for i in 0..NB_BANDS {
        let mut sum = 0.0f32;
        for j in 0..NB_BANDS {
            sum = x[j].mul_add(c.dct_table[j * NB_BANDS + i], sum);
        }
        out[i] = sum;
    }
}

#[inline]
pub(crate) fn apply_window(output: &mut [f32; WINDOW_SIZE], input: &[f32]) {
    let w = &common().window;
    for i in 0..WINDOW_SIZE {
        output[i] = input[i] * w[i];
    }
}

#[inline]
pub(crate) fn apply_window_in_place(xs: &mut [f32; WINDOW_SIZE], scale: f32) {
    let w = &common().window;
    for i in 0..WINDOW_SIZE {
        xs[i] *= w[i] * scale;
    }
}

/// Detect AVX2 + FMA3 support once at runtime.
pub fn has_avx2_fma() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Core 480-sample frame RNNoise denoiser.
pub struct DenoiseState {
    lastg: [f32; NB_BANDS],
    rnn: RnnState,
    feat: DenoiseFeatures,
    use_avx2: bool,
}

impl DenoiseState {
    pub const FRAME_SIZE: usize = FRAME_SIZE;

    pub fn new() -> Box<Self> {
        Self::with_simd(has_avx2_fma())
    }

    pub fn with_simd(use_avx2: bool) -> Box<Self> {
        Box::new(Self {
            lastg: [0.0; NB_BANDS],
            rnn: RnnState::new(use_avx2),
            feat: DenoiseFeatures::new(use_avx2),
            use_avx2,
        })
    }

    pub fn is_avx2_enabled(&self) -> bool {
        self.use_avx2
    }

    pub fn reset(&mut self) {
        self.lastg.fill(0.0);
        self.rnn.reset();
        self.feat.reset();
    }

    /// Denoise one 480-sample frame (48 kHz mono, PCM16-scaled `[-32768.0, 32767.0]`).
    /// Returns voice activity probability in `[0.0, 1.0]`.
    pub fn process_frame(&mut self, output: &mut [f32; FRAME_SIZE], input: &[f32; FRAME_SIZE]) -> f32 {
        let mut g = [0.0f32; NB_BANDS];
        let mut gf = [1.0f32; FREQ_SIZE];
        let mut vad_prob = [0.0f32; 1];

        self.feat.shift_and_filter_input(input);
        let silence = self.feat.compute_frame_features();
        if !silence {
            self.rnn.compute(&mut g, &mut vad_prob, self.feat.features());
            self.feat.pitch_filter(&g);
            for i in 0..NB_BANDS {
                g[i] = g[i].max(0.6 * self.lastg[i]);
                self.lastg[i] = g[i];
            }
            interp_band_gain(&mut gf, &g);
            self.feat.apply_gain(&gf);
        }

        self.feat.frame_synthesis(output);
        vad_prob[0]
    }
}

/// Processing mode selectable live (zero restart):
/// - `Ai10ms` (0): RNNoise AVX2+FMA3 spectral denoiser + VAD gate + HPF + soft limiter (10.00 ms group delay)
/// - `ZeroLatency0ms` (1): Pure time-domain HPF + hysteresis noise gate + soft limiter (0.00 ms / 0 samples delay)
/// - `Bypass` (2): Direct bit-transparent passthrough (0.00 ms delay)
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessingMode {
    Ai10ms = 0,
    ZeroLatency0ms = 1,
    Bypass = 2,
}

impl ProcessingMode {
    #[inline]
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::ZeroLatency0ms,
            2 => Self::Bypass,
            _ => Self::Ai10ms,
        }
    }
}

pub const LIVE_PARAMS_MAGIC: u32 = 0x4C56_5032; // "LVP2"
pub const LIVE_PARAMS_PATH: &str = r"C:\ProgramData\LatenceVoice\params.bin";
pub const APO_CLSID_STR: &str = "{7A41E9C0-4C4E-4B1B-9F2A-8E5D1A70C301}";

/// Lock-free 64-byte shared-memory parameter block exchanged between `latence-voice.exe`
/// (or the Latence UI) and the native `latence_voice_apo.dll` inside `audiodg.exe`.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug)]
pub struct LiveParams {
    pub magic: u32,
    pub seq: u32,
    pub mode: u32,          // 0 = AI 10 ms, 1 = Zero-Latency 0 ms, 2 = Bypass
    pub vad_threshold: f32, // 0.0..1.0 (default 0.80)
    pub grace_ms: f32,      // 0.0..500.0 (default 200.0)
    pub hpf_hz: f32,        // 0.0..200.0 (default 80.0)
    pub gain_db: f32,       // 0.0..12.0 (default 4.0)
    pub _reserved: [u32; 9],
}

impl Default for LiveParams {
    fn default() -> Self {
        Self {
            magic: LIVE_PARAMS_MAGIC,
            seq: 2,
            mode: ProcessingMode::Ai10ms as u32,
            vad_threshold: 0.80,
            grace_ms: 200.0,
            hpf_hz: 80.0,
            gain_db: 4.0,
            _reserved: [0; 9],
        }
    }
}

/// Read current `LiveParams` from `path`, falling back to `LiveParams::default()`.
pub fn read_live_params(path: &std::path::Path) -> LiveParams {
    let Ok(bytes) = std::fs::read(path) else {
        return LiveParams::default();
    };
    if bytes.len() < core::mem::size_of::<LiveParams>() {
        return LiveParams::default();
    }
    let lp = unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const LiveParams) };
    if lp.magic == LIVE_PARAMS_MAGIC {
        lp
    } else {
        LiveParams::default()
    }
}

/// Atomically publish `LiveParams` to `path` WITHOUT truncating the file (Windows forbids
/// truncating files mapped via `MapViewOfFile` in `audiodg.exe` — error 1224).
/// Bumps `seq` to the next even number so mapped APO readers hot-reload on the very next 10 ms tick!
pub fn write_live_params(path: &std::path::Path, params: &LiveParams) -> std::io::Result<LiveParams> {
    use std::io::{Read, Seek, SeekFrom, Write};

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)?;

    // Read previous seq if already initialized
    let mut prev_seq = 0u32;
    let mut old_buf = [0u8; 64];
    if f.read_exact(&mut old_buf).is_ok() {
        let old = unsafe { core::ptr::read_unaligned(old_buf.as_ptr() as *const LiveParams) };
        if old.magic == LIVE_PARAMS_MAGIC {
            prev_seq = old.seq;
        }
    }

    let next_even = (prev_seq & !1).wrapping_add(2);
    let next_even = if next_even == 0 { 2 } else { next_even };

    let mut out = *params;
    out.magic = LIVE_PARAMS_MAGIC;
    out.seq = next_even;

    let bytes = unsafe {
        core::slice::from_raw_parts(
            &out as *const LiveParams as *const u8,
            core::mem::size_of::<LiveParams>(),
        )
    };
    f.seek(SeekFrom::Start(0))?;
    f.write_all(bytes)?;
    f.flush()?;
    Ok(out)
}

/// Complete real-time mono voice processor with two live-switchable modes:
/// - **AI 10 ms (`ProcessingMode::Ai10ms`)**: Fused 80 Hz HPF + AVX2+FMA3 RNNoise (zero-buffer 480-sample fast-path) + smooth VAD gate + make-up gain + soft limiter
/// - **Zero-Latency 0 ms (`ProcessingMode::ZeroLatency0ms`)**: Pure time-domain HPF + fast hysteresis noise gate + make-up gain + soft limiter (exact 0-sample delay!)
pub struct VoiceProcessor {
    denoiser: Box<DenoiseState>,
    hpf: HighPass2,
    sample_rate: f32,

    // Parameters (normalized [0.0, 1.0] + mode)
    pub mode: ProcessingMode,
    pub vad_threshold: f32, // 0.00..1.00 (default 0.80 = 80% VAD / -34.4 dBFS gate open)
    pub grace_param: f32,   // 0.00..1.00 -> 0..500 ms (default 0.40 = 200 ms)
    pub hpf_param: f32,     // 0.00..1.00 -> 0..200 Hz (default 0.40 = 80 Hz)
    pub gain_param: f32,    // 0.00..1.00 -> 0..+12 dB (default 0.333 = +4.0 dB)

    // Precomputed coefficients
    output_gain_lin: f32,
    attack_coeff: f32,
    release_coeff: f32,
    zl_env_atk: f32,
    zl_env_rel: f32,
    zl_gate_atk: f32,
    zl_gate_rel: f32,
    zl_open_lin: f32,
    zl_close_lin: f32,
    zl_hold_samples_max: u32,

    // Fixed frame buffers (zero heap allocation in audio loop)
    in_buf: [f32; FRAME_SIZE],
    out_buf: [f32; FRAME_SIZE],
    pos: usize,

    // Smooth AI VAD gate state
    grace_frames_left: u32,
    gate_target: f32,
    gate_gain: f32,

    // Zero-latency time-domain noise gate state
    zl_env: f32,
    zl_open: bool,
    zl_hold_left: u32,
    zl_gain: f32,
}

impl VoiceProcessor {
    pub fn new() -> Self {
        let sr = 48_000.0;
        let mut p = Self {
            denoiser: DenoiseState::new(),
            hpf: HighPass2::new(80.0, sr),
            sample_rate: sr,
            mode: ProcessingMode::Ai10ms,
            vad_threshold: 0.80,
            grace_param: 0.40,      // 200 ms
            hpf_param: 0.40,        // 80 Hz
            gain_param: 4.0 / 12.0, // +4.0 dB broadcast make-up gain
            output_gain_lin: 1.0,
            attack_coeff: 0.0,
            release_coeff: 0.0,
            zl_env_atk: 0.0,
            zl_env_rel: 0.0,
            zl_gate_atk: 0.0,
            zl_gate_rel: 0.0,
            zl_open_lin: 0.0,
            zl_close_lin: 0.0,
            zl_hold_samples_max: 0,
            in_buf: [0.0; FRAME_SIZE],
            out_buf: [0.0; FRAME_SIZE],
            pos: 0,
            grace_frames_left: 0,
            gate_target: 0.0,
            gate_gain: 0.0,
            zl_env: 0.0,
            zl_open: false,
            zl_hold_left: 0,
            zl_gain: 0.0,
        };
        p.update_coeffs();
        p
    }

    pub fn apply_live_params(&mut self, lp: &LiveParams) {
        let next_mode = ProcessingMode::from_u32(lp.mode);
        if next_mode != self.mode {
            // Reset internal buffers cleanly on mode switch to prevent stale audio clicks
            self.pos = 0;
            self.in_buf.fill(0.0);
            self.out_buf.fill(0.0);
            self.mode = next_mode;
        }
        self.vad_threshold = lp.vad_threshold.clamp(0.0, 1.0);
        self.grace_param = (lp.grace_ms / 500.0).clamp(0.0, 1.0);
        self.hpf_param = (lp.hpf_hz / 200.0).clamp(0.0, 1.0);
        self.gain_param = (lp.gain_db / 12.0).clamp(0.0, 1.0);
        self.update_coeffs();
    }

    pub fn is_avx2_enabled(&self) -> bool {
        self.denoiser.is_avx2_enabled()
    }

    pub fn set_sample_rate(&mut self, sr: f32) {
        if sr > 0.0 {
            self.sample_rate = sr;
            self.update_coeffs();
        }
    }

    pub fn update_coeffs(&mut self) {
        self.hpf.set_cutoff(self.hpf_param * 200.0, self.sample_rate);
        let gain_db = self.gain_param * 12.0;
        self.output_gain_lin = 10.0f32.powf(gain_db * 0.05);
        self.attack_coeff = 1.0 - (-1.0 / (0.002 * self.sample_rate)).exp();
        self.release_coeff = 1.0 - (-1.0 / (0.025 * self.sample_rate)).exp();

        // Zero-latency time-domain gate coefficients:
        // vad_threshold [0..1] maps open threshold to [-60..-28 dBFS] (default 0.80 -> -34.4 dBFS),
        // with 6 dB hysteresis below open threshold so word tails never chatter.
        let open_db = -60.0 + self.vad_threshold.clamp(0.0, 1.0) * 32.0;
        let close_db = open_db - 6.0;
        self.zl_open_lin = 10.0f32.powf(open_db * 0.05);
        self.zl_close_lin = 10.0f32.powf(close_db * 0.05);
        self.zl_env_atk = 1.0 - (-1.0 / (0.0005 * self.sample_rate)).exp(); // 0.5 ms fast peak attack
        self.zl_env_rel = 1.0 - (-1.0 / (0.030 * self.sample_rate)).exp();  // 30 ms smooth envelope release
        self.zl_gate_atk = 1.0 - (-1.0 / (0.0015 * self.sample_rate)).exp(); // 1.5 ms click-free gate open
        self.zl_gate_rel = 1.0 - (-1.0 / (0.050 * self.sample_rate)).exp();  // 50 ms natural fade-out
        self.zl_hold_samples_max = ((self.grace_param * 0.500) * self.sample_rate).round() as u32;
    }

    pub fn reset(&mut self) {
        self.denoiser.reset();
        self.hpf.reset();
        self.in_buf.fill(0.0);
        self.out_buf.fill(0.0);
        self.pos = 0;
        self.grace_frames_left = 0;
        self.gate_target = 0.0;
        self.gate_gain = 0.0;
        self.zl_env = 0.0;
        self.zl_open = false;
        self.zl_hold_left = 0;
        self.zl_gain = 0.0;
    }

    #[inline(always)]
    fn update_vad_gate(&mut self, vad: f32, grace_frames_max: u32) {
        if self.vad_threshold <= 0.001 {
            self.gate_target = 1.0;
            self.gate_gain = 1.0;
        } else if vad >= self.vad_threshold {
            self.grace_frames_left = grace_frames_max;
            self.gate_target = 1.0;
        } else if self.grace_frames_left > 0 {
            self.grace_frames_left -= 1;
            self.gate_target = 1.0;
        } else {
            self.gate_target = 0.0;
        }
    }

    /// Pure time-domain zero-latency path: EXACTLY 0 samples (0.00 ms) algorithmic delay.
    /// Fused 2nd-order Butterworth HPF + hysteresis noise gate + make-up gain + soft limiter.
    unsafe fn process_zero_latency_raw(&mut self, in_ptr: *const f32, out_ptr: *mut f32, n: usize) {
        let _ftz = FtzDazGuard::enter();
        let gain_lin = self.output_gain_lin;
        let gate_disabled = self.vad_threshold <= 0.001;
        let env_atk = self.zl_env_atk;
        let env_rel = self.zl_env_rel;
        let g_atk = self.zl_gate_atk;
        let g_rel = self.zl_gate_rel;
        let open_th = self.zl_open_lin;
        let close_th = self.zl_close_lin;
        let hold_max = self.zl_hold_samples_max;

        let mut env = self.zl_env;
        let mut is_open = self.zl_open;
        let mut hold_left = self.zl_hold_left;
        let mut g = self.zl_gain;

        for i in 0..n {
            let x = self.hpf.process(*in_ptr.add(i));
            if gate_disabled {
                *out_ptr.add(i) = soft_limit(x * gain_lin);
                continue;
            }

            let ax = x.abs();
            let ec = if ax > env { env_atk } else { env_rel };
            env += ec * (ax - env);

            if env >= open_th {
                is_open = true;
                hold_left = hold_max;
            } else if is_open {
                if env >= close_th {
                    hold_left = hold_max;
                } else if hold_left > 0 {
                    hold_left -= 1;
                } else {
                    is_open = false;
                }
            }

            let target = if is_open { 1.0 } else { 0.0 };
            let gc = if target > g { g_atk } else { g_rel };
            g += gc * (target - g);
            if g < 1e-6 && !is_open {
                g = 0.0;
            }
            *out_ptr.add(i) = soft_limit(x * gain_lin * g);
        }

        self.zl_env = env;
        self.zl_open = is_open;
        self.zl_hold_left = hold_left;
        self.zl_gain = g;
    }

    /// Process arbitrary mono buffer (safe for in-place `in_ptr == out_ptr`!).
    /// Dispatches cleanly between `Ai10ms` (10.00 ms zero-buffer fast-path),
    /// `ZeroLatency0ms` (0.00 ms time-domain DSP), and `Bypass` (bit-exact passthrough).
    pub unsafe fn process_raw(&mut self, in_ptr: *const f32, out_ptr: *mut f32, n: usize) {
        match self.mode {
            ProcessingMode::Bypass => {
                if in_ptr != out_ptr as *const f32 {
                    core::ptr::copy_nonoverlapping(in_ptr, out_ptr, n);
                }
                return;
            }
            ProcessingMode::ZeroLatency0ms => {
                self.process_zero_latency_raw(in_ptr, out_ptr, n);
                return;
            }
            ProcessingMode::Ai10ms => {}
        }

        let _ftz = FtzDazGuard::enter();
        let grace_frames_max = ((self.grace_param * 500.0) / 10.0).round() as u32;
        let atk = self.attack_coeff;
        let rel = self.release_coeff;
        let out_scale = INV_PCM16_SCALE * self.output_gain_lin;

        let mut i = 0;

        // ZERO-BUFFER FAST-PATH: when aligned (pos == 0) and at least 480 samples available,
        // process directly and emit immediately -> 0 extra frame delay (10.0 ms total STFT floor!).
        while self.pos == 0 && (n - i) >= FRAME_SIZE {
            for k in 0..FRAME_SIZE {
                let x = self.hpf.process(*in_ptr.add(i + k));
                self.in_buf[k] = x * PCM16_SCALE;
            }
            let vad = self.denoiser.process_frame(&mut self.out_buf, &self.in_buf);
            self.update_vad_gate(vad, grace_frames_max);

            let target = self.gate_target;
            let coeff = if target > self.gate_gain { atk } else { rel };
            let mut g = self.gate_gain;
            for k in 0..FRAME_SIZE {
                g += coeff * (target - g);
                let y = soft_limit(self.out_buf[k] * out_scale * g);
                *out_ptr.add(i + k) = y;
            }
            self.gate_gain = g;
            i += FRAME_SIZE;
        }

        // UNALIGNED FALLBACK (e.g. 528, 256, 128-sample host blocks): seamless ring buffer.
        while i < n {
            let x = self.hpf.process(*in_ptr.add(i));
            self.in_buf[self.pos] = x * PCM16_SCALE;
            let denoised = self.out_buf[self.pos] * out_scale;
            self.pos += 1;

            let target = self.gate_target;
            let coeff = if target > self.gate_gain { atk } else { rel };
            self.gate_gain += coeff * (target - self.gate_gain);
            *out_ptr.add(i) = soft_limit(denoised * self.gate_gain);

            if self.pos == FRAME_SIZE {
                self.pos = 0;
                let vad = self.denoiser.process_frame(&mut self.out_buf, &self.in_buf);
                self.update_vad_gate(vad, grace_frames_max);
            }
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avx2_matches_scalar_reference() {
        let mut s_scalar = DenoiseState::with_simd(false);
        let mut s_avx2 = DenoiseState::with_simd(has_avx2_fma());

        let mut max_err = 0.0f32;
        let mut max_vad_err = 0.0f32;
        for frame_idx in 0..30 {
            let mut input = [0.0f32; FRAME_SIZE];
            for k in 0..FRAME_SIZE {
                let t = (frame_idx * FRAME_SIZE + k) as f32 / 48_000.0;
                input[k] = 5000.0 * (2.0 * core::f32::consts::PI * 180.0 * t).sin()
                    + 2500.0 * (2.0 * core::f32::consts::PI * 360.0 * t).sin()
                    + 300.0 * ((k as f32 * 13.7).sin());
            }
            let mut o1 = [0.0f32; FRAME_SIZE];
            let mut o2 = [0.0f32; FRAME_SIZE];
            let v1 = s_scalar.process_frame(&mut o1, &input);
            let v2 = s_avx2.process_frame(&mut o2, &input);
            max_vad_err = max_vad_err.max((v1 - v2).abs());
            for k in 0..FRAME_SIZE {
                max_err = max_err.max((o1[k] - o2[k]).abs());
            }
        }
        assert!(max_vad_err < 1e-4, "VAD mismatch: {max_vad_err}");
        assert!(max_err < 0.05, "Sample mismatch (PCM16 scale): {max_err}");
    }

    #[test]
    fn fast_path_has_single_frame_stft_latency() {
        let mut proc = VoiceProcessor::new();
        proc.vad_threshold = 0.0;
        proc.hpf_param = 0.0;
        proc.gain_param = 0.0;
        proc.update_coeffs();

        let sr = 48_000usize;
        let onset = 24_000usize; // 500 ms (exact multiple of 480)
        let mut sig = vec![0.0f32; sr];
        for i in onset..sr {
            let tt = (i - onset) as f32 / sr as f32;
            sig[i] = 0.25 * (2.0 * core::f32::consts::PI * 180.0 * tt).sin()
                + 0.15 * (2.0 * core::f32::consts::PI * 360.0 * tt).sin();
        }
        let mut out = vec![0.0f32; sr];
        for chunk_start in (0..sr).step_by(FRAME_SIZE) {
            unsafe {
                proc.process_raw(
                    sig.as_ptr().add(chunk_start),
                    out.as_mut_ptr().add(chunk_start),
                    FRAME_SIZE,
                );
            }
        }
        let first_idx = out
            .iter()
            .position(|&v| v.abs() > 0.01)
            .expect("signal must emerge");
        let onset_delay = first_idx - onset;
        assert!(
            onset_delay <= 500,
            "Expected <= 10.4 ms (~480 samples) onset latency on aligned 480-sample fast-path, got {onset_delay} samples"
        );
    }

    #[test]
    fn zero_latency_mode_has_zero_sample_delay_and_gates_noise() {
        let mut proc = VoiceProcessor::new();
        proc.mode = ProcessingMode::ZeroLatency0ms;
        proc.vad_threshold = 0.80; // -34.4 dBFS open threshold
        proc.hpf_param = 0.40;     // 80 Hz HPF
        proc.gain_param = 0.0;     // 0 dB
        proc.update_coeffs();

        // 1. Ambient noise at -50 dBFS (0.00316) must stay completely gated
        let noise = vec![0.002f32; FRAME_SIZE * 10];
        let mut out_noise = vec![0.0f32; noise.len()];
        unsafe { proc.process_raw(noise.as_ptr(), out_noise.as_mut_ptr(), noise.len()) };
        let max_noise = out_noise.iter().fold(0.0f32, |a, &b| a.max(b.abs()));
        assert!(max_noise < 1e-4, "Noise floor leaked through zero-latency gate: {max_noise}");

        // 2. Step voice signal (-12 dBFS = 0.25) with gate off must appear on sample 0 (EXACT 0-sample delay!)
        proc.vad_threshold = 0.0;
        proc.update_coeffs();
        let mut sig = vec![0.0f32; 960];
        let onset = 480usize;
        for i in onset..960 {
            let tt = (i - onset) as f32 / 48_000.0;
            sig[i] = 0.25 * (2.0 * core::f32::consts::PI * 1000.0 * tt).sin();
        }
        let mut out = vec![0.0f32; 960];
        unsafe { proc.process_raw(sig.as_ptr(), out.as_mut_ptr(), 960) };
        let first_idx = out.iter().position(|&v| v.abs() > 0.01).expect("signal must emerge");
        assert!(
            first_idx - onset <= 2,
            "Expected 0-sample latency in ZeroLatency0ms mode, got {} samples",
            first_idx - onset
        );
    }
}
