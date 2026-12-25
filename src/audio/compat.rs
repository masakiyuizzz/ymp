//! Compatibility layer preserving the 0.0.1 [`Player`] API on top of the new
//! engine, so existing `app.rs` / `selftest.rs` keep compiling and behaving.
//!
//! The legacy API used a linear 0–1 volume and optionally replayed the next
//! track after `take_ended()`; it maps to [`AudioEngine`] with the linear
//! volume curve and `TrackGain::Auto` (ReplayGain is off by default).

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use crate::audio::engine::{AudioEngine, AudioEvent, AudioEventReceiver};
use crate::audio::worker::TrackGainSpec;
use crate::config::{Config, VolumeCurve};

/// Legacy player handle (0.0.1 API). Internally backed by [`AudioEngine`].
pub struct Player {
    engine: AudioEngine,
    events: AudioEventReceiver,
    ended: Mutex<bool>,
    errors: Mutex<VecDeque<String>>,
}

impl Player {
    /// Spawn the engine. `volume` is the old linear 0.0–1.0 gain (values above
    /// 1.0 are clamped to 1.0).
    pub fn spawn(volume: f32) -> Player {
        let mut cfg = Config::default();
        let v = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        cfg.playback.volume = (v * 100.0).round() as u8;
        cfg.playback.volume_curve = VolumeCurve::Linear;
        cfg.playback.gapless = true;
        cfg.playback.preload = true;
        let engine = AudioEngine::spawn(&cfg);
        let events = engine.events();
        Player {
            engine,
            events,
            ended: Mutex::new(false),
            errors: Mutex::new(VecDeque::new()),
        }
    }

    fn drain_events(&self) {
        while let Some(ev) = self.events.try_recv() {
            match ev {
                AudioEvent::Ended { .. } => {
                    *self.ended.lock().unwrap_or_else(|e| e.into_inner()) = true;
                }
                AudioEvent::Error { message, .. } => {
                    let mut q = self.errors.lock().unwrap_or_else(|e| e.into_inner());
                    if q.len() < 32 {
                        q.push_back(message);
                    }
                }
                _ => {}
            }
        }
    }

    /// Load a file and start playing from `start` seconds.
    pub fn load(&self, path: &Path, start: f64) {
        self.drain_events();
        let start_ms = if start.is_finite() && start > 0.0 {
            (start * 1000.0).round() as u64
        } else {
            0
        };
        self.engine
            .load_with(path.to_path_buf(), start_ms, true, TrackGainSpec::Auto);
    }

    pub fn toggle(&self) {
        self.engine.toggle();
    }

    /// Seek to `secs` seconds (clamped to the track duration by the engine).
    pub fn seek(&self, secs: f64) {
        let ms = if secs.is_finite() && secs > 0.0 {
            (secs * 1000.0).round() as u64
        } else {
            0
        };
        self.engine.seek_ms(ms);
    }

    /// Set linear volume (0.0–1.0; values above 1.5 were allowed before, now
    /// clamped to 1.0).
    pub fn set_volume(&self, v: f32) {
        let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        self.engine.set_volume((v * 100.0).round() as u8);
    }

    pub fn stop(&self) {
        self.engine.stop();
    }

    /// Stop the engine and wait for its threads (old `Cmd::Quit`).
    pub fn quit(&self) {
        self.engine.shutdown();
    }

    pub fn paused(&self) -> bool {
        self.engine.is_paused()
    }

    pub fn duration(&self) -> Duration {
        Duration::from_millis(self.engine.duration_ms())
    }

    pub fn position(&self) -> Duration {
        Duration::from_millis(self.engine.position_ms())
    }

    /// Output sample rate actually in use.
    pub fn rate(&self) -> u32 {
        self.engine.output_rate()
    }

    /// Latest post-volume mono samples for the spectrum analyser.
    pub fn tap(&self, out: &mut Vec<f32>) {
        self.engine.tap(out);
    }

    /// True once after the current track finished playing out (latency
    /// compensated).
    pub fn take_ended(&self) -> bool {
        self.drain_events();
        let mut e = self.ended.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *e)
    }

    /// Next pending error message (load/decode/output), if any.
    pub fn take_error(&self) -> Option<String> {
        self.drain_events();
        self.errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    /// Engine thread alive and output available (old semantics: false when the
    /// engine could not start audio output). While the engine is still
    /// building its first stream this reports `true`, matching the legacy
   /// behaviour where `alive()` was checked right after `spawn` (e.g.
    /// `App::new`).
    pub fn alive(&self) -> bool {
        self.engine.is_alive() && (self.engine.has_output() || !self.engine.output_init_done())
    }
}
