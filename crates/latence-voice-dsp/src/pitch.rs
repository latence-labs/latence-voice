// Pitch estimation with runtime-dispatched AVX2+FMA3 inner_prod & pitch_xcorr.
// Adapted from Xiph.Org CELT / RNNoise (BSD-3-Clause) and nnnoiseless (BSD-3-Clause).

use crate::{PITCH_BUF_SIZE, PITCH_FRAME_SIZE, PITCH_MAX_PERIOD, PITCH_MIN_PERIOD};

const SECOND_CHECK: [usize; 16] = [0, 0, 3, 2, 3, 2, 5, 2, 3, 2, 3, 2, 5, 2, 3, 2];

pub struct PitchFinder {
    use_avx2: bool,
    last_period: usize,
    last_gain: f32,
    pitch_buf: [f32; PITCH_BUF_SIZE / 2],
    scratch: [f32; PITCH_MAX_PERIOD + 1],
    scratch2: [f32; PITCH_FRAME_SIZE / 4],
    scratch3: [f32; (PITCH_MAX_PERIOD - 3 * PITCH_MIN_PERIOD) / 2],
}

impl PitchFinder {
    pub fn new(use_avx2: bool) -> Self {
        Self {
            use_avx2,
            last_period: 0,
            last_gain: 0.0,
            pitch_buf: [0.0; PITCH_BUF_SIZE / 2],
            scratch: [0.0; PITCH_MAX_PERIOD + 1],
            scratch2: [0.0; PITCH_FRAME_SIZE / 4],
            scratch3: [0.0; (PITCH_MAX_PERIOD - 3 * PITCH_MIN_PERIOD) / 2],
        }
    }

    pub fn reset(&mut self) {
        self.last_period = 0;
        self.last_gain = 0.0;
        self.pitch_buf.fill(0.0);
    }

    pub fn process(&mut self, input: &[f32]) -> (usize, f32) {
        pitch_downsample(self.use_avx2, input, &mut self.pitch_buf);
        let pitch_idx = PITCH_MAX_PERIOD - self.pitch_search();
        let (period, gain) = self.remove_doubling(pitch_idx);
        self.last_period = period;
        self.last_gain = gain;
        (period, gain)
    }

    fn pitch_search(&mut self) -> usize {
        let avx2 = self.use_avx2;
        let x_lp = &self.pitch_buf[(PITCH_MAX_PERIOD / 2)..];
        let y = &self.pitch_buf[..];
        let len = PITCH_FRAME_SIZE;
        let max_pitch = PITCH_MAX_PERIOD - 3 * PITCH_MIN_PERIOD;
        let x_lp4 = &mut self.scratch2[..(len / 4)];
        let y_lp4 = &mut self.scratch[..(len / 4 + max_pitch / 4)];
        let xcorr = &mut self.scratch3[..];

        for j in 0..x_lp4.len() {
            x_lp4[j] = x_lp[2 * j];
        }
        for j in 0..y_lp4.len() {
            y_lp4[j] = y[2 * j];
        }

        pitch_xcorr(avx2, x_lp4, y_lp4, &mut xcorr[0..(max_pitch / 4)]);
        let (best_pitch, second_best_pitch) =
            find_best_pitch(&xcorr[0..(max_pitch / 4)], y_lp4, len / 4);

        for i in 0..(max_pitch / 2) {
            xcorr[i] = 0.0;
            if (i as isize - 2 * best_pitch as isize).abs() > 2
                && (i as isize - 2 * second_best_pitch as isize).abs() > 2
            {
                continue;
            }
            xcorr[i] = inner_prod(avx2, x_lp, &y[i..], len / 2).max(-1.0);
        }
        let (best_pitch, _) = find_best_pitch(xcorr, y, len / 2);

        let offset: isize = if best_pitch > 0 && best_pitch < (max_pitch / 2) - 1 {
            let a = xcorr[best_pitch - 1];
            let b = xcorr[best_pitch];
            let c = xcorr[best_pitch + 1];
            if c - a > 0.7 * (b - a) {
                1
            } else if a - c > 0.7 * (b - c) {
                -1
            } else {
                0
            }
        } else {
            0
        };
        (2 * best_pitch as isize - offset) as usize
    }

    fn remove_doubling(&mut self, pitch_idx: usize) -> (usize, f32) {
        let avx2 = self.use_avx2;
        let x = &self.pitch_buf[..];
        let min_period = PITCH_MIN_PERIOD / 2;
        let max_period = PITCH_MAX_PERIOD / 2;
        let n = PITCH_FRAME_SIZE / 2;
        let t0 = (pitch_idx / 2).min(max_period - 1);
        let prev_period = self.last_period / 2;

        let yy_lookup = &mut self.scratch[..];
        let mut t = t0;

        let xx = inner_prod(avx2, &x[max_period..], &x[max_period..], n);
        let mut xy = inner_prod(avx2, &x[max_period..], &x[(max_period - t0)..], n);
        yy_lookup[0] = xx;

        let mut yy = xx;
        for i in 1..=max_period {
            yy += x[max_period - i] * x[max_period - i]
                - x[max_period + n - i] * x[max_period + n - i];
            yy_lookup[i] = yy.max(0.0);
        }

        yy = yy_lookup[t0];
        let mut best_xy = xy;
        let mut best_yy = yy;
        let g0 = pitch_gain(xy, xx, yy);
        let mut g = g0;

        for k in 2..=15 {
            let t1 = (2 * t0 + k) / (2 * k);
            if t1 < min_period {
                break;
            }
            let t1b = if k == 2 {
                if t1 + t0 > max_period {
                    t0
                } else {
                    t0 + t1
                }
            } else {
                (2 * SECOND_CHECK[k] * t0 + k) / (2 * k)
            };
            xy = inner_prod(avx2, &x[max_period..], &x[(max_period - t1)..], n);
            let xy2 = inner_prod(avx2, &x[max_period..], &x[(max_period - t1b)..], n);
            xy = (xy + xy2) * 0.5;
            yy = (yy_lookup[t1] + yy_lookup[t1b]) * 0.5;

            let g1 = pitch_gain(xy, xx, yy);
            let cont = if (t1 as isize - prev_period as isize).abs() <= 1 {
                self.last_gain
            } else if (t1 as isize - prev_period as isize).abs() <= 2 && 5 * k * k < t0 {
                self.last_gain * 0.5
            } else {
                0.0
            };

            let thresh = if t1 < 3 * min_period {
                (0.85 * g0 - cont).max(0.4)
            } else if t1 < 2 * min_period {
                (0.9 * g0 - cont).max(0.5)
            } else {
                (0.7 * g0 - cont).max(0.3)
            };
            if g1 > thresh {
                best_xy = xy;
                best_yy = yy;
                t = t1;
                g = g1;
            }
        }

        let best_xy = best_xy.max(0.0);
        let pg = if best_yy <= best_xy {
            1.0
        } else {
            best_xy / (best_yy + 1.0)
        };

        let mut xcorr = [0.0; 3];
        for k in 0..3 {
            xcorr[k] = inner_prod(avx2, &x[max_period..], &x[(max_period - (t + k - 1))..], n);
        }
        let offset: isize = if xcorr[2] - xcorr[0] > 0.7 * (xcorr[1] - xcorr[0]) {
            1
        } else if xcorr[0] - xcorr[2] > 0.7 * (xcorr[1] - xcorr[2]) {
            -1
        } else {
            0
        };

        let pg = pg.min(g);
        let t0 = (2 * t).wrapping_add(offset as usize).max(PITCH_MIN_PERIOD);
        (t0, pg)
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn inner_prod_avx2(xs: &[f32], ys: &[f32], n: usize) -> f32 {
    use core::arch::x86_64::*;
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let xp = xs.as_ptr();
    let yp = ys.as_ptr();
    let mut i = 0;
    let n16 = n & !15;
    while i < n16 {
        acc0 = _mm256_fmadd_ps(_mm256_loadu_ps(xp.add(i)), _mm256_loadu_ps(yp.add(i)), acc0);
        acc1 = _mm256_fmadd_ps(_mm256_loadu_ps(xp.add(i + 8)), _mm256_loadu_ps(yp.add(i + 8)), acc1);
        i += 16;
    }
    let n8 = n & !7;
    while i < n8 {
        acc0 = _mm256_fmadd_ps(_mm256_loadu_ps(xp.add(i)), _mm256_loadu_ps(yp.add(i)), acc0);
        i += 8;
    }
    acc0 = _mm256_add_ps(acc0, acc1);
    let hi = _mm256_extractf128_ps(acc0, 1);
    let lo = _mm256_castps256_ps128(acc0);
    let sum4 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehdup_ps(sum4);
    let sum2 = _mm_add_ps(sum4, shuf);
    let shuf2 = _mm_movehl_ps(shuf, sum2);
    let mut sum = _mm_cvtss_f32(_mm_add_ss(sum2, shuf2));
    while i < n {
        sum = (*xp.add(i)).mul_add(*yp.add(i), sum);
        i += 1;
    }
    sum
}

#[inline(always)]
fn inner_prod(use_avx2: bool, xs: &[f32], ys: &[f32], n: usize) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_avx2 {
        return unsafe { inner_prod_avx2(xs, ys, n) };
    }
    let _ = use_avx2;
    let mut sum0 = 0.0;
    let mut sum1 = 0.0;
    let mut sum2 = 0.0;
    let mut sum3 = 0.0;
    let n4 = n & !3;
    for (x, y) in xs[..n4].chunks_exact(4).zip(ys[..n4].chunks_exact(4)) {
        sum0 += x[0] * y[0];
        sum1 += x[1] * y[1];
        sum2 += x[2] * y[2];
        sum3 += x[3] * y[3];
    }
    let mut sum = sum0 + sum1 + sum2 + sum3;
    for (&x, &y) in xs[n4..n].iter().zip(&ys[n4..n]) {
        sum += x * y;
    }
    sum
}

/// 4-lag simultaneous 8-wide AVX2+FMA3 cross-correlation (32 MACs per loop iteration).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn pitch_xcorr_avx2(xs: &[f32], ys: &[f32], xcorr: &mut [f32]) {
    use core::arch::x86_64::*;
    let len = xs.len();
    let max_pitch = xcorr.len();
    let xp = xs.as_ptr();
    let yp = ys.as_ptr();
    let len8 = len & !7;

    let mut i = 0;
    let mp4 = max_pitch & !3;
    while i < mp4 {
        let mut s0 = _mm256_setzero_ps();
        let mut s1 = _mm256_setzero_ps();
        let mut s2 = _mm256_setzero_ps();
        let mut s3 = _mm256_setzero_ps();
        let mut j = 0;
        while j < len8 {
            let vx = _mm256_loadu_ps(xp.add(j));
            s0 = _mm256_fmadd_ps(vx, _mm256_loadu_ps(yp.add(i + j)), s0);
            s1 = _mm256_fmadd_ps(vx, _mm256_loadu_ps(yp.add(i + 1 + j)), s1);
            s2 = _mm256_fmadd_ps(vx, _mm256_loadu_ps(yp.add(i + 2 + j)), s2);
            s3 = _mm256_fmadd_ps(vx, _mm256_loadu_ps(yp.add(i + 3 + j)), s3);
            j += 8;
        }
        // Horizontal sum of 4 __m256 vectors via transpose
        let t0 = _mm256_hadd_ps(s0, s1);
        let t1 = _mm256_hadd_ps(s2, s3);
        let t2 = _mm256_hadd_ps(t0, t1);
        let sum4 = _mm_add_ps(_mm256_castps256_ps128(t2), _mm256_extractf128_ps(t2, 1));
        let mut tmp = [0.0f32; 4];
        _mm_storeu_ps(tmp.as_mut_ptr(), sum4);
        let (mut c0, mut c1, mut c2, mut c3) = (tmp[0], tmp[1], tmp[2], tmp[3]);
        while j < len {
            let xv = *xp.add(j);
            c0 = xv.mul_add(*yp.add(i + j), c0);
            c1 = xv.mul_add(*yp.add(i + 1 + j), c1);
            c2 = xv.mul_add(*yp.add(i + 2 + j), c2);
            c3 = xv.mul_add(*yp.add(i + 3 + j), c3);
            j += 1;
        }
        *xcorr.get_unchecked_mut(i) = c0;
        *xcorr.get_unchecked_mut(i + 1) = c1;
        *xcorr.get_unchecked_mut(i + 2) = c2;
        *xcorr.get_unchecked_mut(i + 3) = c3;
        i += 4;
    }
    while i < max_pitch {
        *xcorr.get_unchecked_mut(i) = inner_prod_avx2(xs, &ys[i..], len);
        i += 1;
    }
}

#[inline]
fn pitch_xcorr(use_avx2: bool, xs: &[f32], ys: &[f32], xcorr: &mut [f32]) {
    #[cfg(target_arch = "x86_64")]
    if use_avx2 {
        unsafe { pitch_xcorr_avx2(xs, ys, xcorr) };
        return;
    }
    let _ = use_avx2;
    let xcorr_len_4 = xcorr.len() & !3;
    let xs_len_4 = xs.len() & !3;
    for i in (0..xcorr_len_4).step_by(4) {
        let (mut c0, mut c1, mut c2, mut c3) = (0.0, 0.0, 0.0, 0.0);
        let (mut y0, mut y1, mut y2, mut y3) = (ys[i], ys[i + 1], ys[i + 2], ys[i + 3]);
        for (x, y) in xs.chunks_exact(4).zip(ys[(i + 4)..].chunks_exact(4)) {
            c0 += x[0] * y0; c1 += x[0] * y1; c2 += x[0] * y2; c3 += x[0] * y3;
            y0 = y[0];
            c0 += x[1] * y1; c1 += x[1] * y2; c2 += x[1] * y3; c3 += x[1] * y0;
            y1 = y[1];
            c0 += x[2] * y2; c1 += x[2] * y3; c2 += x[2] * y0; c3 += x[2] * y1;
            y2 = y[2];
            c0 += x[3] * y3; c1 += x[3] * y0; c2 += x[3] * y1; c3 += x[3] * y2;
            y3 = y[3];
        }
        for j in xs_len_4..xs.len() {
            c0 += xs[j] * ys[i + j];
            c1 += xs[j] * ys[i + 1 + j];
            c2 += xs[j] * ys[i + 2 + j];
            c3 += xs[j] * ys[i + 3 + j];
        }
        xcorr[i] = c0; xcorr[i + 1] = c1; xcorr[i + 2] = c2; xcorr[i + 3] = c3;
    }
    for i in xcorr_len_4..xcorr.len() {
        xcorr[i] = xs.iter().zip(&ys[i..]).map(|(&x, &y)| x * y).sum();
    }
}

fn find_best_pitch(xcorr: &[f32], ys: &[f32], len: usize) -> (usize, usize) {
    let mut best_num = -1.0;
    let mut second_best_num = -1.0;
    let mut best_den = 0.0;
    let mut second_best_den = 0.0;
    let mut best_pitch = 0;
    let mut second_best_pitch = 1;
    let mut y_sq_norm = 1.0;
    for &y in &ys[0..len] {
        y_sq_norm += y * y;
    }
    for (i, &corr) in xcorr.iter().enumerate() {
        if corr > 0.0 {
            let num = corr * corr;
            if num * second_best_den > second_best_num * y_sq_norm {
                if num * best_den > best_num * y_sq_norm {
                    second_best_num = best_num;
                    second_best_den = best_den;
                    second_best_pitch = best_pitch;
                    best_num = num;
                    best_den = y_sq_norm;
                    best_pitch = i;
                } else {
                    second_best_num = num;
                    second_best_den = y_sq_norm;
                    second_best_pitch = i;
                }
            }
        }
        y_sq_norm += ys[i + len] * ys[i + len] - ys[i] * ys[i];
        y_sq_norm = y_sq_norm.max(1.0);
    }
    (best_pitch, second_best_pitch)
}

fn lpc(lpc: &mut [f32], ac: &[f32]) {
    let p = lpc.len();
    let mut error = ac[0];
    lpc.fill(0.0);
    if ac[0] == 0.0 {
        return;
    }
    for i in 0..p {
        let mut rr = 0.0;
        for j in 0..i {
            rr += lpc[j] * ac[i - j];
        }
        rr += ac[i + 1];
        let r = -rr / error;
        lpc[i] = r;
        for j in 0..((i + 1) / 2) {
            let tmp1 = lpc[j];
            let tmp2 = lpc[i - 1 - j];
            lpc[j] = tmp1 + r * tmp2;
            lpc[i - 1 - j] = tmp2 + r * tmp1;
        }
        error -= r * r * error;
        if error < 0.001 * ac[0] {
            return;
        }
    }
}

fn fir5_in_place(xs: &mut [f32], num: &[f32]) {
    let (num0, num1, num2, num3, num4) = (num[0], num[1], num[2], num[3], num[4]);
    let (mut mem0, mut mem1, mut mem2, mut mem3, mut mem4) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for x in xs {
        let out = *x + num0 * mem0 + num1 * mem1 + num2 * mem2 + num3 * mem3 + num4 * mem4;
        mem4 = mem3;
        mem3 = mem2;
        mem2 = mem1;
        mem1 = mem0;
        mem0 = *x;
        *x = out;
    }
}

fn celt_autocorr(use_avx2: bool, x: &[f32], ac: &mut [f32]) {
    let n = x.len();
    let lag = ac.len() - 1;
    let fast_n = n - lag;
    pitch_xcorr(use_avx2, &x[0..fast_n], x, ac);
    for k in 0..ac.len() {
        let mut d = 0.0;
        for i in (k + fast_n)..n {
            d += x[i] * x[i - k];
        }
        ac[k] += d;
    }
}

fn pitch_downsample(use_avx2: bool, x: &[f32], x_lp: &mut [f32]) {
    let mut ac = [0.0; 5];
    let mut lpc_coeffs = [0.0; 4];
    let mut lpc_coeffs2 = [0.0; 5];
    for i in 1..(x.len() / 2) {
        x_lp[i] = ((x[2 * i - 1] + x[2 * i + 1]) * 0.5 + x[2 * i]) * 0.5;
    }
    x_lp[0] = (x[1] * 0.5 + x[0]) * 0.5;
    celt_autocorr(use_avx2, x_lp, &mut ac);
    ac[0] *= 1.0001;
    for i in 1..5 {
        ac[i] -= ac[i] * (0.008 * i as f32) * (0.008 * i as f32);
    }
    lpc(&mut lpc_coeffs, &ac);
    let mut tmp = 1.0;
    for i in 0..4 {
        tmp *= 0.9;
        lpc_coeffs[i] *= tmp;
    }
    lpc_coeffs2[0] = lpc_coeffs[0] + 0.8;
    lpc_coeffs2[1] = lpc_coeffs[1] + 0.8 * lpc_coeffs[0];
    lpc_coeffs2[2] = lpc_coeffs[2] + 0.8 * lpc_coeffs[1];
    lpc_coeffs2[3] = lpc_coeffs[3] + 0.8 * lpc_coeffs[2];
    lpc_coeffs2[4] = 0.8 * lpc_coeffs[3];
    fir5_in_place(x_lp, &lpc_coeffs2);
}

#[inline(always)]
fn pitch_gain(xy: f32, xx: f32, yy: f32) -> f32 {
    xy / (1.0 + xx * yy).sqrt()
}
