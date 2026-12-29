//! Offline integration tests: real engine thread, real decode worker, real
//! lock-free rings and the real callback core (`RenderCore`), driven through the
//! virtual output sink. No sound card is required.

use std::f64::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::audio::decoder::{open_symphonia_only, supported_extensions, AudioDecoder, DecoderBackend};
use crate::audio::dsp::{resolve_replaygain, ReplayGainTags};
use crate::audio::engine::{
    AudioEngine, AudioErrorKind, AudioEvent, AudioEventReceiver, EngineSettings, NextTrack,
};
use crate::audio::output::{VirtualOutputConfig, VirtualSink};
use crate::audio::shared::PlaybackState;
use crate::audio::worker::TrackGainSpec;
use crate::config::{
    Config, EqualizerPreset, EqualizerSettings, ReplayGain, ResamplerQuality, SampleRate,
    VolumeCurve,
};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn base_config() -> Config {
    let mut c = Config::default();
    c.playback.volume = 100;
    c.playback.volume_curve = VolumeCurve::Perceptual;
    c.playback.gapless = true;
    c.playback.preload = true;
    c.playback.replaygain = ReplayGain::Off;
    c.audio.sample_rate = SampleRate::Auto;
    c.audio.decode_ahead_ms = 3000;
    c.audio.output_buffer_ms = 150;
    c.audio.resampler_quality = ResamplerQuality::High;
    c
}

fn vcfg_48k() -> VirtualOutputConfig {
    VirtualOutputConfig {
        device_name: "Virtual Output".to_string(),
        default_rate: 48_000,
        supported_rate_range: Some((8_000, 96_000)),
        latency_frames: 0,
        channels: 2,
        fail_start: false,
        device_missing: false,
    }
}

fn write_wav_i16(path: &Path, rate: u32, channels: u16, samples: &[i16]) {
    let data_len = (samples.len() * 2) as u32;
    let mut buf = Vec::with_capacity(44 + samples.len() * 2);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    let block_align = channels * 2;
    buf.extend_from_slice(&(rate * block_align as u32).to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(path, buf).unwrap();
}

/// WAVE_FORMAT_EXTENSIBLE PCM16 with an explicit channel mask (for 6ch tests).
fn write_wav_extensible_i16(path: &Path, rate: u32, channels: u16, mask: u32, samples: &[i16]) {
    let data_len = (samples.len() * 2) as u32;
    let mut buf = Vec::with_capacity(68 + samples.len() * 2);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(60 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&0xFFFEu16.to_le_bytes()); // WAVE_FORMAT_EXTENSIBLE
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    let block_align = channels * 2;
    buf.extend_from_slice(&(rate * block_align as u32).to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(&22u16.to_le_bytes()); // cbSize
    buf.extend_from_slice(&16u16.to_le_bytes()); // valid bits
    buf.extend_from_slice(&mask.to_le_bytes());
    // KSDATAFORMAT_SUBTYPE_PCM
    buf.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]);
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(path, buf).unwrap();
}

fn sine_i16(rate: u32, secs: f64, freq: f64, amp: f32, channels: u16) -> Vec<i16> {
    let frames = (rate as f64 * secs).round() as usize;
    let mut out = Vec::with_capacity(frames * channels as usize);
    for i in 0..frames {
        let t = i as f64 / rate as f64;
        let s = (2.0 * PI * freq * t).sin() * amp as f64;
        let v = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        for _ in 0..channels {
            out.push(v);
        }
    }
    out
}

fn constant_i16(frames: usize, channels: u16, value: i16) -> Vec<i16> {
    vec![value; frames * channels as usize]
}

/// Decode a fixture with a standalone decoder for reference comparison.
fn decode_all(path: &Path) -> (u32, Vec<f32>) {
    let mut d = AudioDecoder::open(path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let rate = d.rate;
    let mut out = Vec::new();
    loop {
        match d.next_chunk().expect("decode") {
            Some(chunk) => out.extend_from_slice(chunk),
            None => break,
        }
    }
    (rate, out)
}

fn wait_for<F: FnMut() -> bool>(timeout_ms: u64, mut cond: F) -> bool {
    let start = Instant::now();
    loop {
        if cond() {
            return true;
        }
        if start.elapsed() >= Duration::from_millis(timeout_ms) {
            return cond();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Wait until the engine thread has created its initial virtual stream.
fn spawn_virtual(cfg: &Config, vcfg: VirtualOutputConfig) -> (AudioEngine, VirtualSink, AudioEventReceiver) {
    let (engine, sink) = AudioEngine::spawn_virtual(cfg, vcfg);
    let events = engine.events();
    assert!(
        wait_for(2000, || sink.starts() >= 1),
        "engine did not start the virtual output stream"
    );
    (engine, sink, events)
}

/// Drive callbacks (small buffers) until `cond(events)` holds. Used while
/// playback is playing/paused and no exact sample accounting is needed.
fn pump_until<F>(
    sink: &VirtualSink,
    events: &AudioEventReceiver,
    evs: &mut Vec<AudioEvent>,
    timeout_ms: u64,
    mut cond: F,
) -> bool
where
    F: FnMut(&[AudioEvent]) -> bool,
{
    let start = Instant::now();
    loop {
        events.drain(evs);
        if cond(evs) {
            return true;
        }
        if start.elapsed() >= Duration::from_millis(timeout_ms) {
            return false;
        }
        let _ = sink.fill(96, None);
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Keep ticking zero-length callbacks (which acknowledge the worker's flush
/// handshake without consuming any audio) until `frames` are buffered.
fn wait_buffered(
    engine: &AudioEngine,
    sink: &VirtualSink,
    events: &AudioEventReceiver,
    evs: &mut Vec<AudioEvent>,
    frames: u64,
    timeout_ms: u64,
) -> bool {
    let start = Instant::now();
    loop {
        events.drain(evs);
        if engine.buffered_frames() >= frames {
            return true;
        }
        if start.elapsed() >= Duration::from_millis(timeout_ms) {
            events.drain(evs);
            return engine.buffered_frames() >= frames;
        }
        let _ = sink.fill(0, None);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn event_paths(evs: &[AudioEvent]) -> Vec<String> {
    evs.iter()
        .filter_map(|e| match e {
            AudioEvent::Started { path, .. } => {
                Some(format!("S:{}", path.file_name().unwrap().to_string_lossy()))
            }
            AudioEvent::Ended { path, .. } => {
                Some(format!("E:{}", path.file_name().unwrap().to_string_lossy()))
            }
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Gapless / ended / latency
// ---------------------------------------------------------------------------

#[test]
fn gapless_two_tracks_bit_exact_zero_silence_and_events() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.wav");
    let b = dir.path().join("b.wav");
    // 0.2 s + 0.15 s at 44.1 kHz → 8820 + 6615 frames.
    write_wav_i16(&a, 44_100, 2, &sine_i16(44_100, 0.2, 440.0, 0.4, 2));
    write_wav_i16(&b, 44_100, 2, &sine_i16(44_100, 0.15, 660.0, 0.3, 2));
    let total_frames = 8820 + 6615;
    let cfg = base_config();
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
    engine.load(&a, 0);
    engine.set_next(Some(NextTrack::new(&b)));

    let mut evs = Vec::new();
    // Auto sample rate: the device supports 44.1 kHz so the stream is rebuilt at
    // the source rate (no resampling) and the worker buffers both tracks.
    assert!(
        wait_buffered(&engine, &sink, &events, &mut evs, total_frames as u64, 3000),
        "buffered={} rate={:?} evs={:?}",
        engine.buffered_frames(),
        sink.stream_rate(),
        evs
    );
    assert_eq!(sink.stream_rate(), Some(44_100), "auto rate must prefer the source rate");

    // Render the whole stream in 1000-frame callbacks.
    let mut out: Vec<f32> = Vec::new();
    while out.len() < total_frames * 2 {
        let want = ((total_frames * 2 - out.len()) / 2).min(1000);
        out.extend_from_slice(&sink.fill(want, None));
        events.drain(&mut evs);
    }
    // The engine translates callback events asynchronously; wait for the full
    // Started/Ended sequence and the final Stopped state.
    assert!(
        wait_for(1000, || {
            events.drain(&mut evs);
            event_paths(&evs).len() >= 4 && engine.state().state == PlaybackState::Stopped
        }),
        "events not delivered: {evs:?} state={:?}",
        engine.state().state
    );
    events.drain(&mut evs);

    let (_, da) = decode_all(&a);
    let (_, db) = decode_all(&b);
    let mut expected = da.clone();
    expected.extend_from_slice(&db);
    assert_eq!(out.len(), expected.len());
    assert_eq!(
        out, expected,
        "gapless boundary must be sample-exact with zero inserted silence"
    );

    let seq = event_paths(&evs);
    assert_eq!(seq, vec!["S:a.wav", "E:a.wav", "S:b.wav", "E:b.wav"], "events: {evs:?}");
    // Durations come from the decoder and are reported per track.
    let starts: Vec<(String, u64)> = evs
        .iter()
        .filter_map(|e| match e {
            AudioEvent::Started { path, duration_ms, .. } => {
                Some((path.file_name().unwrap().to_string_lossy().to_string(), *duration_ms))
            }
            _ => None,
        })
        .collect();
    assert_eq!(starts, vec![("a.wav".to_string(), 200), ("b.wav".to_string(), 150)]);
    // After the last track ended the engine is stopped, position/duration refer
    // to the last track (150 ms).
    let st = engine.state();
    assert_eq!(st.state, PlaybackState::Stopped);
    assert_eq!(st.position_ms, 150);
    assert_eq!(st.duration_ms, 150);
    engine.shutdown();
}

#[test]
fn ended_waits_for_device_latency() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("lat.wav");
    // 4800 frames at 48 kHz = 100 ms.
    write_wav_i16(&wav, 48_000, 2, &sine_i16(48_000, 0.1, 440.0, 0.4, 2));
    let cfg = base_config();
    let mut vcfg = vcfg_48k();
    vcfg.latency_frames = 480; // 10 ms device latency in output frames
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg);
    engine.load(&wav, 0);
    let mut evs = Vec::new();
    assert!(
        wait_buffered(&engine, &sink, &events, &mut evs, 4800, 3000),
        "buffered={} evs={:?}", engine.buffered_frames(), evs
    );

    // 10 fills of 480 frames consume the whole ring (4800 frames).
    for _ in 0..10 {
        let out = sink.fill(480, None);
        assert!(out.iter().any(|&s| s != 0.0));
    }
    // Audible frames = 4800 - 480 = 4320 → 90 ms.
    assert_eq!(engine.position_ms(), 90, "position must be latency compensated");
    assert!(
        wait_for(500, || {
            events.drain(&mut evs);
            evs.iter().any(|e| matches!(e, AudioEvent::Started { .. }))
        }),
        "Started event missing: {evs:?}"
    );
    // Give the engine time to drain callback events: the ring is empty but the
    // last frames are still inside the device latency window.
    std::thread::sleep(Duration::from_millis(40));
    events.drain(&mut evs);
    assert!(
        !evs.iter().any(|e| matches!(e, AudioEvent::Ended { .. })),
        "Ended must not fire when the ring merely runs dry (device latency not yet elapsed): {evs:?}"
    );
    assert_eq!(engine.state().state, PlaybackState::Playing);
    assert_eq!(engine.position_ms(), 90);

    // One more device buffer (480 frames) lets the last frames play out.
    let _ = sink.fill(480, None);
    assert!(
        wait_for(500, || {
            events.drain(&mut evs);
            evs.iter().any(|e| matches!(e, AudioEvent::Ended { duration_ms: 100, .. }))
        }),
        "Ended must fire exactly after the latency window: {evs:?}"
    );
    assert_eq!(engine.state().state, PlaybackState::Stopped);
    assert_eq!(engine.position_ms(), 100);
    engine.shutdown();
}

// ---------------------------------------------------------------------------
// Seek / pause / decoder reuse
// ---------------------------------------------------------------------------

#[test]
fn rapid_seeks_land_on_last_target_reuse_decoder_and_do_not_block() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("seek.wav");
    // 2.0 s at 48 kHz (96000 frames), fits in the 3 s decode-ahead ring.
    write_wav_i16(&wav, 48_000, 2, &sine_i16(48_000, 2.0, 440.0, 0.4, 2));
    let cfg = base_config();
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
    engine.load(&wav, 0);
    let mut evs = Vec::new();
    assert!(
        wait_buffered(&engine, &sink, &events, &mut evs, 96_000, 3000),
        "buffered={} evs={:?}", engine.buffered_frames(), evs
    );
    assert_eq!(engine.decoder_open_count(), 1, "one open per load");

    // Play 100 ms.
    for _ in 0..10 {
        let _ = sink.fill(480, None);
    }
    events.drain(&mut evs);
    assert_eq!(engine.position_ms(), 100);

    // Fire 15 seeks as fast as possible; the last one (1500 ms) must win.
    for k in 1..=15u64 {
        engine.seek_ms(k * 100);
    }
    let last_sent = Instant::now();
    let mut seek_events: Vec<u64> = Vec::new();
    let mut pos_after = 0u64;
    let ok = pump_until(&sink, &events, &mut evs, 2000, |evs| {
        seek_events = evs
            .iter()
            .filter_map(|e| match e {
                AudioEvent::Seeked { actual_ms, .. } => Some(*actual_ms),
                _ => None,
            })
            .collect();
        pos_after = engine.position_ms();
        seek_events.last().copied() == Some(1500)
    });
    let latency = last_sent.elapsed();
    assert!(ok, "final seek target not confirmed: {seek_events:?} evs={evs:?}");
    assert!(
        latency < Duration::from_millis(80),
        "seek confirmation took {latency:?}"
    );
    assert_eq!(
        seek_events.last().copied(),
        Some(1500),
        "last confirmed seek must be the final target"
    );
    // Intermediate stale seeks must not produce later confirmations after the last.
    assert!(seek_events.iter().all(|&ms| ms <= 1500));
    assert!(pos_after >= 1500 && pos_after < 1600, "position after seek: {pos_after}");
    // Seeks reused the already-open decoder: still a single open.
    assert_eq!(
        engine.decoder_open_count(),
        1,
        "seek must reuse the open decoder, not reopen the file"
    );
    assert_eq!(engine.state().state, PlaybackState::Playing);
    engine.shutdown();
}

#[test]
fn paused_seek_stays_paused_and_resumes_at_target_sample() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("pseek.wav");
    write_wav_i16(&wav, 48_000, 2, &sine_i16(48_000, 2.0, 440.0, 0.4, 2));
    let (_, decoded) = decode_all(&wav);
    let cfg = base_config();
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
    engine.load(&wav, 0);
    let mut evs = Vec::new();
    assert!(
        wait_buffered(&engine, &sink, &events, &mut evs, 96_000, 3000),
        "buffered={} evs={:?}", engine.buffered_frames(), evs
    );
    for _ in 0..10 {
        let _ = sink.fill(480, None);
    }
    events.drain(&mut evs);
    assert_eq!(engine.position_ms(), 100);

    // Pause: position freezes after the ~5 ms fade.
    engine.pause();
    assert!(wait_for(500, || engine.state().state == PlaybackState::Paused));
    let _ = sink.fill(480, None);
    let frozen = engine.position_ms();
    assert!(frozen <= 106, "pause fade advanced too far: {frozen} ms");
    let _ = sink.fill(480, None);
    let _ = sink.fill(480, None);
    assert_eq!(engine.position_ms(), frozen, "paused position must stay frozen");

    // Seek while paused to exactly 500 ms (24000 frames).
    engine.seek_ms(500);
    // Callbacks keep ticking while paused: they acknowledge the flush and
    // output silence; the worker decodes the new position into the ring.
    let mut saw_seeked = false;
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(1000) {
        let out = sink.fill(480, None);
        assert!(out.iter().all(|&s| s == 0.0), "paused output must be silent");
        events.drain(&mut evs);
        if evs.iter().any(|e| matches!(e, AudioEvent::Seeked { actual_ms: 500, .. })) {
            saw_seeked = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(saw_seeked, "seeked event missing: {evs:?}");
    assert_eq!(engine.state().state, PlaybackState::Paused);
    assert_eq!(engine.position_ms(), 500);
    // Let the worker prebuffer the remainder; still paused and silent.
    for _ in 0..5 {
        let out = sink.fill(480, None);
        assert!(out.iter().all(|&s| s == 0.0));
    }
    assert_eq!(engine.position_ms(), 500);
    assert!(wait_for(1000, || engine.buffered_frames() >= 72_000));
    assert_eq!(engine.decoder_open_count(), 1, "seek reused the decoder");

    // Resume: audio continues from 500 ms (frame 24000).
    engine.play();
    assert!(wait_for(500, || engine.state().state == PlaybackState::Playing));
    let mut resumed: Vec<f32> = Vec::new();
    for _ in 0..20 {
        resumed.extend_from_slice(&sink.fill(480, None));
    }
    events.drain(&mut evs);
    assert_eq!(engine.state().state, PlaybackState::Playing);
    let pos = engine.position_ms();
    assert!(pos >= 690 && pos <= 715, "position after resume: {pos} ms");
    // After the ~5 ms pause fade-in, samples must match the reference at
    // frame 24000 + consumed_index.
    let idx = 2000usize;
    let expected_l = decoded[2 * (24_000 + idx)];
    let expected_r = decoded[2 * (24_000 + idx) + 1];
    assert!(
        (resumed[2 * idx] - expected_l).abs() < 2e-4
            && (resumed[2 * idx + 1] - expected_r).abs() < 2e-4,
        "resumed sample mismatch: got ({}, {}) expected ({}, {})",
        resumed[2 * idx], resumed[2 * idx + 1], expected_l, expected_r
    );
    engine.shutdown();
}

// ---------------------------------------------------------------------------
// Sample rate policy / resampling through the engine
// ---------------------------------------------------------------------------

/// Render exactly `frames` frames and wait for the engine to deliver `Ended`.
fn render_exact_until_ended(sink: &VirtualSink, events: &AudioEventReceiver, evs: &mut Vec<AudioEvent>, frames: usize) {
    let mut done = 0usize;
    while done < frames {
        let n = (frames - done).min(1000);
        let _ = sink.fill(n, None);
        done += n;
    }
    assert!(
        wait_for(1000, || {
            events.drain(evs);
            evs.iter().any(|e| matches!(e, AudioEvent::Ended { .. }))
        }),
        "Ended event missing after {frames} frames: {evs:?}"
    );
}

#[test]
fn sample_rate_auto_prefers_source_and_fixed_rate_resamples() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("rate.wav");
    // 0.25 s at 44.1 kHz = 11025 frames.
    write_wav_i16(&wav, 44_100, 2, &sine_i16(44_100, 0.25, 440.0, 0.4, 2));

    // 1) auto + device supports 44.1 kHz → stream at 44.1 kHz (passthrough).
    {
        let cfg = base_config();
        let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
        engine.load(&wav, 0);
        let mut evs = Vec::new();
        assert!(
            wait_buffered(&engine, &sink, &events, &mut evs, 11_025, 3000),
            "buffered={} evs={:?}", engine.buffered_frames(), evs
        );
        assert_eq!(sink.stream_rate(), Some(44_100));
        assert_eq!(sink.last_plan().unwrap().sample_rate, 44_100);
        // Exact frame count: no resampling, the stream must end after 11025 frames.
        render_exact_until_ended(&sink, &events, &mut evs, 11_025);
        assert_eq!(engine.position_ms(), 250);
        assert!(evs.iter().any(|e| matches!(e, AudioEvent::Ended { duration_ms: 250, .. })));
        assert!(evs.iter().any(|e| matches!(e, AudioEvent::Ended { duration_ms: 250, .. })));
        engine.shutdown();
    }

    // 2) auto + device cannot do 44.1 kHz → device default 48 kHz + resample.
    {
        let cfg = base_config();
        let mut vcfg = vcfg_48k();
        vcfg.supported_rate_range = Some((48_000, 96_000));
        let (engine, sink, events) = spawn_virtual(&cfg, vcfg);
        engine.load(&wav, 0);
        let mut evs = Vec::new();
        let expected_frames = (11_025.0f64 * 48_000.0 / 44_100.0).round() as usize; // 12000
        assert_eq!(expected_frames, 12_000);
        assert!(
            wait_buffered(&engine, &sink, &events, &mut evs, expected_frames as u64, 3000),
            "buffered={} rate={:?} evs={:?}", engine.buffered_frames(), sink.stream_rate(), evs
        );
        assert_eq!(sink.stream_rate(), Some(48_000));
        // Resampled length must be exact within one frame (ms-level duration).
        render_exact_until_ended(&sink, &events, &mut evs, expected_frames);
        assert_eq!(engine.position_ms(), 250);
        assert!(evs.iter().any(|e| matches!(e, AudioEvent::Ended { duration_ms: 250, .. })));
        engine.shutdown();
    }

    // 3) fixed 96000 Hz → forced resampling to 96 kHz.
    {
        let mut cfg = base_config();
        cfg.audio.sample_rate = SampleRate::Hz(96_000);
        let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
        assert_eq!(sink.stream_rate(), Some(96_000), "fixed rate applied at spawn");
        engine.load(&wav, 0);
        let mut evs = Vec::new();
        let expected_frames = (11_025.0f64 * 96_000.0 / 44_100.0).round() as usize; // 24000
        assert_eq!(expected_frames, 24_000);
        assert!(
            wait_buffered(&engine, &sink, &events, &mut evs, expected_frames as u64, 3000),
            "buffered={} evs={:?}", engine.buffered_frames(), evs
        );
        render_exact_until_ended(&sink, &events, &mut evs, expected_frames);
        assert_eq!(engine.position_ms(), 250);
        assert_eq!(sink.last_plan().unwrap().sample_rate, 96_000);
        engine.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Volume / mute / ReplayGain
// ---------------------------------------------------------------------------

#[test]
fn volume_curve_smoothing_and_mute_through_engine() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("vol.wav");
    // 2 s of constant 16384 (0.5 in f32) at 48 kHz.
    write_wav_i16(&wav, 48_000, 2, &constant_i16(96_000, 2, 16384));
    let mut cfg = base_config();
    cfg.playback.volume = 50;
    cfg.playback.volume_curve = VolumeCurve::Perceptual; // (0.5)^3 = 0.125
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
    engine.load(&wav, 0);
    let mut evs = Vec::new();
    assert!(wait_buffered(&engine, &sink, &events, &mut evs, 96_000, 3000));

    // Initial gain is the configured target: 0.5 * 0.125 = 0.0625.
    let out = sink.fill(200, None);
    assert!(
        out.chunks(2).all(|f| (f[0] - 0.0625).abs() < 1e-6 && f[0] == f[1]),
        "first samples must use the perceptual volume curve exactly"
    );

    // Raise to 100: 25 ms time constant → 200 ms (8 tau) settles to 0.5.
    engine.set_volume(100);
    assert!(wait_for(500, || engine.volume() == 100), "engine did not apply SetVolume");
    for _ in 0..20 {
        let out = sink.fill(480, None);
        let _ = out;
    }
    let before = sink.fill(480, None);
    let last = before[before.len() - 2];
    assert!((last - 0.5).abs() < 0.002, "volume ramp did not settle: {last}");

    // Mute smooths to zero, unmute smooths back (hard-clamped, no jumps).
    engine.set_muted(true);
    assert!(wait_for(500, || engine.muted()), "engine did not apply SetMuted");
    for _ in 0..20 {
        let _ = sink.fill(480, None);
    }
    let muted = sink.fill(480, None);
    assert!(muted.iter().all(|s| s.abs() < 5e-3), "mute did not reach silence");
    assert!(engine.muted());
    engine.set_muted(false);
    assert!(wait_for(500, || !engine.muted()), "engine did not apply unmute");
    for _ in 0..20 {
        let _ = sink.fill(480, None);
    }
    let after = sink.fill(480, None);
    assert!((after[0] - 0.5).abs() < 0.002, "unmute did not restore volume: {}", after[0]);
    assert_eq!(engine.state().state, PlaybackState::Playing);
    engine.shutdown();
}

#[test]
fn replaygain_linear_tags_preamp_and_clipping_through_engine() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("rg.wav");
    write_wav_i16(&wav, 48_000, 2, &constant_i16(48_000, 2, 16384)); // 1 s of 0.5

    // 1) Explicit linear gain 0.5 → 0.25 exactly.
    {
        let cfg = base_config();
        let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
        engine.load_with(&wav, 0, true, TrackGainSpec::Linear(0.5));
        let mut evs = Vec::new();
        assert!(wait_buffered(&engine, &sink, &events, &mut evs, 48_000, 3000));
        let out = sink.fill(100, None);
        assert!(out.chunks(2).all(|f| (f[0] - 0.25).abs() < 1e-6), "linear gain: {}", out[0]);
        engine.shutdown();
    }

    // 2) Tag-based track gain with preamp and clipping prevention.
    {
        let mut cfg = base_config();
        cfg.playback.replaygain = ReplayGain::Track;
        cfg.playback.replaygain_preamp_db = 3.0;
        cfg.playback.replaygain_prevent_clipping = true;
        let tags = ReplayGainTags {
            track_gain_db: Some(-6.0),
            track_peak: Some(0.80), // 1/0.8 = 1.25; gain 10^(-3/20)=0.708 → not capped
            ..Default::default()
        };
        let expected_gain = resolve_replaygain(ReplayGain::Track, 3.0, true, &tags);
        let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
        engine.load_with(&wav, 0, true, TrackGainSpec::Tags(tags));
        let mut evs = Vec::new();
        assert!(wait_buffered(&engine, &sink, &events, &mut evs, 48_000, 3000));
        let out = sink.fill(100, None);
        let expected = 0.5 * expected_gain;
        assert!(
            out.chunks(2).all(|f| (f[0] - expected).abs() < 1e-4),
            "replaygain gain mismatch: got {} expected {expected} (gain {expected_gain})", out[0]
        );
        engine.shutdown();
    }

    // 3) Album mode + prevent_clipping caps gain at 1/peak.
    {
        let mut cfg = base_config();
        cfg.playback.replaygain = ReplayGain::Album;
        cfg.playback.replaygain_preamp_db = 0.0;
        cfg.playback.replaygain_prevent_clipping = true;
        let tags = ReplayGainTags {
            album_gain_db: Some(6.0), // 1.995
            album_peak: Some(1.5),    // cap 1/1.5 = 0.6667
            track_gain_db: Some(-12.0),
            ..Default::default()
        };
        let expected_gain = resolve_replaygain(ReplayGain::Album, 0.0, true, &tags);
        assert!((expected_gain - 1.0 / 1.5).abs() < 1e-5);
        let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
        engine.load_with(&wav, 0, true, TrackGainSpec::Tags(tags));
        let mut evs = Vec::new();
        assert!(wait_buffered(&engine, &sink, &events, &mut evs, 48_000, 3000));
        let out = sink.fill(100, None);
        let expected = 0.5 * expected_gain;
        assert!((out[0] - expected).abs() < 1e-4, "got {} expected {expected}", out[0]);
        engine.shutdown();
    }

    // 4) ReplayGain off ignores tags entirely.
    {
        let cfg = base_config(); // replaygain = Off
        let tags = ReplayGainTags { track_gain_db: Some(-12.0), ..Default::default() };
        let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
        engine.load_with(&wav, 0, true, TrackGainSpec::Tags(tags));
        let mut evs = Vec::new();
        assert!(wait_buffered(&engine, &sink, &events, &mut evs, 48_000, 3000));
        let out = sink.fill(100, None);
        assert!((out[0] - 0.5).abs() < 1e-6, "off must be unity: {}", out[0]);
        engine.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Equalizer
// ---------------------------------------------------------------------------

#[test]
fn equalizer_runtime_updates_through_engine_without_stream_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("eq_sine.wav");
    // 4 s of 1 kHz sine at 48 kHz, amplitude 0.25 (i16 8192).
    write_wav_i16(&wav, 48_000, 2, &sine_i16(48_000, 4.0, 1_000.0, 0.25, 2));
    let (_, decoded) = decode_all(&wav);

    // RMS gain in dB of one 0.1 s (4800-frame) left-channel window. An integer
    // number of 1 kHz cycles makes the RMS ratio independent of phase.
    fn measure_gain_db(sink: &VirtualSink, frames: usize) -> f32 {
        let out = sink.fill(frames, None);
        let mut sq = 0.0f64;
        for f in out.chunks(2) {
            sq += f64::from(f[0]) * f64::from(f[0]);
        }
        let rms = (sq / frames as f64).sqrt();
        let input_rms = 0.25 / 2.0f64.sqrt();
        (20.0 * (rms / input_rms).log10()) as f32
    }

    let mut cfg_on = base_config();
    cfg_on.audio.equalizer_enabled = true;
    cfg_on.audio.equalizer_preset = EqualizerPreset::Custom;
    cfg_on.audio.equalizer_bands_db[5] = 6.0; // 1 kHz band

    let (engine, sink, events) = spawn_virtual(&cfg_on, vcfg_48k());
    let starts = sink.starts();
    engine.load(&wav, 0);
    let mut evs = Vec::new();
    assert!(wait_buffered(&engine, &sink, &events, &mut evs, 100_000, 5000));

    // 1) Initial EngineSettings.equalizer is published to Shared before the
    // stream starts: +6 dB at 1 kHz from the first buffers.
    let _ = sink.fill(4_800, None); // filter settling (0.1 s)
    let initial_gain = measure_gain_db(&sink, 4_800);
    assert!(
        (initial_gain - 6.0).abs() < 0.5,
        "initial configured EQ (+6 dB @ 1 kHz) measured {initial_gain} dB"
    );
    assert_eq!(sink.starts(), starts, "initial EQ must not rebuild the stream");

    // 2) apply_config() with EQ disabled takes effect at runtime without a
    // stream rebuild and restores the bypass path (~0 dB).
    engine.apply_config(&base_config());
    std::thread::sleep(Duration::from_millis(40));
    let _ = sink.fill(4_800, None);
    let bypass_gain = measure_gain_db(&sink, 4_800);
    assert!(
        bypass_gain.abs() < 0.05,
        "apply_config(EQ disabled) measured {bypass_gain} dB"
    );
    assert_eq!(
        sink.starts(),
        starts,
        "apply_config(EQ change) must not rebuild the stream"
    );

    // 3) AudioEngine::set_equalizer() alone: -6 dB at 1 kHz via a published
    // version bump on Shared.
    let mut cut_bands = [0.0f32; 10];
    cut_bands[5] = -6.0;
    let cut = EqualizerSettings {
        enabled: true,
        preset: EqualizerPreset::Custom,
        preamp_db: 0.0,
        bands_db: cut_bands,
    };
    engine.set_equalizer(&cut);
    std::thread::sleep(Duration::from_millis(40));
    let _ = sink.fill(4_800, None);
    let cut_gain = measure_gain_db(&sink, 4_800);
    assert!(
        (cut_gain + 6.0).abs() < 0.5,
        "set_equalizer(-6 dB @ 1 kHz) measured {cut_gain} dB"
    );
    assert_eq!(sink.starts(), starts);

    // 4) update_settings() with preamp -6 dB and band +12 dB → net ~+6 dB at
    // 1 kHz, again only via Shared atomics.
    let mut settings = EngineSettings::from_config(&cfg_on);
    settings.equalizer.preamp_db = -6.0;
    settings.equalizer.bands_db[5] = 12.0;
    engine.update_settings(settings);
    std::thread::sleep(Duration::from_millis(40));
    let _ = sink.fill(4_800, None);
    let combined_gain = measure_gain_db(&sink, 4_800);
    assert!(
        (combined_gain - 6.0).abs() < 0.6,
        "update_settings(preamp -6 dB + band +12 dB) measured {combined_gain} dB"
    );
    assert_eq!(
        sink.starts(),
        starts,
        "equalizer-only updates never rebuild the stream"
    );
    assert_eq!(engine.state().state, PlaybackState::Playing);
    engine.shutdown();

    // 5) Default config (EQ off): the full engine path is bit-exact with the
    // decoded PCM on the first 4800 frames.
    {
        let cfg = base_config();
        let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
        engine.load(&wav, 0);
        let mut evs = Vec::new();
        assert!(wait_buffered(&engine, &sink, &events, &mut evs, 100_000, 5000));
        let out = sink.fill(4_800, None);
        assert_eq!(
            out[..],
            decoded[..4_800 * 2],
            "EQ-off engine output must equal decoded PCM bit-for-bit"
        );
        engine.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Multi-channel / mono decode
// ---------------------------------------------------------------------------

#[test]
fn mono_is_duplicated_and_5_1_is_downmixed_by_decoder() {
    let dir = tempfile::tempdir().unwrap();
    // Mono WAV → both channels identical.
    let mono = dir.path().join("mono.wav");
    write_wav_i16(&mono, 48_000, 1, &sine_i16(48_000, 0.05, 440.0, 0.5, 1));
    let (rate, dec) = decode_all(&mono);
    assert_eq!(rate, 48_000);
    assert_eq!(dec.len(), 2400 * 2);
    assert!(dec.chunks(2).all(|f| f[0] == f[1]), "mono must be duplicated to L/R");
    let peak = dec.iter().fold(0.0f32, |a, b| a.max(b.abs()));
    assert!((peak - 0.5).abs() < 0.01, "mono amplitude: {peak}");

    // 6-channel WAVE_FORMAT_EXTENSIBLE (FL FR FC LFE BL BR):
    // per-channel constants so the standard matrix is easy to verify.
    let six = dir.path().join("six.wav");
    let frames = 240usize;
    let vals = [16384i16, 8192, 4096, 32767, 2048, 8192];
    let mut interleaved = Vec::with_capacity(frames * 6);
    for _ in 0..frames {
        interleaved.extend_from_slice(&vals);
    }
    write_wav_extensible_i16(&six, 48_000, 6, 0x3F, &interleaved);
    let mut d = AudioDecoder::open(&six).expect("6ch extensible wav should open");
    assert_eq!(d.channels, 6);
    let mut out = Vec::new();
    while let Some(chunk) = d.next_chunk().expect("decode 6ch") {
        out.extend_from_slice(chunk);
    }
    assert_eq!(out.len(), frames * 2);
    let fl = 0.5f32;
    let fr = 0.25f32;
    let fc = 0.125f32;
    let bl = 0.0625f32;
    let br = 0.25f32;
    let expect_l = fl + fc * std::f32::consts::FRAC_1_SQRT_2 + bl * std::f32::consts::FRAC_1_SQRT_2;
    let expect_r = fr + fc * std::f32::consts::FRAC_1_SQRT_2 + br * std::f32::consts::FRAC_1_SQRT_2;
    for i in 0..frames {
        let l = out[2 * i];
        let r = out[2 * i + 1];
        assert!((l - expect_l).abs() < 2e-3 && (r - expect_r).abs() < 2e-3, "frame {i}: ({l}, {r}) vs ({expect_l}, {expect_r})");
    }
    // LFE (≈1.0) is not folded in: L stays well below FL+FC+BL+LFE.
    assert!(expect_l < 0.7);
}

// ---------------------------------------------------------------------------
// Errors, next-track failure, recovery
// ---------------------------------------------------------------------------

#[test]
fn bad_file_reports_error_and_engine_recovers_on_next_load() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.wav");
    write_wav_i16(&good, 48_000, 2, &sine_i16(48_000, 1.0, 440.0, 0.4, 2));
    let cfg = base_config();
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
    let mut evs = Vec::new();

    let bad = dir.path().join("missing.wav");
    engine.load(&bad, 0);
    assert!(
        pump_until(&sink, &events, &mut evs, 2000, |evs| {
            evs.iter().any(|e| match e {
                AudioEvent::Error { kind: AudioErrorKind::Open, path: Some(p), track_id: Some(_), .. } => {
                    p.ends_with("missing.wav")
                }
                _ => false,
            })
        }),
        "missing open error event: {evs:?}"
    );
    assert_eq!(engine.state().state, PlaybackState::Stopped);
    assert!(engine.is_alive());
    assert!(!evs.iter().any(|e| matches!(e, AudioEvent::Started { .. })));

    // A subsequent valid load works.
    engine.load(&good, 0);
    evs.clear();
    assert!(
        pump_until(&sink, &events, &mut evs, 2000, |evs| {
            evs.iter().any(|e| matches!(e, AudioEvent::Started { .. }))
        }),
        "recovery load did not start: {evs:?}"
    );
    assert_eq!(engine.state().state, PlaybackState::Playing);
    engine.shutdown();
}

#[test]
fn failing_next_track_is_reported_removed_and_current_finishes_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.wav");
    write_wav_i16(&a, 48_000, 2, &sine_i16(48_000, 0.2, 440.0, 0.4, 2));
    let bad = dir.path().join("broken_next.flac");
    fs::write(&bad, b"definitely not audio").unwrap();
    let cfg = base_config();
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
    let mut evs = Vec::new();
    engine.load(&a, 0);
    engine.set_next(Some(NextTrack::new(&bad)));

    // The worker decodes A, then fails to open the next track.
    assert!(
        pump_until(&sink, &events, &mut evs, 3000, |evs| {
            let err = evs.iter().any(|e| match e {
                AudioEvent::Error { path: Some(p), kind: AudioErrorKind::Open, .. } => p.ends_with("broken_next.flac"),
                _ => false,
            });
            let ended = evs.iter().any(|e| matches!(e, AudioEvent::Ended { path, .. } if path.ends_with("a.wav")));
            err && ended
        }),
        "expected error + ended(A): {evs:?}"
    );
    assert_eq!(engine.state().state, PlaybackState::Stopped, "no infinite loop after next failure");
    assert_eq!(event_paths(&evs), vec!["S:a.wav", "E:a.wav"], "failed next must never start: {evs:?}");
    // The engine is still usable after the failure.
    engine.load(&a, 0);
    evs.clear();
    assert!(pump_until(&sink, &events, &mut evs, 2000, |evs| {
        evs.iter().any(|e| matches!(e, AudioEvent::Started { .. }))
    }));
    engine.shutdown();
}

// ---------------------------------------------------------------------------
// Device selection, fallback, rebuild / recovery
// ---------------------------------------------------------------------------

#[test]
fn missing_device_falls_back_to_default_and_set_device_rebuilds_continuing_position() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("dev.wav");
    write_wav_i16(&wav, 48_000, 2, &sine_i16(48_000, 2.0, 440.0, 0.4, 2));
    let mut cfg = base_config();
    cfg.audio.device = "Nonexistent DAC".to_string();
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
    let mut evs = Vec::new();
    assert!(wait_for(2000, || {
        events.drain(&mut evs);
        sink.starts() >= 1
    }));
    assert!(
        evs.iter().any(|e| matches!(e, AudioEvent::Warning(w) if w.contains("Nonexistent DAC") && w.contains("falling back"))),
        "fallback warning missing: {evs:?}"
    );
    let plan = sink.last_plan().unwrap();
    assert!(plan.fallback_device);
    assert_eq!(plan.device_name, "Virtual Output");
    engine.load(&wav, 0);
    assert!(wait_buffered(&engine, &sink, &events, &mut evs, 96_000, 3000));
    let starts_before = sink.starts();
    for _ in 0..10 {
        let _ = sink.fill(480, None); // 100 ms
    }
    events.drain(&mut evs);
    let pos_before = engine.position_ms();
    assert_eq!(pos_before, 100);

    // Select the virtual device explicitly → rebuild stream, keep rate & position.
    engine.set_device("Virtual Output");
    let start = Instant::now();
    let mut continued = false;
    while start.elapsed() < Duration::from_millis(2000) {
        let _ = sink.fill(480, None);
        events.drain(&mut evs);
        if starts_before < sink.starts() && engine.position_ms() > pos_before + 20 {
            continued = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(continued, "playback did not continue after rebuild: starts {:?} pos {} evs {:?}", sink.starts(), engine.position_ms(), evs);
    assert!(evs.iter().any(|e| matches!(e, AudioEvent::DeviceChanged { device, .. } if device == "Virtual Output")), "device changed event: {evs:?}");
    assert!(!evs.iter().any(|e| matches!(e, AudioEvent::Seeked { .. })), "rebuild rewind must not emit a public Seeked");
    assert_eq!(engine.state().state, PlaybackState::Playing);
    assert_eq!(sink.last_plan().unwrap().sample_rate, 48_000);
    engine.shutdown();
}

#[test]
fn output_failure_is_reported_and_engine_recovers_from_audible_position() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("fail.wav");
    write_wav_i16(&wav, 48_000, 2, &sine_i16(48_000, 2.0, 440.0, 0.4, 2));
    let cfg = base_config();
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
    engine.load(&wav, 0);
    let mut evs = Vec::new();
    assert!(wait_buffered(&engine, &sink, &events, &mut evs, 96_000, 3000));
    for _ in 0..10 {
        let _ = sink.fill(480, None); // 100 ms
    }
    events.drain(&mut evs);
    assert_eq!(engine.position_ms(), 100);

    // Simulate a device failure, then trigger a stream rebuild via settings.
    sink.set_fail_start(true);
    let mut settings = EngineSettings::from_config(&cfg);
    settings.output_buffer_ms = 200;
    engine.update_settings(settings);
    assert!(
        pump_until(&sink, &events, &mut evs, 2000, |evs| {
            evs.iter().any(|e| matches!(e, AudioEvent::Error { kind: AudioErrorKind::Output, .. }))
        }),
        "output failure not reported: {evs:?}"
    );
    assert!(!engine.has_output());
    assert!(engine.is_alive());
    let pos_failed = engine.position_ms();

    // Device comes back: the engine retries within ~1 s and resumes from the
    // last audible position.
    sink.set_fail_start(false);
    let start = Instant::now();
    let mut resumed = false;
    while start.elapsed() < Duration::from_millis(3500) {
        let _ = sink.fill(480, None);
        events.drain(&mut evs);
        if engine.has_output() && engine.position_ms() >= pos_failed.saturating_sub(5) + 20 {
            resumed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        resumed,
        "engine did not recover: has_output={} pos={} evs={:?}",
        engine.has_output(), engine.position_ms(), evs
    );
    assert_eq!(engine.state().state, PlaybackState::Playing);
    assert!(evs.iter().any(|e| matches!(e, AudioEvent::DeviceChanged { .. })));
    engine.shutdown();
}

// ---------------------------------------------------------------------------
// Decoder formats: fixtures via ffmpeg / afconvert (ALAC)
// ---------------------------------------------------------------------------

fn make_ffmpeg_fixture(dir: &Path, src: &Path, name: &str, args: &[&str]) -> Option<PathBuf> {
    let out = dir.join(name);
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(src)
        .args(args)
        .arg(&out)
        .status()
        .ok()?;
    if status.success() && out.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        Some(out)
    } else {
        eprintln!("skip fixture {name}: ffmpeg failed");
        None
    }
}

fn make_alac_fixture(dir: &Path, src: &Path) -> Option<PathBuf> {
    let out = dir.join("alac_afconvert.m4a");
    if let Ok(status) = Command::new("afconvert")
        .args(["-f", "m4af", "-d", "alac", "-c", "2"])
        .arg(src)
        .arg(&out)
        .status()
    {
        if status.success() && out.metadata().map(|m| m.len() > 0).unwrap_or(false) {
            return Some(out);
        }
    }
    eprintln!("afconvert ALAC generation failed or unavailable; trying ffmpeg alac");
    let out2 = dir.join("alac_ffmpeg.m4a");
    if let Ok(status) = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(src)
        .args(["-c:a", "alac"])
        .arg(&out2)
        .status()
    {
        if status.success() && out2.metadata().map(|m| m.len() > 0).unwrap_or(false) {
            return Some(out2);
        }
    }
    eprintln!("SKIP ALAC test: neither afconvert nor ffmpeg could create an ALAC fixture");
    None
}

#[test]
fn alac_native_decode_seek_and_playback() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base48.wav");
    // 0.3 s at 48 kHz = 14400 frames.
    write_wav_i16(&base, 48_000, 2, &sine_i16(48_000, 0.3, 440.0, 0.5, 2));
    let Some(alac) = make_alac_fixture(dir.path(), &base) else {
        return; // skipped with an explicit message
    };
    let (_, reference) = decode_all(&base);

    // 1) Decoder: native AudioToolbox path is selected for ALAC.
    let mut dec = AudioDecoder::open(&alac).expect("ALAC fixture must open");
    assert!(dec.is_alac(), "fixture should be detected as ALAC");
    assert_eq!(
        dec.backend(),
        DecoderBackend::NativeAudioToolbox,
        "ALAC must use the macOS native AudioToolbox decoder"
    );
    assert_eq!(dec.rate, 48_000);
    assert_eq!(dec.channels, 2);
    let mut decoded = Vec::new();
    while let Some(chunk) = dec.next_chunk().expect("ALAC decode") {
        decoded.extend_from_slice(chunk);
    }
    assert_eq!(decoded.len(), 14400 * 2, "ALAC frame count must match the lossless source");
    // ALAC is lossless: the decoded waveform matches the source WAV closely.
    let max_diff = decoded
        .iter()
        .zip(reference.iter())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(max_diff < 2e-3, "ALAC decode differs from source: max_diff={max_diff}");

    // 2) Seek is sample-accurate (frame 7200 = 150 ms).
    let actual = dec.seek(0.15).expect("ALAC seek");
    assert!((actual - 0.15).abs() < 1e-6, "actual={actual}");
    let chunk = dec.next_chunk().expect("decode after seek").expect("not EOF");
    let got = chunk[0];
    let exp = reference[2 * 7200];
    assert!((got - exp).abs() < 2e-3, "seek sample mismatch: got {got} expected {exp}");
    drop(dec);

    // 2b) Symphonia's pure-Rust ALAC decoder also works (fallback path).
    let mut sym = open_symphonia_only(&alac).expect("Symphonia ALAC probe");
    assert_eq!(sym.backend(), DecoderBackend::Symphonia);
    let mut first_frames = 0usize;
    while let Some(chunk) = sym.next_chunk().expect("symphonia ALAC decode") {
        first_frames += chunk.len() / 2;
    }
    assert!(first_frames > 0);

    // 3) Engine playback through the virtual output.
    let cfg = base_config();
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
    engine.load(&alac, 0);
    let mut evs = Vec::new();
    assert!(
        wait_buffered(&engine, &sink, &events, &mut evs, 14_400, 3000),
        "buffered={} rate={:?} evs={:?}", engine.buffered_frames(), sink.stream_rate(), evs
    );
    assert_eq!(sink.stream_rate(), Some(48_000));
    let out = sink.fill(480, None);
    assert!(
        wait_for(500, || {
            events.drain(&mut evs);
            evs.iter().any(|e| matches!(e, AudioEvent::Started { path, .. } if path.extension().and_then(|x| x.to_str()) == Some("m4a")))
        }),
        "ALAC Started event missing: {evs:?}"
    );
    assert_eq!(engine.state().state, PlaybackState::Playing);
    assert!(out.iter().any(|&s| s.abs() > 0.01), "ALAC playback produced silence");
    // Compare first 480 frames with the source reference (out rate 48k == src).
    let mut max_err = 0.0f32;
    for i in 0..480 {
        max_err = max_err.max((out[2 * i] - reference[2 * i]).abs());
    }
    assert!(max_err < 2e-3, "ALAC engine output differs from source: {max_err}");
    engine.shutdown();
}

#[test]
fn format_support_matrix_matches_supported_extensions() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.wav");
    write_wav_i16(&base, 48_000, 2, &sine_i16(48_000, 0.2, 440.0, 0.4, 2));

    // (.wav is our own fixture and always present.)
    let mut fixtures: Vec<(&str, Option<PathBuf>)> = vec![("wav", Some(base.clone()))];
    fixtures.push(("flac", make_ffmpeg_fixture(dir.path(), &base, "f.flac", &["-c:a", "flac"])));
    fixtures.push(("mp3", make_ffmpeg_fixture(dir.path(), &base, "f.mp3", &["-c:a", "libmp3lame", "-b:a", "128k"])));
    fixtures.push(("m4a", make_ffmpeg_fixture(dir.path(), &base, "f_aac.m4a", &["-c:a", "aac", "-b:a", "128k"])));
    fixtures.push(("aiff", make_ffmpeg_fixture(dir.path(), &base, "f.aiff", &["-c:a", "pcm_s16be"])));
    let mut ogg = make_ffmpeg_fixture(dir.path(), &base, "f.ogg", &["-c:a", "libvorbis"]);
    if ogg.is_none() {
        ogg = make_ffmpeg_fixture(dir.path(), &base, "f.ogg", &["-c:a", "vorbis", "-strict", "-2"]);
    }
    fixtures.push(("ogg", ogg));
    fixtures.push(("opus", make_ffmpeg_fixture(dir.path(), &base, "f.opus", &["-c:a", "libopus"])));
    fixtures.push(("aac", make_ffmpeg_fixture(dir.path(), &base, "f.aac", &["-c:a", "aac", "-b:a", "128k"])));
    // ALAC: real extension is .m4a; also probe a copy named .alac.
    let alac = make_alac_fixture(dir.path(), &base);
    fixtures.push(("m4a", alac.clone()));
    if let Some(ref a) = alac {
        let alac_ext = dir.path().join("probe.alac");
        fs::copy(a, &alac_ext).unwrap();
        fixtures.push(("alac", Some(alac_ext)));
    }

    let caps = supported_extensions();
    let mut report: Vec<String> = Vec::new();
    let mut results: Vec<(String, Option<bool>)> = Vec::new();
    for (ext, path) in &fixtures {
        match path {
            None => results.push((ext.to_string(), None)),
            Some(p) => {
                let ok = match AudioDecoder::open(p) {
                    Ok(mut d) => {
                        let mut frames = 0usize;
                        let mut failed = false;
                        loop {
                            match d.next_chunk() {
                                Ok(Some(c)) => frames += c.len() / 2,
                                Ok(None) => break,
                                Err(_) => {
                                    failed = true;
                                    break;
                                }
                            }
                        }
                        let good = frames > 1000 && !failed;
                        report.push(format!("{ext}: decoded {frames} frames via {:?}", d.backend()));
                        good
                    }
                    Err(e) => {
                        report.push(format!("{ext}: open failed: {e}"));
                        false
                    }
                };
                results.push((ext.to_string(), Some(ok)));
            }
        }
    }
    eprintln!("format support matrix:\n  {}", report.join("\n  "));

    for (ext, outcome) in &results {
        if let Some(ok) = outcome {
            let listed = caps.contains(&ext.as_str());
            assert_eq!(
                listed, *ok,
                "supported_extensions() says {ext}={listed} but fixture decode={ok}\nreport: {report:?}"
            );
        }
    }
    for must in ["wav", "flac", "mp3", "m4a", "aiff"] {
        let outcome = results.iter().find(|(e, o)| e == must && o.is_some()).map(|(_, o)| o.unwrap());
        assert_eq!(outcome, Some(true), "{must} fixture must decode: {report:?}");
    }
    if alac.is_some() {
        let m4a_ok = results.iter().find(|(e, o)| e == "m4a" && o == &Some(true)).is_some();
        assert!(m4a_ok, "ALAC .m4a fixture must decode");
        let alac_listed = caps.contains(&"alac");
        let alac_ok = results.iter().find(|(e, _)| e == "alac").and_then(|(_, o)| *o).unwrap_or(false);
        assert_eq!(alac_listed, alac_ok, "alac capability must match fixture result: {report:?}");
    }
}


#[test]
fn gapless_disabled_reopens_and_advances_to_next_track() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("ng_a.wav");
    let b = dir.path().join("ng_b.wav");
    write_wav_i16(&a, 48_000, 2, &sine_i16(48_000, 0.1, 440.0, 0.4, 2));
    write_wav_i16(&b, 48_000, 2, &sine_i16(48_000, 0.1, 660.0, 0.4, 2));
    let mut cfg = base_config();
    cfg.playback.gapless = false;
    let (engine, sink, events) = spawn_virtual(&cfg, vcfg_48k());
    let mut evs = Vec::new();
    engine.load(&a, 0);
    engine.set_next(Some(NextTrack::new(&b)));
    assert!(
        pump_until(&sink, &events, &mut evs, 5000, |evs| {
            event_paths(evs).len() >= 4 && engine.state().state == PlaybackState::Stopped
        }),
        "non-gapless sequence did not complete: {:?} state={:?}",
        event_paths(&evs),
        engine.state().state
    );
    assert_eq!(event_paths(&evs), vec!["S:ng_a.wav", "E:ng_a.wav", "S:ng_b.wav", "E:ng_b.wav"], "evs={evs:?}");
    assert_eq!(engine.position_ms(), 100);
    assert_eq!(engine.state().duration_ms, 100);
    engine.shutdown();
}

// ---------------------------------------------------------------------------
// Real CoreAudio smoke (skips cleanly when no output device is available)
// ---------------------------------------------------------------------------

/// Exercises the real cpal/CoreAudio backend end to end. Volume is 0 so the
/// test is silent; when the environment has no output device (headless CI) the
/// test reports the reason and returns without failing.
#[test]
fn real_coreaudio_output_smoke() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("smoke.wav");
    write_wav_i16(&wav, 44_100, 2, &sine_i16(44_100, 1.0, 440.0, 0.3, 2));
    let devices = crate::audio::output::list_output_devices();
    eprintln!("real output devices: {:?}", devices.iter().map(|d| d.label()).collect::<Vec<_>>());
    let mut cfg = Config::default();
    cfg.playback.volume = 0; // silent: safe on developer machines and CI
    cfg.audio.decode_ahead_ms = 1000;
    let engine = AudioEngine::spawn(&cfg);
    let events = engine.events();
    let mut evs = Vec::new();
    if !wait_for(1500, || {
        events.drain(&mut evs);
        engine.has_output()
    }) {
        eprintln!("real CoreAudio output unavailable in this environment; skipping smoke: {evs:?}");
        engine.shutdown();
        return;
    }
    let rate = engine.output_rate();
    assert!(rate >= 8_000, "unexpected real output rate {rate}");
    eprintln!("real CoreAudio stream running at {rate} Hz, {} ch", engine.output_channels());
    engine.load(&wav, 0);
    let started = wait_for(2000, || {
        events.drain(&mut evs);
        evs.iter().any(|e| matches!(e, AudioEvent::Started { .. }))
    });
    if !started {
        eprintln!("real output started but playback did not begin (evs={evs:?}); skipping timing assertions");
        engine.shutdown();
        return;
    }
    assert!(
        wait_for(1500, || engine.position_ms() >= 80),
        "position did not advance on real output: {} ms, evs={:?}",
        engine.position_ms(),
        evs
    );
    engine.pause();
    assert!(wait_for(500, || engine.state().state == PlaybackState::Paused));
    std::thread::sleep(Duration::from_millis(80));
    let a = engine.position_ms();
    std::thread::sleep(Duration::from_millis(150));
    let b = engine.position_ms();
    assert!(a.abs_diff(b) <= 6, "real output: paused position moved {a} -> {b}");
    engine.shutdown();
}
