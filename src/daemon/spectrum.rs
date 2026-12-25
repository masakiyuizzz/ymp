//! Spectrum analyser used by the session daemon to stream band levels to
//! UI clients.
//!
//! The daemon taps the engine's post-volume mono samples, runs one FFT per
//! frame and maps the magnitudes onto logarithmically spaced bands. Values
//! are normalised to 0.0..=1.0 so the UI can render them without knowing
//! anything about the sample rate or the window size.
//!
//! The analyser itself is stateless with respect to time: the daemon decides
//! when to call update (only while a UI client is attached and playback is
//! playing), so no analysis happens while nothing consumes the frames.

use std::sync::Arc;
use std::time::Duration;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::config::GraphicsConfig;

/// FFT window used for every frame.
pub const WINDOW: usize = 1024;
/// Lowest band edge in Hz.
const LOW_HZ: f32 = 45.0;
/// Highest band edge in Hz (capped by the Nyquist frequency).
const HIGH_HZ: f32 = 16_000.0;
/// dBFS floor mapped onto 0.0.
const DB_FLOOR: f32 = -70.0;
/// dBFS range mapped onto 0.0..=1.0.
const DB_RANGE: f32 = 64.0;
/// Hard bounds for the band count (config already validates 8..=64).
const MIN_BANDS: usize = 1;
const MAX_BANDS: usize = 64;

/// Effective spectrum settings for one session (from [graphics]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpectrumSettings {
    /// Master switch: when false the daemon never taps or analyses audio.
    pub enabled: bool,
    /// Number of bands per frame (length of the event payload).
    pub bands: usize,
    /// Frames per second the daemon aims for.
    pub fps: u8,
    /// Smoothing factor in 0.0..=0.95 (higher = smoother / slower release).
    pub smoothing: f32,
}

impl SpectrumSettings {
    /// Derive the settings from the graphics config, clamping defensively so
    /// a hand-built Config can never produce a zero-band or zero-fps pump.
    pub fn from_config(graphics: &GraphicsConfig) -> Self {
        Self {
            enabled: graphics.spectrum,
            bands: (graphics.spectrum_bands as usize).clamp(MIN_BANDS, MAX_BANDS),
            fps: graphics.spectrum_fps.clamp(5, 60),
            smoothing: graphics.spectrum_smoothing.clamp(0.0, 0.95),
        }
    }

    /// Frame interval for the configured fps.
    pub fn frame_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.fps.max(1)))
    }
}

/// Band analyser: FFT + logarithmic band mapping + exponential smoothing.
pub struct Analyzer {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    buf: Vec<Complex<f32>>,
    edges: Vec<usize>,
    rate: f32,
    bands: usize,
    smoothing: f32,
    smooth: Vec<f32>,
}

impl Analyzer {
    pub fn new(settings: SpectrumSettings) -> Self {
        let bands = settings.bands.clamp(MIN_BANDS, MAX_BANDS);
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(WINDOW);
        let window = (0..WINDOW)
            .map(|i| {
                let x = std::f32::consts::PI * 2.0 * i as f32 / (WINDOW as f32 - 1.0);
                0.5 - 0.5 * x.cos()
            })
            .collect();
        let mut me = Self {
            fft,
            window,
            buf: vec![Complex::new(0.0, 0.0); WINDOW],
            edges: Vec::new(),
            rate: 0.0,
            bands,
            smoothing: settings.smoothing.clamp(0.0, 0.95),
            smooth: vec![0.0; bands],
        };
        me.set_rate(48_000.0);
        me
    }

    /// Number of bands produced by every update call.
    pub fn bands(&self) -> usize {
        self.bands
    }

    fn set_rate(&mut self, rate: f32) {
        let rate = if rate.is_finite() && rate > 1.0 {
            rate
        } else {
            48_000.0
        };
        if (self.rate - rate).abs() < 1.0 && !self.edges.is_empty() {
            self.rate = rate;
            return;
        }
        self.rate = rate;
        let nyquist = rate / 2.0;
        let hi = nyquist.min(HIGH_HZ).max(LOW_HZ * 2.0);
        let max_bin = (WINDOW / 2 - 1) as f32;
        let mut edges: Vec<usize> = (0..=self.bands)
            .map(|b| {
                let t = b as f32 / self.bands as f32;
                let f = LOW_HZ * (hi / LOW_HZ).powf(t);
                let bin = (f / nyquist * (WINDOW / 2) as f32).round();
                bin.clamp(1.0, max_bin) as usize
            })
            .collect();
        // Keep the edges strictly increasing even for very small windows.
        for b in 1..edges.len() {
            if edges[b] <= edges[b - 1] {
                edges[b] = (edges[b - 1] + 1).min(max_bin as usize);
            }
        }
        self.edges = edges;
    }

    /// Feed the most recent mono samples; returns the smoothed band levels.
    /// The slice length is always bands and every value is within 0.0..=1.0.
    /// Empty input keeps the previous levels (the caller decides when to
    /// analyse at all, so no decay is applied here).
    pub fn update(&mut self, samples: &[f32], rate: f32) -> &[f32] {
        self.set_rate(rate);
        let n = samples.len().min(WINDOW);
        if n == 0 {
            return &self.smooth;
        }
        let start = samples.len() - n;
        let offset = WINDOW - n;
        for value in self.buf.iter_mut() {
            *value = Complex::new(0.0, 0.0);
        }
        for i in 0..n {
            self.buf[offset + i] = Complex::new(samples[start + i] * self.window[i], 0.0);
        }
        self.fft.process(&mut self.buf);

        // Higher smoothing = slower reaction, mostly on the release side.
        let up = (1.0 - self.smoothing * 0.5).clamp(0.05, 1.0);
        let down = (1.0 - self.smoothing).clamp(0.05, 1.0);
        let half = WINDOW / 2;
        for b in 0..self.bands {
            let lo = self.edges[b];
            let hi = self.edges[b + 1].max(lo + 1).min(half);
            let mut mag = 0.0f32;
            for k in lo..hi {
                let m = self.buf[k].norm();
                if m > mag {
                    mag = m;
                }
            }
            let db = 20.0 * (mag / (WINDOW as f32 * 0.25)).max(1e-6).log10();
            let v = ((db - DB_FLOOR) / DB_RANGE).clamp(0.0, 1.0);
            let cur = self.smooth[b];
            let alpha = if v > cur { up } else { down };
            self.smooth[b] = (cur + (v - cur) * alpha).clamp(0.0, 1.0);
        }
        &self.smooth
    }

    /// Reset the smoothed levels (used when the pump restarts).
    pub fn reset(&mut self) {
        for value in self.smooth.iter_mut() {
            *value = 0.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, rate: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate).sin() * 0.5)
            .collect()
    }

    fn settings(bands: usize, smoothing: f32) -> SpectrumSettings {
        SpectrumSettings {
            enabled: true,
            bands,
            fps: 30,
            smoothing,
        }
    }

    #[test]
    fn band_count_follows_settings_and_values_stay_normalised() {
        let mut analyzer = Analyzer::new(settings(24, 0.0));
        assert_eq!(analyzer.bands(), 24);
        let samples = sine(1_000.0, 48_000.0, WINDOW * 2);
        let bands = analyzer.update(&samples, 48_000.0).to_vec();
        assert_eq!(bands.len(), 24);
        assert!(bands.iter().all(|v| (0.0..=1.0).contains(v)), "{bands:?}");
        assert!(bands.iter().any(|v| *v > 0.2), "{bands:?}");
    }

    #[test]
    fn silence_maps_to_zero_and_smoothing_slows_the_release() {
        let mut fast = Analyzer::new(settings(8, 0.0));
        let mut slow = Analyzer::new(settings(8, 0.9));
        let loud = sine(440.0, 48_000.0, WINDOW * 2);
        let silence = vec![0.0f32; WINDOW];
        fast.update(&loud, 48_000.0);
        slow.update(&loud, 48_000.0);
        let fast_quiet = fast.update(&silence, 48_000.0).to_vec();
        let slow_quiet = slow.update(&silence, 48_000.0).to_vec();
        assert!(fast_quiet.iter().all(|v| *v < 0.05), "{fast_quiet:?}");
        assert!(slow_quiet.iter().all(|v| (0.0..=1.0).contains(v)));
        assert!(
            slow_quiet.iter().sum::<f32>() >= fast_quiet.iter().sum::<f32>(),
            "smoothing should keep more energy after silence"
        );
    }

    #[test]
    fn empty_input_and_rate_changes_are_safe() {
        let mut analyzer = Analyzer::new(settings(16, 0.6));
        let before = analyzer.update(&[], 48_000.0).to_vec();
        assert_eq!(before.len(), 16);
        assert!(before.iter().all(|v| *v == 0.0));
        let samples = sine(440.0, 44_100.0, WINDOW);
        let after = analyzer.update(&samples, 44_100.0).to_vec();
        assert_eq!(after.len(), 16);
        assert!(after.iter().all(|v| (0.0..=1.0).contains(v)));
        // A bogus rate falls back instead of producing NaN/empty edges.
        let bogus = analyzer.update(&samples, 0.0).to_vec();
        assert_eq!(bogus.len(), 16);
        assert!(bogus.iter().all(|v| (0.0..=1.0).contains(v)));
        analyzer.reset();
        assert!(analyzer.update(&[], 48_000.0).iter().all(|v| *v == 0.0));
    }

    #[test]
    fn settings_from_config_clamp_and_convert() {
        let mut graphics = GraphicsConfig::default();
        graphics.spectrum_bands = 64;
        graphics.spectrum_fps = 60;
        graphics.spectrum_smoothing = 0.95;
        let settings = SpectrumSettings::from_config(&graphics);
        assert!(settings.enabled);
        assert_eq!(settings.bands, 64);
        assert_eq!(settings.fps, 60);
        assert!((settings.smoothing - 0.95).abs() < f32::EPSILON);
        assert!(settings.frame_interval() <= Duration::from_millis(17));

        graphics.spectrum = false;
        graphics.spectrum_bands = 0;
        graphics.spectrum_fps = 0;
        graphics.spectrum_smoothing = 5.0;
        let clamped = SpectrumSettings::from_config(&graphics);
        assert!(!clamped.enabled);
        assert_eq!(clamped.bands, MIN_BANDS);
        assert_eq!(clamped.fps, 5);
        assert!((clamped.smoothing - 0.95).abs() < f32::EPSILON);
    }
}
