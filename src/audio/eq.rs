//! Real-time-safe 10-band graphic equalizer DSP.
//!
//! Hard rules (same as `render.rs`): no heap allocation, no locks, no I/O,
//! no syscalls and no printing. All state is fixed-size and pre-allocated;
//! only [`Equalizer::configure`] computes coefficients (still allocation
//! free), and the per-sample path is inline arithmetic.
//!
//! Each band is an RBJ cookbook peaking EQ biquad (constant Q = 1.4) run in
//! Transposed Direct Form II with `f32` state. Bands whose gain is 0 dB are
//! skipped (no coefficient update, no per-sample work), and when the
//! equalizer is disabled or flat (0 dB preamp + all bands 0 dB) the whole
//! stage is a bit-exact bypass that does not touch filter state.

use crate::config::{EqualizerSettings, EQ_BANDS_HZ, EQ_GAIN_MAX_DB, EQ_GAIN_MIN_DB};

/// Number of equalizer bands.
pub const EQ_BAND_COUNT: usize = 10;
/// Quality factor shared by all 10 peaking bands (~one octave bandwidth for
/// the 31 Hz..16 kHz band spacing).
pub const EQ_Q: f32 = 1.4;

/// RBJ peaking biquad coefficients, normalized so that `a0 == 1`.
///
/// Transfer function: `(b0 + b1 z^-1 + b2 z^-2) / (1 + a1 z^-1 + a2 z^-2)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BiquadCoeffs {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    pub a1: f32,
    pub a2: f32,
}

impl BiquadCoeffs {
    /// Unity transfer function (pass-through).
    pub const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    /// True when these coefficients are an exact pass-through.
    #[inline]
    pub fn is_identity(&self) -> bool {
        self.b0 == 1.0 && self.b1 == 0.0 && self.b2 == 0.0 && self.a1 == 0.0 && self.a2 == 0.0
    }
}

impl Default for BiquadCoeffs {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// Compute RBJ peaking-EQ coefficients for one band.
///
/// `gain_db` is the gain at `freq` Hz; `q` is the quality factor. Returns
/// [`BiquadCoeffs::IDENTITY`] (no filtering) for a 0 dB gain, for non-finite
/// or non-positive inputs, or when `freq` lies at/above Nyquist (a peaking
/// biquad cannot be placed there at the given sample rate).
///
/// Coefficients are computed in `f64` for accuracy and stored as normalized
/// `f32` values (`a0 == 1`).
pub fn biquad_coeffs(sample_rate: f32, freq: f32, gain_db: f32, q: f32) -> BiquadCoeffs {
    if !sample_rate.is_finite()
        || !freq.is_finite()
        || !gain_db.is_finite()
        || !q.is_finite()
        || sample_rate <= 0.0
        || freq <= 0.0
        || q <= 0.0
        || gain_db == 0.0
        || freq >= sample_rate * 0.5
    {
        return BiquadCoeffs::IDENTITY;
    }
    let sr = f64::from(sample_rate);
    let f0 = f64::from(freq);
    let a = 10.0_f64.powf(f64::from(gain_db) / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * f0 / sr;
    let (sin_w0, cos_w0) = w0.sin_cos();
    let alpha = sin_w0 / (2.0 * f64::from(q));
    let b0 = 1.0 + alpha * a;
    let b1 = -2.0 * cos_w0;
    let b2 = 1.0 - alpha * a;
    let a0 = 1.0 + alpha / a;
    let a1 = -2.0 * cos_w0;
    let a2 = 1.0 - alpha / a;
    let coeffs = BiquadCoeffs {
        b0: (b0 / a0) as f32,
        b1: (b1 / a0) as f32,
        b2: (b2 / a0) as f32,
        a1: (a1 / a0) as f32,
        a2: (a2 / a0) as f32,
    };
    if coeffs.b0.is_finite()
        && coeffs.b1.is_finite()
        && coeffs.b2.is_finite()
        && coeffs.a1.is_finite()
        && coeffs.a2.is_finite()
    {
        coeffs
    } else {
        BiquadCoeffs::IDENTITY
    }
}

/// Second-order filter history (Transposed Direct Form II).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BiquadState {
    z1: f32,
    z2: f32,
}

impl BiquadState {
    pub const ZERO: Self = Self { z1: 0.0, z2: 0.0 };

    /// Process one sample through the biquad (Transposed Direct Form II):
    /// `y = b0*x + z1; z1 = b1*x - a1*y + z2; z2 = b2*x - a2*y`.
    #[inline]
    pub fn process(&mut self, x: f32, c: &BiquadCoeffs) -> f32 {
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        y
    }
}

/// Magnitude response of `coeffs` at `freq` Hz for `sample_rate`, in dB.
///
/// Pure helper used by tests / diagnostics: evaluates
/// `20 log10 |H(e^{jw})|` with `w = 2*pi*freq/sample_rate`.
pub fn response_db(coeffs: &BiquadCoeffs, sample_rate: f32, freq: f32) -> f32 {
    if !sample_rate.is_finite() || !freq.is_finite() || sample_rate <= 0.0 || freq < 0.0 {
        return 0.0;
    }
    let w = 2.0 * std::f64::consts::PI * f64::from(freq) / f64::from(sample_rate);
    let (sin_w, cos_w) = w.sin_cos();
    // z^-1 = e^{-jw} = cos w - j sin w; z^-2 = e^{-j2w}.
    let (c1, s1) = (cos_w, -sin_w);
    let (c2, s2) = (
        2.0 * cos_w * cos_w - 1.0,
        -2.0 * sin_w * cos_w,
    );
    let b0 = f64::from(coeffs.b0);
    let b1 = f64::from(coeffs.b1);
    let b2 = f64::from(coeffs.b2);
    let a1 = f64::from(coeffs.a1);
    let a2 = f64::from(coeffs.a2);
    let num_re = b0 + b1 * c1 + b2 * c2;
    let num_im = b1 * s1 + b2 * s2;
    let den_re = 1.0 + a1 * c1 + a2 * c2;
    let den_im = a1 * s1 + a2 * s2;
    let num_sq = num_re * num_re + num_im * num_im;
    let den_sq = den_re * den_re + den_im * den_im;
    if den_sq <= 0.0 {
        return f32::NEG_INFINITY;
    }
    if num_sq <= 0.0 {
        return f32::NEG_INFINITY;
    }
    (10.0 * (num_sq / den_sq).log10()) as f32
}

/// Clamp a dB value into the supported range; non-finite values become 0 dB.
#[inline]
fn sanitize_db(db: f32) -> f32 {
    if db.is_finite() {
        db.clamp(EQ_GAIN_MIN_DB, EQ_GAIN_MAX_DB)
    } else {
        0.0
    }
}

/// Real-time 10-band graphic equalizer with stereo state.
///
/// Fixed-size, allocation-free; created once per output stream and owned by
/// the audio callback ([\`crate::audio::render::RenderCore\`]).
#[derive(Clone)]
pub struct Equalizer {
    /// Per-band coefficients ([`BiquadCoeffs::IDENTITY`] for inactive bands).
    coeffs: [BiquadCoeffs; EQ_BAND_COUNT],
    /// Indices of the bands that actually filter, in ascending order.
    active: [u8; EQ_BAND_COUNT],
    active_count: usize,
    left: [BiquadState; EQ_BAND_COUNT],
    right: [BiquadState; EQ_BAND_COUNT],
    /// Linear preamp gain applied to the input before the band cascade.
    preamp: f32,
    /// True when the stage is a bit-exact pass-through.
    bypass: bool,
    /// Sample rate the coefficients were computed for (0 = never configured).
    sample_rate: u32,
}

impl Default for Equalizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Equalizer {
    /// Create an idle equalizer in bypass (output == input, bit-exact).
    pub fn new() -> Self {
        Self {
            coeffs: [BiquadCoeffs::IDENTITY; EQ_BAND_COUNT],
            active: [0; EQ_BAND_COUNT],
            active_count: 0,
            left: [BiquadState::ZERO; EQ_BAND_COUNT],
            right: [BiquadState::ZERO; EQ_BAND_COUNT],
            preamp: 1.0,
            bypass: true,
            sample_rate: 0,
        }
    }

    /// (Re)configure coefficients, preamp and bypass flag for `sample_rate`.
    ///
    /// Invalid values are sanitized: non-finite gains/preamp fall back to
    /// 0 dB, out-of-range gains are clamped to -12..=12 dB, a zero sample rate
    /// or `enabled = false` forces bypass, and bands whose center frequency is
    /// at/above Nyquist for this rate are skipped. Filter history is cleared so
    /// stale state can never ring into a new configuration.
    pub fn configure(&mut self, settings: &EqualizerSettings, sample_rate: u32) {
        self.reset_state();
        self.sample_rate = sample_rate;
        self.coeffs = [BiquadCoeffs::IDENTITY; EQ_BAND_COUNT];
        self.active_count = 0;
        self.preamp = 1.0;

        if !settings.enabled || sample_rate == 0 {
            self.bypass = true;
            return;
        }

        let sr = sample_rate as f32;
        let mut any_band = false;
        for (band, &raw_db) in settings.bands_db.iter().enumerate() {
            let gain_db = sanitize_db(raw_db);
            if gain_db == 0.0 {
                continue;
            }
            let freq = EQ_BANDS_HZ[band] as f32;
            if freq >= sr * 0.5 {
                // Center frequency is at/above Nyquist at this sample rate.
                continue;
            }
            let coeffs = biquad_coeffs(sr, freq, gain_db, EQ_Q);
            if coeffs.is_identity() {
                continue;
            }
            self.coeffs[band] = coeffs;
            self.active[self.active_count] = band as u8;
            self.active_count += 1;
            any_band = true;
        }

        let preamp_db = sanitize_db(settings.preamp_db);
        if preamp_db != 0.0 {
            self.preamp = 10.0_f32.powf(preamp_db / 20.0);
        }
        self.bypass = !any_band && preamp_db == 0.0;
    }

    /// Clear all filter history (flush / seek / track change).
    pub fn reset_state(&mut self) {
        self.left = [BiquadState::ZERO; EQ_BAND_COUNT];
        self.right = [BiquadState::ZERO; EQ_BAND_COUNT];
    }

    /// True when processing is a bit-exact pass-through.
    #[inline]
    pub fn is_bypass(&self) -> bool {
        self.bypass
    }

    /// Linear preamp gain currently applied (1.0 when bypassed / 0 dB).
    #[inline]
    pub fn preamp_linear(&self) -> f32 {
        self.preamp
    }

    /// Sample rate the current coefficients were configured for.
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Number of bands currently filtering (gain != 0 dB and representable
    /// below Nyquist).
    #[inline]
    pub fn active_bands(&self) -> usize {
        self.active_count
    }

    /// Process one stereo frame: preamp → active peaking bands (left/right
    /// independent, identical coefficients). Bypass returns the inputs
    /// bit-for-bit and touches no state.
    #[inline]
    pub fn process_stereo(&mut self, left: f32, right: f32) -> (f32, f32) {
        if self.bypass {
            return (left, right);
        }
        let mut l = left * self.preamp;
        let mut r = right * self.preamp;
        let count = self.active_count;
        for i in 0..count {
            let band = self.active[i] as usize;
            let c = &self.coeffs[band];
            l = self.left[band].process(l, c);
            r = self.right[band].process(r, c);
        }
        (l, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EqualizerPreset;

    fn eq_settings(enabled: bool, preamp_db: f32, bands_db: [f32; 10]) -> EqualizerSettings {
        EqualizerSettings {
            enabled,
            preset: EqualizerPreset::Custom,
            preamp_db,
            bands_db,
        }
    }

    fn bands_with(band: usize, gain_db: f32) -> [f32; 10] {
        let mut bands = [0.0f32; 10];
        bands[band] = gain_db;
        bands
    }

    /// Feed a sine at `freq` Hz through the equalizer and return the measured
    /// dB gain (output RMS / input RMS) after discarding `skip` frames.
    fn measure_sine_db(
        eq: &mut Equalizer,
        rate: u32,
        freq: f32,
        frames: usize,
        skip: usize,
    ) -> f32 {
        let mut input_sq = 0.0f64;
        let mut output_sq = 0.0f64;
        let mut counted = 0usize;
        for i in 0..frames {
            let t = i as f64 / rate as f64;
            let x = (2.0 * std::f64::consts::PI * f64::from(freq) * t).sin() as f32;
            let (yl, yr) = eq.process_stereo(x, x);
            assert!(
                yl.is_finite() && yr.is_finite(),
                "non-finite output at frame {i}: {yl}, {yr}"
            );
            assert_eq!(yl, yr, "left/right must match for identical input");
            if i >= skip {
                input_sq += f64::from(x) * f64::from(x);
                output_sq += f64::from(yl) * f64::from(yl);
                counted += 1;
            }
        }
        assert!(counted > 0);
        let rms_in = (input_sq / counted as f64).sqrt();
        let rms_out = (output_sq / counted as f64).sqrt();
        assert!(rms_in > 0.0, "degenerate test signal");
        (20.0 * (rms_out / rms_in).log10()) as f32
    }

    #[test]
    fn bypass_is_bit_exact_and_flat_is_bypass() {
        let probes = [0.0f32, -0.0, 1.0, -1.0, 0.25, -0.75, 123.456, f32::MIN_POSITIVE];
        let mut eq = Equalizer::new();
        assert!(eq.is_bypass());

        // Disabled with non-zero bands and preamp: must still bypass.
        let settings = eq_settings(true, 0.0, bands_with(5, 6.0));
        eq.configure(&settings, 48_000);
        assert!(!eq.is_bypass());
        assert_eq!(eq.active_bands(), 1);

        let disabled = eq_settings(false, 9.0, [6.0; 10]);
        eq.configure(&disabled, 48_000);
        assert!(eq.is_bypass());
        assert_eq!(eq.active_bands(), 0);
        assert_eq!(eq.preamp_linear(), 1.0);
        for &l in &probes {
            for &r in &probes {
                let (ol, or) = eq.process_stereo(l, r);
                assert_eq!(ol.to_bits(), l.to_bits());
                assert_eq!(or.to_bits(), r.to_bits());
            }
        }

        // Enabled but flat (0 dB preamp + all bands 0 dB) is also bypass.
        let flat = eq_settings(true, 0.0, [0.0; 10]);
        eq.configure(&flat, 48_000);
        assert!(eq.is_bypass());
        for &l in &probes {
            let (ol, or) = eq.process_stereo(l, -l);
            assert_eq!(ol.to_bits(), l.to_bits());
            assert_eq!(or.to_bits(), (-l).to_bits());
        }

        // Preamp alone (bands all 0 dB) is NOT bypass.
        let preamp_only = eq_settings(true, 3.0, [0.0; 10]);
        eq.configure(&preamp_only, 48_000);
        assert!(!eq.is_bypass());
        assert!((eq.preamp_linear() - 10.0f32.powf(3.0 / 20.0)).abs() < 1e-6);
    }

    #[test]
    fn single_band_gain_at_center_frequency_matches_requested_db() {
        // Band 5 = 1000 Hz. 48 kHz, 1 s, skip 0.1 s settling.
        for &gain in &[6.0f32, -6.0, 3.0, -3.0] {
            let mut eq = Equalizer::new();
            eq.configure(&eq_settings(true, 0.0, bands_with(5, gain)), 48_000);
            let measured = measure_sine_db(&mut eq, 48_000, 1_000.0, 48_000, 4_800);
            assert!(
                (measured - gain).abs() < 0.5,
                "1 kHz band gain {gain} dB measured {measured} dB"
            );
        }
    }

    #[test]
    fn preamp_applies_uniform_gain() {
        for &preamp in &[6.0f32, -6.0, 2.5] {
            let mut eq = Equalizer::new();
            eq.configure(&eq_settings(true, preamp, [0.0; 10]), 48_000);
            let measured = measure_sine_db(&mut eq, 48_000, 1_000.0, 48_000, 4_800);
            assert!(
                (measured - preamp).abs() < 0.3,
                "preamp {preamp} dB measured {measured} dB"
            );
        }
    }

    #[test]
    fn boundary_bands_31hz_and_16khz_have_expected_direction() {
        // 31 Hz band at 48 kHz: +6 dB at 31 Hz, negligible at 4 kHz.
        let coeffs_low = biquad_coeffs(48_000.0, 31.0, 6.0, EQ_Q);
        let r31 = response_db(&coeffs_low, 48_000.0, 31.0);
        assert!((r31 - 6.0).abs() < 0.05, "31 Hz response {r31} dB");
        let r4k = response_db(&coeffs_low, 48_000.0, 4_000.0);
        assert!(r4k.abs() < 0.05, "31 Hz band leaks into 4 kHz: {r4k} dB");

        let mut eq = Equalizer::new();
        eq.configure(&eq_settings(true, 0.0, bands_with(0, 6.0)), 48_000);
        // 2 s of 31 Hz = 62 whole cycles; skip 0.2 s settling.
        let measured = measure_sine_db(&mut eq, 48_000, 31.0, 96_000, 9_600);
        assert!(
            (measured - 6.0).abs() < 0.8,
            "31 Hz sine gain measured {measured} dB"
        );

        // 16 kHz band at 48 kHz: +6 dB at 16 kHz.
        let coeffs_high = biquad_coeffs(48_000.0, 16_000.0, 6.0, EQ_Q);
        let r16k = response_db(&coeffs_high, 48_000.0, 16_000.0);
        assert!((r16k - 6.0).abs() < 0.05, "16 kHz response {r16k} dB");
        let r1k_high = response_db(&coeffs_high, 48_000.0, 1_000.0);
        assert!(r1k_high.abs() < 0.05, "16 kHz band leaks into 1 kHz: {r1k_high} dB");

        eq.configure(&eq_settings(true, 0.0, bands_with(9, 6.0)), 48_000);
        let measured_high = measure_sine_db(&mut eq, 48_000, 16_000.0, 48_000, 4_800);
        assert!(
            (measured_high - 6.0).abs() < 0.5,
            "16 kHz sine gain measured {measured_high} dB"
        );
    }

    #[test]
    fn multiband_gain_is_a_superposition_of_the_active_bands() {
        let bands = [3.0f32, 2.0, 0.0, -2.0, 0.0, 4.0, 0.0, -3.0, 2.5, 1.5];
        let preamp_db = -1.5f32;
        let mut eq = Equalizer::new();
        eq.configure(&eq_settings(true, preamp_db, bands), 48_000);
        assert_eq!(eq.active_bands(), 7);

        // Analytic response of the same cascade at 1 kHz.
        let mut expected_db = preamp_db;
        for (band, &gain_db) in bands.iter().enumerate() {
            if gain_db == 0.0 {
                continue;
            }
            let c = biquad_coeffs(48_000.0, EQ_BANDS_HZ[band] as f32, gain_db, EQ_Q);
            expected_db += response_db(&c, 48_000.0, 1_000.0);
        }
        let measured = measure_sine_db(&mut eq, 48_000, 1_000.0, 48_000, 4_800);
        assert!(
            (measured - expected_db).abs() < 0.5,
            "multiband at 1 kHz: measured {measured} dB, analytic {expected_db} dB"
        );

        // A mixed multi-tone signal stays finite and bounded.
        let mut eq2 = Equalizer::new();
        eq2.configure(&eq_settings(true, preamp_db, bands), 48_000);
        for i in 0..48_000 {
            let t = i as f64 / 48_000.0;
            let x = 0.15
                * ((2.0 * std::f64::consts::PI * 100.0 * t).sin()
                    + (2.0 * std::f64::consts::PI * 1_000.0 * t).sin()
                    + (2.0 * std::f64::consts::PI * 8_000.0 * t).sin()) as f32;
            let (l, r) = eq2.process_stereo(x, -x);
            assert!(l.is_finite() && r.is_finite());
            assert!(l.abs() < 10.0 && r.abs() < 10.0, "unexpected blowup: {l}, {r}");
        }
    }

    #[test]
    fn all_sample_rates_are_stable_with_extreme_gains() {
        let extreme = [12.0, -12.0, 12.0, -12.0, 12.0, -12.0, 12.0, -12.0, 12.0, -12.0];
        let boost = [12.0f32; 10];
        for &rate in &[44_100u32, 48_000, 96_000] {
            for bands in [extreme, boost] {
                let mut eq = Equalizer::new();
                eq.configure(&eq_settings(true, 6.0, bands), rate);
                assert_eq!(eq.active_bands(), 10, "all bands below Nyquist at {rate} Hz");
                let frames = (rate as usize) * 2;
                let skip = (rate as usize) / 5;
                for i in 0..frames {
                    let t = i as f64 / f64::from(rate);
                    // Mix of tones hitting several bands.
                    let x = 0.05
                        * ((2.0 * std::f64::consts::PI * 62.0 * t).sin()
                            + (2.0 * std::f64::consts::PI * 1_000.0 * t).sin()
                            + (2.0 * std::f64::consts::PI * 8_000.0 * t).sin()) as f32;
                    let (l, r) = eq.process_stereo(x, x);
                    assert!(
                        l.is_finite() && r.is_finite(),
                        "non-finite at {rate} Hz frame {i}: {l}, {r}"
                    );
                    if i >= skip {
                        assert!(l.abs() < 50.0 && r.abs() < 50.0, "blowup at {rate} Hz: {l}");
                    }
                }
                // Every band center (below Nyquist) reports a finite response.
                for &freq in &EQ_BANDS_HZ {
                    let c = biquad_coeffs(rate as f32, freq as f32, 6.0, EQ_Q);
                    let db = response_db(&c, rate as f32, freq as f32);
                    assert!(db.is_finite() && (db - 6.0).abs() < 0.1, "{rate} Hz / {freq} Hz: {db} dB");
                }
            }
        }

        // 16 kHz is at Nyquist for 32 kHz output: that band is skipped safely.
        let mut eq = Equalizer::new();
        eq.configure(&eq_settings(true, 0.0, bands_with(9, 6.0)), 32_000);
        assert!(eq.is_bypass(), "band at Nyquist must be skipped");
        let (l, r) = eq.process_stereo(0.5, -0.25);
        assert_eq!(l.to_bits(), 0.5f32.to_bits());
        assert_eq!(r.to_bits(), (-0.25f32).to_bits());
    }

    #[test]
    fn reset_state_clears_history_and_step_stays_finite() {
        let mut eq = Equalizer::new();
        eq.configure(&eq_settings(true, 0.0, bands_with(0, 12.0)), 48_000);
        // Drive the 31 Hz filter with DC so its internal state is non-zero.
        for _ in 0..4_800 {
            let (l, r) = eq.process_stereo(1.0, -1.0);
            assert!(l.is_finite() && r.is_finite());
        }
        eq.reset_state();
        // With cleared state, zero input yields exact zero output.
        for _ in 0..64 {
            let (l, r) = eq.process_stereo(0.0, 0.0);
            assert_eq!(l.to_bits(), 0.0f32.to_bits());
            assert_eq!(r.to_bits(), 0.0f32.to_bits());
        }
        // A unit step is finite and settles at the DC gain (0 dB for peaking).
        let mut last = 0.0f32;
        for i in 0..48_000 {
            let (l, r) = eq.process_stereo(0.5, -0.5);
            assert!(l.is_finite() && r.is_finite(), "step blew up at {i}: {l}");
            assert!(l.abs() < 10.0 && r.abs() < 10.0, "step overshoot too large: {l}");
            last = l;
        }
        assert!((last - 0.5).abs() < 0.05, "step did not settle to DC gain: {last}");
    }

    #[test]
    fn biquad_coefficients_and_response_are_sane() {
        let c = biquad_coeffs(48_000.0, 1_000.0, 6.0, EQ_Q);
        assert!(!c.is_identity());
        let at_center = response_db(&c, 48_000.0, 1_000.0);
        assert!((at_center - 6.0).abs() < 0.05, "center response {at_center} dB");
        let far_low = response_db(&c, 48_000.0, 60.0);
        let far_high = response_db(&c, 48_000.0, 12_000.0);
        assert!(far_low.abs() < 0.5, "far low {far_low} dB");
        assert!(far_high.abs() < 0.5, "far high {far_high} dB");

        let cut = biquad_coeffs(48_000.0, 1_000.0, -9.0, EQ_Q);
        let at_center_cut = response_db(&cut, 48_000.0, 1_000.0);
        assert!((at_center_cut + 9.0).abs() < 0.05, "cut response {at_center_cut} dB");

        let identity = BiquadCoeffs::IDENTITY;
        assert!(identity.is_identity());
        for freq in [31.0, 1_000.0, 16_000.0] {
            assert_eq!(response_db(&identity, 48_000.0, freq), 0.0);
        }

        // Zero gain / invalid arguments all yield identity.
        assert!(biquad_coeffs(48_000.0, 1_000.0, 0.0, EQ_Q).is_identity());
        assert!(biquad_coeffs(0.0, 1_000.0, 6.0, EQ_Q).is_identity());
        assert!(biquad_coeffs(48_000.0, 0.0, 6.0, EQ_Q).is_identity());
        assert!(biquad_coeffs(48_000.0, 24_000.0, 6.0, EQ_Q).is_identity());
        assert!(biquad_coeffs(48_000.0, 1_000.0, f32::NAN, EQ_Q).is_identity());
        assert!(biquad_coeffs(f32::NAN, 1_000.0, 6.0, EQ_Q).is_identity());
        assert!(biquad_coeffs(48_000.0, 1_000.0, 6.0, 0.0).is_identity());
    }

    #[test]
    fn invalid_or_out_of_range_settings_fall_back_safely() {
        // All-invalid settings (NaN preamp and bands) → bypass, bit-exact.
        let mut eq = Equalizer::new();
        eq.configure(&eq_settings(true, f32::NAN, [f32::NAN; 10]), 48_000);
        assert!(eq.is_bypass());
        let (l, r) = eq.process_stereo(0.3, -0.7);
        assert_eq!(l.to_bits(), 0.3f32.to_bits());
        assert_eq!(r.to_bits(), (-0.7f32).to_bits());

        // Infinite band and NaN mixed with valid band: invalid ones become 0 dB.
        let mut bands = [0.0f32; 10];
        bands[5] = 6.0;
        bands[0] = f32::INFINITY;
        bands[1] = f32::NEG_INFINITY;
        bands[2] = f32::NAN;
        eq.configure(&eq_settings(true, f32::INFINITY, bands), 48_000);
        assert!(!eq.is_bypass());
        assert_eq!(eq.active_bands(), 1);
        assert_eq!(eq.preamp_linear(), 1.0);
        let measured = measure_sine_db(&mut eq, 48_000, 1_000.0, 48_000, 4_800);
        assert!((measured - 6.0).abs() < 0.5, "measured {measured} dB");

        // Out-of-range gains are clamped to ±12 dB.
        for (requested, limit) in [(100.0f32, 12.0f32), (-100.0, -12.0)] {
            let mut eq = Equalizer::new();
            eq.configure(&eq_settings(true, 0.0, bands_with(5, requested)), 48_000);
            let measured = measure_sine_db(&mut eq, 48_000, 1_000.0, 48_000, 4_800);
            assert!(
                (measured - limit).abs() < 0.6,
                "clamped gain {requested} dB measured {measured} dB (expected ~{limit})"
            );
        }

        // Zero sample rate cannot compute coefficients → bypass.
        let mut eq = Equalizer::new();
        eq.configure(&eq_settings(true, 6.0, bands_with(5, 6.0)), 0);
        assert!(eq.is_bypass());
        let (l, r) = eq.process_stereo(0.125, 0.5);
        assert_eq!(l.to_bits(), 0.125f32.to_bits());
        assert_eq!(r.to_bits(), 0.5f32.to_bits());
    }
}
