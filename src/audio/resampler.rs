//! High-quality band-limited sinc resampler with a fixed polyphase table.
//!
//! Replaces the old linear interpolation (D-01). Only used when the source
//! rate differs from the output rate (§6.6).
//!
//! * Kernel: windowed sinc with a 4-term Blackman-Harris window; the cutoff is
//!   scaled by `min(1, out/in)` so downsampling is properly anti-aliased.
//! * Phases: fixed table of `P+1` fractional phases (linear interpolation
//!   between neighbouring rows for `high`, nearest row for `medium`).
//! * Timeline: zero-phase in the output timeline (output sample `n` sits at
//!   input time `n * src / dst`), with `H` frames of lookahead. At end of
//!   stream [`SincResampler::flush`] emits the remaining lookahead using the
//!   zero-padded tail, so the total frame count is
//!   `round(input_frames * dst / src)` — no swallowed tail, no drift.
//! * State carries across arbitrary input chunk boundaries.

use std::f64::consts::PI;

use crate::config::ResamplerQuality;

const BH_A0: f64 = 0.35875;
const BH_A1: f64 = 0.48829;
const BH_A2: f64 = 0.14128;
const BH_A3: f64 = 0.01168;

fn kernel(d: f64, cutoff: f64, h: f64) -> f64 {
    if d.abs() >= h {
        return 0.0;
    }
    let x = cutoff * d;
    let sinc = if x.abs() < 1e-12 {
        1.0
    } else {
        let px = PI * x;
        px.sin() / px
    };
    let u = PI * d / h;
    let w = BH_A0 + BH_A1 * u.cos() + BH_A2 * (2.0 * u).cos() + BH_A3 * (3.0 * u).cos();
    cutoff * sinc * w
}

fn build_table(cutoff: f64, h: i64, phases: usize) -> Vec<f32> {
    let taps = (2 * h) as usize;
    let mut table = vec![0.0f32; (phases + 1) * taps];
    for p in 0..=phases {
        let frac = p as f64 / phases as f64;
        let row = &mut table[p * taps..(p + 1) * taps];
        let mut sum = 0.0f64;
        for (j, slot) in row.iter_mut().enumerate() {
            let k = j as i64 - (h - 1); // k in [-H+1, H]
            let d = k as f64 - frac;
            let v = kernel(d, cutoff, h as f64);
            *slot = v as f32;
            sum += v;
        }
        if sum.abs() > 1e-12 {
            for s in row.iter_mut() {
                *s = ((*s as f64) / sum) as f32;
            }
        }
    }
    table
}

/// Fixed-phase windowed-sinc resampler (2-channel interleaved frames).
pub struct SincResampler {
    src_rate: u32,
    dst_rate: u32,
    step: f64, // input frames per output frame
    half_width: i64,
    taps: usize,
    phases: usize,
    table: Vec<f32>,
    interpolate: bool,
    // streaming state
    buf: Vec<[f32; 2]>,
    buf_start: i64,
    next_out: u64,
    total_in: u64,
    flushed: bool,
    finished: bool,
}

impl SincResampler {
    pub fn new(src_rate: u32, dst_rate: u32, quality: ResamplerQuality) -> Self {
        let src = src_rate.max(1);
        let dst = dst_rate.max(1);
        let step = f64::from(src) / f64::from(dst);
        let (half_len, phases, interpolate) = match quality {
            ResamplerQuality::High => (24.0f64, 512usize, true),
            ResamplerQuality::Medium => (12.0f64, 256usize, false),
        };
        let cutoff = (f64::from(dst) / f64::from(src)).min(1.0) * 0.97;
        let half_width = (half_len / cutoff).ceil() as i64;
        let table = if src == dst {
            Vec::new()
        } else {
            build_table(cutoff, half_width, phases)
        };
        Self {
            src_rate: src,
            dst_rate: dst,
            step,
            half_width,
            taps: (2 * half_width) as usize,
            phases,
            table,
            interpolate,
            buf: Vec::new(),
            buf_start: 0,
            next_out: 0,
            total_in: 0,
            flushed: false,
            finished: false,
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.src_rate == self.dst_rate
    }

    pub fn src_rate(&self) -> u32 {
        self.src_rate
    }

    pub fn dst_rate(&self) -> u32 {
        self.dst_rate
    }

    /// Input frames of lookahead required before the first output frame.
    pub fn lookahead_frames(&self) -> u64 {
        self.half_width.max(0) as u64
    }

    /// Output frames emitted so far.
    pub fn emitted_frames(&self) -> u64 {
        self.next_out
    }

    #[inline]
    fn sample(&self, i: i64) -> [f32; 2] {
        let rel = i - self.buf_start;
        if rel < 0 {
            [0.0, 0.0]
        } else if (rel as usize) < self.buf.len() {
            self.buf[rel as usize]
        } else {
            [0.0, 0.0]
        }
    }

    #[inline]
    fn tap_value(&self, j: usize, phase_frac: f64) -> f32 {
        if self.interpolate {
            let pf = phase_frac * self.phases as f64;
            let p0 = (pf.floor() as usize).min(self.phases);
            let p1 = (p0 + 1).min(self.phases);
            let t = (pf - p0 as f64) as f32;
            let a = self.table[p0 * self.taps + j];
            let b = self.table[p1 * self.taps + j];
            a + (b - a) * t
        } else {
            let p = ((phase_frac * self.phases as f64).round() as usize).min(self.phases);
            self.table[p * self.taps + j]
        }
    }

    fn emit_one(&self, n_out: u64) -> [f32; 2] {
        let t = n_out as f64 * self.step;
        let i0 = t.floor() as i64;
        let frac = t - i0 as f64;
        let mut l = 0.0f32;
        let mut r = 0.0f32;
        // sample indices i0 + k, k = -H+1 ..= H  →  j = k + H - 1 = 0 .. 2H-1
        let first_idx = i0 - self.half_width + 1;
        for j in 0..self.taps {
            let s = self.sample(first_idx + j as i64);
            let w = self.tap_value(j, frac);
            l += s[0] * w;
            r += s[1] * w;
        }
        [l, r]
    }

    /// Feed input frames; appends all output frames that are now determined.
    pub fn process(&mut self, input: &[[f32; 2]], out: &mut Vec<[f32; 2]>) {
        if input.is_empty() || self.finished {
            return;
        }
        if self.is_passthrough() {
            out.extend_from_slice(input);
            self.total_in += input.len() as u64;
            self.next_out += input.len() as u64;
            return;
        }
        self.buf.extend_from_slice(input);
        self.total_in += input.len() as u64;
        self.emit_available(out, false);
        self.trim();
    }

    fn emit_available(&mut self, out: &mut Vec<[f32; 2]>, tail: bool) {
        loop {
            if tail {
                let total_out = self.total_out();
                if self.next_out >= total_out {
                    break;
                }
            } else {
                let t = self.next_out as f64 * self.step;
                let i0 = t.floor() as i64;
                // need samples up to index i0 + H (inclusive)
                let have_end = self.buf_start + self.buf.len() as i64; // exclusive
                if i0 + self.half_width >= have_end {
                    break;
                }
            }
            let s = self.emit_one(self.next_out);
            out.push(s);
            self.next_out += 1;
        }
    }

    /// Exact number of output frames for the frames received so far.
    fn total_out(&self) -> u64 {
        let exact = self.total_in as f64 * f64::from(self.dst_rate) / f64::from(self.src_rate);
        exact.round().max(0.0) as u64
    }

    fn trim(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let t = self.next_out as f64 * self.step;
        let keep_from = t.floor() as i64 - self.half_width + 1;
        let drop = (keep_from - self.buf_start).max(0) as usize;
        let drop = drop.min(self.buf.len());
        if drop > 0 {
            self.buf.drain(..drop);
            self.buf_start += drop as i64;
        }
    }

    /// Signal end of stream: emit the remaining look-ahead frames (zero-padded
    /// tail). Total output frames equals `round(total_in * dst / src)`.
    pub fn flush(&mut self, out: &mut Vec<[f32; 2]>) {
        if self.is_passthrough() {
            self.finished = true;
            self.flushed = true;
            return;
        }
        if self.finished {
            return;
        }
        if !self.flushed {
            self.flushed = true;
            // Append zero padding so indices past the real end read as silence.
            let pad = (self.half_width + 2) as usize;
            self.buf.resize(self.buf.len() + pad, [0.0, 0.0]);
            self.emit_available(out, true);
            self.finished = true;
            self.buf.clear();
        }
    }

    /// True after [`Self::flush`] has emitted all output.
    pub fn is_finished(&self) -> bool {
        self.finished || (self.is_passthrough() && self.flushed)
    }

    /// Total input frames fed so far.
    pub fn input_frames(&self) -> u64 {
        self.total_in
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_frames(rate: u32, freq: f64, secs: f64, amp: f32) -> Vec<[f32; 2]> {
        let n = (rate as f64 * secs).round() as usize;
        (0..n)
            .map(|i| {
                let t = i as f64 / rate as f64;
                let s = (2.0 * PI * freq * t).sin() as f32 * amp;
                [s, s]
            })
            .collect()
    }

    fn rms(v: &[[f32; 2]]) -> f64 {
        if v.is_empty() {
            return 0.0;
        }
        let sum: f64 = v.iter().map(|f| f[0] as f64 * f[0] as f64).sum();
        (sum / v.len() as f64).sqrt()
    }

    fn rms_error(v: &[[f32; 2]], rate: u32, freq: f64, amp: f32, skip: usize) -> f64 {
        let end = v.len().saturating_sub(skip);
        if end <= skip {
            return f64::INFINITY;
        }
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for (i, f) in v.iter().enumerate().take(end).skip(skip) {
            let t = i as f64 / rate as f64;
            let exp = (2.0 * PI * freq * t).sin() * amp as f64;
            let e = f[0] as f64 - exp;
            sum += e * e;
            count += 1;
        }
        (sum / count as f64).sqrt()
    }

    #[test]
    fn passthrough_is_bit_exact() {
        let mut r = SincResampler::new(44_100, 44_100, ResamplerQuality::High);
        assert!(r.is_passthrough());
        let input = sine_frames(44_100, 1000.0, 0.05, 0.5);
        let mut out = Vec::new();
        r.process(&input[..100], &mut out);
        r.process(&input[100..], &mut out);
        r.flush(&mut out);
        assert_eq!(out, input);
        assert!(r.is_finished());
    }

    #[test]
    fn length_is_exact_for_common_ratios() {
        for (src, dst, secs) in [
            (44_100u32, 48_000u32, 1.0f64),
            (48_000, 44_100, 1.0),
            (44_100, 96_000, 0.5),
            (96_000, 44_100, 0.25),
            (48_000, 16_000, 0.5),
            (22_050, 48_000, 0.37),
        ] {
            let input = sine_frames(src, 440.0, secs, 0.5);
            let expected = (input.len() as f64 * dst as f64 / src as f64).round() as usize;
            let mut r = SincResampler::new(src, dst, ResamplerQuality::High);
            let mut out = Vec::new();
            // feed in awkward chunk sizes
            for chunk in input.chunks(997) {
                r.process(chunk, &mut out);
            }
            r.flush(&mut out);
            assert_eq!(out.len(), expected, "{src}->{dst} {secs}s");
            assert_eq!(r.emitted_frames() as usize, expected);
        }
    }

    #[test]
    fn chunked_output_matches_single_shot_exactly() {
        let input = sine_frames(44_100, 1000.0, 0.2, 0.6);
        for q in [ResamplerQuality::High, ResamplerQuality::Medium] {
            let mut whole = SincResampler::new(44_100, 48_000, q);
            let mut out_whole = Vec::new();
            whole.process(&input, &mut out_whole);
            whole.flush(&mut out_whole);

            let mut chunked = SincResampler::new(44_100, 48_000, q);
            let mut out_chunked = Vec::new();
            for chunk in input.chunks(149) {
                chunked.process(chunk, &mut out_chunked);
            }
            chunked.flush(&mut out_chunked);
            assert_eq!(out_whole.len(), out_chunked.len());
            assert_eq!(out_whole, out_chunked, "quality {q:?}");
        }
    }

    #[test]
    fn passband_sine_has_low_distortion_high_and_medium() {
        for (src, dst, freq) in [
            (44_100u32, 48_000u32, 440.0f64),
            (44_100, 48_000, 1000.0),
            (48_000, 44_100, 1000.0),
            (44_100, 96_000, 10_000.0),
            (96_000, 48_000, 10_000.0),
        ] {
            for q in [ResamplerQuality::High, ResamplerQuality::Medium] {
                let input = sine_frames(src, freq, 0.25, 0.7);
                let mut r = SincResampler::new(src, dst, q);
                let mut out = Vec::new();
                for chunk in input.chunks(512) {
                    r.process(chunk, &mut out);
                }
                r.flush(&mut out);
                let skip = (dst as usize / 50).max(64); // 20ms edges
                let err = rms_error(&out, dst, freq, 0.7, skip);
                let sig = 0.7 / 2.0f64.sqrt();
                let snr_db = 20.0 * (sig / err.max(1e-12)).log10();
                assert!(
                    snr_db > 55.0,
                    "{src}->{dst} {freq}Hz {q:?}: SNR {snr_db:.1} dB (err {err})"
                );
            }
        }
    }

    #[test]
    fn stopband_input_is_rejected_instead_of_aliased() {
        // 48k -> 16k: output Nyquist is 8k; a 10 kHz tone must be removed.
        let input = sine_frames(48_000, 10_000.0, 0.25, 0.8);
        let mut r = SincResampler::new(48_000, 16_000, ResamplerQuality::High);
        let mut out = Vec::new();
        for chunk in input.chunks(480) {
            r.process(chunk, &mut out);
        }
        r.flush(&mut out);
        let skip = 400;
        let body = &out[skip..out.len() - skip];
        let out_rms = rms(body);
        let in_rms = 0.8 / 2.0f64.sqrt();
        let rejection_db = 20.0 * (out_rms / in_rms).max(1e-12).log10();
        assert!(
            rejection_db < -60.0,
            "alias rejection only {rejection_db:.1} dB (rms {out_rms})"
        );
        // For contrast, linear interpolation of the same signal aliases badly.
        let linear = linear_resample(&input, 48_000, 16_000);
        let lin_rms = rms(&linear[skip / 3..linear.len() - skip / 3]);
        assert!(
            lin_rms > out_rms * 100.0,
            "expected linear to alias far more (linear rms {lin_rms}, sinc rms {out_rms})"
        );
    }

    fn linear_resample(input: &[[f32; 2]], src: u32, dst: u32) -> Vec<[f32; 2]> {
        let step = src as f64 / dst as f64;
        let total = (input.len() as f64 / step).round() as usize;
        let mut out = Vec::with_capacity(total);
        for n in 0..total {
            let t = n as f64 * step;
            let i = t.floor() as usize;
            let f = (t - i as f64) as f32;
            let a = input[i.min(input.len() - 1)];
            let b = input[(i + 1).min(input.len() - 1)];
            out.push([a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f]);
        }
        out
    }

    #[test]
    fn tail_impulse_is_not_swallowed() {
        // Impulse at the very last input frame must show up in the flushed output.
        let mut r = SincResampler::new(48_000, 96_000, ResamplerQuality::High);
        let mut input = vec![[0.0f32; 2]; 480];
        input[479] = [1.0, 1.0];
        let mut out = Vec::new();
        r.process(&input, &mut out);
        r.flush(&mut out);
        assert_eq!(out.len(), 960);
        let peak = out.iter().map(|f| f[0]).fold(0.0f32, |a, b| a.max(b));
        let peak_idx = out
            .iter()
            .position(|f| f[0] == peak)
            .expect("peak exists");
        // zero-phase timeline: the impulse at 479/48000 s lands near frame 958
        assert!(peak > 0.5, "peak={peak}");
        assert!(
            (peak_idx as i64 - 958).abs() <= 2,
            "peak index {peak_idx}, peak {peak}"
        );
    }

    #[test]
    fn tiny_and_empty_inputs_are_handled() {
        let mut r = SincResampler::new(44_100, 48_000, ResamplerQuality::High);
        let mut out = Vec::new();
        r.process(&[], &mut out);
        r.flush(&mut out);
        assert!(out.is_empty());
        let mut r = SincResampler::new(44_100, 48_000, ResamplerQuality::High);
        let mut out = Vec::new();
        r.process(&[[0.25, -0.25]], &mut out);
        r.flush(&mut out);
        assert_eq!(out.len(), 1);
        let _ = r.lookahead_frames();
    }

    #[test]
    fn medium_quality_is_cheaper_but_still_correct_length() {
        let input = sine_frames(48_000, 1000.0, 0.1, 0.5);
        let mut h = SincResampler::new(48_000, 44_100, ResamplerQuality::High);
        let mut m = SincResampler::new(48_000, 44_100, ResamplerQuality::Medium);
        let (mut oh, mut om) = (Vec::new(), Vec::new());
        h.process(&input, &mut oh);
        h.flush(&mut oh);
        m.process(&input, &mut om);
        m.flush(&mut om);
        assert_eq!(oh.len(), om.len());
        assert_eq!(oh.len(), 4410);
        assert!(h.taps > m.taps);
    }
}
