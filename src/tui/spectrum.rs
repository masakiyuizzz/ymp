//! Spectrum model for the STAGE panel (design §4.10).
//!
//! The daemon computes the bands and pushes `SessionEvent::Spectrum` frames
//! while a UI is attached; the UI only smooths, keeps peak caps and decays to
//! zero when playback stops. Nothing here runs an FFT.

use std::time::{Duration, Instant};

/// Peak caps hold for 300 ms, then fall one row per frame.
pub const PEAK_HOLD_MS: u64 = 300;

#[derive(Debug, Clone)]
pub struct Spectrum {
    pub bands: Vec<f32>,
    pub peaks: Vec<f32>,
    peak_hold: Vec<Option<Instant>>,
    pub smoothing: f32,
    pub last_push: Option<Instant>,
    pub decaying: bool,
}

impl Spectrum {
    pub fn new(bands: usize, smoothing: f32) -> Self {
        let bands = bands.max(1);
        Self {
            bands: vec![0.0; bands],
            peaks: vec![0.0; bands],
            peak_hold: vec![None; bands],
            smoothing: smoothing.clamp(0.0, 0.95),
            last_push: None,
            decaying: false,
        }
    }

    pub fn resize(&mut self, bands: usize) {
        let bands = bands.max(1);
        if bands == self.bands.len() {
            return;
        }
        self.bands.resize(bands, 0.0);
        self.peaks.resize(bands, 0.0);
        self.peak_hold.resize(bands, None);
    }

    /// Apply one daemon frame with exponential smoothing.
    pub fn push(&mut self, bands: &[f32], now: Instant) {
        self.resize(bands.len().max(1));
        for (index, value) in bands.iter().enumerate() {
            let target = value.clamp(0.0, 1.0);
            let previous = self.bands[index];
            let smoothed = previous * self.smoothing + target * (1.0 - self.smoothing);
            self.bands[index] = smoothed;
            if smoothed >= self.peaks[index] {
                self.peaks[index] = smoothed;
                self.peak_hold[index] = Some(now);
            }
        }
        self.last_push = Some(now);
        self.decaying = false;
    }

    /// Decay towards zero (paused / stopped). Returns true while still moving.
    pub fn decay(&mut self, now: Instant) -> bool {
        let mut moving = false;
        for index in 0..self.bands.len() {
            let value = self.bands[index] * 0.7;
            if value < 0.01 {
                self.bands[index] = 0.0;
            } else {
                self.bands[index] = value;
                moving = true;
            }
            let hold_expired = match self.peak_hold[index] {
                Some(start) => now.saturating_duration_since(start)
                    >= Duration::from_millis(PEAK_HOLD_MS),
                None => true,
            };
            if hold_expired && self.peaks[index] > 0.0 {
                let next = (self.peaks[index] - 0.12).max(0.0);
                self.peaks[index] = next;
                if next > 0.0 {
                    moving = true;
                }
            }
        }
        self.decaying = moving;
        moving
    }

    /// True when nothing is animating and no redraw is needed.
    pub fn is_quiet(&self) -> bool {
        !self.decaying
            && self.bands.iter().all(|v| *v <= 0.0)
            && self.peaks.iter().all(|v| *v <= 0.0)
    }

    #[allow(dead_code)]
    pub fn max_band(&self) -> f32 {
        self.bands.iter().copied().fold(0.0, f32::max)
    }
}
