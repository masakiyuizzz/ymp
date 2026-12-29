//! Audio engine: public command/event/state API and the engine thread.
//!
//! Threading model (§6.1):
//! * the engine thread owns the output stream, the track queue and all
//!   command handling; it **never** opens files, seeks or decodes — those go to
//!   the decode worker through an unbounded channel (non-blocking send);
//! * the decode worker ([`crate::audio::worker`]) produces stereo f32 frames
//!   into the lock-free PCM ring and Start/End markers into the marker ring;
//! * the audio callback ([`crate::audio::render::RenderCore`]) consumes frames
//!   lock-free and publishes position / audible events through atomics and the
//!   callback-event ring.
//!
//! The public API is [\`AudioEngine\`] + [\`AudioCommand\`] / [\`AudioEvent\`] /
//! [\`AudioState\`] / [\`AudioEventReceiver\`]. All handle types are \`Send\`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::dsp::{clamp_seek_ms, volume_gain};
use crate::audio::output::{
    CpalOutput, DeviceChange, OutputBackend, OutputPlan, OutputRequest, OutputSignal, VirtualOutput,
    VirtualOutputConfig, VirtualSink,
};
use crate::audio::render::RenderCore;
use crate::audio::ring::{tap_ring, RingFactory, SpscConsumer, TapReader, TapWriter, TAP_LEN};
use crate::audio::shared::{
    CbEvent, CbEventKind, Marker, PlaybackState, Shared, CB_EVENT_CAP, MARKER_CAP,
};
use crate::audio::worker::{
    self, new_wake, notify_wake, GainSettings, NextTrackSpec, TrackGainSpec, Wake, WorkerCmd,
    WorkerErrorKind, WorkerEvent, WorkerSettings,
};
use crate::config::{
    Config, EqualizerSettings, ReplayGain, ResamplerQuality, SampleRate, VolumeCurve,
};

/// Runtime settings snapshot derived from [\`Config\`] (§8.2).
#[derive(Clone, Debug, PartialEq)]
pub struct EngineSettings {
    pub device: String,
    pub sample_rate: SampleRate,
    pub resampler_quality: ResamplerQuality,
    pub output_buffer_ms: u32,
    pub decode_ahead_ms: u32,
    pub gapless: bool,
    pub preload: bool,
    pub crossfade_ms: u32,
    pub volume: u8,
    pub volume_curve: VolumeCurve,
    pub muted: bool,
    pub replaygain: ReplayGain,
    pub replaygain_preamp_db: f32,
    pub replaygain_prevent_clipping: bool,
    /// 10-band graphic equalizer (runtime-updatable without rebuilding the
    /// output stream).
    pub equalizer: EqualizerSettings,
}

impl EngineSettings {
    /// Build engine settings from the M0 configuration.
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            device: cfg.audio.device.clone(),
            sample_rate: cfg.audio.sample_rate,
            resampler_quality: cfg.audio.resampler_quality,
            output_buffer_ms: cfg.audio.output_buffer_ms,
            decode_ahead_ms: cfg.audio.decode_ahead_ms,
            gapless: cfg.playback.gapless,
            preload: cfg.playback.preload,
            crossfade_ms: cfg.playback.crossfade_ms,
            volume: cfg.playback.volume.min(100),
            volume_curve: cfg.playback.volume_curve,
            muted: false,
            replaygain: cfg.playback.replaygain,
            replaygain_preamp_db: cfg.playback.replaygain_preamp_db,
            replaygain_prevent_clipping: cfg.playback.replaygain_prevent_clipping,
            equalizer: cfg.audio.equalizer(),
        }
    }

    /// Effective linear gain after volume curve and mute.
    pub fn volume_target(&self) -> f32 {
        volume_gain(self.volume_curve, self.volume, self.muted)
    }

    fn worker_settings(&self) -> WorkerSettings {
        WorkerSettings {
            quality: self.resampler_quality,
            decode_ahead_ms: self.decode_ahead_ms,
            gapless: self.gapless,
            preload: self.preload,
            gain: GainSettings {
                mode: self.replaygain,
                preamp_db: self.replaygain_preamp_db,
                prevent_clipping: self.replaygain_prevent_clipping,
            },
        }
    }
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self::from_config(&Config::default())
    }
}

/// Next track to preload for gapless playback. Assign a fresh track id only
/// internally; callers just supply path + gain.
#[derive(Clone, Debug)]
pub struct NextTrack {
    pub path: PathBuf,
    pub gain: TrackGainSpec,
}

impl NextTrack {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            gain: TrackGainSpec::Auto,
        }
    }

    pub fn with_gain(path: impl Into<PathBuf>, gain: TrackGainSpec) -> Self {
        Self {
            path: path.into(),
            gain,
        }
    }
}

/// Non-blocking commands accepted by [\`AudioEngine::send\`] and its helpers.
#[derive(Clone, Debug)]
pub enum AudioCommand {
    /// Replace the current track and (when \`autoplay\`) start playing from
    /// \`start_ms\`. The decode worker flushes the ring, opens the file, reports
    /// the source format and waits for the engine to pick the output rate.
    Load {
        path: PathBuf,
        start_ms: u64,
        autoplay: bool,
        gain: TrackGainSpec,
    },
    /// Set (or clear) the next track for gapless preloading. Safe to call at
    /// any time after the current track has been loaded; replacing a successor
    /// that was already partly written to the ring triggers a transparent
    /// worker rewind to the audible position.
    SetNext(Option<NextTrack>),
    Play,
    Pause,
    Toggle,
    /// Absolute seek in milliseconds (clamped to \`[0, duration - 200 ms]\`).
    Seek { position_ms: u64 },
    /// Relative seek in milliseconds (may be negative).
    SeekRelative { delta_ms: i64 },
    SetVolume(u8),
    SetVolumeCurve(VolumeCurve),
    SetMuted(bool),
    ToggleMute,
    /// Replace only the equalizer settings (takes effect on the next audio
    /// buffer; no output-stream rebuild).
    SetEqualizer(EqualizerSettings),
    Stop,
    /// Select an output device by name or UID (\`"default"\` for system default).
    SetDevice(String),
    SetSampleRate(SampleRate),
    /// Apply a fresh settings snapshot (runtime fields take effect immediately;
    /// device / sample rate / buffer changes rebuild the output stream and
    /// resume from the audible position).
    UpdateSettings(Box<EngineSettings>),
    Shutdown,
}

/// Kind of an [\`AudioEvent::Error\`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioErrorKind {
    Open,
    Decode,
    Seek,
    Output,
}

impl AudioErrorKind {
    fn from_worker(kind: WorkerErrorKind) -> Self {
        match kind {
            WorkerErrorKind::Open => AudioErrorKind::Open,
            WorkerErrorKind::Decode => AudioErrorKind::Decode,
            WorkerErrorKind::Seek => AudioErrorKind::Seek,
        }
    }
}

/// Events emitted by the engine. Delivered through [\`AudioEngine::events\`].
#[derive(Clone, Debug, PartialEq)]
pub enum AudioEvent {
    /// A track became audible (first frame reached the device timeline).
    Started {
        track_id: u64,
        path: PathBuf,
        duration_ms: u64,
    },
    /// A track finished playing out on the audible timeline (after device
    /// latency). With gapless playback the next track's \`Started\` follows.
    Ended {
        track_id: u64,
        path: PathBuf,
        duration_ms: u64,
    },
    /// A seek completed; \`actual_ms\` is the position the decoder actually
    /// reached (accurate seek / trimmed frame boundary).
    Seeked { track_id: u64, actual_ms: u64 },
    PlaybackStateChanged(PlaybackState),
    /// Underrun / buffering state changed.
    Buffering(bool),
    /// The output stream was (re)built for this device/format.
    DeviceChanged {
        backend: String,
        device: String,
        sample_rate: u32,
        channels: u16,
    },
    /// Non-fatal warning (device fallback, buffer fallback, unsupported rate,
    /// unimplemented crossfade config, …).
    Warning(String),
    Error {
        track_id: Option<u64>,
        path: Option<PathBuf>,
        kind: AudioErrorKind,
        message: String,
    },
}

/// Snapshot of the observable playback state (lock-free reads).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioState {
    pub state: PlaybackState,
    pub buffering: bool,
    /// Current (front-of-queue) track id; 0 when nothing is loaded.
    pub track_id: u64,
    /// Audible position in milliseconds (latency compensated, frozen on pause).
    pub position_ms: u64,
    pub duration_ms: u64,
    pub volume: u8,
    pub muted: bool,
    pub output_rate: u32,
    pub output_channels: u16,
    pub generation: u64,
}

/// Cloneable receiver half for [\`AudioEvent\`]s. Multiple consumers may share
/// it; each event is delivered to exactly one `try_recv`/`recv` call.
#[derive(Clone)]
pub struct AudioEventReceiver {
    rx: Arc<Mutex<Receiver<AudioEvent>>>,
}

impl AudioEventReceiver {
    pub fn try_recv(&self) -> Option<AudioEvent> {
        let g = self.rx.lock().unwrap_or_else(|e| e.into_inner());
        g.try_recv().ok()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<AudioEvent> {
        let g = self.rx.lock().unwrap_or_else(|e| e.into_inner());
        g.recv_timeout(timeout).ok()
    }

    /// Blocks until the next event or until the engine stops.
    pub fn recv(&self) -> Option<AudioEvent> {
        let g = self.rx.lock().unwrap_or_else(|e| e.into_inner());
        g.recv().ok()
    }

    /// Append all currently queued events to \`out\`; returns how many were read.
    pub fn drain(&self, out: &mut Vec<AudioEvent>) -> usize {
        let g = self.rx.lock().unwrap_or_else(|e| e.into_inner());
        let mut n = 0;
        while let Ok(ev) = g.try_recv() {
            out.push(ev);
            n += 1;
        }
        n
    }
}

struct EngineInner {
    cmd_tx: Sender<AudioCommand>,
    shared: Arc<Shared>,
    tap: Arc<TapReader>,
    events: AudioEventReceiver,
    engine_thread: Mutex<Option<JoinHandle<()>>>,
}

/// Handle to the running audio engine. Cheap to move across threads; all
/// methods are non-blocking (they enqueue a command) except [\`Self::shutdown\`] /
/// [\`Self::join\`]. Dropping the last handle stops the engine (the engine thread
/// exits when its command channel disconnects).
pub struct AudioEngine {
    inner: Arc<EngineInner>,
}

impl AudioEngine {
    /// Spawn the engine with the real CoreAudio/cpal output backend.
    /// Never fails synchronously: output problems are reported as
    /// [\`AudioEvent::Error\`] with kind [\`AudioErrorKind::Output\`] and retried.
    pub fn spawn(config: &Config) -> AudioEngine {
        Self::spawn_with_output(config, Box::new(CpalOutput::new()))
    }

    /// Spawn the engine with an injected output backend (tests / virtual sink).
    pub fn spawn_with_output(config: &Config, backend: Box<dyn OutputBackend>) -> AudioEngine {
        Self::spawn_with_settings(EngineSettings::from_config(config), backend)
    }

    /// Spawn with explicit engine settings (useful for the legacy compat layer
    /// which uses the linear volume curve and a direct 0–1 volume).
    pub fn spawn_with_settings(settings: EngineSettings, backend: Box<dyn OutputBackend>) -> AudioEngine {
        start_engine(settings, backend)
    }

    /// Spawn a virtual-output engine for offline tests.
    pub fn spawn_virtual(config: &Config, vcfg: VirtualOutputConfig) -> (AudioEngine, VirtualSink) {
        let (out, sink) = VirtualOutput::new(vcfg);
        (Self::spawn_with_output(config, Box::new(out)), sink)
    }

    /// Enqueue a command without blocking. Returns false once the engine exited.
    pub fn send(&self, cmd: AudioCommand) -> bool {
        self.inner.cmd_tx.send(cmd).is_ok()
    }

    // ---- convenience commands -------------------------------------------

    /// Load a track and start playing it from \`start_ms\`.
    pub fn load(&self, path: impl Into<PathBuf>, start_ms: u64) {
        self.load_with(path, start_ms, true, TrackGainSpec::Auto);
    }

    pub fn load_with(&self, path: impl Into<PathBuf>, start_ms: u64, autoplay: bool, gain: TrackGainSpec) {
        let _ = self.send(AudioCommand::Load {
            path: path.into(),
            start_ms,
            autoplay,
            gain,
        });
    }

    pub fn set_next(&self, next: Option<NextTrack>) {
        let _ = self.send(AudioCommand::SetNext(next));
    }

    pub fn play(&self) {
        let _ = self.send(AudioCommand::Play);
    }

    pub fn pause(&self) {
        let _ = self.send(AudioCommand::Pause);
    }

    pub fn toggle(&self) {
        let _ = self.send(AudioCommand::Toggle);
    }

    pub fn stop(&self) {
        let _ = self.send(AudioCommand::Stop);
    }

    pub fn seek_ms(&self, position_ms: u64) {
        let _ = self.send(AudioCommand::Seek { position_ms });
    }

    pub fn seek_relative_ms(&self, delta_ms: i64) {
        let _ = self.send(AudioCommand::SeekRelative { delta_ms });
    }

    pub fn set_volume(&self, volume: u8) {
        let _ = self.send(AudioCommand::SetVolume(volume));
    }

    pub fn set_muted(&self, muted: bool) {
        let _ = self.send(AudioCommand::SetMuted(muted));
    }

    pub fn toggle_mute(&self) {
        let _ = self.send(AudioCommand::ToggleMute);
    }

    pub fn set_device(&self, device: impl Into<String>) {
        let _ = self.send(AudioCommand::SetDevice(device.into()));
    }

    pub fn set_sample_rate(&self, rate: SampleRate) {
        let _ = self.send(AudioCommand::SetSampleRate(rate));
    }

    pub fn update_settings(&self, settings: EngineSettings) {
        let _ = self.send(AudioCommand::UpdateSettings(Box::new(settings)));
    }

    /// Apply a configuration snapshot (runtime values replace current ones,
    /// including the equalizer).
    pub fn apply_config(&self, cfg: &Config) {
        self.update_settings(EngineSettings::from_config(cfg));
    }

    /// Update only the equalizer at runtime. Takes effect on the next audio
    /// buffer through the lock-free `Shared` atomics; the output stream is
    /// not rebuilt and the decode worker is not involved.
    pub fn set_equalizer(&self, equalizer: &EqualizerSettings) {
        let _ = self.send(AudioCommand::SetEqualizer(*equalizer));
    }

    /// Ask the engine to stop and wait for its threads to exit.
    pub fn shutdown(&self) {
        let _ = self.send(AudioCommand::Shutdown);
        self.join();
    }

    /// Wait for the engine thread (and through it the decode worker).
    pub fn join(&self) {
        let handle = {
            let mut g = self.inner.engine_thread.lock().unwrap_or_else(|e| e.into_inner());
            g.take()
        };
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    // ---- observation ----------------------------------------------------

    pub fn events(&self) -> AudioEventReceiver {
        self.inner.events.clone()
    }

    pub fn state(&self) -> AudioState {
        let s = &self.inner.shared;
        AudioState {
            state: s.playback_state(),
            buffering: s.buffering.load(Ordering::Relaxed),
            track_id: s.track_id.load(Ordering::Relaxed),
            position_ms: s.position_ms(),
            duration_ms: s.duration_ms.load(Ordering::Relaxed),
            volume: s.volume.load(Ordering::Relaxed),
            muted: s.muted.load(Ordering::Relaxed),
            output_rate: s.output_rate.load(Ordering::Relaxed),
            output_channels: s.output_channels.load(Ordering::Relaxed),
            generation: s.generation.load(Ordering::Relaxed),
        }
    }

    pub fn position_ms(&self) -> u64 {
        self.inner.shared.position_ms()
    }

    pub fn duration_ms(&self) -> u64 {
        self.inner.shared.duration_ms.load(Ordering::Relaxed)
    }

    pub fn track_id(&self) -> u64 {
        self.inner.shared.track_id.load(Ordering::Relaxed)
    }

    pub fn audible_track_id(&self) -> u64 {
        self.inner.shared.audible_track_id.load(Ordering::Relaxed)
    }

    pub fn output_rate(&self) -> u32 {
        self.inner.shared.output_rate.load(Ordering::Relaxed)
    }

    pub fn output_channels(&self) -> u16 {
        self.inner.shared.output_channels.load(Ordering::Relaxed)
    }

    pub fn volume(&self) -> u8 {
        self.inner.shared.volume.load(Ordering::Relaxed)
    }

    pub fn muted(&self) -> bool {
        self.inner.shared.muted.load(Ordering::Relaxed)
    }

    pub fn is_buffering(&self) -> bool {
        self.inner.shared.buffering.load(Ordering::Relaxed)
    }

    pub fn is_paused(&self) -> bool {
        self.inner.shared.playback_state() != PlaybackState::Playing
    }

    pub fn is_playing(&self) -> bool {
        self.inner.shared.playback_state() == PlaybackState::Playing
    }

    pub fn is_alive(&self) -> bool {
        self.inner.shared.alive.load(Ordering::Acquire)
    }

    /// True while an output stream is running (callback is ticking).
    pub fn has_output(&self) -> bool {
        self.inner.shared.output_active.load(Ordering::Relaxed)
    }

    /// True once the engine has finished its first output-stream attempt.
    /// Before that, `has_output()` is false for a purely transient reason.
    pub fn output_init_done(&self) -> bool {
        self.inner.shared.init_done.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u64 {
        self.inner.shared.generation.load(Ordering::Relaxed)
    }

    /// PCM frames currently sitting in the decode ring (diagnostic).
    pub fn buffered_frames(&self) -> u64 {
        self.inner.shared.buffered_frames.load(Ordering::Relaxed)
    }

    /// How many times the decode worker had to open a file decoder
    /// (diagnostic: seeks reuse open decoders and do not bump this).
    pub fn decoder_open_count(&self) -> u64 {
        self.inner.shared.decoder_opens.load(Ordering::Relaxed)
    }

    /// Copy the latest post-volume mono samples for the spectrum (lock-free).
    pub fn tap(&self, out: &mut Vec<f32>) {
        self.inner.tap.read_latest(out);
    }

    /// Spectrum tap length.
    pub fn tap_len(&self) -> usize {
        TAP_LEN
    }
}

fn start_engine(settings: EngineSettings, backend: Box<dyn OutputBackend>) -> AudioEngine {
    let shared = Shared::new();
    shared.volume.store(settings.volume.min(100), Ordering::Relaxed);
    shared.muted.store(settings.muted, Ordering::Relaxed);
    shared
        .volume_target_bits
        .store(settings.volume_target().to_bits(), Ordering::Relaxed);
    // Publish the initial equalizer before any output stream / RenderCore is
    // created so the first callback buffer configures from Shared.
    shared.publish_equalizer(&settings.equalizer);

    let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCommand>();
    let (ev_tx, ev_rx) = mpsc::channel::<AudioEvent>();
    let events = AudioEventReceiver {
        rx: Arc::new(Mutex::new(ev_rx)),
    };
    let pcm = RingFactory::<[f32; 2]>::new(ring_capacity_frames(settings.decode_ahead_ms));
    let markers = RingFactory::<Marker>::new(MARKER_CAP);
    let cb_ring = RingFactory::<CbEvent>::new(CB_EVENT_CAP);
    let (tap_w, tap_r) = tap_ring(TAP_LEN);
    let tap_reader = Arc::new(tap_r);

    let (worker_tx, worker_rx) = mpsc::channel::<WorkerCmd>();
    let (worker_ev_tx, worker_ev_rx) = mpsc::channel::<WorkerEvent>();
    let worker_wake = new_wake();
    let worker_handle = worker::spawn_worker(
        worker_rx,
        worker_wake.clone(),
        pcm.producer(),
        markers.producer(),
        shared.clone(),
        worker_ev_tx,
        settings.worker_settings(),
    );

    let effective_device = settings.device.clone();
    let engine = Engine {
        shared: shared.clone(),
        settings,
        effective_device,
        backend,
        stream_plan: None,
        output_active: false,
        worker_tx,
        worker_wake,
        worker_events: worker_ev_rx,
        cb_events: cb_ring.consumer(),
        events_tx: ev_tx,
        pcm,
        markers,
        cb_ring,
        tap_proto: tap_w,
        tracks: VecDeque::new(),
        last_track: None,
        next_track_id: 0,
        loading: None,
        last_started_id: 0,
        last_monitor: Instant::now(),
        last_retry: Instant::now(),
        last_warning: None,
        last_output_error: None,
        worker_handle: Some(worker_handle),
        shutdown_requested: false,
    };

    let handle = thread::Builder::new()
        .name("ymp-audio-engine".to_string())
        .spawn(move || engine_main(engine, cmd_rx))
        .expect("spawn audio engine");

    AudioEngine {
        inner: Arc::new(EngineInner {
            cmd_tx,
            shared,
            tap: tap_reader,
            events,
            engine_thread: Mutex::new(Some(handle)),
        }),
    }
}

/// PCM ring capacity: `decode_ahead_ms` frames at the highest configurable
/// output rate (96 kHz), rounded up to a power of two. 4.2 MB at the default
/// 3000 ms. The worker additionally limits itself to `decode_ahead_ms` at the
/// actual output rate.
fn ring_capacity_frames(decode_ahead_ms: u32) -> usize {
    let frames = (decode_ahead_ms.max(50) as u64 * 96_000) / 1000;
    (frames as usize).next_power_of_two().max(4096)
}

// ---------------------------------------------------------------------------
// Engine thread state
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TrackInfo {
    track_id: u64,
    path: PathBuf,
    gain: TrackGainSpec,
    duration_ms: u64,
}

#[derive(Clone, Copy)]
struct LoadingState {
    gen: u64,
    track_id: u64,
}

#[derive(Clone, Copy)]
enum RateRebuild {
    /// Keep the current stream rate (device change / error recovery).
    KeepCurrent,
    /// Re-evaluate from `settings.sample_rate` (sample-rate config change).
    FromSettings,
}

struct Engine {
    shared: Arc<Shared>,
    settings: EngineSettings,
    effective_device: String,
    backend: Box<dyn OutputBackend>,
    stream_plan: Option<OutputPlan>,
    output_active: bool,
    worker_tx: Sender<WorkerCmd>,
    worker_wake: Wake,
    worker_events: Receiver<WorkerEvent>,
    cb_events: SpscConsumer<CbEvent>,
    events_tx: Sender<AudioEvent>,
    pcm: RingFactory<[f32; 2]>,
    markers: RingFactory<Marker>,
    cb_ring: RingFactory<CbEvent>,
    tap_proto: TapWriter,
    tracks: VecDeque<TrackInfo>,
    last_track: Option<TrackInfo>,
    next_track_id: u64,
    loading: Option<LoadingState>,
    last_started_id: u64,
    last_monitor: Instant,
    last_retry: Instant,
    last_warning: Option<String>,
    last_output_error: Option<String>,
    worker_handle: Option<JoinHandle<()>>,
    shutdown_requested: bool,
}

fn engine_main(mut engine: Engine, cmd_rx: Receiver<AudioCommand>) {
    if engine.settings.crossfade_ms > 0 {
        engine.emit_warning(format!(
            "crossfade_ms={} is not implemented; using gapless={}",
            engine.settings.crossfade_ms, engine.settings.gapless
        ));
    }
    // Start the output stream up front so callbacks tick (and worker flush
    // requests can be acknowledged) even before the first Load.
    let _ = engine.try_start_initial_stream();
    engine.shared.init_done.store(true, Ordering::Release);

    loop {
        let timeout = Duration::from_millis(8);
        let mut disconnected = false;
        match cmd_rx.recv_timeout(timeout) {
            Ok(cmd) => engine.handle_command(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => disconnected = true,
        }
        for _ in 0..256 {
            match cmd_rx.try_recv() {
                Ok(cmd) => engine.handle_command(cmd),
                Err(_) => break,
            }
        }
        engine.drain_worker_events();
        engine.drain_callback_events();
        engine.drain_backend_signals();

        if engine.last_monitor.elapsed() >= Duration::from_millis(1000) {
            engine.last_monitor = Instant::now();
            engine.poll_device_changes();
        }
        if !engine.output_active && engine.last_retry.elapsed() >= Duration::from_millis(1000) {
            engine.last_retry = Instant::now();
            if engine.tracks.is_empty() && engine.loading.is_none() {
                let _ = engine.try_start_initial_stream();
            } else {
                engine.rebuild_output(RateRebuild::KeepCurrent);
            }
        }
        if disconnected || engine.shutdown_requested {
            break;
        }
    }
    engine.shutdown_internal();
    if let Some(h) = engine.worker_handle.take() {
        let _ = h.join();
    }
    engine.shared.alive.store(false, Ordering::Release);
}

impl Engine {
    fn emit(&self, ev: AudioEvent) {
        let _ = self.events_tx.send(ev);
    }

    fn emit_warning(&mut self, msg: String) {
        if self.last_warning.as_deref() == Some(msg.as_str()) {
            return;
        }
        self.last_warning = Some(msg.clone());
        self.emit(AudioEvent::Warning(msg));
    }

    fn report_output_error(&mut self, msg: String) {
        if self.last_output_error.as_deref() == Some(msg.as_str()) {
            return;
        }
        self.last_output_error = Some(msg.clone());
        self.emit(AudioEvent::Error {
            track_id: None,
            path: None,
            kind: AudioErrorKind::Output,
            message: msg,
        });
    }

    fn current_gen(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    fn bump_generation(&mut self) -> u64 {
        let g = self.shared.generation.load(Ordering::Relaxed) + 1;
        self.shared.generation.store(g, Ordering::Release);
        g
    }

    fn alloc_track_id(&mut self) -> u64 {
        self.next_track_id += 1;
        self.next_track_id
    }

    fn current_out_rate(&self) -> u32 {
        self.stream_plan
            .as_ref()
            .map(|p| p.sample_rate)
            .filter(|r| *r > 0)
            .unwrap_or_else(|| self.shared.output_rate.load(Ordering::Relaxed).max(44_100))
    }

    fn set_state(&mut self, state: PlaybackState, paused: bool) {
        let changed = self.shared.playback_state() != state;
        self.shared.set_playback_state(state);
        self.shared.paused.store(paused, Ordering::Relaxed);
        if changed {
            self.emit(AudioEvent::PlaybackStateChanged(state));
        }
    }

    fn set_buffering(&mut self, b: bool) {
        if self.shared.buffering.swap(b, Ordering::Relaxed) != b {
            self.emit(AudioEvent::Buffering(b));
        }
    }

    fn notify_worker(&self) {
        notify_wake(&self.worker_wake);
    }

    // ------------------------------------------------------------------
    // Output stream management
    // ------------------------------------------------------------------

    fn try_start_initial_stream(&mut self) -> bool {
        if self.output_active {
            return true;
        }
        let request = OutputRequest {
            device: &self.effective_device,
            fixed_rate: self.settings.sample_rate.hz(),
            source_rate: None,
            buffer_ms: self.settings.output_buffer_ms,
            channels: 2,
        };
        let plan = match self.backend.resolve(&request) {
            Ok(p) => p,
            Err(e) => {
                self.report_output_error(format!("audio output unavailable: {e}"));
                return false;
            }
        };
        if let Some(note) = plan.note.clone() {
            self.emit_warning(note);
        }
        // Start one flush epoch behind so the first callback drains any stale
        // ring frames (there is no worker handshake on the initial stream).
        self.shared.request_flush();
        match self.start_stream(&plan, true) {
            Ok(()) => {
                self.last_output_error = None;
                true
            }
            Err(e) => {
                self.report_output_error(format!("audio output unavailable: {e}"));
                false
            }
        }
    }

    fn start_stream(&mut self, plan: &OutputPlan, drain_current: bool) -> Result<(), String> {
        // Stop any existing stream first; this drops its RenderCore so exactly
        // one callback (and one ring consumer) is alive at a time.
        self.backend.stop();
        self.output_active = false;
        self.shared.output_active.store(false, Ordering::Release);
        self.stream_plan = None;

        let mut plan = plan.clone();
        let mut first_attempt = true;
        loop {
            let core = RenderCore::new(
                self.pcm.consumer(),
                self.markers.consumer(),
                self.cb_ring.producer(),
                self.tap_proto.handle(),
                self.shared.clone(),
                plan.sample_rate,
                drain_current && first_attempt,
            );
            match self.backend.start(&plan, core) {
                Ok(()) => {
                    self.stream_plan = Some(plan.clone());
                    self.output_active = true;
                    self.shared.output_active.store(true, Ordering::Release);
                    self.shared.output_rate.store(plan.sample_rate, Ordering::Relaxed);
                    self.shared.output_channels.store(plan.channels, Ordering::Relaxed);
                    return Ok(());
                }
                Err(e) => {
                    if plan.buffer_frames.is_some() && first_attempt {
                        // Device rejected the fixed buffer request: fall back to
                        // the device default buffer and retry once.
                        self.emit_warning(format!(
                            "output buffer request ({} ms) rejected: {e}; using device default buffer",
                            plan.buffer_ms
                        ));
                        plan.buffer_frames = None;
                        first_attempt = false;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    /// Resolve + start/rebuild the output stream for a Load with a known source
    /// rate. Reuses the existing stream when the plan matches.
    fn ensure_stream_for_rate(&mut self, fixed_rate: Option<u32>, source_rate: Option<u32>) -> Result<u32, String> {
        let request = OutputRequest {
            device: &self.effective_device,
            fixed_rate,
            source_rate,
            buffer_ms: self.settings.output_buffer_ms,
            channels: 2,
        };
        let plan = self.backend.resolve(&request)?;
        if let Some(note) = plan.note.clone() {
            self.emit_warning(note);
        }
        if self.output_active {
            if let Some(cur) = &self.stream_plan {
                if cur.sample_rate == plan.sample_rate
                    && cur.channels == plan.channels
                    && cur.device_name == plan.device_name
                {
                    return Ok(cur.sample_rate);
                }
            }
        }
        let was_active = self.output_active;
        self.start_stream(&plan, !was_active)?;
        Ok(plan.sample_rate)
    }

    /// Rebuild the output stream (device change, stream error or config change)
    /// and ask the worker to rewind and continue from the audible position.
    fn rebuild_output(&mut self, mode: RateRebuild) {
        let current_rate = if self.output_active {
            self.stream_plan.as_ref().map(|p| p.sample_rate).unwrap_or(0)
        } else {
            0
        };
        let (fixed_rate, source_rate) = match mode {
            RateRebuild::KeepCurrent => (
                if current_rate > 0 {
                    Some(current_rate)
                } else {
                    self.settings.sample_rate.hz()
                },
                None,
            ),
            RateRebuild::FromSettings => (self.settings.sample_rate.hz(), None),
        };
        let request = OutputRequest {
            device: &self.effective_device,
            fixed_rate,
            source_rate,
            buffer_ms: self.settings.output_buffer_ms,
            channels: 2,
        };
        let plan = match self.backend.resolve(&request) {
            Ok(p) => p,
            Err(e) => {
                self.output_active = false;
                self.shared.output_active.store(false, Ordering::Release);
                self.report_output_error(format!("audio output unavailable: {e}"));
                return;
            }
        };
        if let Some(note) = plan.note.clone() {
            self.emit_warning(note);
        }
        if let Err(e) = self.start_stream(&plan, false) {
            self.report_output_error(format!("audio output restart failed: {e}"));
            return;
        }
        self.last_output_error = None;
        let rate = plan.sample_rate;
        self.emit(AudioEvent::DeviceChanged {
            backend: self.backend.backend_name().to_string(),
            device: plan.device_name.clone(),
            sample_rate: plan.sample_rate,
            channels: plan.channels,
        });
        self.rewind_after_rebuild(rate);
    }

    /// Continue playback from the last audible position on a new stream. Also
    /// handles a pending Load that was waiting for output (reopens the track).
    fn rewind_after_rebuild(&mut self, rate: u32) {
        let Some(front) = self.tracks.front().cloned() else {
            return;
        };
        let target = clamp_seek_ms(self.shared.position_ms(), front.duration_ms);
        let gen = self.bump_generation();
        self.loading = None;
        let next = self.tracks.get(1).map(|t| NextTrackSpec {
            track_id: t.track_id,
            path: t.path.clone(),
            gain: t.gain.clone(),
        });
        let _ = self.worker_tx.send(WorkerCmd::Seek {
            gen,
            track_id: front.track_id,
            path: front.path,
            gain: front.gain,
            target_ms: target,
            out_rate: rate,
            settings: self.settings.worker_settings(),
            next,
            emit_event: false,
        });
        self.notify_worker();
    }

    // ------------------------------------------------------------------
    // Command handling
    // ------------------------------------------------------------------

    fn handle_command(&mut self, cmd: AudioCommand) {
        match cmd {
            AudioCommand::Load {
                path,
                start_ms,
                autoplay,
                gain,
            } => self.cmd_load(path, start_ms, autoplay, gain),
            AudioCommand::SetNext(next) => self.cmd_set_next(next),
            AudioCommand::Play => self.cmd_play(),
            AudioCommand::Pause => self.cmd_pause(),
            AudioCommand::Toggle => self.cmd_toggle(),
            AudioCommand::Seek { position_ms } => self.seek_to(position_ms, true),
            AudioCommand::SeekRelative { delta_ms } => {
                let cur = self.shared.position_ms() as i64;
                let target = (cur.saturating_add(delta_ms)).max(0) as u64;
                self.seek_to(target, true);
            }
            AudioCommand::SetVolume(v) => {
                let v = v.min(100);
                self.settings.volume = v;
                self.shared.volume.store(v, Ordering::Relaxed);
                self.publish_volume_target();
            }
            AudioCommand::SetVolumeCurve(c) => {
                self.settings.volume_curve = c;
                self.publish_volume_target();
            }
            AudioCommand::SetMuted(m) => self.cmd_set_muted(m),
            AudioCommand::ToggleMute => {
                let m = !self.settings.muted;
                self.cmd_set_muted(m);
            }
            AudioCommand::SetEqualizer(equalizer) => self.cmd_set_equalizer(equalizer),
            AudioCommand::Stop => self.cmd_stop(),
            AudioCommand::SetDevice(d) => {
                let changed = self.settings.device != d || self.effective_device != d;
                self.settings.device = d.clone();
                self.effective_device = d;
                if changed {
                    self.rebuild_output(RateRebuild::KeepCurrent);
                }
            }
            AudioCommand::SetSampleRate(sr) => {
                if self.settings.sample_rate != sr {
                    self.settings.sample_rate = sr;
                    self.rebuild_output(RateRebuild::FromSettings);
                }
            }
            AudioCommand::UpdateSettings(new) => self.cmd_update_settings(*new),
            AudioCommand::Shutdown => {
                self.shutdown_requested = true;
            }
        }
    }

    fn publish_volume_target(&self) {
        self.shared
            .volume_target_bits
            .store(self.settings.volume_target().to_bits(), Ordering::Relaxed);
    }

    fn cmd_set_muted(&mut self, muted: bool) {
        self.settings.muted = muted;
        self.shared.muted.store(muted, Ordering::Relaxed);
        self.publish_volume_target();
    }

    fn cmd_load(&mut self, path: PathBuf, start_ms: u64, autoplay: bool, gain: TrackGainSpec) {
        // Ensure a callback exists so the worker's flush handshake can finish.
        if !self.output_active {
            let _ = self.try_start_initial_stream();
        }
        let gen = self.bump_generation();
        let track_id = self.alloc_track_id();
        let info = TrackInfo {
            track_id,
            path: path.clone(),
            gain: gain.clone(),
            duration_ms: 0,
        };
        self.tracks.clear();
        self.tracks.push_back(info.clone());
        self.last_track = Some(info);
        self.loading = Some(LoadingState { gen, track_id });
        self.last_started_id = 0;
        self.shared.track_id.store(track_id, Ordering::Relaxed);
        self.shared.audible_track_id.store(track_id, Ordering::Relaxed);
        self.shared.duration_ms.store(0, Ordering::Relaxed);
        self.shared
            .position_us
            .store(start_ms.saturating_mul(1000), Ordering::Relaxed);
        self.set_buffering(false);
        self.set_state(
            if autoplay {
                PlaybackState::Playing
            } else {
                PlaybackState::Paused
            },
            !autoplay,
        );
        let _ = self.worker_tx.send(WorkerCmd::Load {
            gen,
            track_id,
            path,
            start_ms,
            gain,
            settings: self.settings.worker_settings(),
        });
        self.notify_worker();
    }

    fn cmd_set_next(&mut self, next: Option<NextTrack>) {
        let Some(front) = self.tracks.front().cloned() else {
            return;
        };
        self.tracks.truncate(1);
        let spec = match next {
            Some(nt) => {
                let id = self.alloc_track_id();
                self.tracks.push_back(TrackInfo {
                    track_id: id,
                    path: nt.path.clone(),
                    gain: nt.gain.clone(),
                    duration_ms: 0,
                });
                Some(NextTrackSpec {
                    track_id: id,
                    path: nt.path,
                    gain: nt.gain,
                })
            }
            None => None,
        };
        let out_rate = self.current_out_rate();
        let _ = self.worker_tx.send(WorkerCmd::SetNext {
            gen: self.current_gen(),
            current_track_id: front.track_id,
            current_path: front.path,
            current_gain: front.gain,
            next: spec,
            audible_ms: self.shared.position_ms(),
            out_rate,
        });
        self.notify_worker();
    }

    fn cmd_play(&mut self) {
        match self.shared.playback_state() {
            PlaybackState::Paused => self.set_state(PlaybackState::Playing, false),
            PlaybackState::Stopped => {
                if let Some(t) = self.last_track.clone() {
                    self.restart_track(t, 0);
                }
            }
            PlaybackState::Playing => {}
        }
    }

    fn cmd_pause(&mut self) {
        if self.shared.playback_state() == PlaybackState::Playing {
            self.set_state(PlaybackState::Paused, true);
        }
    }

    fn cmd_toggle(&mut self) {
        match self.shared.playback_state() {
            PlaybackState::Playing => self.set_state(PlaybackState::Paused, true),
            PlaybackState::Paused => self.set_state(PlaybackState::Playing, false),
            PlaybackState::Stopped => self.cmd_play(),
        }
    }

    fn restart_track(&mut self, track: TrackInfo, start_ms: u64) {
        if !self.output_active {
            let _ = self.try_start_initial_stream();
        }
        let gen = self.bump_generation();
        self.tracks.clear();
        self.tracks.push_back(track.clone());
        self.loading = None;
        self.last_started_id = 0;
        self.shared.track_id.store(track.track_id, Ordering::Relaxed);
        self.shared.audible_track_id.store(track.track_id, Ordering::Relaxed);
        self.shared.duration_ms.store(track.duration_ms, Ordering::Relaxed);
        self.shared.position_us.store(start_ms * 1000, Ordering::Relaxed);
        self.set_buffering(false);
        self.set_state(PlaybackState::Playing, false);
        let out_rate = self.current_out_rate();
        let _ = self.worker_tx.send(WorkerCmd::Seek {
            gen,
            track_id: track.track_id,
            path: track.path,
            gain: track.gain,
            target_ms: start_ms,
            out_rate,
            settings: self.settings.worker_settings(),
            next: None,
            emit_event: false,
        });
        self.notify_worker();
    }

    /// Start the queue front after the previous track ended with
    /// `gapless = false` (the worker never pre-decoded it).
    fn start_next_track(&mut self, track: TrackInfo) {
        if !self.output_active {
            let _ = self.try_start_initial_stream();
        }
        let gen = self.bump_generation();
        self.loading = Some(LoadingState {
            gen,
            track_id: track.track_id,
        });
        self.shared.track_id.store(track.track_id, Ordering::Relaxed);
        self.shared
            .audible_track_id
            .store(track.track_id, Ordering::Relaxed);
        self.shared.duration_ms.store(0, Ordering::Relaxed);
        self.shared.position_us.store(0, Ordering::Relaxed);
        self.set_buffering(false);
        let paused = self.shared.paused.load(Ordering::Relaxed);
        self.set_state(
            if paused {
                PlaybackState::Paused
            } else {
                PlaybackState::Playing
            },
            paused,
        );
        let _ = self.worker_tx.send(WorkerCmd::Load {
            gen,
            track_id: track.track_id,
            path: track.path,
            start_ms: 0,
            gain: track.gain,
            settings: self.settings.worker_settings(),
        });
        self.notify_worker();
    }

    fn cmd_stop(&mut self) {
        let gen = self.bump_generation();
        self.loading = None;
        self.tracks.clear();
        self.last_started_id = 0;
        self.shared.track_id.store(0, Ordering::Relaxed);
        self.shared.audible_track_id.store(0, Ordering::Relaxed);
        self.shared.duration_ms.store(0, Ordering::Relaxed);
        self.shared.position_us.store(0, Ordering::Relaxed);
        self.set_buffering(false);
        self.set_state(PlaybackState::Stopped, true);
        let _ = self.worker_tx.send(WorkerCmd::Stop { gen });
        self.notify_worker();
    }

    fn seek_to(&mut self, target_ms: u64, emit_event: bool) {
        let Some(front) = self.tracks.front().cloned() else {
            return;
        };
        let target = clamp_seek_ms(target_ms, front.duration_ms);
        self.shared.position_us.store(target * 1000, Ordering::Relaxed);
        let out_rate = self.current_out_rate();
        let next = self.tracks.get(1).map(|t| NextTrackSpec {
            track_id: t.track_id,
            path: t.path.clone(),
            gain: t.gain.clone(),
        });
        if let Some(loading) = self.loading {
            // Still opening: keep the generation so the worker can seek the
            // pending decoder without reopening the file.
            let _ = self.worker_tx.send(WorkerCmd::Seek {
                gen: loading.gen,
                track_id: front.track_id,
                path: front.path,
                gain: front.gain,
                target_ms: target,
                out_rate,
                settings: self.settings.worker_settings(),
                next,
                emit_event,
            });
            self.notify_worker();
            return;
        }
        let gen = self.bump_generation();
        self.set_buffering(false);
        let _ = self.worker_tx.send(WorkerCmd::Seek {
            gen,
            track_id: front.track_id,
            path: front.path,
            gain: front.gain,
            target_ms: target,
            out_rate,
            settings: self.settings.worker_settings(),
            next,
            emit_event,
        });
        self.notify_worker();
    }

    fn cmd_set_equalizer(&mut self, equalizer: EqualizerSettings) {
        if self.settings.equalizer == equalizer {
            return;
        }
        self.settings.equalizer = equalizer;
        self.shared.publish_equalizer(&equalizer);
    }

    fn cmd_update_settings(&mut self, new: EngineSettings) {
        let old = self.settings.clone();
        let device_changed = old.device != new.device
            || old.sample_rate != new.sample_rate
            || old.output_buffer_ms != new.output_buffer_ms;
        let rate_changed = old.sample_rate != new.sample_rate;
        let device_name_changed = old.device != new.device;
        let equalizer_changed = old.equalizer != new.equalizer;
        self.settings = new;
        if device_name_changed {
            self.effective_device = self.settings.device.clone();
        }
        self.shared
            .volume
            .store(self.settings.volume.min(100), Ordering::Relaxed);
        self.shared.muted.store(self.settings.muted, Ordering::Relaxed);
        self.publish_volume_target();
        if equalizer_changed {
            self.shared.publish_equalizer(&self.settings.equalizer);
        }
        let _ = self
            .worker_tx
            .send(WorkerCmd::UpdateSettings(self.settings.worker_settings()));
        self.notify_worker();
        if device_changed {
            if rate_changed {
                self.rebuild_output(RateRebuild::FromSettings);
            } else {
                self.rebuild_output(RateRebuild::KeepCurrent);
            }
        }
        if self.settings.crossfade_ms > 0 && old.crossfade_ms == 0 {
            self.emit_warning(format!(
                "crossfade_ms={} is not implemented; using gapless={}",
                self.settings.crossfade_ms, self.settings.gapless
            ));
        }
    }

    // ------------------------------------------------------------------
    // Worker / callback / backend events
    // ------------------------------------------------------------------

    fn drain_worker_events(&mut self) {
        loop {
            match self.worker_events.try_recv() {
                Ok(ev) => self.handle_worker_event(ev),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
    }

    fn handle_worker_event(&mut self, ev: WorkerEvent) {
        match ev {
            WorkerEvent::Opened {
                gen,
                track_id,
                path,
                source_rate,
                source_channels,
                duration_ms,
                actual_ms,
                gain,
            } => {
                if gen != self.current_gen() {
                    return;
                }
                let matches = self
                    .loading
                    .map(|l| l.gen == gen && l.track_id == track_id)
                    .unwrap_or(false);
                if !matches {
                    return;
                }
                let _ = (source_channels, gain);
                let dur = duration_ms.unwrap_or(0);
                if let Some(front) = self.tracks.front_mut() {
                    if front.track_id == track_id {
                        front.duration_ms = dur;
                    }
                }
                if let Some(t) = &mut self.last_track {
                    if t.track_id == track_id {
                        t.duration_ms = dur;
                    }
                }
                self.shared.duration_ms.store(dur, Ordering::Relaxed);
                self.shared
                    .position_us
                    .store((actual_ms.max(0.0) * 1000.0).round() as u64, Ordering::Relaxed);
                let fixed = self.settings.sample_rate.hz();
                let source = if fixed.is_none() { Some(source_rate) } else { None };
                match self.ensure_stream_for_rate(fixed, source) {
                    Ok(rate) => {
                        self.loading = None;
                        let _ = self.worker_tx.send(WorkerCmd::Begin {
                            gen,
                            out_rate: rate,
                            settings: self.settings.worker_settings(),
                        });
                        self.notify_worker();
                    }
                    Err(e) => {
                        self.loading = None;
                        self.tracks.clear();
                        self.shared.track_id.store(0, Ordering::Relaxed);
                        self.shared.audible_track_id.store(0, Ordering::Relaxed);
                        self.shared.duration_ms.store(0, Ordering::Relaxed);
                        self.shared.position_us.store(0, Ordering::Relaxed);
                        self.set_buffering(false);
                        self.set_state(PlaybackState::Stopped, true);
                        let msg = format!("audio output unavailable: {e}");
                        self.report_output_error(msg.clone());
                        self.emit(AudioEvent::Error {
                            track_id: Some(track_id),
                            path: Some(path),
                            kind: AudioErrorKind::Output,
                            message: msg,
                        });
                    }
                }
            }
            WorkerEvent::Seeked {
                gen,
                track_id,
                actual_ms,
                emit_event,
            } => {
                if gen != self.current_gen() {
                    return;
                }
                if !self.tracks.is_empty() && !self.tracks.iter().any(|t| t.track_id == track_id) {
                    return;
                }
                self.shared
                    .position_us
                    .store((actual_ms.max(0.0) * 1000.0).round() as u64, Ordering::Relaxed);
                if emit_event {
                    self.emit(AudioEvent::Seeked {
                        track_id,
                        actual_ms: actual_ms.max(0.0).round() as u64,
                    });
                }
            }
            WorkerEvent::TrackOpened {
                gen,
                track_id,
                source_rate: _,
                source_channels: _,
                duration_ms,
            } => {
                if gen != self.current_gen() {
                    return;
                }
                let dur = duration_ms.unwrap_or(0);
                if let Some(t) = self.tracks.iter_mut().find(|t| t.track_id == track_id) {
                    t.duration_ms = dur;
                }
                if let Some(t) = &mut self.last_track {
                    if t.track_id == track_id {
                        t.duration_ms = dur;
                    }
                }
            }
            WorkerEvent::Failed {
                gen,
                track_id,
                path,
                message,
                kind,
                during_load,
            } => {
                let kind = AudioErrorKind::from_worker(kind);
                if during_load {
                    if gen != self.current_gen() {
                        return;
                    }
                    let is_loading = self
                        .loading
                        .map(|l| l.gen == gen && l.track_id == track_id)
                        .unwrap_or(false);
                    let is_front = self.tracks.front().map(|t| t.track_id) == Some(track_id);
                    if !is_loading && !is_front {
                        return;
                    }
                    self.loading = None;
                    self.tracks.clear();
                    self.last_started_id = 0;
                    self.shared.track_id.store(0, Ordering::Relaxed);
                    self.shared.audible_track_id.store(0, Ordering::Relaxed);
                    self.shared.duration_ms.store(0, Ordering::Relaxed);
                    self.shared.position_us.store(0, Ordering::Relaxed);
                    self.set_buffering(false);
                    self.set_state(PlaybackState::Stopped, true);
                    self.emit(AudioEvent::Error {
                        track_id: Some(track_id),
                        path: Some(path),
                        kind,
                        message,
                    });
                    return;
                }
                self.emit(AudioEvent::Error {
                    track_id: Some(track_id),
                    path: Some(path),
                    kind,
                    message,
                });
                // A track that never became audible (a preloaded next that
                // failed to open, or a front track that failed before its
                // first frame) is dropped from the queue. A track that did
                // start stays until its Ended event arrives (the worker always
                // closes the segment after a mid-stream decode error).
                if self.last_started_id != track_id {
                    self.tracks.retain(|t| t.track_id != track_id);
                    if self.tracks.is_empty() {
                        self.set_buffering(false);
                        self.last_started_id = 0;
                        self.set_state(PlaybackState::Stopped, true);
                    }
                }
            }
        }
    }

    fn drain_callback_events(&mut self) {
        loop {
            match self.cb_events.pop() {
                Some(ev) => self.handle_cb_event(ev),
                None => break,
            }
        }
    }

    fn handle_cb_event(&mut self, ev: CbEvent) {
        if ev.gen != 0 && ev.gen != self.current_gen() {
            return;
        }
        match ev.kind {
            CbEventKind::Started => {
                let Some(pos) = self.tracks.iter().position(|t| t.track_id == ev.track_id) else {
                    return;
                };
                let info = self.tracks[pos].clone();
                if pos > 0 {
                    self.tracks.drain(..pos);
                }
                let dur = {
                    let front = self.tracks.front_mut().unwrap();
                    if front.duration_ms == 0 && ev.value > 0 {
                        front.duration_ms = ev.value;
                    }
                    if front.duration_ms > 0 {
                        front.duration_ms
                    } else {
                        ev.value
                    }
                };
                self.shared.track_id.store(info.track_id, Ordering::Relaxed);
                self.shared
                    .audible_track_id
                    .store(info.track_id, Ordering::Relaxed);
                if dur > 0 {
                    self.shared.duration_ms.store(dur, Ordering::Relaxed);
                }
                self.last_track = Some(TrackInfo {
                    track_id: info.track_id,
                    path: info.path.clone(),
                    gain: info.gain.clone(),
                    duration_ms: dur,
                });
                if self.last_started_id != info.track_id {
                    self.last_started_id = info.track_id;
                    self.emit(AudioEvent::Started {
                        track_id: info.track_id,
                        path: info.path,
                        duration_ms: dur,
                    });
                }
                if !self.shared.paused.load(Ordering::Relaxed)
                    && self.shared.playback_state() != PlaybackState::Playing
                {
                    self.set_state(PlaybackState::Playing, false);
                }
            }
            CbEventKind::Ended => {
                let Some(pos) = self.tracks.iter().position(|t| t.track_id == ev.track_id) else {
                    return;
                };
                let info = self.tracks[pos].clone();
                self.tracks.drain(..=pos);
                let dur = if info.duration_ms > 0 {
                    info.duration_ms
                } else {
                    ev.value
                };
                if let Some(t) = &mut self.last_track {
                    if t.track_id == info.track_id {
                        t.duration_ms = dur;
                    }
                }
                self.emit(AudioEvent::Ended {
                    track_id: info.track_id,
                    path: info.path,
                    duration_ms: dur,
                });
                if self.tracks.is_empty() {
                    self.last_started_id = 0;
                    self.set_buffering(false);
                    self.set_state(PlaybackState::Stopped, true);
                } else if !self.settings.gapless {
                    // Without gapless the worker does not preload the successor.
                    // Start it now from the beginning (brief output gap while
                    // the decoder opens / the stream is rebuilt for its rate).
                    if let Some(next) = self.tracks.front().cloned() {
                        self.start_next_track(next);
                    }
                }
            }
            CbEventKind::Underrun => self.set_buffering(true),
            CbEventKind::UnderrunEnd => self.set_buffering(false),
        }
    }

    fn drain_backend_signals(&mut self) {
        while let Some(sig) = self.backend.poll_signal() {
            match sig {
                OutputSignal::StreamError(msg) => {
                    self.emit_warning(format!("output stream error: {msg}; restarting output"));
                    self.rebuild_output(RateRebuild::KeepCurrent);
                }
            }
        }
    }

    fn poll_device_changes(&mut self) {
        let Some(change) = self.backend.poll_device_change() else {
            return;
        };
        match change {
            DeviceChange::DefaultChanged { name, uid: _ } => {
                let using_default = self.effective_device.trim().is_empty()
                    || self.effective_device.eq_ignore_ascii_case("default")
                    || self
                        .stream_plan
                        .as_ref()
                        .map(|p| p.fallback_device)
                        .unwrap_or(true);
                if using_default {
                    self.emit_warning(format!("default output device changed to '{name}'"));
                    self.effective_device = "default".to_string();
                    self.rebuild_output(RateRebuild::KeepCurrent);
                }
            }
            DeviceChange::ConfiguredDeviceLost => {
                self.emit_warning(format!(
                    "audio device '{}' is no longer available; falling back to default device",
                    self.settings.device
                ));
                self.effective_device = "default".to_string();
                self.rebuild_output(RateRebuild::KeepCurrent);
            }
        }
    }

    fn shutdown_internal(&mut self) {
        self.shared.paused.store(true, Ordering::Relaxed);
        let _ = self.worker_tx.send(WorkerCmd::Shutdown);
        self.notify_worker();
        self.backend.stop();
        self.output_active = false;
        self.shared.output_active.store(false, Ordering::Release);
        self.shared.alive.store(false, Ordering::Release);
    }
}
