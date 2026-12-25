//! Pure DSP helpers shared by the decoder, worker and audio callback:
//! volume curve, smoothing coefficients, ReplayGain gain resolution and
//! multi-channel → stereo downmix. No I/O, no locks, no allocation in the
//! per-frame helpers.

use crate::config::{ReplayGain, VolumeCurve};

/// Time constant of the volume / mute smoother (milliseconds, §6.5).
pub const VOLUME_SMOOTH_MS: f32 = 25.0;
/// Perceived length of the pause/resume fade (the envelope reaches silence in
/// about 5 ms, so pausing moves the position by at most ~5 ms).
pub const PAUSE_FADE_MS: f32 = 5.0;
/// One-pole time constant used to realise the ~5 ms pause fade
/// (decay to <1% takes 4.6 × tau ≈ 4.6 ms).
pub const PAUSE_FADE_TAU_MS: f32 = 1.0;
/// Ramp applied to the ReplayGain gain when crossing a track boundary.
pub const RG_RAMP_MS: f32 = 20.0;

/// -3 dB pan law coefficient used for the centre / surround → L,R matrix.
pub const MINUS_3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Map the 0–100 volume scale (and mute) to a linear amplitude gain.
///
/// * `linear`: g = v/100
/// * `perceptual` (default): g = (v/100)^3 (0 → silence, 50 ≈ -18 dB, 100 → 1.0)
pub fn volume_gain(curve: VolumeCurve, volume: u8, muted: bool) -> f32 {
    if muted {
        return 0.0;
    }
    let v = f32::from(volume.min(100)) / 100.0;
    match curve {
        VolumeCurve::Linear => v,
        VolumeCurve::Perceptual => v * v * v,
    }
}

/// First-order smoothing coefficient for a time constant of `tau_ms` at
/// `sample_rate`: alpha = 1 - exp(-1 / (tau * rate)) with tau in seconds.
/// Using this per-frame coefficient keeps the perceived fade time independent
/// of the output sample rate.
pub fn smoothing_alpha(tau_ms: f32, sample_rate: u32) -> f32 {
    if sample_rate == 0 || tau_ms <= 0.0 {
        return 1.0;
    }
    let tc = f64::from(tau_ms) / 1000.0;
    let alpha = 1.0 - (-1.0 / (tc * f64::from(sample_rate))).exp();
    alpha.clamp(0.0, 1.0) as f32
}

/// One-pole gain smoother. Runs per audio frame on the callback thread.
#[derive(Debug, Clone, Copy)]
pub struct GainSmoother {
    current: f32,
    alpha: f32,
    target: f32,
}

impl GainSmoother {
    pub fn new(initial: f32, alpha: f32) -> Self {
        Self {
            current: initial,
            alpha: alpha.clamp(0.0, 1.0),
            target: initial,
        }
    }

    pub fn set_alpha(&mut self, alpha: f32) {
        self.alpha = alpha.clamp(0.0, 1.0);
    }

    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    /// Jump instantly (used for the very first track gain, where there is no
    /// previous audio to ramp from).
    pub fn snap(&mut self, value: f32) {
        self.current = value;
        self.target = value;
    }

    #[inline]
    pub fn current(&self) -> f32 {
        self.current
    }

    #[inline]
    pub fn target(&self) -> f32 {
        self.target
    }

    /// Advance one frame and return the new gain.
    #[inline]
    pub fn next(&mut self) -> f32 {
        let diff = self.target - self.current;
        if diff.abs() <= f32::EPSILON * 0.5 {
            self.current = self.target;
        } else {
            self.current += diff * self.alpha;
        }
        self.current
    }
}

/// ReplayGain tags of a track (dB values and linear peak values, §6.5).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ReplayGainTags {
    pub track_gain_db: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_gain_db: Option<f32>,
    pub album_peak: Option<f32>,
}

impl ReplayGainTags {
    pub fn is_empty(&self) -> bool {
        self.track_gain_db.is_none()
            && self.track_peak.is_none()
            && self.album_gain_db.is_none()
            && self.album_peak.is_none()
    }
}

/// Linear gain for one track according to the ReplayGain configuration.
///
/// gain_db = tag_gain + preamp_db; gain = 10^(gain_db/20). When
/// `prevent_clipping` is true and a positive peak is known, the gain is limited
/// to `1/peak`. Missing tags yield unity gain (0 dB).
pub fn resolve_replaygain(
    mode: ReplayGain,
    preamp_db: f32,
    prevent_clipping: bool,
    tags: &ReplayGainTags,
) -> f32 {
    let (gain_db, peak) = match mode {
        ReplayGain::Off => return 1.0,
        ReplayGain::Track => (tags.track_gain_db, tags.track_peak),
        ReplayGain::Album => (tags.album_gain_db, tags.album_peak),
    };
    let Some(g_db) = gain_db.filter(|g| g.is_finite()) else {
        return 1.0;
    };
    let preamp = if preamp_db.is_finite() { preamp_db } else { 0.0 };
    let mut gain = 10f32.powf((g_db + preamp) / 20.0);
    if prevent_clipping {
        if let Some(p) = peak.filter(|p| p.is_finite() && *p > 0.0) {
            gain = gain.min(1.0 / p);
        }
    }
    if !gain.is_finite() || gain < 0.0 {
        return 1.0;
    }
    gain
}

/// Hard limit to [-1, 1] applied before converting to the device format.
#[inline]
pub fn clamp_sample(s: f32) -> f32 {
    if s.is_nan() {
        0.0
    } else if s > 1.0 {
        1.0
    } else if s < -1.0 {
        -1.0
    } else {
        s
    }
}

/// Clamp a seek target to `[0, duration - 200ms]` (§6.4). If the duration is
/// unknown (0) the target is only clamped at zero.
pub fn clamp_seek_ms(target_ms: u64, duration_ms: u64) -> u64 {
    if duration_ms == 0 {
        return target_ms;
    }
    let max = duration_ms.saturating_sub(200);
    target_ms.min(max)
}

/// Positional downmix for codecs that only report a channel count (native ALAC).
///
/// Layouts follow the standard WAVE/ALAC order:
/// 1 = mono, 2 = FL FR, 3 = FL FR FC, 4 = FL FR BL BR (quad),
/// 5 = FL FR FC BL BR, 6 = FL FR FC LFE BL BR, 8 = FL FR FC LFE BL BR SL SR.
/// FL/FR at 1.0, FC and surrounds at -3 dB (0.7071) to their side, LFE dropped.
/// Any other layout falls back to FL/FR + alternating -3 dB for the rest.
pub fn downmix_positional(frame: &[f32]) -> [f32; 2] {
    match frame.len() {
        0 => [0.0, 0.0],
        1 => [frame[0], frame[0]],
        2 => [frame[0], frame[1]],
        3 => [
            frame[0] + frame[2] * MINUS_3DB,
            frame[1] + frame[2] * MINUS_3DB,
        ],
        4 => [
            frame[0] + frame[2] * MINUS_3DB,
            frame[1] + frame[3] * MINUS_3DB,
        ],
        5 => [
            frame[0] + frame[2] * MINUS_3DB + frame[3] * MINUS_3DB,
            frame[1] + frame[2] * MINUS_3DB + frame[4] * MINUS_3DB,
        ],
        6 => [
            frame[0] + frame[2] * MINUS_3DB + frame[4] * MINUS_3DB,
            frame[1] + frame[2] * MINUS_3DB + frame[5] * MINUS_3DB,
        ],
        8 => [
            frame[0] + frame[2] * MINUS_3DB
                + frame[4] * MINUS_3DB
                + frame[6] * MINUS_3DB,
            frame[1] + frame[2] * MINUS_3DB
                + frame[5] * MINUS_3DB
                + frame[7] * MINUS_3DB,
        ],
        _n => {
            let mut l = frame[0];
            let mut r = frame[1];
            for (i, s) in frame.iter().enumerate().skip(2) {
                if i % 2 == 0 {
                    l += s * MINUS_3DB;
                } else {
                    r += s * MINUS_3DB;
                }
            }
            [l, r]
        }
    }
}

/// Downmix a single interleaved frame with the channel layout reported by the
/// decoder (Symphonia `Channels`). Handles 5.1 / 7.1 in any bit order:
/// FL/FR at 1.0, FC and (rear/side) left → L, right → R at -3 dB, LFE omitted.
pub fn downmix_frame_layout(frame: &[f32], layout: symphonia::core::audio::Channels) -> [f32; 2] {
    use symphonia::core::audio::Channels;
    let count = layout.count();
    if count == 0 || frame.is_empty() {
        return [0.0, 0.0];
    }
    if count == 1 {
        return [frame[0], frame[0]];
    }
    if count == 2 {
        // Preserve channel order for plain stereo (even if the layout is
        // unusual); any two-channel source maps 1:1 to L/R.
        return [frame[0], frame[1]];
    }
    let mut l = 0.0f32;
    let mut r = 0.0f32;
    let mut used_fl = false;
    let mut used_fr = false;
    for (idx, ch) in layout.iter().enumerate() {
        let s = frame.get(idx).copied().unwrap_or(0.0);
        if ch == Channels::FRONT_LEFT {
            l += s;
            used_fl = true;
        } else if ch == Channels::FRONT_RIGHT {
            r += s;
            used_fr = true;
        } else if ch == Channels::FRONT_CENTRE {
            l += s * MINUS_3DB;
            r += s * MINUS_3DB;
        } else if ch == Channels::REAR_LEFT || ch == Channels::SIDE_LEFT {
            l += s * MINUS_3DB;
        } else if ch == Channels::REAR_RIGHT || ch == Channels::SIDE_RIGHT {
            r += s * MINUS_3DB;
        } else if ch == Channels::LFE1 || ch == Channels::LFE2 {
            // LFE is intentionally not folded in.
        } else if ch == Channels::FRONT_LEFT_CENTRE || ch == Channels::REAR_LEFT_CENTRE {
            l += s * MINUS_3DB;
        } else if ch == Channels::FRONT_RIGHT_CENTRE || ch == Channels::REAR_RIGHT_CENTRE {
            r += s * MINUS_3DB;
        } else if ch == Channels::REAR_CENTRE || ch == Channels::TOP_CENTRE {
            l += s * MINUS_3DB;
            r += s * MINUS_3DB;
        } else {
            // Unlabelled/height channel: keep it audible by splitting evenly.
            l += s * MINUS_3DB;
            r += s * MINUS_3DB;
        }
    }
    // If the layout had >2 channels but no FL/FR bits at all, fold the first
    // two channels in as stereo so nothing is lost.
    if !used_fl && !used_fr {
        l += frame[0];
        r += frame[1];
    }
    [l, r]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_curves_match_spec() {
        assert_eq!(volume_gain(VolumeCurve::Linear, 100, false), 1.0);
        assert_eq!(volume_gain(VolumeCurve::Linear, 50, false), 0.5);
        assert_eq!(volume_gain(VolumeCurve::Linear, 0, false), 0.0);
        assert_eq!(volume_gain(VolumeCurve::Perceptual, 100, false), 1.0);
        assert_eq!(volume_gain(VolumeCurve::Perceptual, 50, false), 0.125);
        assert!((20.0 * volume_gain(VolumeCurve::Perceptual, 50, false).log10() + 18.06).abs() < 0.01);
        assert_eq!(volume_gain(VolumeCurve::Perceptual, 0, false), 0.0);
        assert_eq!(volume_gain(VolumeCurve::Perceptual, 80, false), 0.512);
        // mute overrides volume
        assert_eq!(volume_gain(VolumeCurve::Linear, 100, true), 0.0);
    }

    #[test]
    fn smoothing_alpha_scales_with_sample_rate() {
        let a44 = smoothing_alpha(VOLUME_SMOOTH_MS, 44_100);
        let a48 = smoothing_alpha(VOLUME_SMOOTH_MS, 48_000);
        // 1 - exp(-1/(0.025*44100)) = 9.06e-4
        assert!((a44 - 0.000_9062).abs() < 2e-6, "{a44}");
        assert!(a48 < a44);
        assert!(smoothing_alpha(25.0, 0) == 1.0);
    }

    #[test]
    fn gain_smoother_reaches_63_percent_after_one_time_constant() {
        let sr = 48_000u32;
        let alpha = smoothing_alpha(VOLUME_SMOOTH_MS, sr);
        let mut g = GainSmoother::new(1.0, alpha);
        g.set_target(0.0);
        let frames = (sr as f32 * 0.025) as usize;
        let mut last = 1.0;
        for _ in 0..frames {
            last = g.next();
        }
        // after one time constant the remaining fraction is 1/e
        assert!((last - (-1.0f32).exp()).abs() < 0.002, "last={last}");
        for _ in 0..frames * 12 {
            last = g.next();
        }
        assert!(last.abs() < 1e-3, "last={last}");
    }

    #[test]
    fn gain_smoother_snap_is_exact() {
        let mut g = GainSmoother::new(0.5, 0.01);
        g.snap(1.0);
        assert_eq!(g.next(), 1.0);
        g.set_target(0.25);
        assert!(g.next() < 1.0 && g.next() > 0.25);
    }

    #[test]
    fn replaygain_off_track_album_preamp_and_clipping() {
        let tags = ReplayGainTags {
            track_gain_db: Some(-6.0),
            track_peak: Some(0.8),
            album_gain_db: Some(3.0),
            album_peak: Some(1.25),
        };
        // off → unity even with tags
        assert_eq!(resolve_replaygain(ReplayGain::Off, 6.0, true, &tags), 1.0);
        // track: 10^(-6/20) = 0.5012; peak limit 1/0.8 = 1.25 does not bind
        let g = resolve_replaygain(ReplayGain::Track, 0.0, true, &tags);
        assert!((g - 10f32.powf(-6.0 / 20.0)).abs() < 1e-6, "{g}");
        // track + preamp +3 dB
        let g = resolve_replaygain(ReplayGain::Track, 3.0, true, &tags);
        assert!((g - 10f32.powf(-3.0 / 20.0)).abs() < 1e-6, "{g}");
        // album: 10^(+3/20)=1.4125; peak 1.25 → clipping prevention caps at 0.8
        let g = resolve_replaygain(ReplayGain::Album, 0.0, true, &tags);
        assert!((g - 0.8).abs() < 1e-6, "prevent_clipping should cap at 1/peak: {g}");
        // without clipping prevention the album gain is not capped
        let g = resolve_replaygain(ReplayGain::Album, 0.0, false, &tags);
        assert!((g - 10f32.powf(3.0 / 20.0)).abs() < 1e-6, "{g}");
        // negative album gain below the peak limit is never increased
        let tags_quiet = ReplayGainTags { album_gain_db: Some(-3.0), album_peak: Some(0.5), ..Default::default() };
        let g = resolve_replaygain(ReplayGain::Album, 0.0, true, &tags_quiet);
        assert!((g - 10f32.powf(-3.0 / 20.0)).abs() < 1e-6, "{g}");
        // positive gain +6 dB with no peak: 1.995
        let tags2 = ReplayGainTags { track_gain_db: Some(6.0), ..Default::default() };
        let g = resolve_replaygain(ReplayGain::Track, 0.0, true, &tags2);
        assert!((g - 1.995_262).abs() < 1e-4, "{g}");
    }

    #[test]
    fn replaygain_missing_tags_are_unity() {
        let empty = ReplayGainTags::default();
        assert_eq!(resolve_replaygain(ReplayGain::Track, 6.0, true, &empty), 1.0);
        assert_eq!(resolve_replaygain(ReplayGain::Album, 6.0, true, &empty), 1.0);
        // album mode does not borrow the track tag
        let only_track = ReplayGainTags { track_gain_db: Some(-6.0), ..Default::default() };
        assert_eq!(resolve_replaygain(ReplayGain::Album, 0.0, false, &only_track), 1.0);
        // peak <= 0 or NaN is ignored
        let bad_peak = ReplayGainTags { track_gain_db: Some(0.0), track_peak: Some(0.0), ..Default::default() };
        assert_eq!(resolve_replaygain(ReplayGain::Track, 0.0, true, &bad_peak), 1.0);
    }

    #[test]
    fn clamp_sample_limits_without_wrapping() {
        assert_eq!(clamp_sample(2.5), 1.0);
        assert_eq!(clamp_sample(-2.5), -1.0);
        assert_eq!(clamp_sample(0.25), 0.25);
        assert_eq!(clamp_sample(f32::NAN), 0.0);
        assert_eq!(clamp_sample(f32::INFINITY), 1.0);
    }

    #[test]
    fn clamp_seek_keeps_200ms_tail() {
        assert_eq!(clamp_seek_ms(65_000, 60_000), 59_800);
        assert_eq!(clamp_seek_ms(10_000, 60_000), 10_000);
        assert_eq!(clamp_seek_ms(10_000, 0), 10_000);
        assert_eq!(clamp_seek_ms(10_000, 100), 0);
    }

    #[test]
    fn positional_downmix_mono_stereo_and_5_1() {
        assert_eq!(downmix_positional(&[0.5]), [0.5, 0.5]);
        assert_eq!(downmix_positional(&[0.25, -0.5]), [0.25, -0.5]);
        // 5.1: FL FR FC LFE BL BR
        let frame = [0.4, 0.3, 0.2, 0.9, 0.1, 0.5];
        let [l, r] = downmix_positional(&frame);
        let expect_l = 0.4 + 0.2 * MINUS_3DB + 0.1 * MINUS_3DB;
        let expect_r = 0.3 + 0.2 * MINUS_3DB + 0.5 * MINUS_3DB;
        assert!((l - expect_l).abs() < 1e-6, "{l}");
        assert!((r - expect_r).abs() < 1e-6, "{r}");
        // LFE (0.9) is not folded in
        assert!(l < 0.7 && r < 0.8);
        // 7.1: FL FR FC LFE BL BR SL SR
        let f71 = [0.1, 0.2, 0.3, 0.9, 0.4, 0.5, 0.6, 0.7];
        let [l, r] = downmix_positional(&f71);
        let expect_l = 0.1 + (0.3 + 0.4 + 0.6) * MINUS_3DB;
        let expect_r = 0.2 + (0.3 + 0.5 + 0.7) * MINUS_3DB;
        assert!((l - expect_l).abs() < 1e-6);
        assert!((r - expect_r).abs() < 1e-6);
    }

    #[test]
    fn layout_downmix_respects_channel_bits() {
        use symphonia::core::audio::Channels;
        // 5.1 (FL FR FC LFE RL RR — WAVE order)
        let layout = Channels::FRONT_LEFT
            | Channels::FRONT_RIGHT
            | Channels::FRONT_CENTRE
            | Channels::LFE1
            | Channels::REAR_LEFT
            | Channels::REAR_RIGHT;
        let frame = [0.4, 0.3, 0.2, 0.9, 0.1, 0.5];
        let [l, r] = downmix_frame_layout(&frame, layout);
        let expect_l = 0.4 + 0.2 * MINUS_3DB + 0.1 * MINUS_3DB;
        let expect_r = 0.3 + 0.2 * MINUS_3DB + 0.5 * MINUS_3DB;
        assert!((l - expect_l).abs() < 1e-6);
        assert!((r - expect_r).abs() < 1e-6);
        // 7.1 with side channels
        let layout71 = layout | Channels::SIDE_LEFT | Channels::SIDE_RIGHT;
        let f71 = [0.1, 0.2, 0.3, 0.9, 0.4, 0.5, 0.6, 0.7];
        let [l, r] = downmix_frame_layout(&f71, layout71);
        assert!((l - (0.1 + (0.3 + 0.4 + 0.6) * MINUS_3DB)).abs() < 1e-6);
        assert!((r - (0.2 + (0.3 + 0.5 + 0.7) * MINUS_3DB)).abs() < 1e-6);
        // stereo & mono stay plain copies
        let st = Channels::FRONT_LEFT | Channels::FRONT_RIGHT;
        assert_eq!(downmix_frame_layout(&[0.25, -0.5], st), [0.25, -0.5]);
        assert_eq!(downmix_frame_layout(&[0.25], Channels::FRONT_LEFT), [0.25, 0.25]);
        // quad FL FR RL RR
        let quad = Channels::FRONT_LEFT
            | Channels::FRONT_RIGHT
            | Channels::REAR_LEFT
            | Channels::REAR_RIGHT;
        let [l, r] = downmix_frame_layout(&[0.4, 0.3, 0.1, 0.5], quad);
        assert!((l - (0.4 + 0.1 * MINUS_3DB)).abs() < 1e-6);
        assert!((r - (0.3 + 0.5 * MINUS_3DB)).abs() < 1e-6);
    }
}
