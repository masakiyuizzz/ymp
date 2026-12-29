//! Kitty home-art layer: crisp true-image tiles for the home cover wall.
//!
//! Folder / album / artist tiles, online playlist covers and cover-less
//! playlist tiles are painted by the cells layer as half-block glyphs (32×32
//! clef icon, geometric art, 24×24 thumbnail). On Kitty terminals this layer
//! overlays real images at the same tile rectangles so they match the
//! sharpness of the bottom transport mini cover.
//!
//! Contract:
//! - Only the Kitty graphics protocol is driven. Every other backend returns
//!   Unsupported and writes zero bytes; the cells layer keeps its half-block
//!   fallback visible.
//! - The layer owns a fixed span of at most 16 image ids:
//!   `session_id_base() + 0xB000 + slot`, where `slot` is the tile index in
//!   [`HomeArtWant::tiles`]. Every upload sits on z = 0 and gets its own
//!   placement id. `d=A` is never emitted and only owned image ids are ever
//!   deleted.
//! - `sync` is called every frame. A clef tile uploads the embedded 512×512
//!   PNG directly (no decode, no worker), cached by source + rect. A cover
//!   tile looks up an LRU cache of encoded PNGs keyed by path + file
//!   fingerprint (size/mtime) + target pixel size; cache misses are read,
//!   resized and PNG-encoded on a dedicated worker thread so the UI thread
//!   never blocks on disk or image decoding. Results for an older generation
//!   or a key the slot no longer wants are dropped.
//! - When a tile's content or rectangle changes, its old owned image id is
//!   deleted before the new image is uploaded; when the want becomes empty
//!   (or None) every owned image id is deleted. Unchanged frames write zero
//!   bytes.
//! - Read/decode failures remove that slot's old image, never panic and are
//!   reported once per source (playlist id + path) and file version
//!   (fingerprint). The cells layer's clef stays as the fallback underneath.
//! - `clear_own` is idempotent; dropping the engine performs no IO (the
//!   worker thread exits when its request channel closes).

#![allow(dead_code)]

use std::collections::{HashSet, VecDeque};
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

use super::clef_icon;
use crate::graphics::{kitty_delete_image, kitty_upload_png, session_id_base, Protocol};

/// Offset above the cover id span (0x8000) reserved for the home art layer.
/// Slot `i` uses `session_id_base() + HOME_ART_ID_OFFSET + i` for
/// `i < HOME_ART_MAX_TILES` (0xB000..=0xB00F), above the background
/// (0x8000 + 1), picker preview (0x9000) and mini cover (0xA000) layers.
pub const HOME_ART_ID_OFFSET: u32 = 0xB000;
/// Fixed Kitty z layer for home tile art (above text cells, like the mini
/// cover; the cells layer paints its placeholder underneath).
pub const HOME_ART_Z: i32 = 0;
/// Maximum number of visible tiles driven by one engine (one image id each).
pub const HOME_ART_MAX_TILES: usize = 16;
/// Largest edge (in pixels) of an encoded cover tile; larger targets are
/// scaled down proportionally to protect memory/bandwidth.
pub const MAX_HOME_ART_PX: u32 = 512;
/// Number of encoded cover PNGs kept for zero-decode cache hits.
pub const HOME_ART_CACHE_CAPACITY: usize = 16;
/// Number of failed source/version keys remembered (report once).
const FAILED_KEY_CAPACITY: usize = 32;

/// Artwork source of one home tile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeArtSource {
    /// Embedded 512×512 alto-clef PNG (folder / album / artist tiles and
    /// online playlists without a decoded local cover).
    Clef,
    /// Local cover file of an online playlist.
    Cover { playlist_id: i64, path: PathBuf },
}

/// One visible home tile: the terminal-cell rectangle its artwork fills and
/// the artwork source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeArtTile {
    pub rect: Rect,
    pub source: HomeArtSource,
}

/// What the caller wants on screen this frame (at most
/// [`HOME_ART_MAX_TILES`] tiles; extra entries are ignored). Slot index in
/// `tiles` selects the Kitty image id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HomeArtWant {
    pub tiles: Vec<HomeArtTile>,
}

/// What one sync call did to the terminal image layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeArtEvent {
    /// Backend is not Kitty: nothing is read, decoded or written.
    Unsupported,
    /// Nothing wanted and nothing placed (idempotent no-op), zero bytes.
    Unchanged,
    /// At least one cover decode is in flight; bytes may be nonzero when old
    /// images were deleted or other tiles were uploaded/deleted this call.
    Loading,
    /// Every wanted tile is already on screen: zero bytes written.
    Reused,
    /// At least one tile was uploaded (new tile, changed content/rect, or a
    /// cache hit after a change); other tiles may still be loading.
    Placed,
    /// The want became empty / None and owned placed images were deleted.
    Deleted,
    /// No tile was uploaded this call and at least one wanted cover is in the
    /// failed state (any old image was removed; the cells clef stays visible).
    Failed,
}

/// Result of one HomeArtEngine::sync call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeArtOutcome {
    /// Aggregate outcome of this call (see [`HomeArtEvent`]).
    pub outcome: HomeArtEvent,
    /// Bytes written to the output sink by this call (0 in steady state).
    pub bytes: u64,
    /// One-shot error message (reported once per failing source/version).
    pub error: Option<String>,
    /// True when at least one tile was uploaded from the encoded-PNG cache
    /// this call and no tile needed a fresh worker decode.
    pub cached: bool,
    /// Number of tiles currently placed on screen (one owned image per tile).
    pub placed: usize,
    /// Number of encoded cover PNGs currently held in the engine cache.
    pub cache_len: usize,
}

/// Read-only cache/worker counters, mainly for tests and diagnostics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HomeArtCacheStats {
    /// Cover decode jobs handed to the worker thread (cache misses).
    pub decodes: u64,
    /// Tile uploads served directly from the encoded-PNG cache.
    pub cache_hits: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileFingerprint {
    len: u64,
    mtime_secs: Option<u64>,
    mtime_nanos: Option<u32>,
}

/// Cache key of an encoded cover PNG: path + file fingerprint (size + mtime)
/// + target pixel size.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CoverCacheKey {
    path: PathBuf,
    fingerprint: Option<FileFingerprint>,
    px_w: u32,
    px_h: u32,
}

/// Full visual identity of one tile: source + target rectangle (covers also
/// carry their pixel target and playlist id).
#[derive(Debug, Clone, PartialEq, Eq)]
enum WantKey {
    Clef {
        rect: Rect,
    },
    Cover {
        playlist_id: i64,
        cache: CoverCacheKey,
        x: u16,
        y: u16,
        cols: u16,
        rows: u16,
    },
}

impl WantKey {
    fn rect(&self) -> Rect {
        match self {
            WantKey::Clef { rect } => *rect,
            WantKey::Cover {
                x, y, cols, rows, ..
            } => Rect::new(*x, *y, *cols, *rows),
        }
    }

    fn cache_ref(&self) -> Option<&CoverCacheKey> {
        match self {
            WantKey::Clef { .. } => None,
            WantKey::Cover { cache, .. } => Some(cache),
        }
    }
}

/// Failing source/version key: one playlist's file at one file fingerprint
/// is reported only once.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FailedKey {
    playlist_id: i64,
    path: PathBuf,
    fingerprint: Option<FileFingerprint>,
}

struct PlacedTile {
    key: WantKey,
    placement_id: u32,
}

struct Inflight {
    generation: u64,
    cache: CoverCacheKey,
    playlist_id: i64,
}

#[derive(Default)]
struct SlotState {
    placed: Option<PlacedTile>,
    inflight: Option<Inflight>,
}

struct CoverRequest {
    generation: u64,
    key: CoverCacheKey,
    source: PathBuf,
}

struct CoverResult {
    generation: u64,
    key: CoverCacheKey,
    outcome: Result<Arc<Vec<u8>>, String>,
}

struct CacheEntry {
    key: CoverCacheKey,
    png: Arc<Vec<u8>>,
}

struct Parts {
    outcome: HomeArtEvent,
    error: Option<String>,
    cached: bool,
}

impl Parts {
    fn new(outcome: HomeArtEvent) -> Self {
        Self {
            outcome,
            error: None,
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

/// Self-contained Kitty home-art layer for the cover wall.
///
/// Dropping the engine writes no escape bytes (the caller calls `clear_own`
/// before exit); dropping it simply closes the worker channel so the thread
/// exits cleanly.
pub struct HomeArtEngine {
    proto: Protocol,
    cell_w: u16,
    cell_h: u16,
    id_base: u32,
    next_placement_id: u32,
    next_generation: u64,
    tx: Option<Sender<CoverRequest>>,
    rx: Receiver<CoverResult>,
    slots: Vec<SlotState>,
    cache: VecDeque<CacheEntry>,
    failed: VecDeque<FailedKey>,
    stats: HomeArtCacheStats,
    last_outcome: HomeArtEvent,
    bytes_written: u64,
}

impl HomeArtEngine {
    /// Production constructor. Slot `i` uses image id
    /// `session_id_base() + 0xB000 + i`, distinct from the cover span
    /// (base..base + 0x8000), the background layer (base + 0x8000 + 1), the
    /// picker preview (base + 0x9000) and the mini cover (base + 0xA000).
    pub fn new(proto: Protocol, cell_w: u16, cell_h: u16) -> Self {
        let id_base = session_id_base().wrapping_add(HOME_ART_ID_OFFSET);
        Self::with_image_id_base(proto, cell_w, cell_h, id_base)
    }

    /// Explicit image id base (tests / custom namespaces). Slot `i` uses
    /// `id_base + i`. Never sends `d=A`.
    pub fn with_image_id_base(proto: Protocol, cell_w: u16, cell_h: u16, id_base: u32) -> Self {
        let (tx, rx) = if proto == Protocol::Kitty {
            spawn_worker()
        } else {
            let (_tx, rx) = mpsc::channel::<CoverResult>();
            (None, rx)
        };
        Self {
            proto,
            cell_w: cell_w.max(1),
            cell_h: cell_h.max(1),
            id_base: id_base.max(1),
            next_placement_id: 1,
            next_generation: 0,
            tx,
            rx,
            slots: (0..HOME_ART_MAX_TILES)
                .map(|_| SlotState::default())
                .collect(),
            cache: VecDeque::new(),
            failed: VecDeque::new(),
            stats: HomeArtCacheStats::default(),
            last_outcome: HomeArtEvent::Unchanged,
            bytes_written: 0,
        }
    }

    /// Owned Kitty image id of `slot`, or None when out of range.
    pub fn image_id(&self, slot: usize) -> Option<u32> {
        (slot < HOME_ART_MAX_TILES).then(|| self.image_id_for(slot))
    }

    fn image_id_for(&self, slot: usize) -> u32 {
        self.id_base.wrapping_add(slot as u32).max(1)
    }

    pub fn placed_len(&self) -> usize {
        self.slots.iter().filter(|slot| slot.placed.is_some()).count()
    }

    pub fn placed_rect(&self, slot: usize) -> Option<Rect> {
        self.slots
            .get(slot)?
            .placed
            .as_ref()
            .map(|placed| placed.key.rect())
    }

    pub fn current_placement_id(&self, slot: usize) -> Option<u32> {
        self.slots
            .get(slot)?
            .placed
            .as_ref()
            .map(|placed| placed.placement_id)
    }

    pub fn cached_len(&self) -> usize {
        self.cache.len()
    }

    pub fn cache_stats(&self) -> HomeArtCacheStats {
        self.stats
    }

    pub fn last_outcome(&self) -> HomeArtEvent {
        self.last_outcome
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Per-frame sync. Call on every frame with the visible home tiles (or
    /// None when the home wall is not showing). Unchanged tiles write 0 bytes.
    pub fn sync<W: Write>(
        &mut self,
        out: &mut W,
        want: Option<&HomeArtWant>,
        _now: Instant,
    ) -> io::Result<HomeArtOutcome> {
        let mut sink = Counting {
            inner: out,
            count: 0,
        };
        let parts = self.sync_inner(&mut sink, want)?;
        let bytes = sink.count;
        self.bytes_written = self.bytes_written.saturating_add(bytes);
        self.last_outcome = parts.outcome;
        let placed = self.placed_len();
        Ok(HomeArtOutcome {
            outcome: parts.outcome,
            bytes,
            error: parts.error,
            cached: parts.cached,
            placed,
            cache_len: self.cache.len(),
        })
    }

    /// Remove every owned image from the terminal. Idempotent; never sends
    /// `d=A`. The encoded-PNG cache is kept so returning to the home room is
    /// instant. Non-Kitty backends write zero bytes.
    pub fn clear_own<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        for slot in &mut self.slots {
            slot.inflight = None;
        }
        if self.proto != Protocol::Kitty {
            for slot in &mut self.slots {
                slot.placed = None;
            }
            return Ok(());
        }
        let mut wrote = false;
        for slot in 0..HOME_ART_MAX_TILES {
            if self.slots[slot].placed.take().is_some() {
                kitty_delete_image(out, self.image_id_for(slot))?;
                wrote = true;
            }
        }
        if wrote {
            out.flush()?;
        }
        Ok(())
    }

    fn sync_inner<W: Write>(
        &mut self,
        out: &mut W,
        want: Option<&HomeArtWant>,
    ) -> io::Result<Parts> {
        if self.proto != Protocol::Kitty {
            for slot in &mut self.slots {
                slot.inflight = None;
                slot.placed = None;
            }
            return Ok(Parts::new(HomeArtEvent::Unsupported));
        }

        // 1. Collect finished worker decodes. Results whose generation/key no
        // longer match a slot's in-flight job (or a slot whose want changed
        // since the request) are stale and dropped.
        let mut just_decoded: HashSet<CoverCacheKey> = HashSet::new();
        let mut error: Option<String> = None;
        while let Ok(result) = self.rx.try_recv() {
            let Some(slot) = self.slot_accepting(&result, want) else {
                continue;
            };
            let Some(inflight) = self.slots[slot].inflight.take() else {
                continue;
            };
            match result.outcome {
                Ok(png) => {
                    just_decoded.insert(result.key.clone());
                    self.cache_put(result.key, png);
                }
                Err(message) => {
                    let failed_key = FailedKey {
                        playlist_id: inflight.playlist_id,
                        path: inflight.cache.path,
                        fingerprint: inflight.cache.fingerprint,
                    };
                    if !self.is_failed(&failed_key) {
                        self.mark_failed(failed_key);
                        if error.is_none() {
                            error = Some(message);
                        }
                    }
                }
            }
        }

        // 2. Materialise the desired slots (bounded to HOME_ART_MAX_TILES).
        let tiles: &[HomeArtTile] = want.map(|want| want.tiles.as_slice()).unwrap_or(&[]);
        let bounded = tiles.len().min(HOME_ART_MAX_TILES);

        let mut deleted_any = false;
        let mut uploaded_any = false;
        let mut uploaded_cached_any = false;
        let mut uploaded_fresh_any = false;
        let mut loading_any = false;
        let mut failed_any = false;
        let mut desired_any = false;

        for slot in 0..HOME_ART_MAX_TILES {
            let desired = if slot < bounded {
                self.want_key(&tiles[slot])
            } else {
                None
            };
            let Some(desired) = desired else {
                // No tile (or zero-size / empty cover) for this slot: drop the
                // old owned image and abandon any in-flight decode.
                self.slots[slot].inflight = None;
                if self.delete_placed(out, slot)? {
                    deleted_any = true;
                }
                continue;
            };
            desired_any = true;

            // Changed content or rectangle: remove the old owned image id
            // first so a stale picture can never linger under the new tile.
            let placed_same = self.slots[slot]
                .placed
                .as_ref()
                .map(|placed| placed.key == desired)
                .unwrap_or(false);
            if !placed_same && self.delete_placed(out, slot)? {
                deleted_any = true;
            }
            // An in-flight job for a cache key the slot no longer wants is
            // abandoned; its result is dropped by `slot_accepting`.
            let keep_inflight = self.slots[slot]
                .inflight
                .as_ref()
                .map(|inflight| desired.cache_ref() == Some(&inflight.cache))
                .unwrap_or(false);
            if !keep_inflight {
                self.slots[slot].inflight = None;
            }
            if placed_same {
                continue;
            }
            match &desired {
                WantKey::Clef { .. } => {
                    let png = clef_icon::clef_png_512();
                    self.upload_placed(out, slot, &desired, png)?;
                    uploaded_any = true;
                }
                WantKey::Cover {
                    playlist_id,
                    cache,
                    ..
                } => {
                    if self.is_failed_key(*playlist_id, cache) {
                        failed_any = true;
                        continue;
                    }
                    if let Some(png) = self.cache_lookup(cache) {
                        if just_decoded.contains(cache) {
                            uploaded_fresh_any = true;
                        } else {
                            self.stats.cache_hits += 1;
                            uploaded_cached_any = true;
                        }
                        self.upload_placed(out, slot, &desired, png.as_slice())?;
                        uploaded_any = true;
                        continue;
                    }
                    if self.slots[slot].inflight.is_some() {
                        loading_any = true;
                        continue;
                    }
                    match self.request_decode(slot, *playlist_id, cache) {
                        Ok(()) => loading_any = true,
                        Err(message) => {
                            let failed_key = FailedKey {
                                playlist_id: *playlist_id,
                                path: cache.path.clone(),
                                fingerprint: cache.fingerprint,
                            };
                            if !self.is_failed(&failed_key) {
                                self.mark_failed(failed_key);
                                if error.is_none() {
                                    error = Some(message);
                                }
                            }
                            failed_any = true;
                        }
                    }
                }
            }
        }

        if uploaded_any || deleted_any {
            out.flush()?;
        }

        let outcome = if !desired_any {
            if deleted_any {
                HomeArtEvent::Deleted
            } else {
                HomeArtEvent::Unchanged
            }
        } else if uploaded_any {
            HomeArtEvent::Placed
        } else if error.is_some() || failed_any {
            HomeArtEvent::Failed
        } else if loading_any {
            HomeArtEvent::Loading
        } else {
            HomeArtEvent::Reused
        };
        let cached = uploaded_cached_any && !uploaded_fresh_any;
        Ok(Parts {
            outcome,
            error,
            cached,
        })
    }

    /// Resolve one wanted tile into its visual key. Zero-area rectangles and
    /// empty cover paths resolve to None (slot cleared); a missing file is
    /// still a Cover key whose fingerprint is None, so the worker reports the
    /// IO error once and a later file appearance changes the key.
    fn want_key(&self, tile: &HomeArtTile) -> Option<WantKey> {
        if tile.rect.width == 0 || tile.rect.height == 0 {
            return None;
        }
        match &tile.source {
            HomeArtSource::Clef => Some(WantKey::Clef { rect: tile.rect }),
            HomeArtSource::Cover { playlist_id, path } => {
                if path.as_os_str().is_empty() {
                    return Some(WantKey::Clef { rect: tile.rect });
                }
                let fingerprint = file_fingerprint(path);
                let (px_w, px_h) = target_px(tile.rect, self.cell_w, self.cell_h);
                Some(WantKey::Cover {
                    playlist_id: *playlist_id,
                    cache: CoverCacheKey {
                        path: path.clone(),
                        fingerprint,
                        px_w,
                        px_h,
                    },
                    x: tile.rect.x,
                    y: tile.rect.y,
                    cols: tile.rect.width,
                    rows: tile.rect.height,
                })
            }
        }
    }

    /// A worker result is accepted only when it matches a slot's in-flight
    /// generation and key, and the slot still wants that exact cover key on
    /// this frame.
    fn slot_accepting(&self, result: &CoverResult, want: Option<&HomeArtWant>) -> Option<usize> {
        let tiles: &[HomeArtTile] = want.map(|want| want.tiles.as_slice()).unwrap_or(&[]);
        (0..HOME_ART_MAX_TILES.min(tiles.len())).find(|&slot| {
            let Some(inflight) = self.slots[slot].inflight.as_ref() else {
                return false;
            };
            if inflight.generation != result.generation || inflight.cache != result.key {
                return false;
            }
            matches!(
                self.want_key(&tiles[slot]),
                Some(WantKey::Cover { cache, .. }) if cache == result.key
            )
        })
    }

    fn request_decode(
        &mut self,
        slot: usize,
        playlist_id: i64,
        key: &CoverCacheKey,
    ) -> Result<(), String> {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        let request = CoverRequest {
            generation,
            key: key.clone(),
            source: key.path.clone(),
        };
        let sent = match &self.tx {
            Some(tx) => tx.send(request).is_ok(),
            None => false,
        };
        if !sent {
            self.tx = None;
            self.slots[slot].inflight = None;
            return Err("home art worker unavailable".to_string());
        }
        self.slots[slot].inflight = Some(Inflight {
            generation,
            cache: key.clone(),
            playlist_id,
        });
        self.stats.decodes += 1;
        Ok(())
    }

    /// Delete the owned image id of `slot` (never `d=A`).
    fn delete_placed<W: Write>(&mut self, out: &mut W, slot: usize) -> io::Result<bool> {
        if self.slots[slot].placed.take().is_some() {
            kitty_delete_image(out, self.image_id_for(slot))?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn upload_placed<W: Write>(
        &mut self,
        out: &mut W,
        slot: usize,
        key: &WantKey,
        png: &[u8],
    ) -> io::Result<()> {
        // Defensive: an old image on this slot must be gone before upload.
        self.delete_placed(out, slot)?;
        let placement_id = self.alloc_placement_id();
        kitty_upload_png(
            out,
            key.rect(),
            self.image_id_for(slot),
            placement_id,
            png,
            Some(HOME_ART_Z),
        )?;
        self.slots[slot].placed = Some(PlacedTile {
            key: key.clone(),
            placement_id,
        });
        Ok(())
    }

    fn alloc_placement_id(&mut self) -> u32 {
        let id = self.next_placement_id.max(1);
        self.next_placement_id = id.wrapping_add(1).max(1);
        id
    }

    fn cache_lookup(&mut self, key: &CoverCacheKey) -> Option<Arc<Vec<u8>>> {
        let position = self.cache.iter().position(|entry| &entry.key == key)?;
        let entry = self.cache.remove(position)?;
        let png = entry.png.clone();
        self.cache.push_back(entry);
        Some(png)
    }

    fn cache_put(&mut self, key: CoverCacheKey, png: Arc<Vec<u8>>) {
        if let Some(position) = self.cache.iter().position(|entry| entry.key == key) {
            self.cache.remove(position);
        }
        self.cache.push_back(CacheEntry { key, png });
        while self.cache.len() > HOME_ART_CACHE_CAPACITY {
            self.cache.pop_front();
        }
    }

    fn mark_failed(&mut self, key: FailedKey) {
        if self.is_failed(&key) {
            return;
        }
        if self.failed.len() >= FAILED_KEY_CAPACITY {
            self.failed.pop_front();
        }
        self.failed.push_back(key);
    }

    fn is_failed(&self, key: &FailedKey) -> bool {
        self.failed.iter().any(|existing| {
            existing.playlist_id == key.playlist_id
                && existing.path == key.path
                && existing.fingerprint == key.fingerprint
        })
    }

    fn is_failed_key(&self, playlist_id: i64, cache: &CoverCacheKey) -> bool {
        self.failed.iter().any(|existing| {
            existing.playlist_id == playlist_id
                && existing.path == cache.path
                && existing.fingerprint == cache.fingerprint
        })
    }
}

fn spawn_worker() -> (Option<Sender<CoverRequest>>, Receiver<CoverResult>) {
    let (req_tx, req_rx) = mpsc::channel::<CoverRequest>();
    let (res_tx, res_rx) = mpsc::channel::<CoverResult>();
    let handle = thread::Builder::new()
        .name("ymp-home-art".to_string())
        .spawn(move || {
            while let Ok(request) = req_rx.recv() {
                let outcome = decode_cover_png(&request.source, request.key.px_w, request.key.px_h);
                let result = CoverResult {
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
fn decode_cover_png(source: &Path, px_w: u32, px_h: u32) -> Result<Arc<Vec<u8>>, String> {
    let px_w = px_w.clamp(1, MAX_HOME_ART_PX);
    let px_h = px_h.clamp(1, MAX_HOME_ART_PX);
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

/// Target pixel size for a cell rectangle, clamped to [`MAX_HOME_ART_PX`].
fn target_px(rect: Rect, cell_w: u16, cell_h: u16) -> (u32, u32) {
    let cw = cell_w.max(1) as u32;
    let ch = cell_h.max(1) as u32;
    clamp_home_art_px(
        (rect.width as u32).saturating_mul(cw).max(1),
        (rect.height as u32).saturating_mul(ch).max(1),
    )
}

/// Scale `px_w x px_h` down proportionally when the longest edge exceeds
/// [`MAX_HOME_ART_PX`]. Every dimension stays at least 1.
pub fn clamp_home_art_px(px_w: u32, px_h: u32) -> (u32, u32) {
    let w = px_w.max(1);
    let h = px_h.max(1);
    let longest = w.max(h);
    if longest <= MAX_HOME_ART_PX {
        return (w, h);
    }
    let longest64 = longest as u64;
    let max64 = MAX_HOME_ART_PX as u64;
    let nw = ((w as u64 * max64 / longest64).max(1) as u32).min(MAX_HOME_ART_PX);
    let nh = ((h as u64 * max64 / longest64).max(1) as u32).min(MAX_HOME_ART_PX);
    (nw, nh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use image::{GenericImageView, Rgb, RgbImage};
    use std::path::Path;
    use std::thread;
    use std::time::Duration;

    const TEST_BASE: u32 = 60_000;

    fn write_png(path: &Path, width: u32, height: u32, rgb: [u8; 3]) {
        let img = RgbImage::from_pixel(width, height, Rgb(rgb));
        img.save(path).expect("write test png");
    }

    fn clef_tile(x: u16, y: u16, w: u16, h: u16) -> HomeArtTile {
        HomeArtTile {
            rect: Rect::new(x, y, w, h),
            source: HomeArtSource::Clef,
        }
    }

    fn cover_tile(playlist_id: i64, path: &Path, rect: Rect) -> HomeArtTile {
        HomeArtTile {
            rect,
            source: HomeArtSource::Cover {
                playlist_id,
                path: path.to_path_buf(),
            },
        }
    }

    fn want(tiles: Vec<HomeArtTile>) -> HomeArtWant {
        HomeArtWant { tiles }
    }

    fn sync_vec(
        engine: &mut HomeArtEngine,
        want: Option<&HomeArtWant>,
    ) -> (Vec<u8>, HomeArtOutcome) {
        let mut buf = Vec::new();
        let out = engine
            .sync(&mut buf, want, Instant::now())
            .expect("sync must not fail on a Vec sink");
        (buf, out)
    }

    /// Poll frames until `done` holds (or fail after 5 s), accumulating bytes.
    fn wait_for(
        engine: &mut HomeArtEngine,
        want: Option<&HomeArtWant>,
        mut done: impl FnMut(&HomeArtOutcome) -> bool,
    ) -> (Vec<u8>, HomeArtOutcome) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut all = Vec::new();
        loop {
            let (buf, out) = sync_vec(engine, want);
            all.extend_from_slice(&buf);
            if done(&out) {
                return (all, out);
            }
            assert!(Instant::now() < deadline, "timed out waiting for home art: {out:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn delete_bytes_for(ids: &[u32]) -> Vec<u8> {
        let mut out = Vec::new();
        for id in ids {
            out.extend_from_slice(format!("\x1b_Ga=d,d=i,i={id}\x1b\\").as_bytes());
        }
        out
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

    fn decode_one_upload(bytes: &[u8]) -> image::DynamicImage {
        let uploads = kitty_uploads(bytes);
        assert_eq!(uploads.len(), 1, "expected exactly one Kitty upload");
        image::load_from_memory(&uploads[0]).expect("upload payload must be a PNG")
    }

    #[test]
    fn clef_png_512_is_an_embedded_512_png() {
        let png = clef_icon::clef_png_512();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let img = image::load_from_memory(png).expect("embedded clef PNG decodes");
        assert_eq!(img.dimensions(), (512, 512));
    }

    #[test]
    fn image_id_offsets_do_not_collide_with_cover_background_preview_or_mini() {
        let base = session_id_base();
        let engine = HomeArtEngine::new(Protocol::Kitty, 8, 17);
        assert_eq!(engine.image_id(0), Some(base.wrapping_add(0xB000).max(1)));
        assert_eq!(
            engine.image_id(HOME_ART_MAX_TILES - 1),
            Some(base.wrapping_add(0xB000 + (HOME_ART_MAX_TILES as u32 - 1)).max(1))
        );
        assert_eq!(engine.image_id(HOME_ART_MAX_TILES), None);
        for slot in 0..HOME_ART_MAX_TILES {
            let id = engine.image_id(slot).unwrap();
            assert!(!(base..base.saturating_add(0x8000)).contains(&id));
            assert_ne!(id, base.wrapping_add(0x8000).wrapping_add(1));
            assert_ne!(id, base.wrapping_add(0x9000).max(1));
            assert_ne!(id, base.wrapping_add(0xA000).max(1));
        }
        drop(engine);
    }

    #[test]
    fn non_kitty_backends_write_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.png");
        write_png(&path, 16, 16, [1, 2, 3]);
        let w = want(vec![
            clef_tile(1, 1, 8, 4),
            cover_tile(7, &path, Rect::new(10, 1, 8, 4)),
        ]);
        for proto in [Protocol::Blocks, Protocol::Iterm2, Protocol::Off] {
            let mut engine = HomeArtEngine::with_image_id_base(proto, 8, 17, TEST_BASE);
            for _ in 0..3 {
                let (bytes, out) = sync_vec(&mut engine, Some(&w));
                assert!(bytes.is_empty(), "{proto:?} writes zero bytes");
                assert_eq!(out.outcome, HomeArtEvent::Unsupported);
                assert_eq!(out.bytes, 0);
                assert_eq!(out.placed, 0);
                assert!(out.error.is_none());
            }
            assert_eq!(engine.placed_len(), 0);
            assert_eq!(engine.cache_stats().decodes, 0);
            assert_eq!(engine.cached_len(), 0);
            let mut buf = Vec::new();
            engine.clear_own(&mut buf).unwrap();
            assert!(buf.is_empty());
            let (bytes, out) = sync_vec(&mut engine, None);
            assert!(bytes.is_empty());
            assert_eq!(out.outcome, HomeArtEvent::Unsupported);
        }
    }

    #[test]
    fn clef_tiles_upload_reuse_move_and_clear_only_own_ids() {
        let mut engine = HomeArtEngine::with_image_id_base(Protocol::Kitty, 8, 17, TEST_BASE);
        let w = want(vec![clef_tile(2, 3, 8, 4), clef_tile(12, 3, 8, 4)]);
        let (bytes, out) = sync_vec(&mut engine, Some(&w));
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        assert_eq!(out.bytes, bytes.len() as u64);
        assert_eq!(out.placed, 2);
        assert!(out.error.is_none());
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!text.contains("d=A"));
        assert_eq!(text.matches("a=T").count(), 2);
        assert!(
            text.contains(&format!(
                "i={},p=1,C=1,c=8,r=4,q=2,z=0,m=1;",
                TEST_BASE
            )),
            "clef PNG is multi-chunk; first chunk carries m=1"
        );
        assert!(
            text.contains(&format!(
                "i={},p=2,C=1,c=8,r=4,q=2,z=0,m=1;",
                TEST_BASE + 1
            )),
            "second clef tile header"
        );
        assert!(text.contains("\x1b[4;3H"), "first tile at (2,3): {text:?}");
        assert!(text.contains("\x1b[4;13H"), "second tile at (12,3): {text:?}");
        let uploads = kitty_uploads(&bytes);
        assert_eq!(uploads.len(), 2);
        assert_eq!(uploads[0].as_slice(), clef_icon::clef_png_512());
        assert_eq!(uploads[1].as_slice(), clef_icon::clef_png_512());
        assert_eq!(engine.placed_rect(0), Some(Rect::new(2, 3, 8, 4)));
        assert_eq!(engine.placed_rect(1), Some(Rect::new(12, 3, 8, 4)));
        assert_eq!(engine.current_placement_id(0), Some(1));
        assert_eq!(engine.current_placement_id(1), Some(2));

        // Steady state: zero bytes, Reused.
        let (bytes, out) = sync_vec(&mut engine, Some(&w));
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, HomeArtEvent::Reused);
        assert_eq!(out.bytes, 0);
        assert_eq!(out.placed, 2);

        // Moving tile 1 deletes its own image id and re-uploads only that tile.
        let moved = want(vec![clef_tile(2, 3, 8, 4), clef_tile(14, 3, 8, 4)]);
        let (bytes, out) = sync_vec(&mut engine, Some(&moved));
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        let del = delete_bytes_for(&[TEST_BASE + 1]);
        assert!(bytes.starts_with(&del), "old owned image deleted first");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!text.contains("d=A"));
        assert_eq!(text.matches("a=T").count(), 1);
        assert!(text.contains(&format!("i={},p=3,", TEST_BASE + 1)), "{text:?}");
        assert_eq!(engine.placed_rect(1), Some(Rect::new(14, 3, 8, 4)));

        // clear_own deletes both own ids, never d=A, and is idempotent.
        let mut buf = Vec::new();
        engine.clear_own(&mut buf).unwrap();
        assert_eq!(buf, delete_bytes_for(&[TEST_BASE, TEST_BASE + 1]));
        assert!(!String::from_utf8_lossy(&buf).contains("d=A"));
        assert_eq!(engine.placed_len(), 0);
        let mut buf = Vec::new();
        engine.clear_own(&mut buf).unwrap();
        assert!(buf.is_empty(), "clear_own is idempotent");

        // An empty want deletes what is placed; None / empty stays silent.
        let (_, out) = sync_vec(&mut engine, Some(&w));
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        let (bytes, out) = sync_vec(&mut engine, None);
        assert_eq!(out.outcome, HomeArtEvent::Deleted);
        assert_eq!(bytes, delete_bytes_for(&[TEST_BASE, TEST_BASE + 1]));
        assert!(!String::from_utf8_lossy(&bytes).contains("d=A"));
        assert_eq!(out.placed, 0);

        let (_, out) = sync_vec(&mut engine, Some(&w));
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        let empty = HomeArtWant::default();
        let (bytes, out) = sync_vec(&mut engine, Some(&empty));
        assert_eq!(out.outcome, HomeArtEvent::Deleted);
        assert_eq!(bytes, delete_bytes_for(&[TEST_BASE, TEST_BASE + 1]));
        let (bytes, out) = sync_vec(&mut engine, Some(&empty));
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, HomeArtEvent::Unchanged);
        let (bytes, out) = sync_vec(&mut engine, None);
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, HomeArtEvent::Unchanged);
    }

    #[test]
    fn cover_tiles_decode_async_cache_and_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        write_png(&a, 40, 30, [255, 0, 0]);
        write_png(&b, 24, 24, [0, 0, 255]);
        let mut engine = HomeArtEngine::with_image_id_base(Protocol::Kitty, 8, 17, TEST_BASE);
        let rect = Rect::new(2, 1, 8, 4); // 64×68 px target
        let wa = want(vec![cover_tile(100, &a, rect)]);
        let (bytes, out) = sync_vec(&mut engine, Some(&wa));
        assert!(bytes.is_empty(), "first frame only requests a decode");
        assert_eq!(out.outcome, HomeArtEvent::Loading);
        assert_eq!(out.placed, 0);
        let (bytes, out) = wait_for(&mut engine, Some(&wa), |o| o.outcome != HomeArtEvent::Loading);
        assert_eq!(out.outcome, HomeArtEvent::Placed, "{out:?}");
        assert_eq!(out.placed, 1);
        assert!(!out.cached);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!text.contains("d=A"));
        assert!(
            text.contains(&format!(
                "i={},p=1,C=1,c=8,r=4,q=2,z=0,m=0;",
                TEST_BASE
            )),
            "{text:?}"
        );
        let img = decode_one_upload(&bytes);
        assert_eq!(img.dimensions(), (64, 68));
        assert_eq!(img.to_rgb8().get_pixel(10, 10).0, [255, 0, 0]);
        assert_eq!(engine.cache_stats().decodes, 1);
        assert_eq!(engine.cached_len(), 1);

        // Steady state: zero bytes, Reused.
        let (bytes, out) = sync_vec(&mut engine, Some(&wa));
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, HomeArtEvent::Reused);
        assert_eq!(out.placed, 1);

        // Switch to B: old owned id deleted first, then async decode.
        let wb = want(vec![cover_tile(101, &b, rect)]);
        let (bytes, out) = sync_vec(&mut engine, Some(&wb));
        assert_eq!(out.outcome, HomeArtEvent::Loading);
        assert_eq!(bytes, delete_bytes_for(&[TEST_BASE]));
        assert_eq!(engine.cache_stats().decodes, 2);
        let (bytes, out) = wait_for(&mut engine, Some(&wb), |o| o.outcome != HomeArtEvent::Loading);
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        let img = decode_one_upload(&bytes);
        assert_eq!(img.to_rgb8().get_pixel(10, 10).0, [0, 0, 255]);
        assert_eq!(engine.cache_stats().decodes, 2);
        assert_eq!(engine.cached_len(), 2);

        // Back to A: cache hit in the same call (delete B + upload A), no decode.
        let (bytes, out) = sync_vec(&mut engine, Some(&wa));
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        assert!(out.cached, "A came from the encoded-PNG cache");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!text.contains("d=A"));
        assert_eq!(text.matches("a=T").count(), 1);
        let del = delete_bytes_for(&[TEST_BASE]);
        assert!(bytes.starts_with(&del), "old image deleted before cache upload");
        assert_eq!(engine.cache_stats().decodes, 2, "cache hit launches no decode");
        let img = decode_one_upload(&bytes);
        assert_eq!(img.to_rgb8().get_pixel(10, 10).0, [255, 0, 0]);
        assert_eq!(engine.current_placement_id(0), Some(3));
    }

    #[test]
    fn failed_covers_delete_old_slot_images_report_once_and_recover() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.png");
        let missing = dir.path().join("missing.png");
        let corrupt = dir.path().join("corrupt.png");
        write_png(&good, 16, 16, [9, 9, 9]);
        std::fs::write(&corrupt, b"not an image").unwrap();
        let rect = Rect::new(2, 1, 8, 4);
        let mut engine = HomeArtEngine::with_image_id_base(Protocol::Kitty, 8, 17, TEST_BASE);
        let wg = want(vec![cover_tile(1, &good, rect)]);
        let (_, out) = wait_for(&mut engine, Some(&wg), |o| o.outcome != HomeArtEvent::Loading);
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        assert_eq!(engine.placed_len(), 1);

        // Missing file: old image removed first, then fails once, no upload.
        let wm = want(vec![cover_tile(2, &missing, rect)]);
        let (bytes, out) = sync_vec(&mut engine, Some(&wm));
        assert_eq!(out.outcome, HomeArtEvent::Loading);
        assert_eq!(bytes, delete_bytes_for(&[TEST_BASE]), "old image deleted on change");
        let (bytes, out) = wait_for(&mut engine, Some(&wm), |o| o.outcome != HomeArtEvent::Loading);
        assert_eq!(out.outcome, HomeArtEvent::Failed);
        assert!(out.error.is_some(), "first failure reports an error: {out:?}");
        assert_eq!(out.placed, 0);
        assert!(!bytes.windows(3).any(|w| w == b"a=T"), "no upload on failure");
        assert!(!String::from_utf8_lossy(&bytes).contains("d=A"));
        assert_eq!(engine.placed_len(), 0);
        for _ in 0..3 {
            let (bytes, out) = sync_vec(&mut engine, Some(&wm));
            assert!(bytes.is_empty(), "failed source must not retry or write bytes");
            assert_eq!(out.outcome, HomeArtEvent::Failed);
            assert!(out.error.is_none(), "error reported only once");
        }
        // Resizing the same failing source does not re-report it.
        let wm_big = want(vec![cover_tile(2, &missing, Rect::new(2, 1, 12, 6))]);
        let (bytes, out) = sync_vec(&mut engine, Some(&wm_big));
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, HomeArtEvent::Failed);
        assert!(out.error.is_none());

        // Corrupt bytes: same behaviour, no panic, no partial upload.
        let wc = want(vec![cover_tile(3, &corrupt, rect)]);
        let (bytes, out) = sync_vec(&mut engine, Some(&wc));
        assert_eq!(out.outcome, HomeArtEvent::Loading);
        assert!(bytes.is_empty());
        let (bytes, out) = wait_for(&mut engine, Some(&wc), |o| o.outcome != HomeArtEvent::Loading);
        assert_eq!(out.outcome, HomeArtEvent::Failed);
        assert!(out.error.is_some());
        assert!(!bytes.windows(3).any(|w| w == b"a=T"));
        assert!(!String::from_utf8_lossy(&bytes).contains("d=A"));
        assert_eq!(engine.placed_len(), 0);
        let (bytes, out) = sync_vec(&mut engine, Some(&wc));
        assert!(bytes.is_empty());
        assert_eq!(out.outcome, HomeArtEvent::Failed);
        assert!(out.error.is_none());

        // A good cover still works afterwards.
        let (_, out) = wait_for(&mut engine, Some(&wg), |o| o.outcome != HomeArtEvent::Loading);
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        assert_eq!(engine.placed_len(), 1);
    }

    #[test]
    fn stale_results_are_dropped_and_slot_changes_clean_up_owned_ids() {
        let dir = tempfile::tempdir().unwrap();
        let slow = dir.path().join("slow.png");
        let fast = dir.path().join("fast.png");
        let second = dir.path().join("second.png");
        write_png(&slow, 800, 800, [255, 0, 0]);
        write_png(&fast, 16, 16, [0, 255, 0]);
        write_png(&second, 16, 16, [0, 0, 255]);
        let rect = Rect::new(1, 1, 8, 4);
        let mut engine = HomeArtEngine::with_image_id_base(Protocol::Kitty, 8, 17, TEST_BASE);
        let w_slow = want(vec![cover_tile(1, &slow, rect)]);
        let w_fast = want(vec![cover_tile(1, &fast, rect)]);

        // Request A (slow), then switch to B (fast) before A completes.
        let (bytes, out) = sync_vec(&mut engine, Some(&w_slow));
        assert_eq!(out.outcome, HomeArtEvent::Loading);
        assert!(bytes.is_empty());
        let (bytes, out) = sync_vec(&mut engine, Some(&w_fast));
        assert_eq!(out.outcome, HomeArtEvent::Loading);
        assert!(bytes.is_empty(), "no placement existed to delete");
        let (bytes, out) = wait_for(&mut engine, Some(&w_fast), |o| o.outcome != HomeArtEvent::Loading);
        assert_eq!(out.outcome, HomeArtEvent::Placed, "{out:?}");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert_eq!(text.matches("a=T").count(), 1, "only the fast cover uploads: {text:?}");
        assert!(!text.contains("d=A"));
        let img = decode_one_upload(&bytes);
        assert_eq!(img.to_rgb8().get_pixel(4, 4).0, [0, 255, 0]);
        assert_eq!(engine.placed_rect(0), Some(rect));
        assert_eq!(engine.cached_len(), 1, "stale slow result never enters the cache");

        // Slot layout change: [clef, second] — slot 0 switches cover -> clef
        // (delete own id then upload), slot 1 loads the new cover.
        let two = want(vec![clef_tile(2, 1, 8, 4), cover_tile(2, &second, rect)]);
        let (bytes, out) = sync_vec(&mut engine, Some(&two));
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(bytes.starts_with(&delete_bytes_for(&[TEST_BASE])));
        assert_eq!(text.matches("a=T").count(), 1);
        assert!(text.contains(&format!("i={},p=", TEST_BASE)));
        assert!(!text.contains("d=A"));
        let (bytes, out) = wait_for(&mut engine, Some(&two), |o| {
            o.outcome == HomeArtEvent::Reused || o.outcome == HomeArtEvent::Failed
        });
        assert_eq!(out.outcome, HomeArtEvent::Reused, "{out:?}");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains(&format!("i={},p=", TEST_BASE + 1)), "{text:?}");
        assert!(!text.contains("d=A"));
        assert_eq!(engine.placed_rect(0), Some(Rect::new(2, 1, 8, 4)));
        assert_eq!(engine.placed_rect(1), Some(rect));

        // Drop the first tile: slot 0 re-binds to the cached cover, slot 1's
        // owned image is deleted. Only own ids are touched.
        let one = want(vec![cover_tile(2, &second, rect)]);
        let (bytes, out) = sync_vec(&mut engine, Some(&one));
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        assert!(out.cached, "second cover is served from the cache");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!text.contains("d=A"));
        assert_eq!(text.matches("a=T").count(), 1);
        assert!(bytes.windows(delete_bytes_for(&[TEST_BASE]).len()).any(|w| w == delete_bytes_for(&[TEST_BASE])));
        assert!(bytes.windows(delete_bytes_for(&[TEST_BASE + 1]).len()).any(|w| w == delete_bytes_for(&[TEST_BASE + 1])));
        assert!(!text.contains(&format!("i={},p=", TEST_BASE + 1)));
        assert_eq!(engine.placed_len(), 1);
        assert_eq!(engine.placed_rect(0), Some(rect));
        assert_eq!(engine.placed_rect(1), None);
    }

    #[test]
    fn sixteen_tile_cap_and_encoded_cache_capacity() {
        let mut engine = HomeArtEngine::with_image_id_base(Protocol::Kitty, 8, 17, TEST_BASE);
        let tiles: Vec<HomeArtTile> = (0..(HOME_ART_MAX_TILES + 2))
            .map(|i| clef_tile(i as u16 * 4, 0, 4, 2))
            .collect();
        let w = want(tiles);
        let (bytes, out) = sync_vec(&mut engine, Some(&w));
        assert_eq!(out.outcome, HomeArtEvent::Placed);
        assert_eq!(out.placed, HOME_ART_MAX_TILES);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert_eq!(text.matches("a=T").count(), HOME_ART_MAX_TILES);
        assert!(!text.contains(&format!("i={},p=", TEST_BASE + HOME_ART_MAX_TILES as u32)));
        assert!(!text.contains("d=A"));

        // Clearing drops all 16 owned ids and nothing else.
        let mut cleared = Vec::new();
        engine.clear_own(&mut cleared).unwrap();
        let expected: Vec<u32> = (0..HOME_ART_MAX_TILES as u32).map(|i| TEST_BASE + i).collect();
        assert_eq!(cleared, delete_bytes_for(&expected));

        // Encoded cache keeps only the most recent HOME_ART_CACHE_CAPACITY PNGs.
        let dir = tempfile::tempdir().unwrap();
        let mut engine = HomeArtEngine::with_image_id_base(Protocol::Kitty, 8, 17, TEST_BASE);
        let rect = Rect::new(1, 1, 8, 4);
        for index in 0..(HOME_ART_CACHE_CAPACITY + 2) {
            let path = dir.path().join(format!("img-{index}.png"));
            write_png(&path, 8, 8, [index as u8 * 10, 0, 0]);
            let w = want(vec![cover_tile(index as i64, &path, rect)]);
            let (_, out) = wait_for(&mut engine, Some(&w), |o| o.outcome != HomeArtEvent::Loading);
            assert_eq!(out.outcome, HomeArtEvent::Placed, "{out:?}");
            assert!(!out.cached);
            assert!(engine.cached_len() <= HOME_ART_CACHE_CAPACITY);
        }
        assert_eq!(engine.cached_len(), HOME_ART_CACHE_CAPACITY);
        assert_eq!(
            engine.cache_stats().decodes,
            (HOME_ART_CACHE_CAPACITY + 2) as u64
        );
    }

    #[test]
    fn pixel_targets_are_clamped_to_the_max_edge() {
        assert_eq!(clamp_home_art_px(0, 0), (1, 1));
        assert_eq!(clamp_home_art_px(64, 68), (64, 68));
        assert_eq!(clamp_home_art_px(512, 512), (512, 512));
        assert_eq!(clamp_home_art_px(1024, 512), (512, 256));
        assert_eq!(clamp_home_art_px(2400, 3400), (361, 512));
        let (w, h) = target_px(Rect::new(0, 0, 300, 200), 8, 17);
        assert!(w <= MAX_HOME_ART_PX && h <= MAX_HOME_ART_PX);
        assert!(w >= 1 && h >= 1);
        assert_eq!((w, h), clamp_home_art_px(2400, 3400));
    }
}
