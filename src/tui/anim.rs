//! Motion state (design §5).
//!
//! Every effect has an explicit duration and a stop condition; with
//! `animations = off` (or `reduce_motion`) all offsets collapse to zero and
//! the UI keeps only the functional updates (progress, spectrum).

#![allow(dead_code)]

use std::time::{Duration, Instant};

pub const FOCUS_MS: u64 = 120;
pub const OVERLAY_IN_MS: u64 = 150;
pub const OVERLAY_OUT_MS: u64 = 80;
#[allow(dead_code)]
pub const SCRIM_MS: u64 = 100;
pub const TOAST_IN_MS: u64 = 120;
pub const TOAST_OUT_MS: u64 = 80;
pub const SHAKE_MS: u64 = 300;
pub const MODE_FLASH_MS: u64 = 150;
pub const DETACH_FLASH_MS: u64 = 120;
pub const LYRICS_MS: u64 = 180;
pub const SHIMMER_MS: u64 = 1500;
/// Progress head advances at 4 Hz (functional, not decorative).
pub const PROGRESS_TICK_MS: u64 = 250;

fn phase(start: Option<Instant>, now: Instant, total_ms: u64, frames: u64) -> Option<u64> {
    let start = start?;
    let elapsed = now.saturating_duration_since(start);
    if elapsed >= Duration::from_millis(total_ms) {
        return None;
    }
    let frame = (elapsed.as_millis() as u64 * frames) / total_ms.max(1);
    Some(frame.min(frames.saturating_sub(1)))
}

#[derive(Debug, Clone, Default)]
pub struct Anim {
    /// Master switch (design §5.3).
    pub enabled: bool,
    pub focus: Option<Instant>,
    pub overlay_in: Option<Instant>,
    pub overlay_out: Option<Instant>,
    pub toast_in: Option<Instant>,
    pub toast_out: Option<Instant>,
    pub shake: Option<Instant>,
    pub mode_flash: Option<Instant>,
    pub detach_flash: Option<Instant>,
    pub lyrics: Option<Instant>,
    pub shimmer: Option<Instant>,
}

impl Anim {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    /// Update the master switch after a settings change (motion tier).
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            *self = Anim::new(false);
        }
    }

    /// Earliest moment an effect needs another frame.
    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.enabled {
            return None;
        }
        let mut deadline: Option<Instant> = None;
        let mut consider = |start: Option<Instant>, ms: u64| {
            if let Some(start) = start {
                let end = start + Duration::from_millis(ms);
                if Instant::now() < end {
                    deadline = Some(match deadline {
                        Some(current) if current <= end => current,
                        _ => end,
                    });
                }
            }
        };
        consider(self.focus, FOCUS_MS);
        consider(self.overlay_in, OVERLAY_IN_MS);
        consider(self.overlay_out, OVERLAY_OUT_MS);
        consider(self.toast_in, TOAST_IN_MS);
        consider(self.toast_out, TOAST_OUT_MS);
        consider(self.shake, SHAKE_MS);
        consider(self.mode_flash, MODE_FLASH_MS);
        consider(self.detach_flash, DETACH_FLASH_MS);
        consider(self.lyrics, LYRICS_MS);
        consider(self.shimmer, SHIMMER_MS);
        deadline
    }

    pub fn is_active(&self, now: Instant) -> bool {
        self.enabled
            && (phase(self.focus, now, FOCUS_MS, 2).is_some()
                || phase(self.overlay_in, now, OVERLAY_IN_MS, 3).is_some()
                || phase(self.overlay_out, now, OVERLAY_OUT_MS, 2).is_some()
                || phase(self.toast_in, now, TOAST_IN_MS, 3).is_some()
                || phase(self.toast_out, now, TOAST_OUT_MS, 2).is_some()
                || phase(self.shake, now, SHAKE_MS, 6).is_some()
                || phase(self.mode_flash, now, MODE_FLASH_MS, 1).is_some()
                || phase(self.detach_flash, now, DETACH_FLASH_MS, 1).is_some()
                || phase(self.lyrics, now, LYRICS_MS, 3).is_some()
                || phase(self.shimmer, now, SHIMMER_MS, 3).is_some())
    }

    /// Rows an entering/exiting overlay is shifted down (design §5.1 #3/#4).
    pub fn overlay_offset(&self, now: Instant) -> u16 {
        if !self.enabled {
            return 0;
        }
        if let Some(frame) = phase(self.overlay_in, now, OVERLAY_IN_MS, 3) {
            return (3 - frame) as u16;
        }
        if let Some(frame) = phase(self.overlay_out, now, OVERLAY_OUT_MS, 2) {
            return (frame + 1) as u16;
        }
        0
    }

    pub fn toast_offset(&self, now: Instant) -> u16 {
        if !self.enabled {
            return 0;
        }
        if let Some(frame) = phase(self.toast_in, now, TOAST_IN_MS, 3) {
            return (2 - frame.min(2)) as u16;
        }
        if let Some(frame) = phase(self.toast_out, now, TOAST_OUT_MS, 2) {
            return (frame + 1) as u16;
        }
        0
    }

    /// Horizontal jitter for the error banner (design §5.1 #8).
    pub fn shake_offset(&self, now: Instant) -> i16 {
        if !self.enabled {
            return 0;
        }
        match phase(self.shake, now, SHAKE_MS, 6) {
            Some(0) | Some(4) => 1,
            Some(1) | Some(3) | Some(5) => -1,
            Some(2) => 1,
            _ => 0,
        }
    }

    /// 0 = old bar colour, 1 = focus colour (2 frames, design §5.1 #1).
    #[allow(dead_code)]
    pub fn focus_step(&self, now: Instant) -> u8 {
        if !self.enabled {
            return 1;
        }
        match phase(self.focus, now, FOCUS_MS, 2) {
            Some(0) => 0,
            _ => 1,
        }
    }

    pub fn mode_flash_on(&self, now: Instant) -> bool {
        self.enabled && phase(self.mode_flash, now, MODE_FLASH_MS, 1).is_some()
    }

    pub fn detach_flash_on(&self, now: Instant) -> bool {
        self.enabled && phase(self.detach_flash, now, DETACH_FLASH_MS, 1).is_some()
    }

    #[allow(dead_code)]
    pub fn lyrics_step(&self, now: Instant) -> u8 {
        if !self.enabled {
            return 0;
        }
        phase(self.lyrics, now, LYRICS_MS, 3).unwrap_or(0) as u8
    }

    /// Shimmer frame at 2 fps, stopping after 1.5 s (design §5.1 #14).
    pub fn shimmer_frame(&self, now: Instant) -> Option<usize> {
        let start = self.shimmer?;
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= Duration::from_millis(SHIMMER_MS) {
            return None;
        }
        Some((elapsed.as_millis() as usize / 500) % 3)
    }

    pub fn clear_expired(&mut self, now: Instant) {
        let clear = |slot: &mut Option<Instant>, ms: u64| {
            if let Some(start) = *slot {
                if now.saturating_duration_since(start) >= Duration::from_millis(ms) {
                    *slot = None;
                }
            }
        };
        clear(&mut self.focus, FOCUS_MS);
        clear(&mut self.overlay_in, OVERLAY_IN_MS);
        clear(&mut self.overlay_out, OVERLAY_OUT_MS);
        clear(&mut self.toast_in, TOAST_IN_MS);
        clear(&mut self.toast_out, TOAST_OUT_MS);
        clear(&mut self.shake, SHAKE_MS);
        clear(&mut self.mode_flash, MODE_FLASH_MS);
        clear(&mut self.detach_flash, DETACH_FLASH_MS);
        clear(&mut self.lyrics, LYRICS_MS);
        clear(&mut self.shimmer, SHIMMER_MS);
    }
}
