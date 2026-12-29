//! Audio callback core: the only code that runs on the real-time audio thread.
//!
//! Hard rules (§6.1, YMP-AUD-01): no mutex, no heap allocation, no I/O, no
//! syscalls, no printing. It only touches atomics, pre-allocated SPSC rings and
//! pre-allocated segment slots (`SEG_CAP`).
//!
//! Responsibilities:
//! * detect ring flush requests (`flush_req` vs local ack) and reset the
//!   segment/consumption accounting while draining stale ring items;
//! * pop PCM frames, apply the per-track ReplayGain ramp (20 ms), the volume
//!   smoother (25 ms), the pause fade (5 ms), hard clamp to [-1, 1] and convert
//!   to the device sample format;
//! * write the mono post-volume tap ring for the spectrum;
//! * track `total_consumed` (real PCM frames only — underrun silence never
//!   counts) and compute the audible position `consumed - latency`;
//! * emit `Started` / `Ended` / `Underrun` events based on the audible timeline,
//!   so `Ended` never fires when the ring merely runs empty (D-03).

use std::sync::atomic::Ordering;
use std::sync::Arc;

use cpal::{FromSample, SizedSample};

use crate::audio::dsp::{
    clamp_sample, smoothing_alpha, GainSmoother, PAUSE_FADE_TAU_MS, RG_RAMP_MS, VOLUME_SMOOTH_MS,
};
use crate::audio::eq::Equalizer;

/// Pause envelope below this level counts as silence (position stops moving).
const PAUSE_SILENCE_EPS: f32 = 0.01;
use crate::audio::ring::{SpscConsumer, SpscProducer, TapWriter};
use crate::audio::shared::{CbEvent, CbEventKind, Marker, Shared, SEG_CAP};

#[derive(Clone, Copy)]
struct Segment {
    gen: u64,
    track_id: u64,
    base_us: u64,
    rate: u32,
    duration_ms: u64,
    gain: f32,
    frames: Option<u64>,
    /// Absolute `total_consumed` at which this segment's first frame is consumed.
    start_total: u64,
    started_emitted: bool,
}

impl Segment {
    const EMPTY: Segment = Segment {
        gen: 0,
        track_id: 0,
        base_us: 0,
        rate: 1,
        duration_ms: 0,
        gain: 1.0,
        frames: None,
        start_total: 0,
        started_emitted: false,
    };
}

/// Audio-callback state. Owned by the output stream's data callback (or by the
/// virtual sink in tests). `Send` because it is moved into the callback.
pub struct RenderCore {
    ring: SpscConsumer<[f32; 2]>,
    markers: SpscConsumer<Marker>,
    cb_events: SpscProducer<CbEvent>,
    tap: TapWriter,
    shared: Arc<Shared>,
    rate: u32,
    vol: GainSmoother,
    pause: GainSmoother,
    rg: GainSmoother,
    /// 10-band graphic EQ (post-ReplayGain, pre-volume/pause smoother).
    eq: Equalizer,
    /// Last `Shared::eq_version` this core configured its equalizer from;
    /// `u64::MAX` forces a load from `Shared` on the first buffer.
    eq_version: u64,
    rg_initialized: bool,
    rg_seg: u64,
    flush_ack: u64,
    segs: [Segment; SEG_CAP],
    seg_head: u64,
    seg_tail: u64,
    consume_idx: u64,
    consumed_in_seg: u64,
    total_consumed: u64,
    /// Output frames rendered since the last flush (device timeline). Paused
    /// silence does not advance it (so pause freezes the audible position).
    rendered: u64,
    /// `rendered` value at which the first frame of this epoch was consumed;
    /// the device latency is applied relative to it.
    render_origin: Option<u64>,
    was_buffering: bool,
    retired_published: u64,
}

impl RenderCore {
    pub fn new(
        ring: SpscConsumer<[f32; 2]>,
        markers: SpscConsumer<Marker>,
        cb_events: SpscProducer<CbEvent>,
        tap: TapWriter,
        shared: Arc<Shared>,
        rate: u32,
        drain_current: bool,
    ) -> Self {
        let rate = rate.max(1);
        let vol_target = f32::from_bits(shared.volume_target_bits.load(Ordering::Relaxed));
        let vol = GainSmoother::new(vol_target, smoothing_alpha(VOLUME_SMOOTH_MS, rate));
        let pause = GainSmoother::new(1.0, smoothing_alpha(PAUSE_FADE_TAU_MS, rate));
        let rg = GainSmoother::new(1.0, smoothing_alpha(RG_RAMP_MS, rate));
        // A freshly created stream normally adopts the current flush epoch so it
        // does not drain frames the worker pushed for the new epoch. When the
        // engine starts a stream with `drain_current` (previous callback was
        // gone, ring may hold stale frames), it starts one epoch behind so the
        // first fill drains and acknowledges the latest flush request.
        let cur = shared.flush_req.load(Ordering::Acquire);
        let flush_ack = if drain_current {
            cur.saturating_sub(1)
        } else {
            cur
        };
        Self {
            ring,
            markers,
            cb_events,
            tap,
            shared,
            rate,
            vol,
            pause,
            rg,
            eq: Equalizer::new(),
            eq_version: u64::MAX,
            rg_initialized: false,
            rg_seg: u64::MAX,
            flush_ack,
            segs: [Segment::EMPTY; SEG_CAP],
            seg_head: 0,
            seg_tail: 0,
            consume_idx: 0,
            consumed_in_seg: 0,
            total_consumed: 0,
            rendered: 0,
            render_origin: None,
            was_buffering: false,
            retired_published: 0,
        }
    }

    /// Output sample rate this core was built for.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Number of real PCM frames consumed so far in the current flush epoch.
    pub fn total_consumed_frames(&self) -> u64 {
        self.total_consumed
    }

    #[inline]
    fn push_event(&mut self, kind: CbEventKind, gen: u64, track_id: u64, value: u64) {
        let _ = self.cb_events.push(CbEvent {
            kind,
            gen,
            track_id,
            value,
        });
    }

    fn reset_epoch(&mut self, req: u64) {
        self.ring.drain();
        self.markers.drain();
        self.shared.buffered_frames.store(0, Ordering::Relaxed);
        self.seg_head = 0;
        self.seg_tail = 0;
        self.consume_idx = 0;
        self.consumed_in_seg = 0;
        self.total_consumed = 0;
        self.rendered = 0;
        self.render_origin = None;
        self.rg_initialized = false;
        self.rg_seg = u64::MAX;
        self.eq.reset_state();
        self.flush_ack = req;
        self.shared.flush_ack.store(req, Ordering::Release);
        self.shared.segments_retired.store(0, Ordering::Relaxed);
        self.retired_published = 0;
        if self.was_buffering {
            self.was_buffering = false;
            let (gen, track) = self.last_known_identity();
            self.push_event(CbEventKind::UnderrunEnd, gen, track, 0);
        }
    }

    fn last_known_identity(&self) -> (u64, u64) {
        if self.seg_head < self.seg_tail {
            let seg = self.segs[(self.seg_head % SEG_CAP as u64) as usize];
            (seg.gen, seg.track_id)
        } else {
            (0, 0)
        }
    }

    #[inline]
    fn publish_retired(&mut self) {
        if self.retired_published != self.seg_head {
            self.retired_published = self.seg_head;
            self.shared
                .segments_retired
                .store(self.seg_head, Ordering::Relaxed);
        }
    }

    /// Pop markers in order, completing fully consumed segments and recording
    /// End frame counts. Never allocates.
    fn process_markers(&mut self) {
        loop {
            // Retire segments that were fully consumed (frames known).
            while self.consume_idx < self.seg_tail {
                let seg = self.segs[(self.consume_idx % SEG_CAP as u64) as usize];
                match seg.frames {
                    Some(total) if self.consumed_in_seg >= total => {
                        self.consume_idx += 1;
                        self.consumed_in_seg = 0;
                    }
                    _ => break,
                }
            }
            match self.markers.pop() {
                Some(Marker::Start {
                    gen,
                    track_id,
                    seg_seq: _,
                    base_us,
                    rate,
                    duration_ms,
                    gain,
                    source_rate: _,
                }) => {
                    let idx = self.seg_tail;
                    if idx - self.seg_head >= SEG_CAP as u64 {
                        // Producer flow control makes this unreachable; if it ever
                        // happens, keep old segments intact and ignore the marker.
                        continue;
                    }
                    self.segs[(idx % SEG_CAP as u64) as usize] = Segment {
                        gen,
                        track_id,
                        base_us,
                        rate: rate.max(1),
                        duration_ms,
                        gain: gain.max(0.0),
                        frames: None,
                        start_total: 0,
                        started_emitted: false,
                    };
                    self.seg_tail = idx + 1;
                }
                Some(Marker::End { seg_seq, frames }) => {
                    if self.seg_tail > self.seg_head {
                        let slot = ((self.seg_tail - 1) % SEG_CAP as u64) as usize;
                        let _ = seg_seq;
                        self.segs[slot].frames = Some(frames);
                    }
                }
                None => break,
            }
        }
    }

    #[inline]
    fn has_consumable(&self) -> bool {
        if self.consume_idx >= self.seg_tail {
            return false;
        }
        match self.segs[(self.consume_idx % SEG_CAP as u64) as usize].frames {
            Some(total) => self.consumed_in_seg < total,
            None => true,
        }
    }

    #[inline]
    fn sync_consume_segment(&mut self) {
        if self.consume_idx >= self.seg_tail || self.rg_seg == self.consume_idx {
            return;
        }
        self.rg_seg = self.consume_idx;
        let slot = (self.consume_idx % SEG_CAP as u64) as usize;
        let gain = self.segs[slot].gain;
        self.segs[slot].start_total = self.total_consumed;
        if !self.rg_initialized {
            // First track after load/flush: start directly at its gain.
            self.rg.snap(gain);
            self.rg_initialized = true;
        } else {
            // Gapless boundary: ramp over ~20 ms.
            self.rg.set_target(gain);
        }
    }

    /// Fill the next output buffer. `channels` is the device channel count
    /// (1, 2 or >2 — L/R go to the first two channels, the rest are silent).
    /// `latency_frames` is the device latency estimate used for the audible
    /// timeline (cpal timestamp or a fixed buffer estimate in tests).
    pub fn fill<T: SizedSample + FromSample<f32>>(
        &mut self,
        data: &mut [T],
        channels: usize,
        latency_frames: u64,
    ) {
        let channels = channels.max(1);
        let frames = data.len() / channels;
        self.shared.callback_ticks.fetch_add(1, Ordering::Relaxed);

        // 1. Flush handshake (lock-free). Performed even for a zero-length
        // buffer so tests/backends can acknowledge a flush without consuming.
        let req = self.shared.flush_req.load(Ordering::Acquire);
        if req != self.flush_ack {
            self.reset_epoch(req);
        }
        if frames == 0 {
            return;
        }

        // 1b. Equalizer configuration: one acquire load per buffer. Only when
        // the engine published a new `eq_version` (or on the very first
        // buffer of this core) are the atomics read and the coefficients
        // recomputed for this stream's sample rate.
        let eq_version = self.shared.eq_version.load(Ordering::Acquire);
        if eq_version != self.eq_version {
            let settings = self.shared.load_equalizer();
            self.eq.configure(&settings, self.rate);
            self.eq_version = eq_version;
        }

        // 2. Volume target and pause state (snapshot once per buffer).
        let vol_target = f32::from_bits(self.shared.volume_target_bits.load(Ordering::Relaxed));
        self.vol.set_target(vol_target);
        let paused = self.shared.paused.load(Ordering::Relaxed);
        self.pause.set_target(if paused { 0.0 } else { 1.0 });

        // 3. Markers first so segments/frames are attributable.
        self.process_markers();
        self.publish_retired();

        let write_end = self.ring.write_pos();
        let mut read = self.ring.read_pos();
        let zero = T::from_sample(0.0f32);
        let rendered_before = self.rendered;
        let mut out_frame = 0usize;
        let mut starved = false;

        while out_frame < frames {
            if paused && self.pause.current().abs() < PAUSE_SILENCE_EPS {
                self.pause.snap(0.0);
                break;
            }
            if !self.has_consumable() {
                self.process_markers();
                self.publish_retired();
                if !self.has_consumable() {
                    starved = self.consume_idx < self.seg_tail;
                    break;
                }
            }
            if read >= write_end {
                // Frames exist logically (segment not complete) but the worker has
                // not produced them yet: underrun, do not consume, do not advance.
                starved = true;
                break;
            }
            self.sync_consume_segment();
            let [l, r] = self.ring.slot(read);
            read += 1;

            let vg = self.vol.next();
            let pg = self.pause.next();
            let rg = self.rg.next();
            let g = vg * pg;
            // Signal order: ReplayGain gain → equalizer → volume & pause
            // smoother → hard clamp → sample conversion. When the equalizer is
            // bypassed (default), `process_stereo` returns its inputs bit for
            // bit, so `(l * rg) * g` matches the pre-EQ path exactly.
            let (el, er) = self.eq.process_stereo(l * rg, r * rg);
            let sl = clamp_sample(el * g);
            let sr = clamp_sample(er * g);
            self.tap.push((sl + sr) * 0.5);

            let base = out_frame * channels;
            if channels == 1 {
                data[base] = T::from_sample(clamp_sample((sl + sr) * 0.5));
            } else {
                data[base] = T::from_sample(sl);
                data[base + 1] = T::from_sample(sr);
                for c in 2..channels {
                    data[base + c] = zero;
                }
            }
            if self.render_origin.is_none() {
                self.render_origin = Some(rendered_before + out_frame as u64);
            }
            out_frame += 1;
            self.consumed_in_seg += 1;
            self.total_consumed += 1;

            // Segment completed? (frames count is always known once consumed,
            // because completion needs the End marker.)
            let seg_slot = (self.consume_idx % SEG_CAP as u64) as usize;
            let done = match self.segs[seg_slot].frames {
                Some(total) => self.consumed_in_seg >= total,
                None => false,
            };
            if done {
                self.consume_idx += 1;
                self.consumed_in_seg = 0;
                self.process_markers();
                self.publish_retired();
            }
        }

        // Device timeline: while playing, every rendered output frame (including
        // underrun/idle silence) advances it; while paused only frames processed
        // during the fade advance it, so pause freezes the audible position.
        let advance = if paused { out_frame as u64 } else { frames as u64 };
        self.rendered = rendered_before + advance;

        // Fill any remaining frames (paused / underrun / idle) with silence.
        while out_frame < frames {
            let base = out_frame * channels;
            for c in 0..channels {
                data[base + c] = zero;
            }
            out_frame += 1;
        }

        self.ring.set_read(read);
        self.shared
            .buffered_frames
            .store(self.ring.write_pos().saturating_sub(read) as u64, Ordering::Relaxed);
        self.publish_retired();

        // 4. Underrun notifications.
        if starved {
            if !self.was_buffering {
                self.was_buffering = true;
                let (gen, track) = self.current_identity();
                self.push_event(CbEventKind::Underrun, gen, track, 0);
            }
        } else if self.was_buffering {
            self.was_buffering = false;
            let (gen, track) = self.last_known_identity();
            self.push_event(CbEventKind::UnderrunEnd, gen, track, 0);
        }

        // 5. Audible timeline: Started/Ended and position (latency compensated).
        self.update_audible(latency_frames);
    }

    fn current_identity(&self) -> (u64, u64) {
        if self.consume_idx < self.seg_tail {
            let seg = self.segs[(self.consume_idx % SEG_CAP as u64) as usize];
            (seg.gen, seg.track_id)
        } else {
            self.last_known_identity()
        }
    }

    fn update_audible(&mut self, latency_frames: u64) {
        // Audible frame count = frames that finished playing out on the device
        // timeline (rendered since the epoch origin, minus device latency),
        // never more than the real PCM frames actually consumed. This lets the
        // final frames play out after the ring runs dry (fixes early Ended) and
        // ignores underrun silence (it never counts as track progress).
        let origin = self.render_origin.unwrap_or(0);
        let audible = self
            .rendered
            .saturating_sub(origin)
            .saturating_sub(latency_frames)
            .min(self.total_consumed);
        loop {
            if self.seg_head >= self.seg_tail {
                break;
            }
            let slot = (self.seg_head % SEG_CAP as u64) as usize;
            let seg = self.segs[slot];
            let rate = seg.rate.max(1) as u64;
            match seg.frames {
                Some(seg_frames) => {
                    let seg_end = seg.start_total + seg_frames;
                    if audible >= seg_end {
                        // The last frame of this segment has now been heard.
                        let end_us = seg.base_us + seg_frames * 1_000_000 / rate;
                        self.shared.position_us.store(end_us, Ordering::Relaxed);
                        self.shared
                            .audible_track_id
                            .store(seg.track_id, Ordering::Relaxed);
                        self.push_event(
                            CbEventKind::Ended,
                            seg.gen,
                            seg.track_id,
                            seg.duration_ms,
                        );
                        self.seg_head += 1;
                        continue;
                    }
                    if audible < seg.start_total {
                        self.shared.position_us.store(seg.base_us, Ordering::Relaxed);
                        self.shared
                            .audible_track_id
                            .store(seg.track_id, Ordering::Relaxed);
                        break;
                    }
                    if !seg.started_emitted {
                        self.segs[slot].started_emitted = true;
                        self.push_event(
                            CbEventKind::Started,
                            seg.gen,
                            seg.track_id,
                            seg.duration_ms,
                        );
                    }
                    let pos_us =
                        seg.base_us + (audible - seg.start_total) * 1_000_000 / rate;
                    self.shared.position_us.store(pos_us, Ordering::Relaxed);
                    self.shared
                        .audible_track_id
                        .store(seg.track_id, Ordering::Relaxed);
                    break;
                }
                None => {
                    // Still being produced; frames are known when consumed.
                    self.shared
                        .audible_track_id
                        .store(seg.track_id, Ordering::Relaxed);
                    if audible < seg.start_total {
                        self.shared.position_us.store(seg.base_us, Ordering::Relaxed);
                        break;
                    }
                    if !seg.started_emitted {
                        self.segs[slot].started_emitted = true;
                        self.push_event(
                            CbEventKind::Started,
                            seg.gen,
                            seg.track_id,
                            seg.duration_ms,
                        );
                    }
                    let pos_us =
                        seg.base_us + (audible - seg.start_total) * 1_000_000 / rate;
                    self.shared.position_us.store(pos_us, Ordering::Relaxed);
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::eq::{biquad_coeffs, EQ_Q};
    use crate::audio::ring::{tap_ring, RingFactory};
    use crate::audio::shared::MARKER_CAP;
    use crate::config::{EqualizerPreset, EqualizerSettings};

    struct Harness {
        core: RenderCore,
        pcm: crate::audio::ring::SpscProducer<[f32; 2]>,
        markers: crate::audio::ring::SpscProducer<Marker>,
        events: crate::audio::ring::SpscConsumer<CbEvent>,
        shared: Arc<Shared>,
        tap: crate::audio::ring::TapReader,
    }

    impl Harness {
        fn new(rate: u32, volume: u8) -> Self {
            let shared = Shared::new();
            shared.paused.store(false, Ordering::Relaxed);
            shared.volume.store(volume, Ordering::Relaxed);
            shared
                .volume_target_bits
                .store(1.0f32.to_bits(), Ordering::Relaxed);
            Self::with_shared(rate, shared)
        }

        /// Build a fresh callback core around an existing `Shared` (simulates
        /// an output-stream rebuild at a new sample rate while keeping the
        /// published equalizer configuration).
        fn with_shared(rate: u32, shared: Arc<Shared>) -> Self {
            let pcm_f = RingFactory::<[f32; 2]>::new(4096);
            let marker_f = RingFactory::<Marker>::new(MARKER_CAP);
            let ev_f = RingFactory::<CbEvent>::new(64);
            let (tap_w, tap_r) = tap_ring(64);
            let core = RenderCore::new(
                pcm_f.consumer(),
                marker_f.consumer(),
                ev_f.producer(),
                tap_w,
                shared.clone(),
                rate,
                false,
            );
            Self {
                core,
                pcm: pcm_f.producer(),
                markers: marker_f.producer(),
                events: ev_f.consumer(),
                shared,
                tap: tap_r,
            }
        }

        fn start(&self, gen: u64, track_id: u64, seg_seq: u64, base_us: u64, rate: u32, frames: u64, gain: f32) {
            assert!(self.markers.push(Marker::Start {
                gen,
                track_id,
                seg_seq,
                base_us,
                rate,
                duration_ms: base_us / 1000 + frames * 1000 / rate as u64,
                gain,
                source_rate: rate,
            }));
        }

        fn end(&self, seg_seq: u64, frames: u64) {
            assert!(self.markers.push(Marker::End { seg_seq, frames }));
        }

        fn push_frames(&self, frames: &[[f32; 2]]) {
            let mut i = 0;
            while i < frames.len() {
                let n = self.pcm.push_slice(&frames[i..]);
                assert!(n > 0, "ring full");
                i += n;
            }
        }

        fn drain_events(&self) -> Vec<CbEvent> {
            let mut out = Vec::new();
            while let Some(e) = self.events.pop() {
                out.push(e);
            }
            out
        }

        fn fill_f32(&mut self, frames: usize, latency: u64) -> Vec<f32> {
            let mut buf = vec![0.0f32; frames * 2];
            self.core.fill(&mut buf, 2, latency);
            buf
        }
    }

    #[test]
    fn silence_when_nothing_is_loaded() {
        let mut h = Harness::new(48_000, 100);
        let out = h.fill_f32(16, 0);
        assert!(out.iter().all(|&s| s == 0.0));
        assert!(h.drain_events().is_empty());
        assert_eq!(h.shared.position_ms(), 0);
    }

    #[test]
    fn started_and_ended_follow_the_audible_timeline_with_latency() {
        // 100 frames at 1000 Hz (100 ms), latency = 30 frames.
        let mut h = Harness::new(1000, 100);
        h.start(1, 7, 1, 0, 1000, 100, 1.0);
        let frames: Vec<[f32; 2]> = (0..100).map(|_| [0.5, 0.5]).collect();
        h.push_frames(&frames);
        h.end(1, 100);

        // Fill the playout plus latency in 20-frame buffers.
        let mut all_events = Vec::new();
        for _ in 0..8 {
            let out = h.fill_f32(20, 30);
            assert_eq!(out.len(), 40);
            all_events.extend(h.drain_events());
            // position must never exceed the audible duration
            assert!(h.shared.position_ms() <= 100, "{}", h.shared.position_ms());
        }
        // Ring emptied after 5 fills (100 frames) but Ended waits for latency.
        let started_at = all_events.iter().position(|e| e.kind == CbEventKind::Started).unwrap();
        let ended_at = all_events.iter().position(|e| e.kind == CbEventKind::Ended).unwrap();
        assert!(started_at < ended_at);
        assert_eq!(all_events[ended_at].track_id, 7);
        assert_eq!(all_events[ended_at].gen, 1);
        assert_eq!(all_events[ended_at].value, 100);
        assert_eq!(h.shared.position_us.load(Ordering::Relaxed), 100_000);

        // Now verify precise timing: with 20-frame steps and latency 30,
        // audible frames after k fills = 20k - 30, so Ended fires at fill 7
        // (140 consumed - 30 = 110 >= 100), not at fill 5 (ring drained).
        let mut h = Harness::new(1000, 100);
        h.start(1, 7, 1, 0, 1000, 100, 1.0);
        h.push_frames(&frames);
        h.end(1, 100);
        let mut ended_fill = None;
        for fill in 1..=8 {
            h.fill_f32(20, 30);
            if h.drain_events().iter().any(|e| e.kind == CbEventKind::Ended) {
                ended_fill = Some(fill);
                break;
            }
        }
        assert_eq!(ended_fill, Some(7), "ended must wait for device latency");
    }

    #[test]
    fn position_freezes_and_does_not_drift_across_underrun() {
        // 1000 Hz, 200 frames; push 60, play 60 (latency 0), run dry, then push rest.
        let mut h = Harness::new(1000, 100);
        h.start(1, 1, 1, 0, 1000, 200, 1.0);
        let part1: Vec<[f32; 2]> = (0..60).map(|_| [0.25, 0.25]).collect();
        h.push_frames(&part1);
        let out = h.fill_f32(80, 0);
        assert_eq!(out[..120], part1.iter().flat_map(|f| [f[0], f[1]]).collect::<Vec<_>>()[..]);
        assert!(out[120..].iter().all(|&s| s == 0.0), "underrun must output silence");
        assert_eq!(h.shared.position_ms(), 60);
        assert_eq!(h.core.total_consumed_frames(), 60);
        // The underrun is reported to the engine through a callback event.
        let evs = h.drain_events();
        assert!(evs.iter().any(|e| e.kind == CbEventKind::Underrun));
        // More callbacks while starved: position must not move.
        let _ = h.fill_f32(50, 0);
        assert_eq!(h.shared.position_ms(), 60);
        assert!(h.drain_events().is_empty(), "underrun is reported once per transition");
        // Produce the remaining frames; playback resumes at exactly frame 60.
        let part2: Vec<[f32; 2]> = (0..140).map(|_| [0.75, 0.75]).collect();
        h.push_frames(&part2);
        h.end(1, 200);
        let out = h.fill_f32(40, 0);
        assert!(out.iter().all(|&s| s == 0.75));
        assert_eq!(h.shared.position_ms(), 100);
        let evs = h.drain_events();
        assert!(evs.iter().any(|e| e.kind == CbEventKind::UnderrunEnd));
        let out = h.fill_f32(100, 0);
        assert!(out.iter().all(|&s| s == 0.75));
        assert_eq!(h.core.total_consumed_frames(), 200);
        assert!(h.drain_events().iter().any(|e| e.kind == CbEventKind::Ended));
    }

    #[test]
    fn paused_freezes_position_after_a_short_fade() {
        let mut h = Harness::new(1000, 100);
        h.start(1, 1, 1, 0, 1000, 1000, 1.0);
        let frames: Vec<[f32; 2]> = (0..1000).map(|_| [0.5, 0.5]).collect();
        h.push_frames(&frames);
        h.end(1, 1000);
        let _ = h.fill_f32(50, 0);
        assert_eq!(h.shared.position_ms(), 50);
        h.shared.paused.store(true, Ordering::Relaxed);
        // Fade-out consumes a few ms, then consumption stops.
        let _ = h.fill_f32(100, 0);
        let frozen = h.shared.position_us.load(Ordering::Relaxed);
        let _ = h.fill_f32(200, 0);
        let _ = h.fill_f32(200, 0);
        assert_eq!(h.shared.position_us.load(Ordering::Relaxed), frozen);
        // Ensure fade time is small (~5ms): at most 5 extra frames at 1 kHz.
        assert_eq!(frozen, 55_000, "fade advanced too far: {frozen}us");
        // Resume: position continues from the frozen point.
        h.shared.paused.store(false, Ordering::Relaxed);
        let out = h.fill_f32(100, 0);
        assert!(out.iter().any(|&s| s != 0.0));
        assert!(h.shared.position_us.load(Ordering::Relaxed) > frozen);
        assert_eq!(h.core.total_consumed_frames(), (frozen / 1000) + 100);
    }

    #[test]
    fn gapless_boundary_has_zero_silence_frames() {
        let mut h = Harness::new(1000, 100);
        let a: Vec<[f32; 2]> = (0..40).map(|i| [0.01 * i as f32, 0.0]).collect();
        let b: Vec<[f32; 2]> = (0..40).map(|i| [0.0, 0.2 + 0.01 * i as f32]).collect();
        h.start(1, 1, 1, 0, 1000, 40, 1.0);
        h.push_frames(&a);
        h.end(1, 40);
        h.start(1, 2, 2, 0, 1000, 40, 1.0);
        h.push_frames(&b);
        h.end(2, 40);
        let mut l_out = Vec::new();
        let mut r_out = Vec::new();
        for _ in 0..4 {
            let out = h.fill_f32(25, 0);
            for f in out.chunks(2) {
                l_out.push(f[0]);
                r_out.push(f[1]);
            }
        }
        assert_eq!(l_out.len(), 100);
        // First 40 frames are A and frames 40..80 are B with no gap/zero frame.
        for (i, f) in a.iter().enumerate() {
            assert_eq!((l_out[i], r_out[i]), (f[0], f[1]), "frame {i}");
        }
        for (i, f) in b.iter().enumerate() {
            assert_eq!((l_out[40 + i], r_out[40 + i]), (f[0], f[1]), "frame {}", 40 + i);
        }
        assert!(l_out[80..].iter().all(|&s| s == 0.0));
        let evs = h.drain_events();
        assert_eq!(evs.iter().filter(|e| e.kind == CbEventKind::Started).count(), 2);
        assert_eq!(evs.iter().filter(|e| e.kind == CbEventKind::Ended).count(), 2);
        // Order: Started(1), Ended(1), Started(2), Ended(2)
        let order: Vec<(CbEventKind, u64)> = evs.iter().map(|e| (e.kind, e.track_id)).collect();
        assert_eq!(
            order,
            vec![
                (CbEventKind::Started, 1),
                (CbEventKind::Ended, 1),
                (CbEventKind::Started, 2),
                (CbEventKind::Ended, 2),
            ]
        );
    }

    #[test]
    fn flush_discards_stale_frames_and_resets_position_basis() {
        let mut h = Harness::new(1000, 100);
        h.start(1, 1, 1, 0, 1000, 1000, 1.0);
        let old: Vec<[f32; 2]> = (0..200).map(|_| [0.1, 0.1]).collect();
        h.push_frames(&old);
        let _ = h.fill_f32(50, 0);
        assert_eq!(h.shared.position_ms(), 50);
        // Worker requests a flush (e.g. seek to 300 ms), then pushes new data.
        let seq = h.shared.request_flush();
        // The callback acks on its next fill and drains the stale ring data.
        let out = h.fill_f32(50, 0);
        assert!(out.iter().all(|&s| s == 0.0), "stale frames must be discarded");
        assert_eq!(h.shared.flush_acked(), seq);
        assert_eq!(h.core.total_consumed_frames(), 0);
        h.start(2, 1, 2, 300_000, 1000, 500, 1.0);
        let new: Vec<[f32; 2]> = (0..100).map(|_| [0.9, 0.9]).collect();
        h.push_frames(&new);
        h.end(2, 500);
        let out = h.fill_f32(50, 0);
        assert!(out.iter().all(|&s| s == 0.9));
        assert_eq!(h.shared.position_ms(), 350);
        let evs = h.drain_events();
        assert!(evs.iter().any(|e| e.kind == CbEventKind::Started && e.gen == 2));
        // old generation's Ended must never fire
        assert!(!evs.iter().any(|e| e.kind == CbEventKind::Ended && e.gen == 1));
    }

    #[test]
    fn volume_smoothing_and_replaygain_ramp_are_applied_in_order() {
        // 1000 Hz so alpha is meaningful: 25 ms tau → 25 frames.
        let mut h = Harness::new(1000, 100);
        h.start(1, 1, 1, 0, 1000, 400, 1.0);
        let frames: Vec<[f32; 2]> = (0..400).map(|_| [1.0, -0.5]).collect();
        h.push_frames(&frames);
        h.end(1, 400);
        // First fill at full volume: exact unity.
        let out = h.fill_f32(10, 0);
        for f in out.chunks(2) {
            assert!((f[0] - 1.0).abs() < 1e-6);
            assert!((f[1] + 0.5).abs() < 1e-6);
        }
        // Lower the volume target to 0 (mute): gain decays exponentially.
        h.shared.volume_target_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        let out = h.fill_f32(50, 0);
        let alpha = smoothing_alpha(VOLUME_SMOOTH_MS, 1000);
        let expect_after_25 = (1.0 - alpha).powi(25);
        let s25 = out[2 * 24];
        assert!((s25 - expect_after_25).abs() < 0.005, "s25={s25} expect={expect_after_25}");
        let last = out[2 * 49];
        assert!(last.abs() < 0.15, "last={last}");
        // Silence smoothing continues to zero.
        let out = h.fill_f32(300, 0);
        assert!(out[2 * 299].abs() < 1e-3);
    }

    #[test]
    fn replaygain_ramps_between_tracks_and_clamps() {
        let mut h = Harness::new(1000, 100);
        let frames: Vec<[f32; 2]> = vec![[0.8, 0.8]; 400];
        // Track 1 at gain 0.5, track 2 at gain 1.0 (gapless boundary at frame 100).
        h.start(1, 1, 1, 0, 1000, 100, 0.5);
        h.push_frames(&frames[..100]);
        h.end(1, 100);
        h.start(1, 2, 2, 0, 1000, 300, 1.0);
        h.push_frames(&frames[100..]);
        h.end(2, 300);
        let out = h.fill_f32(100, 0);
        // Track 1: 0.8 * 0.5 = 0.4 exactly (first gain snapped).
        for f in out.chunks(2).take(100) {
            assert!((f[0] - 0.4).abs() < 1e-6, "{}", f[0]);
        }
        // Ramp from 0.5 to 1.0 over ~20 ms (20 frames at 1 kHz).
        let alpha = smoothing_alpha(RG_RAMP_MS, 1000);
        let out2 = h.fill_f32(200, 0);
        let g_after_20 = 0.5 + (1.0 - 0.5) * (1.0 - (1.0 - alpha).powi(20));
        let expected = 0.8 * g_after_20;
        assert!((out2[2 * 19] - expected).abs() < 0.01, "{} vs {expected}", out2[2 * 19]);
        // Steady state reaches 0.8 without overshoot beyond 1.0.
        let steady = out2[2 * 199];
        assert!((steady - 0.8).abs() < 1e-3, "steady={steady}");
        // Hard clamp: 2.0 * 1.0 → 1.0, no wrap.
        let mut h2 = Harness::new(1000, 100);
        h2.start(1, 1, 1, 0, 1000, 10, 1.0);
        let loud: Vec<[f32; 2]> = vec![[2.0, -2.0]; 10];
        h2.push_frames(&loud);
        h2.end(1, 10);
        let out = h2.fill_f32(10, 0);
        assert!(out.chunks(2).all(|f| f[0] == 1.0 && f[1] == -1.0));
    }

    #[test]
    fn tap_receives_mono_post_volume_samples() {
        let mut h = Harness::new(1000, 100);
        h.start(1, 1, 1, 0, 1000, 4, 1.0);
        h.push_frames(&[[1.0, 0.0], [0.0, 1.0], [-1.0, -1.0], [0.5, 0.5]]);
        h.end(1, 4);
        let _ = h.fill_f32(4, 0);
        let mut tap = Vec::new();
        h.tap.read_latest(&mut tap);
        assert_eq!(tap.len(), 4);
        assert!((tap[0] - 0.5).abs() < 1e-6);
        assert!((tap[1] - 0.5).abs() < 1e-6);
        assert!((tap[2] + 1.0).abs() < 1e-6);
        assert!((tap[3] - 0.5).abs() < 1e-6);
    }

    /// Feed a 1 kHz sine through the harness in ring-sized chunks and return
    /// `(measured_gain_db, bit_exact)`. `bit_exact` is true only if every
    /// measured output frame equals its input frame bit-for-bit.
    fn drive_eq_sine(
        h: &mut Harness,
        freq: f64,
        amp: f32,
        total_frames: usize,
        skip_frames: usize,
    ) -> (f32, bool) {
        let rate = h.core.rate() as f64;
        let chunk = 2048usize;
        h.start(1, 1, 1, 0, h.core.rate(), total_frames as u64, 1.0);
        let mut consumed = 0usize;
        let mut in_sq = 0.0f64;
        let mut out_sq = 0.0f64;
        let mut all_exact = true;
        while consumed < total_frames {
            let n = chunk.min(total_frames - consumed);
            let mut frames = Vec::with_capacity(n);
            for i in 0..n {
                let t = (consumed + i) as f64 / rate;
                let x = (2.0 * std::f64::consts::PI * freq * t).sin() as f32 * amp;
                frames.push([x, x]);
            }
            h.push_frames(&frames);
            let out = h.fill_f32(n, 0);
            for (i, f) in frames.iter().enumerate() {
                let idx = consumed + i;
                let ol = out[2 * i];
                let or = out[2 * i + 1];
                assert!(ol.is_finite() && or.is_finite(), "non-finite output at frame {idx}");
                if idx >= skip_frames {
                    in_sq += f64::from(f[0]) * f64::from(f[0]);
                    out_sq += f64::from(ol) * f64::from(ol);
                    if ol.to_bits() != f[0].to_bits() || or.to_bits() != f[1].to_bits() {
                        all_exact = false;
                    }
                }
            }
            consumed += n;
        }
        assert!(in_sq > 0.0);
        let gain_db = 10.0 * (out_sq / in_sq).log10();
        (gain_db as f32, all_exact)
    }

    #[test]
    fn equalizer_live_update_via_shared_changes_output_and_restores_bit_exact_bypass() {
        let mut h = Harness::new(48_000, 100);

        // Default Shared (eq disabled, version 0): the first fill configures
        // the equalizer as bypass, bit-identical to the pre-EQ path.
        let (gain_bypass, exact) = drive_eq_sine(&mut h, 1_000.0, 0.2, 12_288, 2_048);
        assert!(exact, "default equalizer must be a bit-exact bypass");
        assert!(gain_bypass.abs() < 1e-6, "default bypass gain {gain_bypass} dB");

        // Publish enabled +6 dB at 1 kHz (band index 5) through Shared; the
        // same RenderCore picks it up on the next buffer without any rebuild.
        let mut bands = [0.0f32; 10];
        bands[5] = 6.0;
        let on = EqualizerSettings {
            enabled: true,
            preset: EqualizerPreset::Custom,
            preamp_db: 0.0,
            bands_db: bands,
        };
        h.shared.publish_equalizer(&on);
        let (gain_on, _) = drive_eq_sine(&mut h, 1_000.0, 0.2, 19_456, 4_096);
        assert!((gain_on - 6.0).abs() < 0.5, "+6 dB band measured {gain_on} dB");

        // A second publish with preamp +6 dB and flat bands also takes effect.
        let preamp_only = EqualizerSettings {
            enabled: true,
            preset: EqualizerPreset::Flat,
            preamp_db: 6.0,
            bands_db: [0.0; 10],
        };
        h.shared.publish_equalizer(&preamp_only);
        let (gain_preamp, _) = drive_eq_sine(&mut h, 1_000.0, 0.2, 19_456, 4_096);
        assert!((gain_preamp - 6.0).abs() < 0.3, "preamp +6 dB measured {gain_preamp} dB");

        // Disabling restores bit-exact bypass immediately (state is reset).
        h.shared.publish_equalizer(&EqualizerSettings::default());
        let (gain_off, exact_off) = drive_eq_sine(&mut h, 1_000.0, 0.2, 12_288, 2_048);
        assert!(exact_off, "disabled equalizer must restore bit-exact bypass");
        assert!(gain_off.abs() < 1e-6, "disabled gain {gain_off} dB");
    }

    #[test]
    fn new_render_core_adopts_shared_equalizer_at_any_sample_rate() {
        let shared = Shared::new();
        shared.paused.store(false, Ordering::Relaxed);
        shared.volume.store(100, Ordering::Relaxed);
        shared
            .volume_target_bits
            .store(1.0f32.to_bits(), Ordering::Relaxed);
        let mut bands = [0.0f32; 10];
        bands[5] = 6.0; // 1 kHz
        let settings = EqualizerSettings {
            enabled: true,
            preset: EqualizerPreset::Custom,
            preamp_db: 0.0,
            bands_db: bands,
        };
        shared.publish_equalizer(&settings);

        for &rate in &[44_100u32, 48_000, 96_000] {
            // A fresh RenderCore (as created by an output-stream rebuild for a
            // new sample rate) loads the published EQ on its first buffer and
            // computes coefficients for its own rate.
            let mut h = Harness::with_shared(rate, shared.clone());
            let total = (rate as usize) * 3 / 4;
            let skip = (rate as usize) / 5;
            let (gain, _) = drive_eq_sine(&mut h, 1_000.0, 0.2, total, skip);
            assert!(
                (gain - 6.0).abs() < 0.5,
                "{rate} Hz new RenderCore measured {gain} dB"
            );
        }

        // A fresh core with no published EQ (disabled) stays bypassed.
        let idle = Shared::new();
        idle.paused.store(false, Ordering::Relaxed);
        idle.volume.store(100, Ordering::Relaxed);
        idle.volume_target_bits.store(1.0f32.to_bits(), Ordering::Relaxed);
        let mut h = Harness::with_shared(48_000, idle);
        let (gain, exact) = drive_eq_sine(&mut h, 1_000.0, 0.2, 12_288, 2_048);
        assert!(exact);
        assert!(gain.abs() < 1e-6, "idle core gain {gain} dB");
    }

    #[test]
    fn flush_epoch_resets_equalizer_filter_state() {
        let mut h = Harness::new(48_000, 100);
        let mut bands = [0.0f32; 10];
        bands[0] = 12.0; // 31 Hz, large gain → long filter memory
        let settings = EqualizerSettings {
            enabled: true,
            preset: EqualizerPreset::Custom,
            preamp_db: 0.0,
            bands_db: bands,
        };
        h.shared.publish_equalizer(&settings);

        // Drive DC through the 31 Hz peaking filter so its state is non-zero.
        h.start(1, 1, 1, 0, 48_000, 2_000, 1.0);
        let dc: Vec<[f32; 2]> = vec![[0.5, 0.5]; 400];
        h.push_frames(&dc);
        let out = h.fill_f32(400, 0);
        assert!(out.iter().all(|s| s.is_finite()));
        assert!(
            (out[out.len() - 2] - 0.5).abs() > 1e-4,
            "31 Hz +12 dB filter should alter the DC transient: {}",
            out[out.len() - 2]
        );

        // Flush (seek / track change): next fill acknowledges, drains stale
        // frames and resets EQ filter history.
        let seq = h.shared.request_flush();
        let _ = h.fill_f32(50, 0);
        assert_eq!(h.shared.flush_acked(), seq);

        // New epoch starting from rest: the first output sample is exactly
        // `b0 * x` because z1 == z2 == 0 after the reset.
        h.start(2, 2, 2, 0, 48_000, 100, 1.0);
        let new_dc: Vec<[f32; 2]> = vec![[0.5, 0.5]; 100];
        h.push_frames(&new_dc);
        let out = h.fill_f32(100, 0);
        let b0 = biquad_coeffs(48_000.0, 31.0, 12.0, EQ_Q).b0;
        assert!(
            (out[0] - b0 * 0.5).abs() < 1e-6,
            "first sample after flush must start from cleared state: got {}, expected {}",
            out[0],
            b0 * 0.5
        );
        assert!(out.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn mono_and_multichannel_device_outputs_are_handled() {
        let mut h = Harness::new(1000, 100);
        h.start(1, 1, 1, 0, 1000, 2, 1.0);
        h.push_frames(&[[0.5, 0.25], [0.5, 0.25]]);
        h.end(1, 2);
        let mut mono = [0.0f32; 4];
        h.core.fill(&mut mono, 1, 0);
        assert_eq!(mono, [0.375, 0.375, 0.0, 0.0]);
        let mut h = Harness::new(1000, 100);
        h.start(1, 1, 1, 0, 1000, 2, 1.0);
        h.push_frames(&[[0.5, 0.25], [0.5, 0.25]]);
        h.end(1, 2);
        let mut six = [9.0f32; 6];
        h.core.fill(&mut six, 6, 0);
        assert_eq!(six, [0.5, 0.25, 0.0, 0.0, 0.0, 0.0]);
    }
}
