// Hand-tuned runtime-dispatched AVX2+FMA3 RNN inference for Xiph RNNoise weights.
// Register-blocked i8 -> f32 FMA3 inner loops keep output accumulators in YMM registers
// with zero intermediate memory writes and zero heap allocations during inference.

use crate::util::{relu, sigmoid_approx, tansig_approx};
use std::sync::OnceLock;

const MAX_NEURONS: usize = 128;
const INPUT_SIZE: usize = 42;
const WEIGHTS_SCALE: f32 = 1.0 / 256.0;

#[derive(Clone, Copy, Debug)]
pub enum Activation {
    Tanh = 0,
    Sigmoid = 1,
    Relu = 2,
}

pub struct DenseLayer {
    pub bias: &'static [i8],
    pub input_weights: &'static [i8],
    pub nb_inputs: usize,
    pub nb_neurons: usize,
    pub activation: Activation,
}

pub struct GruLayer {
    pub bias: &'static [i8],
    pub input_weights: &'static [i8],
    pub recurrent_weights: &'static [i8],
    #[allow(dead_code)]
    pub nb_inputs: usize,
    pub nb_neurons: usize,
    pub activation: Activation,
}

pub struct RnnModel {
    pub input_dense: DenseLayer,
    pub vad_gru: GruLayer,
    pub noise_gru: GruLayer,
    pub denoise_gru: GruLayer,
    pub denoise_output: DenseLayer,
    pub vad_output: DenseLayer,
}

static DEFAULT_MODEL: OnceLock<RnnModel> = OnceLock::new();

fn to_i8(x: &'static [u8]) -> &'static [i8] {
    unsafe { core::slice::from_raw_parts(x.as_ptr() as *const i8, x.len()) }
}

impl RnnModel {
    pub fn default_static() -> &'static RnnModel {
        DEFAULT_MODEL.get_or_init(|| {
            let bytes: &'static [u8] = include_bytes!("weights.rnn");
            Self::from_static_bytes(bytes).expect("embedded weights.rnn must be valid")
        })
    }

    pub fn from_static_bytes(raw: &'static [u8]) -> Option<RnnModel> {
        let bytes = to_i8(raw);

        fn unsigned(b: i8) -> Option<usize> {
            (b >= 0).then_some(b as usize)
        }

        fn act(x: i8) -> Option<Activation> {
            match x {
                0 => Some(Activation::Tanh),
                1 => Some(Activation::Sigmoid),
                2 => Some(Activation::Relu),
                _ => None,
            }
        }

        fn read_slice(bytes: &'static [i8], len: usize) -> Option<(&'static [i8], &'static [i8])> {
            if bytes.len() >= len {
                Some((&bytes[..len], &bytes[len..]))
            } else {
                None
            }
        }

        let read_dense = |bytes: &'static [i8]| -> Option<(DenseLayer, &'static [i8])> {
            if bytes.len() < 3 {
                return None;
            }
            let nb_inputs = unsigned(bytes[0])?;
            let nb_neurons = unsigned(bytes[1])?;
            let activation = act(bytes[2])?;
            let (input_weights, bytes) = read_slice(&bytes[3..], nb_neurons * nb_inputs)?;
            let (bias, bytes) = read_slice(bytes, nb_neurons)?;
            Some((
                DenseLayer {
                    bias,
                    input_weights,
                    nb_inputs,
                    nb_neurons,
                    activation,
                },
                bytes,
            ))
        };

        let read_gru = |bytes: &'static [i8]| -> Option<(GruLayer, &'static [i8])> {
            if bytes.len() < 3 {
                return None;
            }
            let nb_inputs = unsigned(bytes[0])?;
            let nb_neurons = unsigned(bytes[1])?;
            let activation = act(bytes[2])?;
            let (input_weights, bytes) = read_slice(&bytes[3..], 3 * nb_neurons * nb_inputs)?;
            let (recurrent_weights, bytes) = read_slice(bytes, 3 * nb_neurons * nb_neurons)?;
            let (bias, bytes) = read_slice(bytes, 3 * nb_neurons)?;
            Some((
                GruLayer {
                    bias,
                    input_weights,
                    recurrent_weights,
                    nb_inputs,
                    nb_neurons,
                    activation,
                },
                bytes,
            ))
        };

        let (input_dense, bytes) = read_dense(bytes)?;
        let (vad_gru, bytes) = read_gru(bytes)?;
        let (noise_gru, bytes) = read_gru(bytes)?;
        let (denoise_gru, bytes) = read_gru(bytes)?;
        let (denoise_output, bytes) = read_dense(bytes)?;
        let (vad_output, bytes) = read_dense(bytes)?;

        if !bytes.is_empty()
            || input_dense.nb_inputs != 42
            || denoise_output.nb_neurons != 22
            || vad_output.nb_neurons != 1
            || vad_gru.nb_neurons > MAX_NEURONS
            || noise_gru.nb_neurons > MAX_NEURONS
            || denoise_gru.nb_neurons > MAX_NEURONS
        {
            return None;
        }

        Some(RnnModel {
            input_dense,
            vad_gru,
            noise_gru,
            denoise_gru,
            denoise_output,
            vad_output,
        })
    }
}

/// Scalar reference `output[j] += sum_k weights[k * stride + offset + j] * input[k]`.
#[inline]
pub(crate) fn mul_add_scalar(
    output: &mut [f32],
    input: &[f32],
    weights: &[i8],
    stride: usize,
    offset: usize,
) {
    let n = output.len();
    for (col, &inp) in weights.chunks_exact(stride).zip(input.iter()) {
        let row = &col[offset..offset + n];
        for j in 0..n {
            output[j] += row[j] as f32 * inp;
        }
    }
}

/// Hand-tuned AVX2+FMA3 kernel for exact multiples of 8 neurons (24, 48, 96) and general sizes.
/// Keeps accumulators in YMM registers across the entire input loop (zero intermediate memory stores).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
pub(crate) unsafe fn mul_add_avx2(
    output: &mut [f32],
    input: &[f32],
    weights: &[i8],
    stride: usize,
    offset: usize,
) {
    use core::arch::x86_64::*;

    let n = output.len();
    let k_len = input.len();
    let base_ptr = weights.as_ptr().add(offset);
    let out_ptr = output.as_mut_ptr();

    // Fast register-blocked specializations for RNNoise's exact layer widths (24, 48, 96)
    match n {
        24 => {
            let mut a0 = _mm256_loadu_ps(out_ptr);
            let mut a1 = _mm256_loadu_ps(out_ptr.add(8));
            let mut a2 = _mm256_loadu_ps(out_ptr.add(16));
            let mut row = base_ptr;
            for k in 0..k_len {
                let vx = _mm256_set1_ps(*input.get_unchecked(k));
                let w0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row as *const __m128i)));
                let w1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(8) as *const __m128i)));
                let w2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(16) as *const __m128i)));
                a0 = _mm256_fmadd_ps(w0, vx, a0);
                a1 = _mm256_fmadd_ps(w1, vx, a1);
                a2 = _mm256_fmadd_ps(w2, vx, a2);
                row = row.add(stride);
            }
            _mm256_storeu_ps(out_ptr, a0);
            _mm256_storeu_ps(out_ptr.add(8), a1);
            _mm256_storeu_ps(out_ptr.add(16), a2);
            return;
        }
        48 => {
            let mut a0 = _mm256_loadu_ps(out_ptr);
            let mut a1 = _mm256_loadu_ps(out_ptr.add(8));
            let mut a2 = _mm256_loadu_ps(out_ptr.add(16));
            let mut a3 = _mm256_loadu_ps(out_ptr.add(24));
            let mut a4 = _mm256_loadu_ps(out_ptr.add(32));
            let mut a5 = _mm256_loadu_ps(out_ptr.add(40));
            let mut row = base_ptr;
            for k in 0..k_len {
                let vx = _mm256_set1_ps(*input.get_unchecked(k));
                a0 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row as *const __m128i))), vx, a0);
                a1 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(8) as *const __m128i))), vx, a1);
                a2 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(16) as *const __m128i))), vx, a2);
                a3 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(24) as *const __m128i))), vx, a3);
                a4 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(32) as *const __m128i))), vx, a4);
                a5 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(40) as *const __m128i))), vx, a5);
                row = row.add(stride);
            }
            _mm256_storeu_ps(out_ptr, a0);
            _mm256_storeu_ps(out_ptr.add(8), a1);
            _mm256_storeu_ps(out_ptr.add(16), a2);
            _mm256_storeu_ps(out_ptr.add(24), a3);
            _mm256_storeu_ps(out_ptr.add(32), a4);
            _mm256_storeu_ps(out_ptr.add(40), a5);
            return;
        }
        96 => {
            // 12 YMM accumulators fit cleanly inside x86_64's 16 YMM registers!
            let mut a0 = _mm256_loadu_ps(out_ptr);
            let mut a1 = _mm256_loadu_ps(out_ptr.add(8));
            let mut a2 = _mm256_loadu_ps(out_ptr.add(16));
            let mut a3 = _mm256_loadu_ps(out_ptr.add(24));
            let mut a4 = _mm256_loadu_ps(out_ptr.add(32));
            let mut a5 = _mm256_loadu_ps(out_ptr.add(40));
            let mut a6 = _mm256_loadu_ps(out_ptr.add(48));
            let mut a7 = _mm256_loadu_ps(out_ptr.add(56));
            let mut a8 = _mm256_loadu_ps(out_ptr.add(64));
            let mut a9 = _mm256_loadu_ps(out_ptr.add(72));
            let mut a10 = _mm256_loadu_ps(out_ptr.add(80));
            let mut a11 = _mm256_loadu_ps(out_ptr.add(88));
            let mut row = base_ptr;
            for k in 0..k_len {
                let vx = _mm256_set1_ps(*input.get_unchecked(k));
                a0 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row as *const __m128i))), vx, a0);
                a1 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(8) as *const __m128i))), vx, a1);
                a2 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(16) as *const __m128i))), vx, a2);
                a3 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(24) as *const __m128i))), vx, a3);
                a4 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(32) as *const __m128i))), vx, a4);
                a5 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(40) as *const __m128i))), vx, a5);
                a6 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(48) as *const __m128i))), vx, a6);
                a7 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(56) as *const __m128i))), vx, a7);
                a8 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(64) as *const __m128i))), vx, a8);
                a9 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(72) as *const __m128i))), vx, a9);
                a10 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(80) as *const __m128i))), vx, a10);
                a11 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(88) as *const __m128i))), vx, a11);
                row = row.add(stride);
            }
            _mm256_storeu_ps(out_ptr, a0);
            _mm256_storeu_ps(out_ptr.add(8), a1);
            _mm256_storeu_ps(out_ptr.add(16), a2);
            _mm256_storeu_ps(out_ptr.add(24), a3);
            _mm256_storeu_ps(out_ptr.add(32), a4);
            _mm256_storeu_ps(out_ptr.add(40), a5);
            _mm256_storeu_ps(out_ptr.add(48), a6);
            _mm256_storeu_ps(out_ptr.add(56), a7);
            _mm256_storeu_ps(out_ptr.add(64), a8);
            _mm256_storeu_ps(out_ptr.add(72), a9);
            _mm256_storeu_ps(out_ptr.add(80), a10);
            _mm256_storeu_ps(out_ptr.add(88), a11);
            return;
        }
        22 => {
            // denoise_output (22 bands): 2x8 AVX2 + 6 scalar
            let mut a0 = _mm256_loadu_ps(out_ptr);
            let mut a1 = _mm256_loadu_ps(out_ptr.add(8));
            let mut s0 = *out_ptr.add(16);
            let mut s1 = *out_ptr.add(17);
            let mut s2 = *out_ptr.add(18);
            let mut s3 = *out_ptr.add(19);
            let mut s4 = *out_ptr.add(20);
            let mut s5 = *out_ptr.add(21);
            let mut row = base_ptr;
            for k in 0..k_len {
                let x = *input.get_unchecked(k);
                let vx = _mm256_set1_ps(x);
                a0 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row as *const __m128i))), vx, a0);
                a1 = _mm256_fmadd_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(8) as *const __m128i))), vx, a1);
                s0 = (*row.add(16) as f32).mul_add(x, s0);
                s1 = (*row.add(17) as f32).mul_add(x, s1);
                s2 = (*row.add(18) as f32).mul_add(x, s2);
                s3 = (*row.add(19) as f32).mul_add(x, s3);
                s4 = (*row.add(20) as f32).mul_add(x, s4);
                s5 = (*row.add(21) as f32).mul_add(x, s5);
                row = row.add(stride);
            }
            _mm256_storeu_ps(out_ptr, a0);
            _mm256_storeu_ps(out_ptr.add(8), a1);
            *out_ptr.add(16) = s0;
            *out_ptr.add(17) = s1;
            *out_ptr.add(18) = s2;
            *out_ptr.add(19) = s3;
            *out_ptr.add(20) = s4;
            *out_ptr.add(21) = s5;
            return;
        }
        _ => {}
    }

    // Generic fallback for any other neuron count (e.g. vad_output n=1)
    let chunks8 = n & !7;
    let mut row = base_ptr;
    for k in 0..k_len {
        let x = *input.get_unchecked(k);
        let vx = _mm256_set1_ps(x);
        let mut j = 0;
        while j < chunks8 {
            let acc = _mm256_loadu_ps(out_ptr.add(j));
            let w = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(row.add(j) as *const __m128i)));
            _mm256_storeu_ps(out_ptr.add(j), _mm256_fmadd_ps(w, vx, acc));
            j += 8;
        }
        while j < n {
            *out_ptr.add(j) = (*row.add(j) as f32).mul_add(x, *out_ptr.add(j));
            j += 1;
        }
        row = row.add(stride);
    }
}

#[inline(always)]
fn mul_add_dispatch(
    use_avx2: bool,
    output: &mut [f32],
    input: &[f32],
    weights: &[i8],
    stride: usize,
    offset: usize,
) {
    #[cfg(target_arch = "x86_64")]
    if use_avx2 {
        unsafe { mul_add_avx2(output, input, weights, stride, offset) };
        return;
    }
    let _ = use_avx2;
    mul_add_scalar(output, input, weights, stride, offset);
}

#[inline(always)]
fn copy_i8(dst: &mut [f32], src: &[i8]) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d = s as f32;
    }
}

impl DenseLayer {
    #[inline]
    fn compute(&self, use_avx2: bool, output: &mut [f32], input: &[f32]) {
        let n = self.nb_neurons;
        copy_i8(&mut output[..n], self.bias);
        mul_add_dispatch(use_avx2, &mut output[..n], input, self.input_weights, n, 0);
        match self.activation {
            Activation::Sigmoid => {
                for o in &mut output[..n] {
                    *o = sigmoid_approx(*o * WEIGHTS_SCALE);
                }
            }
            Activation::Tanh => {
                for o in &mut output[..n] {
                    *o = tansig_approx(*o * WEIGHTS_SCALE);
                }
            }
            Activation::Relu => {
                for o in &mut output[..n] {
                    *o = relu(*o * WEIGHTS_SCALE);
                }
            }
        }
    }
}

impl GruLayer {
    #[inline]
    fn compute(&self, use_avx2: bool, state: &mut [f32], input: &[f32]) {
        let mut z = [0.0f32; MAX_NEURONS];
        let mut r = [0.0f32; MAX_NEURONS];
        let mut h = [0.0f32; MAX_NEURONS];
        let n = self.nb_neurons;
        let stride = n * 3;

        // Update gate z
        copy_i8(&mut z[..n], &self.bias[..n]);
        mul_add_dispatch(use_avx2, &mut z[..n], input, self.input_weights, stride, 0);
        mul_add_dispatch(use_avx2, &mut z[..n], &state[..n], self.recurrent_weights, stride, 0);
        for v in &mut z[..n] {
            *v = sigmoid_approx(WEIGHTS_SCALE * *v);
        }

        // Reset gate r
        copy_i8(&mut r[..n], &self.bias[n..2 * n]);
        mul_add_dispatch(use_avx2, &mut r[..n], input, self.input_weights, stride, n);
        mul_add_dispatch(use_avx2, &mut r[..n], &state[..n], self.recurrent_weights, stride, n);
        for i in 0..n {
            r[i] = state[i] * sigmoid_approx(WEIGHTS_SCALE * r[i]);
        }

        // Candidate activation h
        copy_i8(&mut h[..n], &self.bias[2 * n..3 * n]);
        mul_add_dispatch(use_avx2, &mut h[..n], input, self.input_weights, stride, 2 * n);
        mul_add_dispatch(use_avx2, &mut h[..n], &r[..n], self.recurrent_weights, stride, 2 * n);

        match self.activation {
            Activation::Relu => {
                for i in 0..n {
                    let hi = relu(WEIGHTS_SCALE * h[i]);
                    state[i] = z[i] * state[i] + (1.0 - z[i]) * hi;
                }
            }
            Activation::Tanh => {
                for i in 0..n {
                    let hi = tansig_approx(WEIGHTS_SCALE * h[i]);
                    state[i] = z[i] * state[i] + (1.0 - z[i]) * hi;
                }
            }
            Activation::Sigmoid => {
                for i in 0..n {
                    let hi = sigmoid_approx(WEIGHTS_SCALE * h[i]);
                    state[i] = z[i] * state[i] + (1.0 - z[i]) * hi;
                }
            }
        }
    }
}

pub struct RnnState {
    model: &'static RnnModel,
    use_avx2: bool,
    vad_gru_state: [f32; MAX_NEURONS],
    noise_gru_state: [f32; MAX_NEURONS],
    denoise_gru_state: [f32; MAX_NEURONS],
}

impl RnnState {
    pub fn new(use_avx2: bool) -> Self {
        Self {
            model: RnnModel::default_static(),
            use_avx2,
            vad_gru_state: [0.0; MAX_NEURONS],
            noise_gru_state: [0.0; MAX_NEURONS],
            denoise_gru_state: [0.0; MAX_NEURONS],
        }
    }

    pub fn reset(&mut self) {
        self.vad_gru_state.fill(0.0);
        self.noise_gru_state.fill(0.0);
        self.denoise_gru_state.fill(0.0);
    }

    pub fn compute(&mut self, gains: &mut [f32; 22], vad: &mut [f32; 1], input: &[f32; INPUT_SIZE]) {
        let m = self.model;
        let avx2 = self.use_avx2;

        let n_in = m.input_dense.nb_neurons;
        let n_vad = m.vad_gru.nb_neurons;
        let n_noise = m.noise_gru.nb_neurons;
        let n_den = m.denoise_gru.nb_neurons;

        let mut buf = [0.0f32; MAX_NEURONS * 3];
        let mut denoise_buf = [0.0f32; MAX_NEURONS * 3];

        m.input_dense.compute(avx2, &mut buf[..n_in], input);
        m.vad_gru.compute(avx2, &mut self.vad_gru_state[..n_vad], &buf[..n_in]);
        m.vad_output.compute(avx2, vad, &self.vad_gru_state[..n_vad]);

        buf[n_in..n_in + n_vad].copy_from_slice(&self.vad_gru_state[..n_vad]);
        buf[n_in + n_vad..n_in + n_vad + INPUT_SIZE].copy_from_slice(input);
        m.noise_gru.compute(
            avx2,
            &mut self.noise_gru_state[..n_noise],
            &buf[..n_in + n_vad + INPUT_SIZE],
        );

        denoise_buf[..n_vad].copy_from_slice(&self.vad_gru_state[..n_vad]);
        denoise_buf[n_vad..n_vad + n_noise].copy_from_slice(&self.noise_gru_state[..n_noise]);
        denoise_buf[n_vad + n_noise..n_vad + n_noise + INPUT_SIZE].copy_from_slice(input);
        m.denoise_gru.compute(
            avx2,
            &mut self.denoise_gru_state[..n_den],
            &denoise_buf[..n_vad + n_noise + INPUT_SIZE],
        );
        m.denoise_output.compute(avx2, gains, &self.denoise_gru_state[..n_den]);
    }
}
