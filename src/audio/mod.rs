#![allow(unused_imports)]
// This module is the audio backend library inside the ymp binary crate; much of
// the public surface (commands, events, device helpers, compat shims) is
// consumed by the daemon/UI tasks and by the offline tests rather than by
// `main.rs` directly.
#![allow(dead_code)]
//! Audio engine for ymp (docs/ymp.md §6).
//!
//! Pipelines and modules:
//!
//! * [`ring`] — lock-free SPSC rings (PCM frames, markers, callback events) and
//!   the independent lock-free tap ring for the spectrum.
//! * [`shared`] — atomics shared across engine / worker / callback.
//! * [`render`] — the real-time callback core ([`render::RenderCore`]): no
//!   locks, no allocation, no I/O; volume / ReplayGain smoothing, pause fade,
//!   hard clamp, sample conversion, audible position + latency-compensated
//!   `Started`/`Ended`.
//! * [`decoder`] — Symphonia (mp3/flac/m4a-AAC/wav/aiff/ogg) + macOS native
//!   ALAC via AudioToolbox ([`alac`]); ALAC prefers the native path and falls
//!   back to Symphonia's ALAC codec.
//! * [`resampler`] — fixed-phase windowed-sinc (Blackman-Harris) resampler with
//!   exact-length flush (replaces the old linear interpolation).
//! * [`dsp`] / [`replaygain`] — volume curves, smoothing coefficients,
//!   ReplayGain resolution + lofty tag reading, standard multi-channel downmix.
//! * [`worker`] — decode worker thread (preload / gapless, decoder reuse on
//!   seek, generation filtering, ring-full condition-variable waiting).
//! * [`output`] — [`OutputBackend`] abstraction: cpal/CoreAudio backend, device
//!   enumeration/selection/rate policy, and the offline [`VirtualOutput`] sink.
//! * [`engine`] — [`AudioEngine`] handle + [`AudioCommand`] / [`AudioEvent`] /
//!   [`AudioState`] and the engine thread.
//! * [`compat`] — legacy 0.0.1 [`Player`] API preserved for `app.rs`.

pub mod alac;
pub mod compat;
pub mod decoder;
pub mod dsp;
pub mod engine;
pub mod eq;
pub mod output;
pub mod render;
pub mod replaygain;
pub mod resampler;
pub mod ring;
pub mod shared;
pub mod worker;

#[cfg(test)]
mod tests;

pub use compat::Player;
pub use decoder::{supported_extensions, AudioDecoder, DecoderBackend};
pub use dsp::{
    clamp_seek_ms, resolve_replaygain, volume_gain, ReplayGainTags, MINUS_3DB, RG_RAMP_MS,
    VOLUME_SMOOTH_MS,
};
pub use engine::{
    AudioCommand, AudioEngine, AudioErrorKind, AudioEvent, AudioEventReceiver, AudioState,
    EngineSettings, NextTrack,
};
pub use output::{
    decide_output_rate, list_output_devices, select_device, AudioDeviceInfo, CpalOutput,
    OutputBackend, OutputPlan, OutputRequest, VirtualOutput, VirtualOutputConfig, VirtualSink,
};
pub use replaygain::read_replaygain_tags;
pub use resampler::SincResampler;
pub use shared::PlaybackState;
pub use worker::{NextTrackSpec, TrackGainSpec as TrackGain};

/// Spectral tap length (mono post-volume samples kept for the UI).
pub const TAP_LEN: usize = ring::TAP_LEN;
