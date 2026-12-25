//! Shared lock-free state between the engine thread, decode worker, audio
//! callback and API handles. Everything here is atomic or an SPSC endpoint:
//! the audio callback only touches atomics and pre-allocated ring slots.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

/// Maximum number of track segments tracked inside the audio callback
/// (covers 3 s of ≥ 23 ms tracks at the default `decode_ahead_ms`).
/// Workers reserve two slots before emitting a segment, so the callback can
/// never overflow this array.
pub const SEG_CAP: usize = 64;
/// Marker FIFO capacity (Start/End pairs → at least 128 tracks).
pub const MARKER_CAP: usize = 256;
/// Callback → engine event FIFO capacity.
pub const CB_EVENT_CAP: usize = 256;

/// Descriptor pushed by the decode worker into the marker ring *before* the
/// track's frames and *after* its last frame respectively. Both markers and PCM
/// frames are FIFO, so the callback can attribute every frame to a track even
/// when several gapless tracks are queued.
#[derive(Clone, Copy, Debug)]
pub enum Marker {
    Start {
        gen: u64,
        track_id: u64,
        seg_seq: u64,
        base_us: u64,
        /// Output sample rate of the frames that follow.
        rate: u32,
        duration_ms: u64,
        /// Linear gain applied before the volume stage (ReplayGain).
        gain: f32,
        source_rate: u32,
    },
    End {
        seg_seq: u64,
        /// Exact number of stereo frames written to the ring for this pass.
        frames: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CbEventKind {
    /// The first frame of a track became audible.
    Started = 0,
    /// The last frame of a track finished playing out (after device latency).
    Ended = 1,
    /// Playback ran dry (buffering).
    Underrun = 2,
    UnderrunEnd = 3,
}

#[derive(Clone, Copy, Debug)]
pub struct CbEvent {
    pub kind: CbEventKind,
    pub gen: u64,
    pub track_id: u64,
    /// duration_ms for Started/Ended, 0 otherwise.
    pub value: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PlaybackState {
    Stopped = 0,
    Playing = 1,
    Paused = 2,
}

impl PlaybackState {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => PlaybackState::Playing,
            2 => PlaybackState::Paused,
            _ => PlaybackState::Stopped,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PlaybackState::Stopped => "stopped",
            PlaybackState::Playing => "playing",
            PlaybackState::Paused => "paused",
        }
    }
}

/// Cross-thread atomics. Written by the engine (commands/state) or the audio
/// callback (position, audible track, flush ack, buffering); read by handles.
pub struct Shared {
    /// Engine epoch: bumped on every Load / Seek / Stop to discard stale worker work.
    pub generation: AtomicU64,
    /// Ring flush handshake: worker bumps `flush_req`; the audio callback
    /// drains the PCM/marker rings, resets its segment accounting and stores
    /// the value into `flush_ack` (lock-free, checked at the top of each fill).
    pub flush_req: AtomicU64,
    pub flush_ack: AtomicU64,
    /// True when the callback should not consume frames (paused/stopped).
    pub paused: AtomicBool,
    pub state: AtomicU8,
    pub buffering: AtomicBool,
    /// User-facing volume 0–100 and mute flag.
    pub volume: AtomicU8,
    pub muted: AtomicBool,
    /// Effective linear gain after volume curve and mute (f32 bits).
    pub volume_target_bits: AtomicU32,
    /// Last audible position / duration (microseconds / milliseconds).
    pub position_us: AtomicU64,
    pub duration_ms: AtomicU64,
    /// Engine-selected current track (front of the playback queue).
    pub track_id: AtomicU64,
    /// Track currently being heard according to the callback.
    pub audible_track_id: AtomicU64,
    pub output_rate: AtomicU32,
    pub output_channels: AtomicU16,
    /// Number of segments whose audible end has been emitted (callback → worker
    /// flow control for the segment array).
    pub segments_retired: AtomicU64,
    /// Incremented on every callback invocation (diagnostics/tests).
    pub callback_ticks: AtomicU64,
    /// PCM frames currently buffered in the ring (diagnostics/tests).
    pub buffered_frames: AtomicU64,
    /// Number of times the worker had to open a decoder (diagnostics/tests:
    /// seeks reuse open decoders and must not increase this).
    pub decoder_opens: AtomicU64,
    /// True while an output stream is running and its callback is ticking.
    pub output_active: AtomicBool,
    /// Set once the engine performed its first output-stream attempt.
    pub init_done: AtomicBool,
    pub alive: AtomicBool,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            generation: AtomicU64::new(0),
            flush_req: AtomicU64::new(0),
            flush_ack: AtomicU64::new(0),
            paused: AtomicBool::new(true),
            state: AtomicU8::new(PlaybackState::Stopped as u8),
            buffering: AtomicBool::new(false),
            volume: AtomicU8::new(80),
            muted: AtomicBool::new(false),
            volume_target_bits: AtomicU32::new(1.0f32.to_bits()),
            position_us: AtomicU64::new(0),
            duration_ms: AtomicU64::new(0),
            track_id: AtomicU64::new(0),
            audible_track_id: AtomicU64::new(0),
            output_rate: AtomicU32::new(0),
            output_channels: AtomicU16::new(2),
            segments_retired: AtomicU64::new(0),
            callback_ticks: AtomicU64::new(0),
            buffered_frames: AtomicU64::new(0),
            decoder_opens: AtomicU64::new(0),
            output_active: AtomicBool::new(false),
            init_done: AtomicBool::new(false),
            alive: AtomicBool::new(true),
        })
    }

    /// Request a ring flush; returns the new sequence number to wait for.
    pub fn request_flush(&self) -> u64 {
        self.flush_req.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn flush_requested(&self) -> u64 {
        self.flush_req.load(Ordering::Acquire)
    }

    pub fn flush_acked(&self) -> u64 {
        self.flush_ack.load(Ordering::Acquire)
    }

    pub fn playback_state(&self) -> PlaybackState {
        PlaybackState::from_u8(self.state.load(Ordering::Relaxed))
    }

    pub fn set_playback_state(&self, state: PlaybackState) {
        self.state.store(state as u8, Ordering::Relaxed);
    }

    pub fn position_ms(&self) -> u64 {
        self.position_us.load(Ordering::Relaxed) / 1000
    }

    pub fn audible_track(&self) -> u64 {
        self.audible_track_id.load(Ordering::Relaxed)
    }
}
