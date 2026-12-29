//! Async Kitty preview layer for the mini yazi-style picker (the small
//! in-settings upload panel; reusable by any other picker with a preview
//! column).
//!
//! Contract:
//! - Only the Kitty graphics protocol is driven. Every other backend returns
//!   Unsupported and writes zero bytes (the caller falls back to the
//!   half-block preview).
//! - The layer owns exactly one fixed image id (session_id_base() + 0x9000)
//!   and an increasing placement id. It never sends d=A; it only ever deletes
//!   its own image id.
//! - sync is called on every frame. While the wanted key (path + file
//!   fingerprint + target pixel size + rect) is unchanged it writes zero
//!   bytes.
//! - Decoding, resizing and PNG encoding happen on a dedicated worker thread.
//!   The UI thread only uploads already-encoded PNGs. Results for an older
//!   selection (stale generation) are dropped so a slow decode can never paint
//!   over a newer selection.
//! - The most recent encoded PNGs (8) are cached so returning to a previously
//!   previewed file at the same pixel size is an immediate cache hit with no
//!   decode.
//! - Read/decode errors clear any old placement, never panic, and are reported
//!   once per failing source file/version (missing files are retried only when
//!   the fingerprint changes, e.g. the file appears or is edited).

#![allow(dead_code)]

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Instant, UNIX_EPOCH};

use image::imageops::FilterType;
use image::ImageFormat;
use ratatui::layout::Rect;

use crate::graphics::{kitty_delete_image, kitty_upload_png, session_id_base, Protocol};

/// Offset above the cover id span (0x8000) reserved for the picker preview.
pub const PICKER_PREVIEW_ID_OFFSET: u32 = 0x9000;
/// Fixed Kitty z layer for the preview: above text/cells, no negative-z
/// dependency (the preview area never has text painted over it).
pub const PICKER_PREVIEW_Z: i32 = 0;
/// Largest edge (in pixels) of an encoded preview; larger targets are scaled
/// down proportionally to protect memory/bandwidth.
pub const MAX_PREVIEW_PX: u32 = 1024;
/// Number of encoded PNG thumbnails kept for zero-decode cache hits.
pub const PREVIEW_CACHE_CAPACITY: usize = 8;
/// Number of failed keys remembered so a bad file is reported only once.
const FAILED_KEY_CAPACITY: usize = 32;

/// What the caller wants on screen this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerPreviewWant {
    /// Image file to preview.
    pub source: PathBuf,
    /// Terminal-cell rectangle the image should fill (zero width/height means
    /// "no preview").
    pub rect: Rect,
}

/// What one sync call did to the terminal image layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerPreviewEvent {
    /// Backend is not Kitty: nothing is read, decoded or written.
    Unsupported,
    /// Nothing wanted and nothing placed (idempotent no-op), zero bytes.
    Unchanged,
    /// A decode for the wanted key is in flight, zero or more bytes (bytes may
    /// be nonzero when an old placement was deleted in the same call).
    Loading,
    /// The wanted key is already on screen: zero bytes written.
    Reused,
    /// A new image was uploaded (no old placement existed).
    Placed,
    /// The old owned image was deleted first, then the new image was uploaded.
    Replaced,
    /// The owned image was deleted (want cleared, zero-area rect, or a new
    /// selection removed the previous image before its decode finished).
    Deleted,
    /// The current key failed to read/decode; any old placement was removed.
    Failed,
}

/// Result of one PickerPreviewEngine::sync call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerPreviewOutcome {
    /// What happened to the terminal image layer this call.
    pub outcome: PickerPreviewEvent,
    /// Bytes written to the output sink by this call (0 on steady state).
    pub bytes: u64,
    /// One-shot error message (reported once per failing key, for toasts).
    pub error: Option<String>,
    /// True when the PNG for the current key came from the encoded-PNG cache
    /// (no fresh decode of the source file).
    pub cached: bool,
    /// Number of encoded PNGs currently held in the engine cache.
    pub cache_len: usize,
}

/// Read-only cache/worker counters, mainly for tests and diagnostics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PickerPreviewCacheStats {
    /// Decode jobs handed to the worker thread (cache misses).
    pub decodes: u64,
    /// Uploads served directly from the encoded-PNG cache.
    pub cache_hits: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    mtime_secs: Option<u64>,
    mtime_nanos: Option<u32>,
}

/// Cache key: path + file fingerprint (size + mtime) + target pixel size.
/// A missing/unreadable file falls back to fingerprint = None; the worker
/// then reports the IO error (and the key changes to Some if the file later
/// appears).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewCacheKey {
    path: PathBuf,
    fingerprint: Option<FileFingerprint>,
    px_w: u32,
    px_h: u32,
}

/// Full visual key: the cache key plus the terminal-cell rectangle.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WantKey {
    cache: PreviewCacheKey,
    x: u16,
    y: u16,
    cols: u16,
    rows: u16,
}

impl WantKey {
    fn rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.cols, self.rows)
    }
}

struct PlacedPreview {
    key: WantKey,
    placement_id: u32,
    cached: bool,
}

struct Inflight {
    generation: u64,
    key: WantKey,
}

struct PreviewRequest {
    generation: u64,
    key: PreviewCacheKey,
    source: PathBuf,
}

struct PreviewResult {
    generation: u64,
    key: PreviewCacheKey,
    outcome: Result<Arc<Vec<u8>>, String>,
}

struct CacheEntry {
    key: PreviewCacheKey,
    png: Arc<Vec<u8>>,
}

struct Parts {
    outcome: PickerPreviewEvent,
    error: Option<String>,
    cached: bool,
}

impl Parts {
    fn new(outcome: PickerPreviewEvent) -> Self {
        Self {
            outcome,
            error: None,
            cached: false,
        }
    }

    fn with_cached(outcome: PickerPreviewEvent, cached: bool) -> Self {
        Self {
            outcome,
            error: None,
            cached,
        }
    }

    fn with_error(outcome: PickerPreviewEvent, error: String) -> Self {
        Self {
            outcome,
            error: Some(error),
            cached: false,
        }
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

/// Self-contained Kitty preview layer for the mini file picker.
///
/// Dropping the engine does not write any escape bytes (the caller is
/// responsible for calling clear_own before exit); dropping it simply closes
/// the worker channel so the thread exits cleanly.
pub struct PickerPreviewEngine {
    proto: Protocol,
    cell_w: u16,
    cell_h: u16,
    image_id: u32,
    next_placement_id: u32,
    next_generation: u64,
    tx: Option<Sender<PreviewRequest>>,
    rx: Receiver<PreviewResult>,
    wanted: Option<WantKey>,
    inflight: Option<Inflight>,
    placed: Option<PlacedPreview>,
    cache: VecDeque<CacheEntry>,
    failed: VecDeque<PreviewCacheKey>,
    stats: PickerPreviewCacheStats,
    last_outcome: PickerPreviewEvent,
    bytes_written: u64,
}

impl PickerPreviewEngine {
    /// Production constructor. The Kitty image id is
    /// session_id_base() + 0x9000, distinct from the cover span
    /// (base..base + 0x8000), the background layer (base + 0x8000 + 1)
    /// and the mini cover (base + 0xA000).
    pub fn new(proto: Protocol, cell_w: u16, cell_h: u16) -> Self {
        let image_id = session_id_base()
            .wrapping_add(PICKER_PREVIEW_ID_OFFSET)
            .max(1);
        Self::with_image_id(proto, cell_w, cell_h, image_id)
    }

    /// Explicit image id (tests / custom namespaces). Never uses d=A.
    pub fn with_image_id(proto: Protocol, cell_w: u16, cell_h: u16, image_id: u32) -> Self {
        let (tx, rx) = if proto == Protocol::Kitty {
            spawn_worker()
        } else {
            let (_tx, rx) = mpsc::channel::<PreviewResult>();
            (None, rx)
        };
        Self {
            proto,
            cell_w: cell_w.max(1),
            cell_h: cell_h.max(1),
            image_id: image_id.max(1),
            next_placement_id: 1,
            next_generation: 0,
            tx,
            rx,
            wanted: None,
            inflight: None,
            placed: None,
            cache: VecDeque::new(),
            failed: VecDeque::new(),
            stats: PickerPreviewCacheStats::default(),
            last_outcome: PickerPreviewEvent::Unchanged,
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
        self.placed.as_ref().map(|placed| placed.key.rect())
    }

    pub fn current_image_id(&self) -> Option<u32> {
        self.placed.as_ref().map(|_| self.image_id)
    }

    pub fn current_placement_id(&self) -> Option<u32> {
        self.placed.as_ref().map(|placed| placed.placement_id)
    }

    pub fn cached_len(&self) -> usize {
        self.cache.len()
    }

    pub fn cache_stats(&self) -> PickerPreviewCacheStats {
        self.stats
    }

    pub fn last_outcome(&self) -> PickerPreviewEvent {
        self.last_outcome
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Per-frame sync. Call on every frame with the wanted preview (or None
    /// when no preview should be visible). Unchanged targets write 0 bytes.
    pub fn sync<W: Write>(
        &mut self,
        out: &mut W,
        want: Option<&PickerPreviewWant>,
        _now: Instant,
    ) -> io::Result<PickerPreviewOutcome> {
        let mut sink = Counting {
            inner: out,
            count: 0,
        };
        let parts = self.sync_inner(&mut sink, want)?;
        let bytes = sink.count;
        self.bytes_written = self.bytes_written.saturating_add(bytes);
        self.last_outcome = parts.outcome;
        Ok(PickerPreviewOutcome {
            outcome: parts.outcome,
            bytes,
            error: parts.error,
            cached: parts.cached,
            cache_len: self.cache.len(),
        })
    }

    /// Remove the owned image (if any) from the terminal. Idempotent; never
    /// sends d=A. The encoded-PNG cache is kept so reopening is instant.
    pub fn clear_own<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        self.cancel_inflight();
        self.wanted = None;
        self.drain_stale();
        self.delete_placed(out)
    }

    fn sync_inner<W: Write>(
        &mut self,
        out: &mut W,
        want: Option<&PickerPreviewWant>,
    ) -> io::Result<Parts> {
        if self.proto != Protocol::Kitty {
            self.cancel_inflight();
            self.wanted = None;
            self.drain_stale();
            self.delete_placed(out)?;
            return Ok(Parts::new(PickerPreviewEvent::Unsupported));
        }

        let resolved = want.and_then(|want| {
            if want.rect.width == 0
                || want.rect.height == 0
                || want.source.as_os_str().is_empty()
            {
                return None;
            }
            let fingerprint = file_fingerprint(&want.source);
            let (px_w, px_h) = target_px(want.rect, self.cell_w, self.cell_h);
            Some(WantKey {
                cache: PreviewCacheKey {
                    path: want.source.clone(),
                    fingerprint,
                    px_w,
                    px_h,
                },
                x: want.rect.x,
                y: want.rect.y,
                cols: want.rect.width,
                rows: want.rect.height,
            })
        });

        let Some(key) = resolved else {
            self.cancel_inflight();
            self.wanted = None;
            self.drain_stale();
            let had = self.placed.is_some();
            if had {
                self.delete_placed(out)?;
            }
            return Ok(Parts::new(if had {
                PickerPreviewEvent::Deleted
            } else {
                PickerPreviewEvent::Unchanged
            }));
        };

        if self.wanted.as_ref() != Some(&key) {
            // Selection / geometry changed (or first want): remove the old
            // placement before anything else so the previous file can never
            // linger under the new selection, then serve or request the new one.
            self.cancel_inflight();
            self.drain_stale();
            self.wanted = Some(key.clone());
            let had_old = self.placed.is_some();
            if had_old {
                self.delete_placed(out)?;
            }
            if let Some(png) = self.cache_lookup(&key.cache) {
                self.stats.cache_hits += 1;
                let event = self.upload_placed(out, &key, png.as_slice(), had_old, true)?;
                return Ok(Parts::with_cached(event, true));
            }
            if self.is_failed(&key.cache) {
                return Ok(Parts::new(PickerPreviewEvent::Failed));
            }
            return self.request_decode(out, &key);
        }

        // Same wanted key as the previous frame: collect worker results.
        let mut just_decoded = false;
        let mut error: Option<String> = None;
        while let Ok(result) = self.rx.try_recv() {
            if !self.accepts(&result) {
                continue;
            }
            self.inflight = None;
            match result.outcome {
                Ok(png) => {
                    self.cache_put(result.key, png);
                    just_decoded = true;
                }
                Err(message) => {
                    self.mark_failed(result.key.clone());
                    error = Some(message);
                }
            }
        }
        if let Some(message) = error {
            self.delete_placed(out)?;
            return Ok(Parts::with_error(PickerPreviewEvent::Failed, message));
        }
        if self.is_failed(&key.cache) {
            self.delete_placed(out)?;
            return Ok(Parts::new(PickerPreviewEvent::Failed));
        }
        if let Some(placed) = &self.placed {
            if placed.key == key {
                return Ok(Parts::with_cached(PickerPreviewEvent::Reused, placed.cached));
            }
        }
        if let Some(png) = self.cache_lookup(&key.cache) {
            let came_from_cache = !just_decoded;
            if came_from_cache {
                self.stats.cache_hits += 1;
            }
            let had_old = self.placed.is_some();
            let event = self.upload_placed(out, &key, png.as_slice(), had_old, came_from_cache)?;
            return Ok(Parts::with_cached(event, came_from_cache));
        }
        if self.inflight.is_none() {
            // Nothing in flight (e.g. a previous upload write failed).
            return self.request_decode(out, &key);
        }
        Ok(Parts::new(PickerPreviewEvent::Loading))
    }

    fn request_decode<W: Write>(&mut self, out: &mut W, key: &WantKey) -> io::Result<Parts> {
        // Never show an old image while a new decode is pending.
        self.delete_placed(out)?;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        let request = PreviewRequest {
            generation,
            key: key.cache.clone(),
            source: key.cache.path.clone(),
        };
        let sent = match &self.tx {
            Some(tx) => tx.send(request).is_ok(),
            None => false,
        };
        if !sent {
            self.tx = None;
            self.inflight = None;
            self.mark_failed(key.cache.clone());
            return Ok(Parts::with_error(
                PickerPreviewEvent::Failed,
                "picker preview worker unavailable".to_string(),
            ));
        }
        self.inflight = Some(Inflight {
            generation,
            key: key.clone(),
        });
        self.stats.decodes += 1;
        Ok(Parts::new(PickerPreviewEvent::Loading))
    }

    /// Delete the owned image id (never d=A) and clear placement state.
    fn delete_placed<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if self.placed.take().is_some() {
            kitty_delete_image(out, self.image_id)?;
            out.flush()?;
        }
        Ok(())
    }

    fn upload_placed<W: Write>(
        &mut self,
        out: &mut W,
        key: &WantKey,
        png: &[u8],
        had_old: bool,
        cached: bool,
    ) -> io::Result<PickerPreviewEvent> {
        // Defensive: an old placement must be deleted before the upload.
        self.delete_placed(out)?;
        let placement_id = self.alloc_placement_id();
        kitty_upload_png(
            out,
            key.rect(),
            self.image_id,
            placement_id,
            png,
            Some(PICKER_PREVIEW_Z),
        )?;
        out.flush()?;
        self.placed = Some(PlacedPreview {
            key: key.clone(),
            placement_id,
            cached,
        });
        Ok(if had_old {
            PickerPreviewEvent::Replaced
        } else {
            PickerPreviewEvent::Placed
        })
    }

    fn alloc_placement_id(&mut self) -> u32 {
        let id = self.next_placement_id.max(1);
        self.next_placement_id = id.wrapping_add(1).max(1);
        id
    }

    fn cancel_inflight(&mut self) {
        self.inflight = None;
    }

    fn drain_stale(&mut self) {
        while self.rx.try_recv().is_ok() {}
    }

    /// A worker result is accepted only when it matches the single in-flight
    /// generation and key, and that key is still the wanted one.
    fn accepts(&self, result: &PreviewResult) -> bool {
        let current = self
            .inflight
            .as_ref()
            .map(|req| req.generation == result.generation && req.key.cache == result.key)
            .unwrap_or(false);
        current
            && self
                .wanted
                .as_ref()
                .map(|want| want.cache == result.key)
                .unwrap_or(false)
    }

    fn cache_lookup(&mut self, key: &PreviewCacheKey) -> Option<Arc<Vec<u8>>> {
        let position = self.cache.iter().position(|entry| &entry.key == key)?;
        let entry = self.cache.remove(position)?;
        let png = entry.png.clone();
        self.cache.push_back(entry);
        Some(png)
    }

    fn cache_put(&mut self, key: PreviewCacheKey, png: Arc<Vec<u8>>) {
        if let Some(position) = self.cache.iter().position(|entry| entry.key == key) {
            self.cache.remove(position);
        }
        self.cache.push_back(CacheEntry { key, png });
        while self.cache.len() > PREVIEW_CACHE_CAPACITY {
            self.cache.pop_front();
        }
    }

    /// Failures are remembered per source file (path + fingerprint), not per
    /// pixel size, so one bad file is reported only once per file version even
    /// when the preview rectangle is resized.
    fn mark_failed(&mut self, key: PreviewCacheKey) {
        if self.is_failed(&key) {
            return;
        }
        if self.failed.len() >= FAILED_KEY_CAPACITY {
            self.failed.pop_front();
        }
        self.failed.push_back(key);
    }

    fn is_failed(&self, key: &PreviewCacheKey) -> bool {
        self.failed.iter().any(|existing| {
            existing.path == key.path && existing.fingerprint == key.fingerprint
        })
    }
}

fn spawn_worker() -> (Option<Sender<PreviewRequest>>, Receiver<PreviewResult>) {
    let (req_tx, req_rx) = mpsc::channel::<PreviewRequest>();
    let (res_tx, res_rx) = mpsc::channel::<PreviewResult>();
    let handle = thread::Builder::new()
        .name("ymp-picker-preview".to_string())
        .spawn(move || {
            while let Ok(request) = req_rx.recv() {
                let outcome = decode_preview_png(&request.source, request.key.px_w, request.key.px_h);
                let result = PreviewResult {
                    generation: request.generation,
                    key: request.key,
                    outcome,
                };
                if res_tx.send(result).is_err() {
                    break;
                }
            }
        });
    let tx = if handle.is_ok() { Some(req_tx) } else { None };
    (tx, res_rx)
}

/// Worker-side decode: read the file, resize to the target pixel box and
/// encode a PNG. Never touches the terminal or UI state.
fn decode_preview_png(source: &Path, px_w: u32, px_h: u32) -> Result<Arc<Vec<u8>>, String> {
    let px_w = px_w.clamp(1, MAX_PREVIEW_PX);
    let px_h = px_h.clamp(1, MAX_PREVIEW_PX);
    let bytes = fs::read(source).map_err(|error| format!("{}: {error}", source.display()))?;
    if bytes.is_empty() {
        return Err(format!("{}: empty image", source.display()));
    }
    let decoded = image::load_from_memory(&bytes)
        .map_err(|error| format!("{}: {error}", source.display()))?;
    let resized = decoded.resize_exact(px_w, px_h, FilterType::CatmullRom);
    let mut png = Vec::new();
    {
        let mut cursor = io::Cursor::new(&mut png);
        resized
            .write_to(&mut cursor, ImageFormat::Png)
            .map_err(|error| format!("{}: {error}", source.display()))?;
    }
    Ok(Arc::new(png))
}

/// File fingerprint: size + mtime (seconds + nanoseconds). None when the
/// file cannot be stat'ed; the worker then surfaces the IO error.
fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = fs::metadata(path).ok()?;
    let (mtime_secs, mtime_nanos) = match meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
    {
        Some(duration) => (Some(duration.as_secs()), Some(duration.subsec_nanos())),
        None => (None, None),
    };
    Some(FileFingerprint {
        len: meta.len(),
        mtime_secs,
        mtime_nanos,
    })
}

/// Target pixel size for a cell rectangle, clamped to MAX_PREVIEW_PX.
fn target_px(rect: Rect, cell_w: u16, cell_h: u16) -> (u32, u32) {
    let cw = cell_w.max(1) as u32;
    let ch = cell_h.max(1) as u32;
    clamp_preview_px(
        (rect.width as u32).saturating_mul(cw).max(1),
        (rect.height as u32).saturating_mul(ch).max(1),
    )
}

/// Scale px_w x px_h down proportionally when the longest edge exceeds
/// MAX_PREVIEW_PX. Every dimension stays at least 1.
pub fn clamp_preview_px(px_w: u32, px_h: u32) -> (u32, u32) {
    let w = px_w.max(1);
    let h = px_h.max(1);
    let longest = w.max(h);
    if longest <= MAX_PREVIEW_PX {
        return (w, h);
    }
    let longest64 = longest as u64;
    let max64 = MAX_PREVIEW_PX as u64;
    let nw = ((w as u64 * max64 / longest64).max(1) as u32).min(MAX_PREVIEW_PX);
    let nh = ((h as u64 * max64 / longest64).max(1) as u32).min(MAX_PREVIEW_PX);
    (nw, nh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use image::{GenericImageView, Rgb, RgbImage};
    use std::time::Duration;

    const TEST_ID: u32 = 4242;

    fn write_png(path: &Path, width: u32, height: u32, rgb: [u8; 3]) {
        let img = RgbImage::from_pixel(width, height, Rgb(rgb));
        img.save(path).expect("write test png");
    }

    fn rect(x: u16, y: u16, width: u16, height: u16) -> Rect {
        Rect::new(x, y, width, height)
    }

    fn want(path: &Path, rect: Rect) -> PickerPreviewWant {
        PickerPreviewWant {
            source: path.to_path_buf(),
            rect,
        }
    }

    fn sync_vec(
        engine: &mut PickerPreviewEngine,
        want: Option<&PickerPreviewWant>,
    ) -> (Vec<u8>, PickerPreviewOutcome) {
        let mut buf = Vec::new();
        let outcome = engine
            .sync(&mut buf, want, Instant::now())
            .expect("sync must not fail on Vec sink");
        (buf, outcome)
    }

    fn wait_for<F>(
        engine: &mut PickerPreviewEngine,
        want: Option<&PickerPreviewWant>,
        mut done: F,
    ) -> (Vec<u8>, PickerPreviewOutcome)
    where
        F: FnMut(&PickerPreviewOutcome) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut all = Vec::new();
        loop {
            let (buf, out) = sync_vec(engine, want);
            all.extend_from_slice(&buf);
            if done(&out) {
                return (all, out);
            }
            assert!(Instant::now() < deadline, "timed out waiting for preview: {out:?}");
            thread::sleep(Duration::from_millis(5));
        }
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
                let is_final = control.windows(3).any(|w| w == b"m=0");
                if is_final {
                    uploads.push(STANDARD.decode(&b64).unwrap_or_default());
                    b64.clear();
                }
            }
        }
        uploads
    }

    fn delete_bytes() -> Vec<u8> {
        format!("\x1b_Ga=d,d=i,i={TEST_ID}\x1b\\").into_bytes()
    }

    fn decode_upload(bytes: &[u8]) -> image::DynamicImage {
        let uploads = kitty_uploads(bytes);
        assert_eq!(uploads.len(), 1, "expected exactly one Kitty upload");
        image::load_from_memory(&uploads[0]).expect("upload payload must be a PNG")
    }

    #[test]
    fn image_id_offsets_do_not_collide_with_cover_or_background() {
        let base = session_id_base();
        let engine = PickerPreviewEngine::new(Protocol::Kitty, 8, 17);
        let picker_id = engine.image_id();
        assert_eq!(picker_id, base.wrapping_add(0x9000).max(1));
        assert!(!(base..base.saturating_add(0x8000)).contains(&picker_id));
        assert_ne!(picker_id, base.wrapping_add(0x8000).wrapping_add(1));
        assert_ne!(picker_id, base.wrapping_add(0xA000).max(1));
    }

    #[test]
    fn kitty_uploads_reuses_and_replaces_with_zero_byte_steady_state() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        write_png(&a, 24, 24, [255, 0, 0]);
        write_png(&b, 24, 24, [0, 0, 255]);

        let mut engine = PickerPreviewEngine::with_image_id(Protocol::Kitty, 8, 17, TEST_ID);
        let first = want(&a, rect(2, 1, 16, 8));
        let (bytes, out) = wait_for(&mut engine, Some(&first), |o| {
            matches!(o.outcome, PickerPreviewEvent::Placed | PickerPreviewEvent::Replaced)
        });
        assert_eq!(out.outcome, PickerPreviewEvent::Placed);
        assert!(!out.cached);
        assert_eq!(out.bytes, bytes.len() as u64);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains("\x1b[2;3H"), "positioned at rect: {text:?}");
        assert!(
            text.contains(&format!(
                "i={TEST_ID},p=1,C=1,c=16,r=8,q=2,z=0,m=0;"
            )),
            "header: {text:?}"
        );
        assert!(!text.contains("d=A"));
        let img = decode_upload(&bytes);
        assert_eq!(img.dimensions(), (128, 136));
        assert_eq!(img.to_rgb8().get_pixel(10, 10).0, [255, 0, 0]);
        assert_eq!(engine.cached_len(), 1);
        assert_eq!(engine.current_image_id(), Some(TEST_ID));
        assert_eq!(engine.current_placement_id(), Some(1));
        assert_eq!(engine.placed_rect(), Some(rect(2, 1, 16, 8)));

        // Same want: zero bytes and Reused.
        let (bytes, out) = sync_vec(&mut engine, Some(&first));
        assert!(bytes.is_empty(), "steady state must write 0 bytes");
        assert_eq!(out.outcome, PickerPreviewEvent::Reused);
        assert_eq!(out.bytes, 0);
        assert!(!out.cached);

        // Move the same image (same px size => cache hit): delete own id, upload p=2.
        let moved = want(&a, rect(4, 2, 16, 8));
        let (bytes, out) = sync_vec(&mut engine, Some(&moved));
        assert_eq!(out.outcome, PickerPreviewEvent::Replaced);
        assert!(out.cached);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let del = String::from_utf8(delete_bytes()).unwrap();
        assert!(text.starts_with(&del), "delete own id first: {text:?}");
        let upload_at = text.find("a=T").expect("upload follows delete");
        assert!(text.find(&del).unwrap() < upload_at);
        assert!(text.contains("\x1b[3;5H"), "new position: {text:?}");
        assert!(text.contains("i=4242,p=2,C=1,c=16,r=8,q=2,z=0,"), "{text:?}");
        assert!(!text.contains("d=A"));
        assert_eq!(engine.current_placement_id(), Some(2));
        assert_eq!(engine.cache_stats().cache_hits, 1);

        // New pixel size => cache miss: delete old immediately, decode, upload when ready.
        let resized = want(&a, rect(4, 2, 12, 6));
        let (bytes, out) = sync_vec(&mut engine, Some(&resized));
        assert_eq!(out.outcome, PickerPreviewEvent::Loading);
        assert_eq!(bytes, delete_bytes(), "old image removed before decoding");
        let (bytes, out) = wait_for(&mut engine, Some(&resized), |o| {
            o.outcome == PickerPreviewEvent::Placed
        });
        assert!(!out.cached);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains("i=4242,p=3,C=1,c=12,r=6,q=2,z=0,m=0;"), "{text:?}");
        assert!(!text.contains("a=d"), "old id was deleted on the previous frame");
        let img = decode_upload(&bytes);
        assert_eq!(img.dimensions(), (96, 102));
        assert_eq!(engine.cache_stats().decodes, 2);

        // Different image: delete old id first, then upload the new PNG once ready.
        let other = want(&b, rect(4, 2, 12, 6));
        let (bytes, out) = sync_vec(&mut engine, Some(&other));
        assert_eq!(out.outcome, PickerPreviewEvent::Loading);
        assert_eq!(bytes, delete_bytes());
        let (bytes, out) = wait_for(&mut engine, Some(&other), |o| {
            o.outcome == PickerPreviewEvent::Placed
        });
        assert!(!out.cached);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains("i=4242,p=4,C=1,c=12,r=6,q=2,z=0,m=0;"), "{text:?}");
        assert!(!text.contains("a=d"));
        let img = decode_upload(&bytes);
        assert_eq!(img.to_rgb8().get_pixel(5, 5).0, [0, 0, 255]);
        assert_eq!(engine.cache_stats().decodes, 3);
        assert!(!String::from_utf8_lossy(&bytes).contains("d=A"));
    }

    #[test]
    fn want_none_zero_rect_and_clear_own_delete_own_id_once() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        write_png(&a, 16, 16, [10, 200, 30]);
        let mut engine = PickerPreviewEngine::with_image_id(Protocol::Kitty, 8, 17, TEST_ID);
        let w = want(&a, rect(2, 1, 16, 8));
        wait_for(&mut engine, Some(&w), |o| o.outcome == PickerPreviewEvent::Placed);

        // want None: delete own id only, never d=A.
        let (bytes, out) = sync_vec(&mut engine, None);
        assert_eq!(out.outcome, PickerPreviewEvent::Deleted);
        assert_eq!(bytes, delete_bytes());
        assert!(!String::from_utf8_lossy(&bytes).contains("d=A"));
        assert!(!engine.has_placement());
        assert_eq!(out.bytes, bytes.len() as u64);

        // Repeated None writes nothing.
        let (bytes, out) = sync_vec(&mut engine, None);
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, PickerPreviewEvent::Unchanged);

        // Zero-area rect is treated as no preview as well.
        let (_, out) = sync_vec(&mut engine, Some(&w));
        assert_eq!(out.outcome, PickerPreviewEvent::Placed);
        let zero = want(&a, rect(2, 1, 0, 8));
        let (bytes, out) = sync_vec(&mut engine, Some(&zero));
        assert_eq!(out.outcome, PickerPreviewEvent::Deleted);
        assert_eq!(bytes, delete_bytes());

        // clear_own is idempotent and does not emit d=A.
        let (_, out) = sync_vec(&mut engine, Some(&w));
        assert_eq!(out.outcome, PickerPreviewEvent::Placed);
        let mut buf = Vec::new();
        engine.clear_own(&mut buf).unwrap();
        assert_eq!(buf, delete_bytes());
        assert!(!engine.has_placement());
        buf.clear();
        engine.clear_own(&mut buf).unwrap();
        assert!(buf.is_empty());
        engine.clear_own(&mut buf).unwrap();
        assert!(buf.is_empty());
        // A subsequent sync after clear_own with no want stays quiet.
        let (bytes, out) = sync_vec(&mut engine, None);
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, PickerPreviewEvent::Unchanged);
    }

    #[test]
    fn non_kitty_backends_never_write_or_decode() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        write_png(&a, 16, 16, [1, 2, 3]);
        for proto in [Protocol::Blocks, Protocol::Iterm2, Protocol::Off] {
            let mut engine = PickerPreviewEngine::with_image_id(proto, 8, 17, TEST_ID);
            let w = want(&a, rect(2, 1, 16, 8));
            for _ in 0..3 {
                let (bytes, out) = sync_vec(&mut engine, Some(&w));
                assert!(bytes.is_empty(), "non-Kitty writes no bytes ({proto:?})");
                assert_eq!(out.outcome, PickerPreviewEvent::Unsupported);
                assert_eq!(out.error, None);
                assert!(!engine.has_placement());
            }
            let (bytes, out) = sync_vec(&mut engine, None);
            assert!(bytes.is_empty());
            assert_eq!(out.outcome, PickerPreviewEvent::Unsupported);
            assert_eq!(engine.cache_stats().decodes, 0);
            assert_eq!(engine.cached_len(), 0);
            let mut buf = Vec::new();
            engine.clear_own(&mut buf).unwrap();
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn returning_to_a_previous_image_hits_the_encoded_cache() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        write_png(&a, 20, 20, [255, 0, 0]);
        write_png(&b, 20, 20, [0, 0, 255]);
        let mut engine = PickerPreviewEngine::with_image_id(Protocol::Kitty, 8, 17, TEST_ID);
        let wa = want(&a, rect(1, 1, 16, 8));
        let wb = want(&b, rect(1, 1, 16, 8));

        wait_for(&mut engine, Some(&wa), |o| o.outcome == PickerPreviewEvent::Placed);
        assert_eq!(engine.cache_stats().decodes, 1);
        assert_eq!(engine.cache_stats().cache_hits, 0);

        let (bytes, out) = sync_vec(&mut engine, Some(&wb));
        assert_eq!(out.outcome, PickerPreviewEvent::Loading);
        assert_eq!(bytes, delete_bytes());
        wait_for(&mut engine, Some(&wb), |o| o.outcome == PickerPreviewEvent::Placed);
        assert_eq!(engine.cache_stats().decodes, 2);
        assert_eq!(engine.cached_len(), 2);

        // Back to A: immediate cache hit, delete B then upload A, no new decode.
        let (bytes, out) = sync_vec(&mut engine, Some(&wa));
        assert_eq!(out.outcome, PickerPreviewEvent::Replaced);
        assert!(out.cached);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.starts_with(&String::from_utf8(delete_bytes()).unwrap()));
        assert!(text.contains("i=4242,p=3,C=1,c=16,r=8,q=2,z=0,m=0;"), "{text:?}");
        assert_eq!(engine.cache_stats().decodes, 2, "cache hit must not decode again");
        assert_eq!(engine.cache_stats().cache_hits, 1);
        let img = decode_upload(&bytes);
        assert_eq!(img.to_rgb8().get_pixel(3, 3).0, [255, 0, 0]);

        // Steady state on the cached image stays zero bytes.
        let (bytes, out) = sync_vec(&mut engine, Some(&wa));
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, PickerPreviewEvent::Reused);
        assert!(out.cached);
        assert_eq!(engine.cache_stats().cache_hits, 1);
    }

    #[test]
    fn changed_file_fingerprint_invalidates_the_cached_png() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        write_png(&a, 16, 16, [255, 0, 0]);
        let mut engine = PickerPreviewEngine::with_image_id(Protocol::Kitty, 8, 17, TEST_ID);
        let w = want(&a, rect(1, 1, 16, 8));
        wait_for(&mut engine, Some(&w), |o| o.outcome == PickerPreviewEvent::Placed);

        // Overwrite with a different size/content: fingerprint changes => new key.
        write_png(&a, 32, 32, [0, 255, 0]);
        let (bytes, out) = sync_vec(&mut engine, Some(&w));
        assert_eq!(out.outcome, PickerPreviewEvent::Loading);
        assert_eq!(bytes, delete_bytes(), "old placement removed on key change");
        let (bytes, out) = wait_for(&mut engine, Some(&w), |o| {
            o.outcome == PickerPreviewEvent::Placed
        });
        assert!(!out.cached);
        let img = decode_upload(&bytes);
        assert_eq!(img.to_rgb8().get_pixel(4, 4).0, [0, 255, 0]);
        assert_eq!(engine.cache_stats().decodes, 2);
    }

    #[test]
    fn missing_and_corrupt_images_fail_once_and_clear_old_placement() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        write_png(&a, 16, 16, [9, 9, 9]);
        let missing = dir.path().join("missing.png");
        let corrupt = dir.path().join("corrupt.png");
        fs::write(&corrupt, b"definitely not an image").unwrap();

        let mut engine = PickerPreviewEngine::with_image_id(Protocol::Kitty, 8, 17, TEST_ID);
        let wa = want(&a, rect(2, 1, 16, 8));
        let wm = want(&missing, rect(2, 1, 16, 8));
        wait_for(&mut engine, Some(&wa), |o| o.outcome == PickerPreviewEvent::Placed);

        // Switch to a missing file: old placement is removed immediately.
        let (bytes, out) = sync_vec(&mut engine, Some(&wm));
        assert_eq!(out.outcome, PickerPreviewEvent::Loading);
        assert_eq!(bytes, delete_bytes());
        assert!(!engine.has_placement());
        let (bytes, out) = wait_for(&mut engine, Some(&wm), |o| {
            o.outcome == PickerPreviewEvent::Failed
        });
        assert!(out.error.is_some(), "first failure reports an error: {out:?}");
        assert!(!String::from_utf8_lossy(&bytes).contains("a=T"));
        assert!(!engine.has_placement());
        for _ in 0..3 {
            let (bytes, out) = sync_vec(&mut engine, Some(&wm));
            assert!(bytes.is_empty(), "failed key must not retry or write bytes");
            assert_eq!(out.outcome, PickerPreviewEvent::Failed);
            assert!(out.error.is_none(), "error must be reported only once");
        }
        // Resizing the preview rectangle does not re-report the same bad file.
        let wm_big = want(&missing, rect(2, 1, 12, 6));
        let (bytes, out) = sync_vec(&mut engine, Some(&wm_big));
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, PickerPreviewEvent::Failed);
        assert!(out.error.is_none(), "same bad file is not reported again on resize");

        // Corrupt image bytes: no panic, no partial upload, reported once.
        let wc = want(&corrupt, rect(2, 1, 16, 8));
        let (_, out) = sync_vec(&mut engine, Some(&wc));
        assert_eq!(out.outcome, PickerPreviewEvent::Loading);
        let (bytes, out) = wait_for(&mut engine, Some(&wc), |o| {
            o.outcome == PickerPreviewEvent::Failed
        });
        assert!(out.error.is_some());
        assert!(!String::from_utf8_lossy(&bytes).contains("a=T"));
        assert!(!engine.has_placement());
        let (bytes, out) = sync_vec(&mut engine, Some(&wc));
        assert!(bytes.is_empty());
        assert!(out.error.is_none());

        // The engine still works afterwards.
        let (_, out) = sync_vec(&mut engine, Some(&wa));
        assert_eq!(out.outcome, PickerPreviewEvent::Placed);
        assert!(engine.has_placement());
    }

    #[test]
    fn accepts_only_the_current_generation_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        write_png(&a, 8, 8, [1, 1, 1]);
        let mut engine = PickerPreviewEngine::with_image_id(Protocol::Kitty, 8, 17, TEST_ID);
        let wa = want(&a, rect(1, 1, 16, 8));
        let (_, out) = sync_vec(&mut engine, Some(&wa));
        assert_eq!(out.outcome, PickerPreviewEvent::Loading);
        let wanted = engine.wanted.clone().unwrap();
        let generation = engine.inflight.as_ref().unwrap().generation;

        let good = PreviewResult {
            generation,
            key: wanted.cache.clone(),
            outcome: Ok(Arc::new(Vec::new())),
        };
        assert!(engine.accepts(&good));

        let old_generation = PreviewResult {
            generation: generation.wrapping_sub(1),
            key: wanted.cache.clone(),
            outcome: Ok(Arc::new(Vec::new())),
        };
        assert!(!engine.accepts(&old_generation));

        let other_key = PreviewResult {
            generation,
            key: PreviewCacheKey {
                path: dir.path().join("other.png"),
                fingerprint: None,
                px_w: wanted.cache.px_w,
                px_h: wanted.cache.px_h,
            },
            outcome: Ok(Arc::new(Vec::new())),
        };
        assert!(!engine.accepts(&other_key));
    }

    #[test]
    fn stale_results_are_dropped_when_selection_changes() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("slow.png");
        let b = dir.path().join("fast.png");
        // A is large enough to keep the worker busy while the selection moves on.
        write_png(&a, 600, 600, [255, 0, 0]);
        write_png(&b, 16, 16, [0, 0, 255]);
        let mut engine = PickerPreviewEngine::with_image_id(Protocol::Kitty, 8, 17, TEST_ID);
        let wa = want(&a, rect(2, 1, 16, 8));
        let wb = want(&b, rect(2, 1, 16, 8));

        // Request A (gen 1), then switch to B (gen 2) before A completes.
        let (bytes_a, out_a) = sync_vec(&mut engine, Some(&wa));
        assert_eq!(out_a.outcome, PickerPreviewEvent::Loading);
        assert!(bytes_a.is_empty());
        let (bytes_b, out_b) = sync_vec(&mut engine, Some(&wb));
        assert_eq!(out_b.outcome, PickerPreviewEvent::Loading);
        assert!(bytes_b.is_empty());

        let (bytes, out) = wait_for(&mut engine, Some(&wb), |o| {
            matches!(o.outcome, PickerPreviewEvent::Placed | PickerPreviewEvent::Replaced)
        });
        assert_eq!(out.outcome, PickerPreviewEvent::Placed);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert_eq!(text.matches("a=T").count(), 1, "only B may be uploaded: {text:?}");
        let img = decode_upload(&bytes);
        assert_eq!(img.to_rgb8().get_pixel(5, 5).0, [0, 0, 255]);
        assert_eq!(engine.placed_rect(), Some(rect(2, 1, 16, 8)));
        // The stale A decode never entered the cache (only B is cached).
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine.cached_len() != 1 && Instant::now() < deadline {
            let _ = sync_vec(&mut engine, Some(&wb));
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(engine.cached_len(), 1, "stale decode must not populate the cache");
    }

    #[test]
    fn oversized_rects_are_clamped_to_the_max_preview_edge() {
        assert_eq!(clamp_preview_px(0, 0), (1, 1));
        assert_eq!(clamp_preview_px(64, 64), (64, 64));
        assert_eq!(clamp_preview_px(2048, 1024), (1024, 512));
        assert_eq!(clamp_preview_px(2400, 3400), target_px(Rect::new(0, 0, 300, 200), 8, 17));
        let (w, h) = target_px(Rect::new(0, 0, 300, 200), 8, 17);
        assert!(w <= MAX_PREVIEW_PX && h <= MAX_PREVIEW_PX);
        assert!(w >= 1 && h >= 1);

        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("big.png");
        write_png(&a, 40, 40, [10, 20, 30]);
        let mut engine = PickerPreviewEngine::with_image_id(Protocol::Kitty, 8, 17, TEST_ID);
        let huge = want(&a, rect(0, 0, 300, 200));
        let (bytes, out) = wait_for(&mut engine, Some(&huge), |o| {
            o.outcome == PickerPreviewEvent::Placed
        });
        assert_eq!(out.outcome, PickerPreviewEvent::Placed);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains("c=300,r=200"), "{text:?}");
        let img = decode_upload(&bytes);
        let (pw, ph) = img.dimensions();
        assert!(pw <= MAX_PREVIEW_PX && ph <= MAX_PREVIEW_PX, "{pw}x{ph}");
        assert_eq!((pw, ph), target_px(rect(0, 0, 300, 200), 8, 17));
    }

    #[test]
    fn encoded_cache_keeps_only_the_most_recent_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = PickerPreviewEngine::with_image_id(Protocol::Kitty, 8, 17, TEST_ID);
        for index in 0..(PREVIEW_CACHE_CAPACITY + 2) {
            let path = dir.path().join(format!("img-{index}.png"));
            write_png(&path, 8, 8, [index as u8 * 10, 0, 0]);
            let w = want(&path, rect(1, 1, 16, 8));
            let (_, out) = wait_for(&mut engine, Some(&w), |o| {
                matches!(o.outcome, PickerPreviewEvent::Placed | PickerPreviewEvent::Replaced)
            });
            assert!(matches!(
                out.outcome,
                PickerPreviewEvent::Placed | PickerPreviewEvent::Replaced
            ));
            assert!(engine.cached_len() <= PREVIEW_CACHE_CAPACITY);
        }
        assert_eq!(engine.cached_len(), PREVIEW_CACHE_CAPACITY);
        assert_eq!(
            engine.cache_stats().decodes,
            (PREVIEW_CACHE_CAPACITY + 2) as u64
        );
    }
}
