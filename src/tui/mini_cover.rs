//! Kitty mini cover layer for the bottom transport bar (4x2 cell artwork).
//!
//! The transport bar still paints its single-colour placeholder underneath;
//! this layer places the real cover as a Kitty image on top of it (z = 0) when
//! the backend is Kitty and artwork is available. Non-Kitty backends, missing
//! artwork and decode failures simply leave the placeholder visible.
//!
//! Reuses the existing async cover pipeline: a dedicated worker owns a
//! CoverCache and runs load_cover_result for each request, while the UI thread
//! drives a CoverRequestTracker so stale results (previous track / size) are
//! dropped. Contract:
//! - Fixed owned image id = session_id_base() + 0xA000 (distinct from the
//!   cover span, the background layer and the picker preview layer).
//! - Only that image id is ever deleted; d=A is never emitted.
//! - Unchanged key (cover + px size + rect) writes 0 bytes.
//! - Switching tracks / rect deletes the old owned image before uploading the
//!   new one; an inactive want (no cover / no rect / non-Kitty) deletes it.
//! - Errors never panic and are reported once per cover/size; the placeholder
//!   stays and the bad cover is not re-requested while it remains selected.
//! - clear_own is idempotent; Drop performs no IO.

#![allow(dead_code)]

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use ratatui::layout::Rect;

use crate::config::GraphicsConfig;
use crate::core::CoverRef;
use crate::graphics::{
    kitty_delete_image, kitty_upload_png, load_cover_result, session_id_base, CoverArt, CoverCache,
    CoverCacheStats, CoverId, CoverRequest, CoverRequestTracker, CoverResult, EncodedCover,
    Protocol,
};

/// Offset above the cover id span (0x8000) reserved for the mini cover layer.
pub const MINI_COVER_ID_OFFSET: u32 = 0xA000;
/// Fixed Kitty z layer for the mini cover (above cells; the placeholder is
/// simply painted underneath).
pub const MINI_COVER_Z: i32 = 0;
/// Upper clamp for the requested pixel size (matches the cover encoder limit).
const MAX_MINI_COVER_PX: u32 = 4096;

/// What the transport bar wants this frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MiniCoverWant {
    /// Cover reference of the current track (None / CoverRef::None = no cover).
    pub source: Option<CoverRef>,
    /// Transport-bar cover rectangle (None or zero-size = hidden).
    pub rect: Option<Rect>,
}

/// What one sync call did to the terminal image layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiniCoverEvent {
    /// Backend is not Kitty: nothing is read or written.
    Unsupported,
    /// Nothing wanted and nothing placed (idempotent no-op).
    Unchanged,
    /// A decode for the wanted cover/size is in flight; bytes may be nonzero
    /// when the previous owned image was deleted in the same call.
    Loading,
    /// The wanted cover is already on screen: zero bytes written.
    Reused,
    /// A new image was uploaded (no old placement existed).
    Placed,
    /// The old owned image was deleted, then a new one uploaded.
    Replaced,
    /// The owned image was deleted because the want became inactive or changed
    /// before the new artwork was ready.
    Deleted,
    /// The current cover failed to read/decode; any old image was removed and
    /// the placeholder should stay visible.
    Failed,
}

/// High-level pipeline state (useful for callers/diagnostics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiniCoverState {
    /// Backend is not Kitty.
    Unsupported,
    /// No usable want (no cover / no rect).
    Hidden,
    /// Decode/encode in flight.
    Loading,
    /// Artwork for the current want is placed on screen.
    Ready,
    /// Read/decode failure for the current cover.
    Failed,
}

/// Result of one MiniCoverEngine::sync call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiniCoverOutcome {
    /// What happened to the terminal image layer this call.
    pub outcome: MiniCoverEvent,
    /// Coarse pipeline state after this call.
    pub state: MiniCoverState,
    /// True when the real mini cover image is on screen for the current want
    /// (state == Ready). The caller can keep the placeholder painted beneath.
    pub active: bool,
    /// True when the artwork was served from the CoverCache without a fresh
    /// decode/encode.
    pub cached: bool,
    /// Bytes written to the output sink by this call.
    pub bytes: u64,
    /// One-shot error message (reported once per cover/size).
    pub error: Option<String>,
}

struct MiniCoverMessage {
    result: CoverResult,
    stats: CoverCacheStats,
    cached_entries: usize,
    cached: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MiniPlacementKey {
    cover_id: CoverId,
    px_w: u32,
    px_h: u32,
    x: u16,
    y: u16,
    cols: u16,
    rows: u16,
    backend: Protocol,
}

struct MiniPlacement {
    key: MiniPlacementKey,
    placement_id: u32,
}

struct Parts {
    event: MiniCoverEvent,
    state: MiniCoverState,
    error: Option<String>,
    cached: bool,
}

impl Parts {
    fn new(event: MiniCoverEvent, state: MiniCoverState) -> Self {
        Self {
            event,
            state,
            error: None,
            cached: false,
        }
    }

    fn with_error(event: MiniCoverEvent, state: MiniCoverState, error: String) -> Self {
        Self {
            event,
            state,
            error: Some(error),
            cached: false,
        }
    }

    fn cached(mut self, cached: bool) -> Self {
        self.cached = cached;
        self
    }
}

struct Counting<'a, W: Write> {
    inner: &'a mut W,
    count: u64,
}

impl<W: Write> Write for Counting<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.count += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Kitty mini cover layer for the transport bar.
///
/// Dropping the engine writes no IO; the caller calls clear_own on exit.
pub struct MiniCoverEngine {
    proto: Protocol,
    cell_w: u16,
    cell_h: u16,
    image_id: u32,
    next_placement_id: u32,
    tx: Option<Sender<CoverRequest>>,
    rx: Receiver<MiniCoverMessage>,
    tracker: CoverRequestTracker,
    art: Option<CoverArt>,
    art_key: Option<(CoverId, u32, u32, Protocol)>,
    art_cached: bool,
    placed: Option<MiniPlacement>,
    failed_key: Option<(CoverId, u32, u32, Protocol)>,
    reported: Option<(CoverId, u32, u32, Protocol)>,
    state: MiniCoverState,
    cache_stats: CoverCacheStats,
    cache_entries: usize,
    last_outcome: MiniCoverEvent,
    bytes_written: u64,
}

impl MiniCoverEngine {
    /// Production constructor. Image id = session_id_base() + 0xA000.
    pub fn new(proto: Protocol, cell_w: u16, cell_h: u16) -> Self {
        let image_id = session_id_base()
            .wrapping_add(MINI_COVER_ID_OFFSET)
            .max(1);
        Self::with_image_id(proto, cell_w, cell_h, image_id)
    }

    /// Explicit image id (tests / custom namespaces).
    pub fn with_image_id(proto: Protocol, cell_w: u16, cell_h: u16, image_id: u32) -> Self {
        let (tx, rx) = if proto == Protocol::Kitty {
            spawn_worker()
        } else {
            let (_tx, rx) = mpsc::channel::<MiniCoverMessage>();
            (None, rx)
        };
        Self {
            proto,
            cell_w: cell_w.max(1),
            cell_h: cell_h.max(1),
            image_id: image_id.max(1),
            next_placement_id: 1,
            tx,
            rx,
            tracker: CoverRequestTracker::new(),
            art: None,
            art_key: None,
            art_cached: false,
            placed: None,
            failed_key: None,
            reported: None,
            state: MiniCoverState::Hidden,
            cache_stats: CoverCacheStats::default(),
            cache_entries: 0,
            last_outcome: MiniCoverEvent::Unchanged,
            bytes_written: 0,
        }
    }

    pub fn image_id(&self) -> u32 {
        self.image_id
    }

    pub fn has_placement(&self) -> bool {
        self.placed.is_some()
    }

    pub fn placed_rect(&self) -> Option<Rect> {
        self.placed
            .as_ref()
            .map(|placed| Rect::new(placed.key.x, placed.key.y, placed.key.cols, placed.key.rows))
    }

    pub fn current_placement_id(&self) -> Option<u32> {
        self.placed.as_ref().map(|placed| placed.placement_id)
    }

    pub fn state(&self) -> MiniCoverState {
        self.state
    }

    pub fn last_outcome(&self) -> MiniCoverEvent {
        self.last_outcome
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Worker-side CoverCache stats as of the latest accepted result.
    pub fn cache_stats(&self) -> CoverCacheStats {
        self.cache_stats
    }

    /// Number of encoded entries in the worker CoverCache.
    pub fn cached_len(&self) -> usize {
        self.cache_entries
    }

    /// Terminal cell size changed: keys include pixel size, so the next sync
    /// re-requests / re-places at the new size automatically.
    pub fn on_resize(&mut self, cell_w: u16, cell_h: u16) {
        self.cell_w = cell_w.max(1);
        self.cell_h = cell_h.max(1);
    }

    /// Per-frame sync. Call on every frame; unchanged targets write 0 bytes.
    pub fn sync<W: Write>(
        &mut self,
        out: &mut W,
        want: &MiniCoverWant,
        _now: Instant,
    ) -> io::Result<MiniCoverOutcome> {
        let mut sink = Counting {
            inner: out,
            count: 0,
        };
        let parts = self.sync_inner(&mut sink, want)?;
        let bytes = sink.count;
        self.bytes_written = self.bytes_written.saturating_add(bytes);
        self.last_outcome = parts.event;
        self.state = parts.state;
        Ok(MiniCoverOutcome {
            outcome: parts.event,
            state: parts.state,
            active: parts.state == MiniCoverState::Ready,
            cached: parts.cached,
            bytes,
            error: parts.error,
        })
    }

    /// Remove the owned image (if any); idempotent, never sends d=A.
    pub fn clear_own<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        self.tracker.cancel();
        self.art = None;
        self.art_key = None;
        self.art_cached = false;
        self.failed_key = None;
        self.reported = None;
        self.delete_placed(out)?;
        if self.state == MiniCoverState::Ready {
            self.state = MiniCoverState::Hidden;
        }
        Ok(())
    }

    fn sync_inner<W: Write>(
        &mut self,
        out: &mut W,
        want: &MiniCoverWant,
    ) -> io::Result<Parts> {
        if self.proto != Protocol::Kitty {
            self.tracker.cancel();
            self.art = None;
            self.art_key = None;
            self.art_cached = false;
            self.failed_key = None;
            self.reported = None;
            self.delete_placed(out)?;
            return Ok(Parts::new(
                MiniCoverEvent::Unsupported,
                MiniCoverState::Unsupported,
            ));
        }

        let rect = want.rect.filter(|rect| rect.width > 0 && rect.height > 0);
        let source = want.source.clone().filter(|cover| !cover.is_none());
        let (Some(rect), Some(source)) = (rect, source) else {
            // Inactive want: cancel in-flight work, forget the artwork and
            // remove any owned image.
            self.tracker.cancel();
            self.art = None;
            self.art_key = None;
            self.art_cached = false;
            self.failed_key = None;
            self.reported = None;
            let had = self.placed.is_some();
            if had {
                self.delete_placed(out)?;
            }
            return Ok(Parts::new(
                if had {
                    MiniCoverEvent::Deleted
                } else {
                    MiniCoverEvent::Unchanged
                },
                MiniCoverState::Hidden,
            ));
        };

        let cover_id = CoverId::from_cover_ref(&source);
        let (px_w, px_h) = mini_px(rect, self.cell_w, self.cell_h);
        let backend = Protocol::Kitty;
        let wanted = (cover_id, px_w, px_h, backend);
        let mut error: Option<String> = None;

        let art_ready = self.art_key == Some(wanted) && self.art.is_some();
        if !art_ready {
            let pending = self
                .tracker
                .current()
                .map(|request| {
                    request.cover_id == cover_id
                        && request.px_w == px_w
                        && request.px_h == px_h
                        && request.backend == backend
                })
                .unwrap_or(false);
            if !pending && self.failed_key != Some(wanted) {
                self.art = None;
                self.art_key = None;
                self.art_cached = false;
                if let Some(request) = self.tracker.request_if_needed(
                    cover_id,
                    source.clone(),
                    px_w,
                    px_h,
                    backend,
                ) {
                    let sent = match &self.tx {
                        Some(tx) => tx.send(request).is_ok(),
                        None => false,
                    };
                    if !sent {
                        self.tx = None;
                        self.tracker.cancel();
                        self.failed_key = Some(wanted);
                        if self.reported != Some(wanted) {
                            self.reported = Some(wanted);
                            error = Some("mini cover worker unavailable".to_string());
                        }
                    }
                }
            }
        }

        // Collect finished worker work; the tracker drops stale generations
        // (previous track, previous pixel size, cancelled wants).
        while let Ok(message) = self.rx.try_recv() {
            self.cache_stats = message.stats;
            self.cache_entries = message.cached_entries;
            let Some(result) = self.tracker.accept(message.result) else {
                continue;
            };
            let key = (result.cover_id, result.px_w, result.px_h, result.backend);
            match result.outcome {
                Ok(art) => {
                    self.art_key = Some(key);
                    self.art = Some(art);
                    self.art_cached = message.cached;
                    self.failed_key = None;
                    self.reported = None;
                }
                Err(failure) => {
                    self.art = None;
                    self.art_key = None;
                    self.art_cached = false;
                    self.failed_key = Some(key);
                    if self.reported != Some(key) {
                        self.reported = Some(key);
                        error = Some(failure.to_string());
                    }
                }
            }
        }

        let placement_key = MiniPlacementKey {
            cover_id,
            px_w,
            px_h,
            x: rect.x,
            y: rect.y,
            cols: rect.width,
            rows: rect.height,
            backend,
        };
        let encoded: Option<Arc<EncodedCover>> =
            match (&self.art, self.art_key == Some(wanted)) {
                (Some(art), true) => Some(art.encoded.clone()),
                _ => None,
            };
        let Some(encoded) = encoded else {
            // Not ready: remove any placement belonging to a previous
            // track/size so a stale cover never lingers while decoding.
            if self.placed.is_some() {
                self.delete_placed(out)?;
            }
            if let Some(message) = error {
                return Ok(Parts::with_error(
                    MiniCoverEvent::Failed,
                    MiniCoverState::Failed,
                    message,
                ));
            }
            if self.failed_key == Some(wanted) {
                return Ok(Parts::new(MiniCoverEvent::Failed, MiniCoverState::Failed));
            }
            return Ok(Parts::new(MiniCoverEvent::Loading, MiniCoverState::Loading));
        };
        let EncodedCover::Png(png) = encoded.as_ref() else {
            // Defensive: this layer only requests Kitty PNGs.
            self.delete_placed(out)?;
            self.failed_key = Some(wanted);
            let mut parts = Parts::new(MiniCoverEvent::Failed, MiniCoverState::Failed);
            if self.reported != Some(wanted) {
                self.reported = Some(wanted);
                parts.error = Some("mini cover payload is not a PNG".to_string());
            }
            return Ok(parts);
        };

        if self
            .placed
            .as_ref()
            .map(|placed| placed.key == placement_key)
            .unwrap_or(false)
        {
            return Ok(
                Parts::new(MiniCoverEvent::Reused, MiniCoverState::Ready).cached(self.art_cached)
            );
        }

        let had_old = self.placed.is_some();
        if had_old {
            self.delete_placed(out)?;
        }
        let placement_id = self.alloc_placement_id();
        kitty_upload_png(
            out,
            rect,
            self.image_id,
            placement_id,
            png.as_slice(),
            Some(MINI_COVER_Z),
        )?;
        out.flush()?;
        self.placed = Some(MiniPlacement {
            key: placement_key,
            placement_id,
        });
        let event = if had_old {
            MiniCoverEvent::Replaced
        } else {
            MiniCoverEvent::Placed
        };
        Ok(Parts::new(event, MiniCoverState::Ready).cached(self.art_cached))
    }

    fn delete_placed<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if self.placed.take().is_some() {
            kitty_delete_image(out, self.image_id)?;
            out.flush()?;
        }
        Ok(())
    }

    fn alloc_placement_id(&mut self) -> u32 {
        let id = self.next_placement_id.max(1);
        self.next_placement_id = id.wrapping_add(1).max(1);
        id
    }
}

fn spawn_worker() -> (Option<Sender<CoverRequest>>, Receiver<MiniCoverMessage>) {
    let (req_tx, req_rx) = mpsc::channel::<CoverRequest>();
    let (res_tx, res_rx) = mpsc::channel::<MiniCoverMessage>();
    let handle = thread::Builder::new()
        .name("ymp-mini-cover".to_string())
        .spawn(move || {
            let mut cache = CoverCache::from_config(&GraphicsConfig::default());
            while let Ok(request) = req_rx.recv() {
                let before = cache.stats();
                let result = load_cover_result(&request, &mut cache);
                let stats = cache.stats();
                let cached = stats.decoded_hits > before.decoded_hits
                    || stats.encoded_hits > before.encoded_hits;
                let message = MiniCoverMessage {
                    result,
                    stats,
                    cached_entries: cache.encoded_len(),
                    cached,
                };
                if res_tx.send(message).is_err() {
                    break;
                }
            }
        });
    let tx = if handle.is_ok() { Some(req_tx) } else { None };
    (tx, res_rx)
}

/// Pixel size requested for the mini cover: cells x cell pixels, at least 1
/// and clamped to MAX_MINI_COVER_PX per edge.
fn mini_px(rect: Rect, cell_w: u16, cell_h: u16) -> (u32, u32) {
    let cw = cell_w.max(1) as u32;
    let ch = cell_h.max(1) as u32;
    let px_w = (rect.width as u32)
        .saturating_mul(cw)
        .clamp(1, MAX_MINI_COVER_PX);
    let px_h = (rect.height as u32)
        .saturating_mul(ch)
        .clamp(1, MAX_MINI_COVER_PX);
    (px_w, px_h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use image::{GenericImageView, Rgb, RgbImage};
    use std::path::Path;
    use std::time::Duration;

    const TEST_ID: u32 = 7777;

    fn write_png(path: &Path, width: u32, height: u32, rgb: [u8; 3]) {
        let img = RgbImage::from_pixel(width, height, Rgb(rgb));
        img.save(path).expect("write test png");
    }

    fn want(cover: Option<CoverRef>, rect: Option<Rect>) -> MiniCoverWant {
        MiniCoverWant {
            source: cover,
            rect,
        }
    }

    fn sync_vec(
        engine: &mut MiniCoverEngine,
        want: &MiniCoverWant,
    ) -> (Vec<u8>, MiniCoverOutcome) {
        let mut buf = Vec::new();
        let out = engine
            .sync(&mut buf, want, Instant::now())
            .expect("sync must not fail on Vec sink");
        (buf, out)
    }

    /// Poll frames until the cover is ready (or failed), accumulating bytes.
    fn wait_settled(
        engine: &mut MiniCoverEngine,
        want: &MiniCoverWant,
    ) -> (Vec<u8>, MiniCoverOutcome) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut all = Vec::new();
        loop {
            let (buf, out) = sync_vec(engine, want);
            all.extend_from_slice(&buf);
            if matches!(out.state, MiniCoverState::Ready | MiniCoverState::Failed) {
                return (all, out);
            }
            assert!(Instant::now() < deadline, "timed out waiting for mini cover: {out:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn delete_bytes() -> Vec<u8> {
        format!("\x1b_Ga=d,d=i,i={TEST_ID}\x1b\\").into_bytes()
    }

    /// Decode every Kitty transmit chunk group into PNG payload bytes.
    fn kitty_uploads(output: &[u8]) -> Vec<Vec<u8>> {
        let mut uploads = Vec::new();
        let mut b64 = Vec::new();
        let mut i = 0usize;
        while i < output.len() {
            let Some(rel) = output[i..].windows(3).position(|w| w == b"\x1b_G") else {
                break;
            };
            let start = i + rel + 3;
            let Some(st_rel) = output[start..].windows(2).position(|w| w == b"\x1b\\") else {
                break;
            };
            let chunk = &output[start..start + st_rel];
            i = start + st_rel + 2;
            if let Some(semi) = chunk.iter().position(|&b| b == b';') {
                let control = &chunk[..semi];
                b64.extend_from_slice(&chunk[semi + 1..]);
                if control.windows(3).any(|w| w == b"m=0") {
                    uploads.push(STANDARD.decode(&b64).unwrap_or_default());
                    b64.clear();
                }
            }
        }
        uploads
    }

    fn decode_upload(bytes: &[u8]) -> image::DynamicImage {
        let uploads = kitty_uploads(bytes);
        assert_eq!(uploads.len(), 1, "expected exactly one Kitty upload");
        image::load_from_memory(&uploads[0]).expect("upload payload must be a PNG")
    }

    #[test]
    fn image_id_offsets_do_not_collide_with_cover_background_or_preview() {
        let base = session_id_base();
        let engine = MiniCoverEngine::new(Protocol::Kitty, 8, 17);
        let id = engine.image_id();
        assert_eq!(id, base.wrapping_add(0xA000).max(1));
        assert!(!(base..base.saturating_add(0x8000)).contains(&id));
        assert_ne!(id, base.wrapping_add(0x8000).wrapping_add(1));
        assert_ne!(id, base.wrapping_add(0x9000).max(1));
    }

    #[test]
    fn kitty_uploads_reuses_and_switches_tracks_and_rects() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        write_png(&a, 32, 32, [255, 0, 0]);
        write_png(&b, 32, 32, [0, 0, 255]);
        let cover_a = CoverRef::loose(a.clone());
        let cover_b = CoverRef::loose(b.clone());
        let rect = Rect::new(2, 10, 4, 2);

        let mut engine = MiniCoverEngine::with_image_id(Protocol::Kitty, 16, 32, TEST_ID);
        let wa = want(Some(cover_a.clone()), Some(rect));
        let (bytes, out) = wait_settled(&mut engine, &wa);
        assert_eq!(out.outcome, MiniCoverEvent::Placed);
        assert_eq!(out.state, MiniCoverState::Ready);
        assert!(out.active);
        assert!(!out.cached);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains("\x1b[11;3H"), "positioned at rect: {text:?}");
        assert!(
            text.contains(&format!("i={TEST_ID},p=1,C=1,c=4,r=2,q=2,z=0,m=0;")),
            "header: {text:?}"
        );
        assert!(!text.contains("d=A"));
        let img = decode_upload(&bytes);
        assert_eq!(img.dimensions(), (64, 64));
        assert_eq!(img.to_rgb8().get_pixel(8, 8).0, [255, 0, 0]);
        assert_eq!(engine.current_placement_id(), Some(1));
        assert_eq!(engine.placed_rect(), Some(rect));

        // Steady state: zero bytes, Reused.
        let (bytes, out) = sync_vec(&mut engine, &wa);
        assert!(bytes.is_empty(), "unchanged frame must write 0 bytes");
        assert_eq!(out.outcome, MiniCoverEvent::Reused);
        assert!(out.active);
        assert_eq!(out.bytes, 0);

        // Switch track: delete old own id first, then upload the new cover.
        let wb = want(Some(cover_b.clone()), Some(rect));
        let (del, out) = sync_vec(&mut engine, &wb);
        assert_eq!(out.outcome, MiniCoverEvent::Loading);
        assert_eq!(out.state, MiniCoverState::Loading);
        assert!(!out.active);
        assert_eq!(del, delete_bytes(), "old cover removed before new decode");
        let (up, out) = wait_settled(&mut engine, &wb);
        assert_eq!(out.outcome, MiniCoverEvent::Placed);
        assert!(out.active);
        let text = String::from_utf8_lossy(&up).into_owned();
        assert!(text.contains("i=7777,p=2,C=1,c=4,r=2,q=2,z=0,m=0;"), "{text:?}");
        assert!(!text.contains("a=d"));
        let img = decode_upload(&up);
        assert_eq!(img.to_rgb8().get_pixel(4, 4).0, [0, 0, 255]);

        // Change rect (new pixel size): delete old, decode, upload at new geometry.
        let bigger = Rect::new(5, 12, 4, 3);
        let wbig = want(Some(cover_b.clone()), Some(bigger));
        let (del, out) = sync_vec(&mut engine, &wbig);
        assert_eq!(out.outcome, MiniCoverEvent::Loading);
        assert_eq!(del, delete_bytes());
        let (up, out) = wait_settled(&mut engine, &wbig);
        assert_eq!(out.outcome, MiniCoverEvent::Placed);
        let text = String::from_utf8_lossy(&up).into_owned();
        assert!(text.contains("\x1b[13;6H"), "{text:?}");
        assert!(text.contains("i=7777,p=3,C=1,c=4,r=3,q=2,z=0,m=0;"), "{text:?}");
        assert!(!text.contains("a=d"));
        let img = decode_upload(&up);
        assert_eq!(img.dimensions(), (64, 96));

        // Move rect without changing pixel size: same cached art, delete then upload in one sync.
        let moved = Rect::new(8, 12, 4, 3);
        let wmoved = want(Some(cover_b.clone()), Some(moved));
        let (bytes, out) = sync_vec(&mut engine, &wmoved);
        assert_eq!(out.outcome, MiniCoverEvent::Replaced);
        assert!(out.cached);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.starts_with(&String::from_utf8(delete_bytes()).unwrap()));
        assert!(text.contains("p=4,C=1,c=4,r=3,q=2,z=0"), "{text:?}");
        assert!(text.find("a=d").unwrap() < text.find("a=T").unwrap());
        assert!(!text.contains("d=A"));

        // Cancel want: delete own id; repeated None/Hidden stays quiet.
        let hidden = want(None, None);
        let (bytes, out) = sync_vec(&mut engine, &hidden);
        assert_eq!(out.outcome, MiniCoverEvent::Deleted);
        assert_eq!(out.state, MiniCoverState::Hidden);
        assert!(!out.active);
        assert_eq!(bytes, delete_bytes());
        assert!(!String::from_utf8_lossy(&bytes).contains("d=A"));
        let (bytes, out) = sync_vec(&mut engine, &hidden);
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, MiniCoverEvent::Unchanged);
        assert!(!out.active);

        // Cover disabled (source present, rect None) behaves like hidden.
        let (_, out) = wait_settled(&mut engine, &wa);
        assert!(out.active);
        let disabled = want(Some(cover_a.clone()), None);
        let (bytes, out) = sync_vec(&mut engine, &disabled);
        assert_eq!(out.outcome, MiniCoverEvent::Deleted);
        assert_eq!(bytes, delete_bytes());

        // clear_own is idempotent.
        let (_, out) = wait_settled(&mut engine, &wa);
        assert!(out.active);
        let mut buf = Vec::new();
        engine.clear_own(&mut buf).unwrap();
        assert_eq!(buf, delete_bytes());
        assert!(!engine.has_placement());
        buf.clear();
        engine.clear_own(&mut buf).unwrap();
        assert!(buf.is_empty());
        engine.clear_own(&mut buf).unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn non_kitty_backends_write_nothing_and_stay_inactive() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        write_png(&a, 16, 16, [1, 2, 3]);
        let w = want(
            Some(CoverRef::loose(a)),
            Some(Rect::new(2, 10, 4, 2)),
        );
        for proto in [Protocol::Blocks, Protocol::Iterm2, Protocol::Off] {
            let mut engine = MiniCoverEngine::with_image_id(proto, 16, 32, TEST_ID);
            for _ in 0..3 {
                let (bytes, out) = sync_vec(&mut engine, &w);
                assert!(bytes.is_empty(), "non-Kitty writes no bytes ({proto:?})");
                assert_eq!(out.outcome, MiniCoverEvent::Unsupported);
                assert_eq!(out.state, MiniCoverState::Unsupported);
                assert!(!out.active);
                assert!(!engine.has_placement());
            }
            assert_eq!(engine.cache_stats().decoded_hits, 0);
            assert_eq!(engine.cached_len(), 0);
            let mut buf = Vec::new();
            engine.clear_own(&mut buf).unwrap();
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn returning_to_a_previous_cover_hits_the_cover_cache() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        write_png(&a, 32, 32, [255, 0, 0]);
        write_png(&b, 32, 32, [0, 0, 255]);
        let cover_a = CoverRef::loose(a);
        let cover_b = CoverRef::loose(b);
        let rect = Rect::new(2, 10, 4, 2);
        let wa = want(Some(cover_a), Some(rect));
        let wb = want(Some(cover_b), Some(rect));
        let mut engine = MiniCoverEngine::with_image_id(Protocol::Kitty, 16, 32, TEST_ID);

        let (_, out) = wait_settled(&mut engine, &wa);
        assert!(out.active);
        assert!(!out.cached);
        assert_eq!(engine.cache_stats().encodes, 1);
        assert_eq!(engine.cache_stats().decoded_misses, 1);

        let (_, out) = wait_settled(&mut engine, &wb);
        assert!(out.active);
        assert!(!out.cached);
        assert_eq!(engine.cache_stats().encodes, 2);
        assert_eq!(engine.cache_stats().decoded_misses, 2);

        // Back to A: delete B then upload A from cache, no new encode/decode misses.
        let (del, out) = sync_vec(&mut engine, &wa);
        assert_eq!(out.outcome, MiniCoverEvent::Loading);
        assert_eq!(del, delete_bytes());
        let (up, out) = wait_settled(&mut engine, &wa);
        assert_eq!(out.outcome, MiniCoverEvent::Placed);
        assert!(out.active);
        assert!(out.cached, "returning to A must be a cache hit");
        assert_eq!(engine.cache_stats().encodes, 2, "no new encode for cache hit");
        assert_eq!(engine.cache_stats().decoded_misses, 2);
        assert!(engine.cache_stats().decoded_hits >= 1);
        assert!(engine.cache_stats().encoded_hits >= 1);
        assert!(engine.cached_len() >= 2);
        let img = decode_upload(&up);
        assert_eq!(img.to_rgb8().get_pixel(4, 4).0, [255, 0, 0]);

        // Steady state stays zero bytes and cached.
        let (bytes, out) = sync_vec(&mut engine, &wa);
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, MiniCoverEvent::Reused);
        assert!(out.cached);
    }

    #[test]
    fn invalid_cover_never_panics_stays_inactive_and_reports_once() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.png");
        write_png(&good, 16, 16, [9, 9, 9]);
        let missing = dir.path().join("missing.png");
        let corrupt = dir.path().join("corrupt.png");
        std::fs::write(&corrupt, b"not an image").unwrap();
        let rect = Rect::new(2, 10, 4, 2);
        let mut engine = MiniCoverEngine::with_image_id(Protocol::Kitty, 16, 32, TEST_ID);

        // Missing file: fails once, inactive, no upload bytes, no panic.
        let wm = want(Some(CoverRef::loose(missing)), Some(rect));
        let (bytes, out) = wait_settled(&mut engine, &wm);
        assert_eq!(out.outcome, MiniCoverEvent::Failed);
        assert_eq!(out.state, MiniCoverState::Failed);
        assert!(!out.active);
        assert!(out.error.is_some(), "first failure reports an error: {out:?}");
        assert!(!String::from_utf8_lossy(&bytes).contains("a=T"));
        assert!(!engine.has_placement());
        for _ in 0..3 {
            let (bytes, out) = sync_vec(&mut engine, &wm);
            assert!(bytes.is_empty(), "failed cover must not re-request or write");
            assert_eq!(out.outcome, MiniCoverEvent::Failed);
            assert!(!out.active);
            assert!(out.error.is_none(), "error must be reported only once");
        }
        assert_eq!(engine.cache_stats().decoded_misses, 0, "missing file fails before decoding");
        assert_eq!(engine.cache_stats().encodes, 0);

        // Corrupt bytes: same behaviour.
        let wc = want(Some(CoverRef::loose(corrupt)), Some(rect));
        let (bytes, out) = wait_settled(&mut engine, &wc);
        assert_eq!(out.outcome, MiniCoverEvent::Failed);
        assert!(!out.active);
        assert!(out.error.is_some());
        assert!(!String::from_utf8_lossy(&bytes).contains("a=T"));
        let (bytes, out) = sync_vec(&mut engine, &wc);
        assert!(bytes.is_empty());
        assert!(out.error.is_none());

        // A good cover still works afterwards; switching to a bad one removes
        // the old image before failing (placeholder returns).
        let wg = want(Some(CoverRef::loose(good)), Some(rect));
        let (_, out) = wait_settled(&mut engine, &wg);
        assert!(out.active);
        assert!(engine.has_placement());
        let (bytes, out) = sync_vec(&mut engine, &wm);
        assert_eq!(out.outcome, MiniCoverEvent::Loading);
        assert_eq!(bytes, delete_bytes(), "old cover deleted on track change");
        let (bytes, out) = wait_settled(&mut engine, &wm);
        assert_eq!(out.outcome, MiniCoverEvent::Failed);
        assert!(!out.active);
        assert!(!engine.has_placement());
        assert!(!String::from_utf8_lossy(&bytes).contains("a=T"));
    }

    #[test]
    fn stale_results_for_a_previous_track_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let slow = dir.path().join("slow.png");
        let fast = dir.path().join("fast.png");
        // Large PNG to keep the worker busy while the track changes.
        write_png(&slow, 700, 700, [255, 0, 0]);
        write_png(&fast, 16, 16, [0, 0, 255]);
        let rect = Rect::new(2, 10, 4, 2);
        let w_slow = want(Some(CoverRef::loose(slow)), Some(rect));
        let w_fast = want(Some(CoverRef::loose(fast)), Some(rect));
        let mut engine = MiniCoverEngine::with_image_id(Protocol::Kitty, 16, 32, TEST_ID);

        let (bytes, out) = sync_vec(&mut engine, &w_slow);
        assert_eq!(out.outcome, MiniCoverEvent::Loading);
        assert!(bytes.is_empty());
        let (bytes, out) = sync_vec(&mut engine, &w_fast);
        assert_eq!(out.outcome, MiniCoverEvent::Loading);
        assert!(bytes.is_empty());

        let (bytes, out) = wait_settled(&mut engine, &w_fast);
        assert_eq!(out.outcome, MiniCoverEvent::Placed);
        assert!(out.active);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert_eq!(text.matches("a=T").count(), 1, "only the fast cover uploads: {text:?}");
        let img = decode_upload(&bytes);
        assert_eq!(img.to_rgb8().get_pixel(4, 4).0, [0, 0, 255]);
        assert_eq!(engine.placed_rect(), Some(rect));
    }
}

