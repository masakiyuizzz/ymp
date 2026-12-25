//! Decode worker thread.
//!
//! Owns every blocking operation: opening files, seeking, decoding,
//! resampling, ReplayGain tag reading and waiting for ring space. The engine
//! thread never blocks on any of this (§6.1).
//!
//! Key behaviours:
//! * **generation filtering** — every Load/Seek/Stop carries the engine epoch;
//!   commands whose generation is not current are discarded, so rapid seeks
//!   land on the last target and stale work never touches the ring.
//! * **decoder reuse** — seeking reuses the open decoder (or one of the last
//!   few finished decoders kept in `recent`), reopening only as a last resort.
//! * **flush handshake** — ring resets are requested with `Shared::request_flush`
//!   and the worker waits for the audio callback to acknowledge (`flush_ack`),
//!   so stale frames are always dropped by the consumer.
//! * **gapless preload** — when the head track reaches EOF and a next track was
//!   provided (gapless enabled), the worker pushes `End(head)` then
//!   `Start(next)` and keeps producing into the ring; boundaries contain zero
//!   silence frames.
//! * **ring-full waiting** — the worker sleeps on a condition variable (woken
//!   immediately by engine commands, with a short timed wait for consumer
//!   progress) instead of busy-spinning; the audio callback never signals.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::audio::decoder::AudioDecoder;
use crate::audio::dsp::{clamp_seek_ms, resolve_replaygain, ReplayGainTags};
use crate::audio::replaygain::read_replaygain_tags;
use crate::audio::resampler::SincResampler;
use crate::audio::ring::SpscProducer;
use crate::audio::shared::{Marker, Shared, MARKER_CAP, SEG_CAP};
use crate::config::{ReplayGain, ResamplerQuality};

/// How a track's linear gain is determined.
#[derive(Clone, Debug, PartialEq)]
pub enum TrackGainSpec {
    /// Resolve ReplayGain tags from the file using the engine's ReplayGain
    /// settings (no tag read at all when the mode is `off`).
    Auto,
    /// Explicit linear gain (already includes ReplayGain + preamp + clipping).
    Linear(f32),
    /// Explicit ReplayGain tags resolved with the engine settings.
    Tags(ReplayGainTags),
}

impl Default for TrackGainSpec {
    fn default() -> Self {
        TrackGainSpec::Auto
    }
}

/// Next track to preload for gapless playback.
#[derive(Clone, Debug)]
pub struct NextTrackSpec {
    pub track_id: u64,
    pub path: PathBuf,
    pub gain: TrackGainSpec,
}

/// ReplayGain settings snapshot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GainSettings {
    pub mode: ReplayGain,
    pub preamp_db: f32,
    pub prevent_clipping: bool,
}

/// Worker-relevant settings (updatable at runtime via `UpdateSettings`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkerSettings {
    pub quality: ResamplerQuality,
    pub decode_ahead_ms: u32,
    pub gapless: bool,
    pub preload: bool,
    pub gain: GainSettings,
}

impl Default for WorkerSettings {
    fn default() -> Self {
        Self {
            quality: ResamplerQuality::High,
            decode_ahead_ms: 3000,
            gapless: true,
            preload: true,
            gain: GainSettings {
                mode: ReplayGain::Off,
                preamp_db: 0.0,
                prevent_clipping: true,
            },
        }
    }
}

/// Commands sent from the engine thread to the worker. Non-blocking for the
/// engine (`mpsc::Sender::send` on an unbounded channel).
#[derive(Debug)]
pub enum WorkerCmd {
    Load {
        gen: u64,
        track_id: u64,
        path: PathBuf,
        start_ms: u64,
        gain: TrackGainSpec,
        settings: WorkerSettings,
    },
    Begin {
        gen: u64,
        out_rate: u32,
        settings: WorkerSettings,
    },
    Seek {
        gen: u64,
        track_id: u64,
        path: PathBuf,
        gain: TrackGainSpec,
        target_ms: u64,
        out_rate: u32,
        settings: WorkerSettings,
        next: Option<NextTrackSpec>,
        emit_event: bool,
    },
    SetNext {
        gen: u64,
        current_track_id: u64,
        current_path: PathBuf,
        current_gain: TrackGainSpec,
        next: Option<NextTrackSpec>,
        audible_ms: u64,
        out_rate: u32,
    },
    UpdateSettings(WorkerSettings),
    Stop {
        gen: u64,
    },
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerErrorKind {
    Open,
    Decode,
    Seek,
}

/// Events sent from the worker back to the engine.
#[derive(Clone, Debug)]
pub enum WorkerEvent {
    Opened {
        gen: u64,
        track_id: u64,
        path: PathBuf,
        source_rate: u32,
        source_channels: u16,
        duration_ms: Option<u64>,
        actual_ms: f64,
        gain: f32,
    },
    Seeked {
        gen: u64,
        track_id: u64,
        actual_ms: f64,
        emit_event: bool,
    },
    /// Metadata for a gapless next track that was opened without an engine
    /// handshake.
    TrackOpened {
        gen: u64,
        track_id: u64,
        source_rate: u32,
        source_channels: u16,
        duration_ms: Option<u64>,
    },
    Failed {
        gen: u64,
        track_id: u64,
        path: PathBuf,
        message: String,
        kind: WorkerErrorKind,
        during_load: bool,
    },
}

/// Wake-up handle shared with the engine: the engine notifies after pushing a
/// command; the worker also waits with a short timeout for ring space.
pub type Wake = Arc<(Mutex<()>, Condvar)>;

pub fn new_wake() -> Wake {
    Arc::new((Mutex::new(()), Condvar::new()))
}

pub fn notify_wake(wake: &Wake) {
    let _guard = match wake.0.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    wake.1.notify_all();
}

struct ActiveTrack {
    gen: u64,
    track_id: u64,
    path: PathBuf,
    gain_spec: TrackGainSpec,
    gain: f32,
    decoder: Option<AudioDecoder>,
    source_rate: u32,
    source_channels: u16,
    duration_ms: Option<u64>,
    base_ms: f64,
    resampler: Option<SincResampler>,
    seg_seq: u64,
    frames_written: u64,
    started_marker: bool,
    finished: bool,
}

struct RecentDecoder {
    track_id: u64,
    decoder: AudioDecoder,
    source_rate: u32,
    source_channels: u16,
    duration_ms: Option<u64>,
    gain: f32,
    path: PathBuf,
    gain_spec: TrackGainSpec,
}

struct PreparedNext {
    track_id: u64,
    decoder: AudioDecoder,
    source_rate: u32,
    source_channels: u16,
    duration_ms: Option<u64>,
    gain: f32,
    path: PathBuf,
    gain_spec: TrackGainSpec,
}

impl PreparedNext {
    fn from_recent(r: RecentDecoder) -> Self {
        Self {
            track_id: r.track_id,
            decoder: r.decoder,
            source_rate: r.source_rate,
            source_channels: r.source_channels,
            duration_ms: r.duration_ms,
            gain: r.gain,
            path: r.path,
            gain_spec: r.gain_spec,
        }
    }

    fn into_recent(self) -> RecentDecoder {
        RecentDecoder {
            track_id: self.track_id,
            decoder: self.decoder,
            source_rate: self.source_rate,
            source_channels: self.source_channels,
            duration_ms: self.duration_ms,
            gain: self.gain,
            path: self.path,
            gain_spec: self.gain_spec,
        }
    }
}

struct PendingLoad {
    gen: u64,
    track_id: u64,
    path: PathBuf,
    gain_spec: TrackGainSpec,
    gain: f32,
    decoder: AudioDecoder,
    source_rate: u32,
    source_channels: u16,
    duration_ms: Option<u64>,
    start_secs: f64,
}

enum Flow {
    Continue,
    Exit,
}

enum Step {
    Progressed,
    HeadFinished,
    Yield,
}

struct Interrupt;

struct Worker {
    rx: Receiver<WorkerCmd>,
    wake: Wake,
    pcm: SpscProducer<[f32; 2]>,
    markers: SpscProducer<Marker>,
    shared: Arc<Shared>,
    event_tx: std::sync::mpsc::Sender<WorkerEvent>,
    settings: WorkerSettings,
    out_rate: u32,
    pending: VecDeque<WorkerCmd>,
    seg_seq_next: u64,
    segs_started_since_flush: u64,
    head: Option<ActiveTrack>,
    next_spec: Option<NextTrackSpec>,
    next_prepared: Option<PreparedNext>,
    recent: Vec<RecentDecoder>,
    stopping: bool,
}

/// Spawn the decode worker thread.
pub fn spawn_worker(
    rx: Receiver<WorkerCmd>,
    wake: Wake,
    pcm: SpscProducer<[f32; 2]>,
    markers: SpscProducer<Marker>,
    shared: Arc<Shared>,
    event_tx: std::sync::mpsc::Sender<WorkerEvent>,
    settings: WorkerSettings,
) -> std::thread::JoinHandle<()> {
    let worker = Worker {
        rx,
        wake,
        pcm,
        markers,
        shared,
        event_tx,
        settings,
        out_rate: 0,
        pending: VecDeque::new(),
        seg_seq_next: 0,
        segs_started_since_flush: 0,
        head: None,
        next_spec: None,
        next_prepared: None,
        recent: Vec::new(),
        stopping: false,
    };
    std::thread::Builder::new()
        .name("ymp-decoder".to_string())
        .spawn(move || worker.run())
        .expect("spawn decode worker")
}

const RECENT_DECODERS_MAX: usize = 4;

impl Worker {
    fn emit(&self, ev: WorkerEvent) {
        let _ = self.event_tx.send(ev);
    }

    fn pump(&mut self) {
        loop {
            match self.rx.try_recv() {
                Ok(cmd) => self.pending.push_back(cmd),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.stopping = true;
                    break;
                }
            }
        }
    }

    fn pending_shutdown(&self) -> bool {
        self.pending.iter().any(|c| matches!(c, WorkerCmd::Shutdown))
    }

    fn wait_tick(&mut self, ms: u64) {
        {
            let guard = match self.wake.0.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            let _ = self.wake.1.wait_timeout(guard, Duration::from_millis(ms));
        }
        self.pump();
    }

    fn is_stale(&self, gen: u64) -> bool {
        self.shared.generation.load(std::sync::atomic::Ordering::Acquire) != gen
    }

    fn current_gen(&self) -> u64 {
        self.shared.generation.load(std::sync::atomic::Ordering::Acquire)
    }

    fn run(mut self) {
        loop {
            self.pump();
            let mut flow = Flow::Continue;
            while let Some(cmd) = self.pending.pop_front() {
                if let Flow::Exit = self.handle_command(cmd) {
                    flow = Flow::Exit;
                    break;
                }
                self.pump();
            }
            if self.stopping || matches!(flow, Flow::Exit) {
                return;
            }
            // Promote a finished head if a gapless next is waiting. With
            // `preload = false` the next track is only decoded once less than
            // 1.5 s of the current track remains buffered (§6.2).
            if let Some(h) = &self.head {
                if h.finished && self.next_spec.is_some() && self.settings.gapless {
                    if !self.settings.preload {
                        let remaining_ms =
                            (self.pcm.len() as u64 * 1000) / u64::from(self.out_rate.max(1));
                        if remaining_ms >= 1500 {
                            self.wait_tick(10);
                            continue;
                        }
                    }
                    self.finish_head_or_promote();
                    continue;
                }
            }
            let active = self.head.as_ref().map(|h| !h.finished).unwrap_or(false);
            if active {
                match self.step_decode() {
                    Step::Progressed => continue,
                    Step::HeadFinished => {
                        self.finish_head_or_promote();
                        continue;
                    }
                    Step::Yield => {
                        self.wait_tick(3);
                        continue;
                    }
                }
            }
            // Idle: block until a command arrives.
            if let Some(cmd) = self.pending.pop_front() {
                self.pending.push_front(cmd);
                continue;
            }
            match self.rx.recv() {
                Ok(cmd) => self.pending.push_back(cmd),
                Err(_) => return,
            }
        }
    }

    // ------------------------------------------------------------------
    // Command handling
    // ------------------------------------------------------------------

    fn handle_command(&mut self, cmd: WorkerCmd) -> Flow {
        match cmd {
            WorkerCmd::Load {
                gen,
                track_id,
                path,
                start_ms,
                gain,
                settings,
            } => self.handle_load(gen, track_id, path, start_ms, gain, settings),
            WorkerCmd::Begin {
                gen,
                out_rate,
                settings,
            } => {
                // A Begin without a matching pending Load is stale.
                let _ = (gen, out_rate, settings);
                Flow::Continue
            }
            WorkerCmd::Seek {
                gen,
                track_id,
                path,
                gain,
                target_ms,
                out_rate,
                settings,
                next,
                emit_event,
            } => self.handle_seek(gen, track_id, path, gain, target_ms, out_rate, settings, next, emit_event),
            WorkerCmd::SetNext {
                gen,
                current_track_id,
                current_path,
                current_gain,
                next,
                audible_ms,
                out_rate,
            } => {
                if self.is_stale(gen) {
                    return Flow::Continue;
                }
                let _ = self.handle_set_next(
                    gen,
                    current_track_id,
                    current_path,
                    current_gain,
                    next,
                    audible_ms,
                    out_rate,
                );
                Flow::Continue
            }
            WorkerCmd::UpdateSettings(s) => {
                self.settings = s;
                Flow::Continue
            }
            WorkerCmd::Stop { gen } => {
                if self.is_stale(gen) {
                    return Flow::Continue;
                }
                // Ask the callback to drain; no wait (Stop must never block).
                let _seq = self.shared.request_flush();
                self.segs_started_since_flush = 0;
                self.seg_seq_next = 0;
                self.head = None;
                self.next_spec = None;
                self.next_prepared = None;
                self.recent.clear();
                Flow::Continue
            }
            WorkerCmd::Shutdown => Flow::Exit,
        }
    }

    fn handle_load(
        &mut self,
        gen: u64,
        track_id: u64,
        path: PathBuf,
        start_ms: u64,
        gain: TrackGainSpec,
        settings: WorkerSettings,
    ) -> Flow {
        if self.is_stale(gen) {
            return Flow::Continue;
        }
        self.settings = settings;
        // Flush the ring first: old audio stops immediately and the callback
        // drops stale frames before the new file is opened.
        if !self.flush_and_wait(gen) {
            return Flow::Continue;
        }
        self.head = None;
        self.next_spec = None;
        self.next_prepared = None;
        self.recent.clear();

        self.shared
            .decoder_opens
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut decoder = match AudioDecoder::open(&path) {
            Ok(d) => d,
            Err(e) => {
                self.emit(WorkerEvent::Failed {
                    gen,
                    track_id,
                    path,
                    message: e.to_string(),
                    kind: WorkerErrorKind::Open,
                    during_load: true,
                });
                return Flow::Continue;
            }
        };
        if self.is_stale(gen) {
            return Flow::Continue;
        }
        let source_rate = decoder.rate.max(1);
        let source_channels = decoder.channels.max(1) as u16;
        let duration_ms = decoder.duration.map(|d| (d * 1000.0).round() as u64);
        let gain_linear = self.resolve_gain(&gain, &path);
        let target = clamp_seek_ms(start_ms, duration_ms.unwrap_or(0));
        let mut actual_secs = 0.0f64;
        if target > 0 {
            match decoder.seek(target as f64 / 1000.0) {
                Ok(a) => actual_secs = a,
                Err(e) => {
                    self.emit(WorkerEvent::Failed {
                        gen,
                        track_id,
                        path,
                        message: e.to_string(),
                        kind: WorkerErrorKind::Seek,
                        during_load: true,
                    });
                    return Flow::Continue;
                }
            }
        }
        if self.is_stale(gen) {
            return Flow::Continue;
        }
        self.emit(WorkerEvent::Opened {
            gen,
            track_id,
            path: path.clone(),
            source_rate,
            source_channels,
            duration_ms,
            actual_ms: actual_secs * 1000.0,
            gain: gain_linear,
        });

        let mut pending = PendingLoad {
            gen,
            track_id,
            path,
            gain_spec: gain,
            gain: gain_linear,
            decoder,
            source_rate,
            source_channels,
            duration_ms,
            start_secs: actual_secs,
        };
        // Wait for the engine to choose the output rate (`Begin`). While
        // waiting, later SetNext / Seek / UpdateSettings commands are folded
        // into the pending load; a newer Load/Stop/Shutdown is pushed back for
        // the main loop (which discards this pending load).
        loop {
            if let Some(cmd) = self.pending.pop_front() {
                match cmd {
                    WorkerCmd::Begin {
                        gen: g,
                        out_rate,
                        settings,
                    } if g == pending.gen => {
                        self.settings = settings;
                        self.out_rate = out_rate.max(1);
                        self.install_pending_head(pending);
                        return Flow::Continue;
                    }
                    WorkerCmd::SetNext {
                        gen: g,
                        next,
                        out_rate,
                        ..
                    } if g == pending.gen => {
                        if out_rate > 0 {
                            self.out_rate = out_rate;
                        }
                        self.next_spec = if self.settings.gapless { next } else { None };
                        self.next_prepared = None;
                        continue;
                    }
                    WorkerCmd::Seek {
                        gen: g,
                        track_id: tid,
                        target_ms,
                        out_rate,
                        settings,
                        next,
                        emit_event,
                        ..
                    } if g == pending.gen && tid == pending.track_id => {
                        // Seek while the track is still opening: reuse the
                        // already opened decoder, no reopen.
                        self.settings = settings;
                        if out_rate > 0 {
                            self.out_rate = out_rate;
                        }
                        let target = clamp_seek_ms(target_ms, pending.duration_ms.unwrap_or(0));
                        match pending.decoder.seek(target as f64 / 1000.0) {
                            Ok(actual) => {
                                pending.start_secs = actual;
                                self.next_spec = if self.settings.gapless { next } else { None };
                                self.emit(WorkerEvent::Seeked {
                                    gen: g,
                                    track_id: tid,
                                    actual_ms: actual * 1000.0,
                                    emit_event,
                                });
                            }
                            Err(e) => {
                                self.emit(WorkerEvent::Failed {
                                    gen: g,
                                    track_id: tid,
                                    path: pending.path.clone(),
                                    message: e.to_string(),
                                    kind: WorkerErrorKind::Seek,
                                    during_load: true,
                                });
                                return Flow::Continue;
                            }
                        }
                        continue;
                    }
                    WorkerCmd::UpdateSettings(s) => {
                        self.settings = s;
                        continue;
                    }
                    other => {
                        self.pending.push_front(other);
                        return Flow::Continue;
                    }
                }
            }
            match self.rx.recv() {
                Ok(cmd) => self.pending.push_back(cmd),
                Err(_) => return Flow::Exit,
            }
        }
    }

    fn resolve_gain(&self, spec: &TrackGainSpec, path: &Path) -> f32 {
        match spec {
            TrackGainSpec::Linear(g) => {
                if g.is_finite() && *g >= 0.0 {
                    *g
                } else {
                    1.0
                }
            }
            TrackGainSpec::Tags(tags) => resolve_replaygain(
                self.settings.gain.mode,
                self.settings.gain.preamp_db,
                self.settings.gain.prevent_clipping,
                tags,
            ),
            TrackGainSpec::Auto => {
                if self.settings.gain.mode == ReplayGain::Off {
                    1.0
                } else {
                    let tags = read_replaygain_tags(path);
                    resolve_replaygain(
                        self.settings.gain.mode,
                        self.settings.gain.preamp_db,
                        self.settings.gain.prevent_clipping,
                        &tags,
                    )
                }
            }
        }
    }

    fn flush_and_wait(&mut self, gen: u64) -> bool {
        let seq = self.shared.request_flush();
        self.segs_started_since_flush = 0;
        self.seg_seq_next = 0;
        loop {
            if self.shared.flush_acked() >= seq {
                self.shared
                    .buffered_frames
                    .store(0, std::sync::atomic::Ordering::Relaxed);
                return true;
            }
            self.pump();
            if self.is_stale(gen) || self.pending_shutdown() {
                return false;
            }
            self.wait_tick(2);
        }
    }

    fn make_resampler(&self, source_rate: u32) -> Option<SincResampler> {
        if source_rate == self.out_rate {
            None
        } else {
            Some(SincResampler::new(
                source_rate,
                self.out_rate.max(1),
                self.settings.quality,
            ))
        }
    }

    fn ahead_frames(&self) -> u64 {
        let logical = ((self.settings.decode_ahead_ms.max(1) as u64) * (self.out_rate.max(1) as u64)) / 1000;
        let cap = self.pcm.capacity() as u64;
        logical.max(256).min(cap.saturating_sub(8).max(1))
    }

    fn install_pending_head(&mut self, pending: PendingLoad) {
        let resampler = self.make_resampler(pending.source_rate);
        self.head = Some(ActiveTrack {
            gen: pending.gen,
            track_id: pending.track_id,
            path: pending.path,
            gain_spec: pending.gain_spec,
            gain: pending.gain,
            decoder: Some(pending.decoder),
            source_rate: pending.source_rate,
            source_channels: pending.source_channels,
            duration_ms: pending.duration_ms,
            base_ms: pending.start_secs * 1000.0,
            resampler,
            seg_seq: 0,
            frames_written: 0,
            started_marker: false,
            finished: false,
        });
        if !self.settings.gapless {
            self.next_spec = None;
            self.next_prepared = None;
        }
    }

    fn push_recent(&mut self, r: RecentDecoder) {
        self.recent.retain(|x| x.track_id != r.track_id);
        self.recent.push(r);
        while self.recent.len() > RECENT_DECODERS_MAX {
            self.recent.remove(0);
        }
    }

    fn take_recent(&mut self, track_id: u64) -> Option<RecentDecoder> {
        let pos = self.recent.iter().position(|r| r.track_id == track_id)?;
        Some(self.recent.remove(pos))
    }

    fn open_recent(&mut self, track_id: u64, path: &Path, gain_spec: &TrackGainSpec) -> Result<RecentDecoder, String> {
        self.shared
            .decoder_opens
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let decoder = AudioDecoder::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let source_rate = decoder.rate.max(1);
        let source_channels = decoder.channels.max(1) as u16;
        let duration_ms = decoder.duration.map(|d| (d * 1000.0).round() as u64);
        let gain = self.resolve_gain(gain_spec, path);
        Ok(RecentDecoder {
            track_id,
            decoder,
            source_rate,
            source_channels,
            duration_ms,
            gain,
            path: path.to_path_buf(),
            gain_spec: gain_spec.clone(),
        })
    }

    fn handle_seek(
        &mut self,
        gen: u64,
        track_id: u64,
        path: PathBuf,
        gain: TrackGainSpec,
        target_ms: u64,
        out_rate: u32,
        settings: WorkerSettings,
        next: Option<NextTrackSpec>,
        emit_event: bool,
    ) -> Flow {
        if self.is_stale(gen) {
            return Flow::Continue;
        }
        self.settings = settings;
        self.out_rate = out_rate.max(1);
        if !self.flush_and_wait(gen) {
            return Flow::Continue;
        }
        // Find a decoder: current head, a recently finished track, or reopen.
        let mut reused: Option<RecentDecoder> = self.take_recent(track_id);
        if reused.is_none() {
            if let Some(h) = self.head.take() {
                if h.track_id == track_id {
                    if let Some(dec) = h.decoder {
                        reused = Some(RecentDecoder {
                            track_id: h.track_id,
                            decoder: dec,
                            source_rate: h.source_rate,
                            source_channels: h.source_channels,
                            duration_ms: h.duration_ms,
                            gain: h.gain,
                            path: h.path,
                            gain_spec: h.gain_spec,
                        });
                    }
                } else if let Some(dec) = h.decoder {
                    let rec = RecentDecoder {
                        track_id: h.track_id,
                        decoder: dec,
                        source_rate: h.source_rate,
                        source_channels: h.source_channels,
                        duration_ms: h.duration_ms,
                        gain: h.gain,
                        path: h.path,
                        gain_spec: h.gain_spec,
                    };
                    // If this successor is the requested next track, keep its
                    // decoder as the prepared next; otherwise park it in recent.
                    let is_next = next.as_ref().map(|n| n.track_id == rec.track_id).unwrap_or(false);
                    if is_next {
                        self.next_prepared = Some(PreparedNext::from_recent(rec));
                    } else {
                        self.push_recent(rec);
                    }
                }
            }
        }
        // Drop a prepared next that is not the requested successor.
        if let Some(p) = &self.next_prepared {
            if next.as_ref().map(|n| n.track_id) != Some(p.track_id) {
                let p = self.next_prepared.take().unwrap();
                self.push_recent(p.into_recent());
            }
        }
        self.next_spec = next;
        if self.next_spec.is_none() {
            if let Some(p) = self.next_prepared.take() {
                self.push_recent(p.into_recent());
            }
        }
        let mut rec = match reused {
            Some(r) => r,
            None => match self.open_recent(track_id, &path, &gain) {
                Ok(r) => r,
                Err(msg) => {
                    self.emit(WorkerEvent::Failed {
                        gen,
                        track_id,
                        path,
                        message: msg,
                        kind: WorkerErrorKind::Open,
                        during_load: false,
                    });
                    self.head = None;
                    return Flow::Continue;
                }
            },
        };
        let target = clamp_seek_ms(target_ms, rec.duration_ms.unwrap_or(0));
        let actual_secs = match rec.decoder.seek(target as f64 / 1000.0) {
            Ok(a) => a,
            Err(e) => {
                self.emit(WorkerEvent::Failed {
                    gen,
                    track_id,
                    path,
                    message: e.to_string(),
                    kind: WorkerErrorKind::Seek,
                    during_load: false,
                });
                self.push_recent(rec);
                self.head = None;
                return Flow::Continue;
            }
        };
        self.emit(WorkerEvent::Seeked {
            gen,
            track_id,
            actual_ms: actual_secs * 1000.0,
            emit_event,
        });
        let resampler = self.make_resampler(rec.source_rate);
        self.head = Some(ActiveTrack {
            gen,
            track_id,
            path,
            gain_spec: rec.gain_spec,
            gain: rec.gain,
            decoder: Some(rec.decoder),
            source_rate: rec.source_rate,
            source_channels: rec.source_channels,
            duration_ms: rec.duration_ms,
            base_ms: actual_secs * 1000.0,
            resampler,
            seg_seq: 0,
            frames_written: 0,
            started_marker: false,
            finished: false,
        });
        Flow::Continue
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_set_next(
        &mut self,
        gen: u64,
        current_track_id: u64,
        current_path: PathBuf,
        current_gain: TrackGainSpec,
        next: Option<NextTrackSpec>,
        audible_ms: u64,
        out_rate: u32,
    ) -> Result<(), Interrupt> {
        if out_rate > 0 {
            self.out_rate = out_rate;
        }
        if !self.settings.gapless {
            self.next_spec = None;
            self.next_prepared = None;
            return Ok(());
        }
        let head_is_current = self
            .head
            .as_ref()
            .map(|h| h.track_id == current_track_id)
            .unwrap_or(false);
        if self.head.is_none() || head_is_current {
            // Nothing of the successor has been written to the ring yet.
            let next_id = next.as_ref().map(|n| n.track_id);
            self.next_spec = next;
            match next_id {
                None => self.next_prepared = None,
                Some(id) => {
                    if let Some(p) = &self.next_prepared {
                        if p.track_id != id {
                            self.next_prepared = None;
                        }
                    }
                }
            }
            return Ok(());
        }
        // The head is already a successor of the current track and has frames
        // in the ring. Flush, rewind the current track to the audible position
        // and re-queue the new successor.
        if !self.flush_and_wait(gen) {
            return Err(Interrupt);
        }
        let old_head = match self.head.take() {
            Some(h) => h,
            None => {
                self.next_spec = next;
                return Ok(());
            }
        };
        let mut current = match self.take_recent(current_track_id) {
            Some(mut r) => {
                // Current decoder was parked; restore.
                r.path = current_path.clone();
                r.gain_spec = current_gain.clone();
                r
            }
            None => match self.open_recent(current_track_id, &current_path, &current_gain) {
                Ok(r) => r,
                Err(msg) => {
                    self.emit(WorkerEvent::Failed {
                        gen,
                        track_id: current_track_id,
                        path: current_path,
                        message: msg,
                        kind: WorkerErrorKind::Open,
                        during_load: false,
                    });
                    self.head = Some(old_head);
                    return Err(Interrupt);
                }
            },
        };
        // Keep the old head decoder as prepared next when it is still wanted.
        let reuse_next = next
            .as_ref()
            .map(|n| n.track_id == old_head.track_id)
            .unwrap_or(false);
        if let Some(dec) = old_head.decoder {
            let rec = RecentDecoder {
                track_id: old_head.track_id,
                decoder: dec,
                source_rate: old_head.source_rate,
                source_channels: old_head.source_channels,
                duration_ms: old_head.duration_ms,
                gain: old_head.gain,
                path: old_head.path,
                gain_spec: old_head.gain_spec,
            };
            if reuse_next {
                self.next_prepared = Some(PreparedNext::from_recent(rec));
            } else {
                self.push_recent(rec);
            }
        }
        if !reuse_next {
            self.next_prepared = None;
        }
        let target = clamp_seek_ms(audible_ms, current.duration_ms.unwrap_or(0));
        let actual_secs = match current.decoder.seek(target as f64 / 1000.0) {
            Ok(a) => a,
            Err(e) => {
                self.emit(WorkerEvent::Failed {
                    gen,
                    track_id: current_track_id,
                    path: current_path,
                    message: e.to_string(),
                    kind: WorkerErrorKind::Seek,
                    during_load: false,
                });
                self.push_recent(current);
                self.next_spec = next;
                return Err(Interrupt);
            }
        };
        let resampler = self.make_resampler(current.source_rate);
        self.head = Some(ActiveTrack {
            gen,
            track_id: current_track_id,
            path: current_path,
            gain_spec: current_gain,
            gain: current.gain,
            decoder: Some(current.decoder),
            source_rate: current.source_rate,
            source_channels: current.source_channels,
            duration_ms: current.duration_ms,
            base_ms: actual_secs * 1000.0,
            resampler,
            seg_seq: 0,
            frames_written: 0,
            started_marker: false,
            finished: false,
        });
        self.next_spec = next;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Decoding
    // ------------------------------------------------------------------

    fn ensure_started(&mut self, gen: u64) -> Result<(), Interrupt> {
        let need = match &self.head {
            Some(h) => !h.started_marker && !h.finished,
            None => false,
        };
        if !need {
            return Ok(());
        }
        loop {
            self.pump();
            if self.is_stale(gen) || self.pending_shutdown() {
                return Err(Interrupt);
            }
            let retired = self
                .shared
                .segments_retired
                .load(std::sync::atomic::Ordering::Acquire);
            let in_use = self.segs_started_since_flush.saturating_sub(retired);
            if self.markers.free() >= 2 && in_use + 1 < SEG_CAP as u64 {
                break;
            }
            self.wait_tick(3);
        }
        let seg_seq = self.seg_seq_next;
        self.seg_seq_next += 1;
        let out_rate = self.out_rate.max(1);
        let head = match self.head.as_mut() {
            Some(h) => h,
            None => return Ok(()),
        };
        let base_us = (head.base_ms.max(0.0) * 1000.0).round() as u64;
        let duration_ms = head.duration_ms.unwrap_or(0);
        let marker = Marker::Start {
            gen,
            track_id: head.track_id,
            seg_seq,
            base_us,
            rate: out_rate,
            duration_ms,
            gain: head.gain,
            source_rate: head.source_rate,
        };
        head.seg_seq = seg_seq;
        head.started_marker = true;
        head.frames_written = 0;
        if !self.markers.push(marker) {
            // Should not happen (we reserved two slots), but keep state honest.
            if let Some(h) = self.head.as_mut() {
                h.started_marker = false;
            }
            self.wait_tick(2);
            return Err(Interrupt);
        }
        self.segs_started_since_flush += 1;
        Ok(())
    }

    fn write_frames(&mut self, frames: &[[f32; 2]], gen: u64) -> Result<(), Interrupt> {
        let mut off = 0usize;
        while off < frames.len() {
            self.pump();
            if self.is_stale(gen) || self.pending_shutdown() {
                return Err(Interrupt);
            }
            let ahead = self.ahead_frames();
            let buffered = self.pcm.len() as u64;
            if buffered >= ahead {
                self.wait_tick(4);
                continue;
            }
            let room = (ahead - buffered).min((frames.len() - off) as u64) as usize;
            let n = self.pcm.push_slice(&frames[off..off + room]);
            if n == 0 {
                self.wait_tick(4);
            } else {
                off += n;
                self.shared
                    .buffered_frames
                    .store(self.pcm.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn push_end(&mut self, seg_seq: u64, frames: u64, gen: u64) -> Result<(), Interrupt> {
        loop {
            self.pump();
            if self.is_stale(gen) || self.pending_shutdown() {
                return Err(Interrupt);
            }
            if self.markers.free() >= 1 {
                let _ = self.markers.push(Marker::End { seg_seq, frames });
                return Ok(());
            }
            self.wait_tick(3);
        }
    }

    fn flush_resampler(head: &mut ActiveTrack) -> Vec<[f32; 2]> {
        match head.resampler.as_mut() {
            Some(rs) => {
                let mut out = Vec::new();
                rs.flush(&mut out);
                out
            }
            None => Vec::new(),
        }
    }

    fn step_decode(&mut self) -> Step {
        self.pump();
        let (gen, started) = match self.head.as_ref() {
            Some(h) if !h.finished => (h.gen, h.started_marker),
            _ => return Step::Yield,
        };
        if self.is_stale(gen) || self.pending_shutdown() {
            return Step::Yield;
        }
        if !started {
            if self.ensure_started(gen).is_err() {
                return Step::Yield;
            }
        }
        enum Chunk {
            Data(Vec<[f32; 2]>),
            Eof,
            Err(String),
        }
        let chunk = {
            let head = self.head.as_mut().unwrap();
            let res = head.decoder.as_mut().unwrap().next_chunk();
            match res {
                Ok(Some(samples)) => Chunk::Data(samples.chunks_exact(2).map(|p| [p[0], p[1]]).collect()),
                Ok(None) => Chunk::Eof,
                Err(e) => Chunk::Err(e.to_string()),
            }
        };
        match chunk {
            Chunk::Data(input) => {
                let out = {
                    let head = self.head.as_mut().unwrap();
                    match head.resampler.as_mut() {
                        Some(rs) => {
                            let mut o = Vec::with_capacity(input.len() + 64);
                            rs.process(&input, &mut o);
                            o
                        }
                        None => input,
                    }
                };
                if !out.is_empty() {
                    if self.write_frames(&out, gen).is_err() {
                        return Step::Yield;
                    }
                    if let Some(h) = self.head.as_mut() {
                        h.frames_written += out.len() as u64;
                    }
                }
                Step::Progressed
            }
            Chunk::Eof => self.finish_pass_eof(gen),
            Chunk::Err(msg) => self.fail_active_decode(gen, msg),
        }
    }

    fn finish_pass_eof(&mut self, gen: u64) -> Step {
        let tail = {
            let head = self.head.as_mut().unwrap();
            Worker::flush_resampler(head)
        };
        if !tail.is_empty() {
            if self.write_frames(&tail, gen).is_err() {
                return Step::Yield;
            }
            if let Some(h) = self.head.as_mut() {
                h.frames_written += tail.len() as u64;
            }
        }
        let (seg_seq, frames) = {
            let h = self.head.as_ref().unwrap();
            (h.seg_seq, h.frames_written)
        };
        if self.push_end(seg_seq, frames, gen).is_err() {
            return Step::Yield;
        }
        if let Some(h) = self.head.as_mut() {
            h.finished = true;
        }
        Step::HeadFinished
    }

    fn fail_active_decode(&mut self, gen: u64, msg: String) -> Step {
        let tail = {
            let head = self.head.as_mut().unwrap();
            Worker::flush_resampler(head)
        };
        if !tail.is_empty() {
            if self.write_frames(&tail, gen).is_err() {
                return Step::Yield;
            }
            if let Some(h) = self.head.as_mut() {
                h.frames_written += tail.len() as u64;
            }
        }
        let (seg_seq, frames, track_id, path) = {
            let h = self.head.as_ref().unwrap();
            (h.seg_seq, h.frames_written, h.track_id, h.path.clone())
        };
        if self.push_end(seg_seq, frames, gen).is_err() {
            return Step::Yield;
        }
        if let Some(h) = self.head.as_mut() {
            h.finished = true;
        }
        self.emit(WorkerEvent::Failed {
            gen,
            track_id,
            path,
            message: format!("decode error: {msg}"),
            kind: WorkerErrorKind::Decode,
            during_load: false,
        });
        Step::HeadFinished
    }

    fn finish_head_or_promote(&mut self) {
        let Some(mut head) = self.head.take() else {
            return;
        };
        if !head.finished {
            self.head = Some(head);
            return;
        }
        let gen = head.gen;
        if self.is_stale(gen) {
            self.head = Some(head);
            return;
        }
        if !self.settings.gapless {
            self.head = Some(head);
            return;
        }
        let Some(spec) = self.next_spec.take() else {
            self.head = Some(head);
            return;
        };
        // Move the finished head's decoder to recent for future seek reuse.
        let decoder = match head.decoder.take() {
            Some(d) => d,
            None => {
                self.head = Some(head);
                self.next_spec = Some(spec);
                return;
            }
        };
        let old = RecentDecoder {
            track_id: head.track_id,
            decoder,
            source_rate: head.source_rate,
            source_channels: head.source_channels,
            duration_ms: head.duration_ms,
            gain: head.gain,
            path: head.path.clone(),
            gain_spec: head.gain_spec.clone(),
        };
        // Prepared decoder reuse (seek back to 0 so the whole track replays).
        let prepared = self.next_prepared.take().filter(|p| p.track_id == spec.track_id);
        let reused = prepared.and_then(|mut p| match p.decoder.seek(0.0) {
            Ok(_) => Some(p.into_recent()),
            Err(_) => {
                self.push_recent(p.into_recent());
                None
            }
        });
        let next_rec = match reused {
            Some(mut r) => {
                r.path = spec.path.clone();
                r.gain_spec = spec.gain.clone();
                r
            }
            None => match self.open_recent(spec.track_id, &spec.path, &spec.gain) {
                Ok(r) => r,
                Err(msg) => {
                    self.emit(WorkerEvent::Failed {
                        gen,
                        track_id: spec.track_id,
                        path: spec.path,
                        message: msg,
                        kind: WorkerErrorKind::Open,
                        during_load: false,
                    });
                    self.push_recent(old);
                    self.head = Some(head);
                    return;
                }
            },
        };
        self.push_recent(old);
        self.emit(WorkerEvent::TrackOpened {
            gen,
            track_id: next_rec.track_id,
            source_rate: next_rec.source_rate,
            source_channels: next_rec.source_channels,
            duration_ms: next_rec.duration_ms,
        });
        let resampler = self.make_resampler(next_rec.source_rate);
        self.head = Some(ActiveTrack {
            gen,
            track_id: next_rec.track_id,
            path: next_rec.path,
            gain_spec: next_rec.gain_spec,
            gain: next_rec.gain,
            decoder: Some(next_rec.decoder),
            source_rate: next_rec.source_rate,
            source_channels: next_rec.source_channels,
            duration_ms: next_rec.duration_ms,
            base_ms: 0.0,
            resampler,
            seg_seq: 0,
            frames_written: 0,
            started_marker: false,
            finished: false,
        });
    }
}

/// Static assertions for the marker FIFO sizing.
const _: () = assert!(MARKER_CAP >= 2 * SEG_CAP);
