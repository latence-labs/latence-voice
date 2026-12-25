// Pre-planned realfft feature extraction and STFT overlap-add synthesis (zero locks, zero allocs/frame).
// Adapted from Xiph.Org RNNoise (BSD-3-Clause) and nnnoiseless (BSD-3-Clause).

use crate::{
    apply_window, apply_window_in_place, common, compute_band_corr, dct, interp_band_gain,
    pitch::PitchFinder, util::BIQUAD_HP, CEPS_MEM, FRAME_SIZE, FREQ_SIZE, NB_BANDS, NB_DELTA_CEPS,
    NB_FEATURES, PITCH_BUF_SIZE, WINDOW_SIZE,
};
use realfft::{num_complex::Complex32, ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::Arc;

const INPUT_MEM_LEN: usize = if FRAME_SIZE > PITCH_BUF_SIZE {
    FRAME_SIZE
} else {
    PITCH_BUF_SIZE
};

pub struct DenoiseFeatures {
    input_mem: [f32; INPUT_MEM_LEN],
    cepstral_mem: [[f32; NB_BANDS]; CEPS_MEM],
    mem_id: usize,
    mem_hp_x: [f32; 2],
    synthesis_mem: [f32; FRAME_SIZE],
    window_buf: [f32; WINDOW_SIZE],

    // Pre-planned FFT & IFFT (zero mutex / zero allocation during process_frame!)
    r2c: Arc<dyn RealToComplex<f32>>,
    c2r: Arc<dyn ComplexToReal<f32>>,
    r2c_scratch: Vec<Complex32>,
    c2r_scratch: Vec<Complex32>,

    x: [Complex32; FREQ_SIZE],
    p: [Complex32; FREQ_SIZE],
    ex: [f32; NB_BANDS],
    ep: [f32; NB_BANDS],
    exp: [f32; NB_BANDS],
    features: [f32; NB_FEATURES],

    pitch_finder: PitchFinder,
}

impl DenoiseFeatures {
    pub fn new(use_avx2: bool) -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let r2c = planner.plan_fft_forward(WINDOW_SIZE);
        let c2r = planner.plan_fft_inverse(WINDOW_SIZE);
        let r2c_scratch = r2c.make_scratch_vec();
        let c2r_scratch = c2r.make_scratch_vec();

        Self {
            input_mem: [0.0; INPUT_MEM_LEN],
            cepstral_mem: [[0.0; NB_BANDS]; CEPS_MEM],
            mem_id: 0,
            mem_hp_x: [0.0; 2],
            synthesis_mem: [0.0; FRAME_SIZE],
            window_buf: [0.0; WINDOW_SIZE],
            r2c,
            c2r,
            r2c_scratch,
            c2r_scratch,
            x: [Complex32::new(0.0, 0.0); FREQ_SIZE],
            p: [Complex32::new(0.0, 0.0); FREQ_SIZE],
            ex: [0.0; NB_BANDS],
            ep: [0.0; NB_BANDS],
            exp: [0.0; NB_BANDS],
            features: [0.0; NB_FEATURES],
            pitch_finder: PitchFinder::new(use_avx2),
        }
    }

    pub fn reset(&mut self) {
        self.input_mem.fill(0.0);
        for row in &mut self.cepstral_mem {
            row.fill(0.0);
        }
        self.mem_id = 0;
        self.mem_hp_x = [0.0; 2];
        self.synthesis_mem.fill(0.0);
        self.pitch_finder.reset();
    }

    #[inline(always)]
    pub fn features(&self) -> &[f32; NB_FEATURES] {
        &self.features
    }

    pub fn shift_and_filter_input(&mut self, input: &[f32; FRAME_SIZE]) {
        let new_idx = INPUT_MEM_LEN - FRAME_SIZE;
        self.input_mem.copy_within(FRAME_SIZE..INPUT_MEM_LEN, 0);
        BIQUAD_HP.filter(&mut self.input_mem[new_idx..], &mut self.mem_hp_x, input);
    }

    fn transform_input(
        r2c: &Arc<dyn RealToComplex<f32>>,
        scratch: &mut [Complex32],
        input_mem: &[f32; INPUT_MEM_LEN],
        lag: usize,
        window_buf: &mut [f32; WINDOW_SIZE],
        out_spec: &mut [Complex32; FREQ_SIZE],
        ex: &mut [f32; NB_BANDS],
    ) {
        let start = INPUT_MEM_LEN - WINDOW_SIZE - lag;
        apply_window(window_buf, &input_mem[start..start + WINDOW_SIZE]);
        let _ = r2c.process_with_scratch(window_buf, out_spec, scratch);

        let norm = common().wnorm;
        for c in out_spec.iter_mut() {
            c.re *= norm;
            c.im *= norm;
        }
        compute_band_corr(ex, out_spec, out_spec);
    }

    pub fn compute_frame_features(&mut self) -> bool {
        let mut ly = [0.0f32; NB_BANDS];
        let mut tmp = [0.0f32; NB_BANDS];

        Self::transform_input(
            &self.r2c,
            &mut self.r2c_scratch,
            &self.input_mem,
            0,
            &mut self.window_buf,
            &mut self.x,
            &mut self.ex,
        );

        let pitch_input = &self.input_mem[INPUT_MEM_LEN - PITCH_BUF_SIZE..];
        let (pitch_idx, _gain) = self.pitch_finder.process(pitch_input);

        Self::transform_input(
            &self.r2c,
            &mut self.r2c_scratch,
            &self.input_mem,
            pitch_idx,
            &mut self.window_buf,
            &mut self.p,
            &mut self.ep,
        );

        compute_band_corr(&mut self.exp, &self.x, &self.p);
        for i in 0..NB_BANDS {
            self.exp[i] /= (0.001 + self.ex[i] * self.ep[i]).sqrt();
        }
        dct(&mut tmp, &self.exp);
        for i in 0..NB_DELTA_CEPS {
            self.features[NB_BANDS + 2 * NB_DELTA_CEPS + i] = tmp[i];
        }

        self.features[NB_BANDS + 2 * NB_DELTA_CEPS] -= 1.3;
        self.features[NB_BANDS + 2 * NB_DELTA_CEPS + 1] -= 0.9;
        self.features[NB_BANDS + 3 * NB_DELTA_CEPS] = 0.01 * (pitch_idx as f32 - 300.0);

        let mut log_max = -2.0f32;
        let mut follow = -2.0f32;
        let mut e = 0.0f32;
        for i in 0..NB_BANDS {
            ly[i] = (1e-2 + self.ex[i])
                .log10()
                .max(log_max - 7.0)
                .max(follow - 1.5);
            log_max = log_max.max(ly[i]);
            follow = (follow - 1.5).max(ly[i]);
            e += self.ex[i];
        }

        if e < 0.04 {
            self.features.fill(0.0);
            return true;
        }

        dct(&mut self.features[..NB_BANDS], &ly);
        self.features[0] -= 12.0;
        self.features[1] -= 4.0;

        let ceps_0_idx = self.mem_id;
        let ceps_1_idx = if self.mem_id < 1 {
            CEPS_MEM + self.mem_id - 1
        } else {
            self.mem_id - 1
        };
        let ceps_2_idx = if self.mem_id < 2 {
            CEPS_MEM + self.mem_id - 2
        } else {
            self.mem_id - 2
        };

        self.cepstral_mem[ceps_0_idx].copy_from_slice(&self.features[..NB_BANDS]);
        self.mem_id += 1;
        if self.mem_id == CEPS_MEM {
            self.mem_id = 0;
        }

        let ceps_0 = &self.cepstral_mem[ceps_0_idx];
        let ceps_1 = &self.cepstral_mem[ceps_1_idx];
        let ceps_2 = &self.cepstral_mem[ceps_2_idx];
        for i in 0..NB_DELTA_CEPS {
            self.features[i] = ceps_0[i] + ceps_1[i] + ceps_2[i];
            self.features[NB_BANDS + i] = ceps_0[i] - ceps_2[i];
            self.features[NB_BANDS + NB_DELTA_CEPS + i] =
                ceps_0[i] - 2.0 * ceps_1[i] + ceps_2[i];
        }

        let mut spec_variability = 0.0f32;
        for i in 0..CEPS_MEM {
            let mut min_dist = 1e15f32;
            for j in 0..CEPS_MEM {
                if j == i {
                    continue;
                }
                let mut dist = 0.0f32;
                for k in 0..NB_BANDS {
                    let d = self.cepstral_mem[i][k] - self.cepstral_mem[j][k];
                    dist += d * d;
                }
                min_dist = min_dist.min(dist);
            }
            spec_variability += min_dist;
        }
        self.features[NB_BANDS + 3 * NB_DELTA_CEPS + 1] =
            spec_variability / CEPS_MEM as f32 - 2.1;

        false
    }

    pub fn pitch_filter(&mut self, gain: &[f32; NB_BANDS]) {
        let mut r = [0.0f32; NB_BANDS];
        let mut rf = [0.0f32; FREQ_SIZE];
        for i in 0..NB_BANDS {
            r[i] = if self.exp[i] > gain[i] {
                1.0
            } else {
                let exp_sq = self.exp[i] * self.exp[i];
                let g_sq = gain[i] * gain[i];
                exp_sq * (1.0 - g_sq) / (0.001 + g_sq * (1.0 - exp_sq))
            };
            r[i] = r[i].clamp(0.0, 1.0).sqrt();
            r[i] *= (self.ex[i] / (1e-8 + self.ep[i])).sqrt();
        }
        interp_band_gain(&mut rf, &r);
        for i in 0..FREQ_SIZE {
            self.x[i].re += self.p[i].re * rf[i];
            self.x[i].im += self.p[i].im * rf[i];
        }

        let mut new_e = [0.0f32; NB_BANDS];
        compute_band_corr(&mut new_e, &self.x, &self.x);
        for i in 0..NB_BANDS {
            r[i] = (self.ex[i] / (1e-8 + new_e[i])).sqrt();
        }
        interp_band_gain(&mut rf, &r);
        self.apply_gain(&rf);
    }

    #[inline]
    pub fn apply_gain(&mut self, gain: &[f32; FREQ_SIZE]) {
        for i in 0..FREQ_SIZE {
            self.x[i].re *= gain[i];
            self.x[i].im *= gain[i];
        }
    }

    pub fn frame_synthesis(&mut self, out: &mut [f32; FRAME_SIZE]) {
        // realfft requires DC and Nyquist imaginary parts to be strictly 0.0
        self.x[0].im = 0.0;
        self.x[FREQ_SIZE - 1].im = 0.0;
        let _ = self
            .c2r
            .process_with_scratch(&mut self.x, &mut self.window_buf, &mut self.c2r_scratch);

        // Scale by 0.5 and apply Vorbis synthesis window in a single fused pass!
        apply_window_in_place(&mut self.window_buf, 0.5);

        for i in 0..FRAME_SIZE {
            out[i] = self.window_buf[i] + self.synthesis_mem[i];
            self.synthesis_mem[i] = self.window_buf[FRAME_SIZE + i];
        }
    }
}
