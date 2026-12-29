//! Cover graphics state machine, protocol backends, decode generations and cache.
//!
//! Spec: docs/ymp.md section 5 (covers and graphics protocol), section 8.2
//! [graphics], acceptance YMP-COV-01..07 and YMP-TERM-02.
//!
//! Every frame the UI calls Graphics::sync with an explicit CoverTarget --
//! including CoverTarget::None when there is no cover, the cover is loading or
//! failed to decode, or the cover column is hidden by the layout. sync only
//! ever deletes the Kitty image/placement it created itself; it never emits the
//! d=A broadcast that used to wipe other sessions' images (D-10).
//!
//! The legacy present / delete / clear_all API stays available for the old UI
//! (app.rs / ui.rs); clear_all is now an alias of clear_own.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use image::{imageops::FilterType, DynamicImage, ImageFormat};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::config::{GraphicsBackend, GraphicsConfig, KittyZ};
use crate::core::CoverRef;
use crate::term::Caps;

/// Kitty base64 payload chunk size (bytes per escape sequence).
const KITTY_CHUNK_BYTES: usize = 4096;
const MAX_COVER_PX: u32 = 4096;
const MIN_COVER_COLS: u16 = 2;
const MIN_COVER_ROWS: u16 = 1;
/// Solid background used when iTerm2 has to paint over an inline image.
pub const PLACEHOLDER_BG_SGR: &str = "\x1b[48;5;236m";
pub const SGR_RESET: &str = "\x1b[0m";

// ---------------------------------------------------------------------------
// Protocol
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    Kitty,
    Iterm2,
    Blocks,
    Off,
}

impl Protocol {
    pub fn label(&self) -> &'static str {
        match self {
            Protocol::Kitty => "kitty",
            Protocol::Iterm2 => "iterm2",
            Protocol::Blocks => "blocks",
            Protocol::Off => "off",
        }
    }

    pub fn is_graphics(&self) -> bool {
        matches!(*self, Protocol::Kitty | Protocol::Iterm2)
    }

    /// Resolve the configured backend against terminal capabilities
    /// (auto: Kitty -> iTerm2 -> blocks).
    pub fn from_backend(backend: GraphicsBackend, kitty_ok: bool, iterm_ok: bool) -> Protocol {
        match backend {
            GraphicsBackend::Auto => {
                if kitty_ok {
                    Protocol::Kitty
                } else if iterm_ok {
                    Protocol::Iterm2
                } else {
                    Protocol::Blocks
                }
            }
            GraphicsBackend::Kitty => Protocol::Kitty,
            GraphicsBackend::Iterm => Protocol::Iterm2,
            GraphicsBackend::Blocks => Protocol::Blocks,
            GraphicsBackend::Off => Protocol::Off,
        }
    }

    pub fn from_config(cfg: &GraphicsConfig, kitty_ok: bool, iterm_ok: bool) -> Protocol {
        Self::from_backend(cfg.backend, kitty_ok, iterm_ok)
    }

    pub fn key(self) -> &'static str {
        self.label()
    }
}

// ---------------------------------------------------------------------------
// Cover identity and targets
// ---------------------------------------------------------------------------

const FNV128_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const FNV128_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

/// Stable 128-bit content/source identifier for a cover.
///
/// Never build it from a track index: two tracks that share a cover (same
/// album sidecar, or the same embedded bytes) must produce the same CoverId so
/// switching between them is zero-traffic and hits the cache. Use from_bytes
/// for content hashes and from_cover_ref / from_source for lazy source ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CoverId(u128);

impl CoverId {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut hash = FNV128_OFFSET;
        for &b in bytes {
            hash ^= b as u128;
            hash = hash.wrapping_mul(FNV128_PRIME);
        }
        CoverId(hash)
    }

    pub fn from_label(label: &str) -> Self {
        Self::from_bytes(label.as_bytes())
    }

    pub fn from_source(source: &str) -> Self {
        Self::from_label(source)
    }

    pub fn from_u64(v: u64) -> Self {
        CoverId((v as u128).wrapping_mul(FNV128_PRIME) ^ FNV128_OFFSET)
    }

    /// Identity derived from a lazy cover reference (no bytes are read).
    pub fn from_cover_ref(cover: &CoverRef) -> Self {
        match cover {
            CoverRef::None => CoverId(0),
            CoverRef::Embedded { path, index } => {
                Self::from_label(&format!("embedded:{}#{index}", path.display()))
            }
            CoverRef::Loose { path } => Self::from_label(&format!("loose:{}", path.display())),
        }
    }

    pub fn as_u128(self) -> u128 {
        self.0
    }

    pub fn to_hex(self) -> String {
        format!("{:032x}", self.0)
    }
}

impl fmt::Display for CoverId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// What is currently painted for the cover. This is the full key used by the
/// state machine to decide between zero traffic and a delete + re-place:
/// content id, cell/pixel geometry, position, scale, backend and layout
/// revision. A track index is never part of the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CoverKey {
    pub cover_id: CoverId,
    pub cols: u16,
    pub rows: u16,
    pub px_w: u32,
    pub px_h: u32,
    pub x: u16,
    pub y: u16,
    pub scale: u8,
    pub backend: Protocol,
    pub layout: u32,
    /// Kitty z layer sent with the upload (design §6.4 G1/G2). `None` keeps the
    /// legacy command without a `z` key (image drawn above the text).
    pub z: Option<i32>,
}

impl CoverKey {
    pub fn rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.cols, self.rows)
    }

    pub fn cache_key(&self) -> CacheKey {
        CacheKey {
            content_hash: self.cover_id,
            px_w: self.px_w,
            px_h: self.px_h,
            backend: self.backend,
        }
    }
}

/// Per-frame cover target. The UI must call Graphics::sync with Some form of
/// this on every frame, passing CoverTarget::None whenever nothing should be
/// shown (no cover, loading, decode failure, column hidden, overlay).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverTarget {
    None,
    Show {
        cover_id: CoverId,
        rect: Rect,
        scale: u8,
    },
}

impl CoverTarget {
    pub fn show(cover_id: CoverId, rect: Rect) -> Self {
        CoverTarget::Show {
            cover_id,
            rect,
            scale: 0,
        }
    }

    pub fn show_scaled(cover_id: CoverId, rect: Rect, scale: u8) -> Self {
        CoverTarget::Show {
            cover_id,
            rect,
            scale,
        }
    }

    pub fn is_none(&self) -> bool {
        matches!(self, CoverTarget::None)
    }

    pub fn cover_id(&self) -> Option<CoverId> {
        match self {
            CoverTarget::None => None,
            CoverTarget::Show { cover_id, .. } => Some(*cover_id),
        }
    }

    pub fn rect(&self) -> Option<Rect> {
        match self {
            CoverTarget::None => None,
            CoverTarget::Show { rect, .. } => Some(*rect),
        }
    }

    /// Resolve the full state-machine key. Returns None when there is no cover
    /// or the rect is too small to hold one (layout hid the cover column).
    /// px_w/px_h are the cell-pixel geometry (cols * cell_w, rows * cell_h).
    pub fn key(&self, proto: Protocol, cell_w: u16, cell_h: u16, layout: u32) -> Option<CoverKey> {
        self.key_with_z(proto, cell_w, cell_h, layout, None)
    }

    /// Same as [`CoverTarget::key`] plus the Kitty z layer. z is part of the
    /// state-machine key (design §6.4 G2): changing `kitty_z` / `kitty_z_index`
    /// makes `is_unchanged` fail so the image is re-placed on the new layer.
    pub fn key_with_z(
        &self,
        proto: Protocol,
        cell_w: u16,
        cell_h: u16,
        layout: u32,
        z: Option<i32>,
    ) -> Option<CoverKey> {
        let CoverTarget::Show {
            cover_id,
            rect,
            scale,
        } = self
        else {
            return None;
        };
        if rect.width < MIN_COVER_COLS || rect.height < MIN_COVER_ROWS {
            return None;
        }
        let cell_w = cell_w.max(1) as u32;
        let cell_h = cell_h.max(1) as u32;
        let px_w = (rect.width as u32 * cell_w).clamp(1, MAX_COVER_PX);
        let px_h = (rect.height as u32 * cell_h).clamp(1, MAX_COVER_PX);
        Some(CoverKey {
            cover_id: *cover_id,
            cols: rect.width,
            rows: rect.height,
            px_w,
            px_h,
            x: rect.x,
            y: rect.y,
            scale: *scale,
            backend: proto,
            layout,
            z,
        })
    }
}

// ---------------------------------------------------------------------------
// Encoding and cache types
// ---------------------------------------------------------------------------

/// Cache key for pre-scaled / pre-encoded cover artwork.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub content_hash: CoverId,
    pub px_w: u32,
    pub px_h: u32,
    pub backend: Protocol,
}

/// Pre-scaled/pre-encoded cover payload produced on a worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodedCover {
    /// PNG bytes for Kitty / iTerm2 (already resized to the target px size).
    Png(Vec<u8>),
    /// Raw RGBA pixels for blocks fallback (px_w x px_h).
    Rgba {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
}

impl EncodedCover {
    pub fn as_png(&self) -> Option<&[u8]> {
        match self {
            EncodedCover::Png(bytes) => Some(bytes.as_slice()),
            _ => None,
        }
    }

    pub fn as_rgba(&self) -> Option<(u32, u32, &[u8])> {
        match self {
            EncodedCover::Rgba {
                width,
                height,
                pixels,
            } => Some((*width, *height, pixels.as_slice())),
            _ => None,
        }
    }

    pub fn byte_len(&self) -> usize {
        match self {
            EncodedCover::Png(bytes) => bytes.len(),
            EncodedCover::Rgba { pixels, .. } => pixels.len(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverError {
    Empty,
    Decode(String),
    Encode(String),
    Io(String),
    Unsupported,
}

impl fmt::Display for CoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CoverError::Empty => write!(f, "cover source is empty"),
            CoverError::Decode(msg) => write!(f, "cannot decode cover: {msg}"),
            CoverError::Encode(msg) => write!(f, "cannot encode cover: {msg}"),
            CoverError::Io(msg) => write!(f, "cannot read cover: {msg}"),
            CoverError::Unsupported => write!(f, "cover backend does not encode images"),
        }
    }
}

impl std::error::Error for CoverError {}

/// Decode cover bytes (PNG / JPEG / WebP) into a raw image.
pub fn decode_cover_bytes(bytes: &[u8]) -> Result<DynamicImage, CoverError> {
    if bytes.is_empty() {
        return Err(CoverError::Empty);
    }
    image::load_from_memory(bytes).map_err(|e| CoverError::Decode(e.to_string()))
}

/// Resize to the cell-pixel geometry and encode as PNG (CatmullRom, the
/// existing visual behavior). Safe to call on a worker thread.
pub fn encode_cover_png(img: &DynamicImage, px_w: u32, px_h: u32) -> Result<Vec<u8>, CoverError> {
    let px_w = px_w.clamp(1, MAX_COVER_PX);
    let px_h = px_h.clamp(1, MAX_COVER_PX);
    let resized = img.resize_exact(px_w, px_h, FilterType::CatmullRom);
    let mut raw = Vec::new();
    {
        let mut cur = io::Cursor::new(&mut raw);
        resized
            .write_to(&mut cur, ImageFormat::Png)
            .map_err(|e| CoverError::Encode(e.to_string()))?;
    }
    Ok(raw)
}

/// Encode for a specific backend: Kitty/iTerm2 get PNG at cell-pixel size,
/// Blocks gets pre-scaled RGBA (two pixels per cell row is the caller choice).
pub fn encode_cover(
    backend: Protocol,
    img: &DynamicImage,
    px_w: u32,
    px_h: u32,
) -> Result<EncodedCover, CoverError> {
    let px_w = px_w.clamp(1, MAX_COVER_PX);
    let px_h = px_h.clamp(1, MAX_COVER_PX);
    match backend {
        Protocol::Kitty | Protocol::Iterm2 => {
            Ok(EncodedCover::Png(encode_cover_png(img, px_w, px_h)?))
        }
        Protocol::Blocks | Protocol::Off => {
            let resized = img
                .resize_exact(px_w, px_h, FilterType::Triangle)
                .to_rgba8();
            let (width, height) = resized.dimensions();
            Ok(EncodedCover::Rgba {
                width,
                height,
                pixels: resized.into_raw(),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Graphics state machine
// ---------------------------------------------------------------------------

/// Result of one Graphics::sync call. Text backends (Blocks/Off) never write
/// escapes; the UI uses the outcome to decide that the text layer must redraw
/// the half-block cover (TextCover) or a placeholder covering the full rect
/// (Placeholder).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutcome {
    /// Target unchanged, zero bytes written, nothing to repaint.
    Unchanged,
    /// First graphic placement (Kitty upload / iTerm2 inline upload).
    Placed,
    /// Old placement removed, then the new image was placed.
    Replaced,
    /// Owned placement removed and no new image placed (target None, hidden,
    /// loading, decode failure). Kitty: exact delete. iTerm2: placeholder
    /// repaint covering the old rect.
    Cleared,
    /// Encoding failed; any old placement was removed. Show the placeholder.
    EncodeFailed,
    /// Blocks/Off text path: redraw the placeholder over the rect.
    Placeholder,
    /// Blocks text path: redraw the half-block cover text over the rect.
    TextCover,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Placement {
    image_id: u32,
    placement_id: u32,
    rect: Rect,
    proto: Protocol,
    key: CoverKey,
    /// z layer actually sent with the upload (design §6.4 G3).
    z: Option<i32>,
}

fn default_id_base() -> u32 {
    let pid = std::process::id() & 0x7fff;
    (pid + 1) << 16
}

/// Base of the per-process Kitty image-id namespace used by [`Graphics`].
///
/// Covers live in `base..base + 0x8000`; auxiliary layers use offsets above
/// that span (background image `base + 0x8000 + 1`, picker preview
/// `base + 0x9000`, mini cover `base + 0xA000`) so no two layers can collide.
/// The algorithm is unchanged from [`Graphics::new`]'s historical default.
pub fn session_id_base() -> u32 {
    default_id_base()
}

const DEFAULT_ID_SPAN: u32 = 0x8000;

/// Cover/graphics state for one UI session.
///
/// The public fields proto / cell_w / cell_h / visible are kept for the old
/// UI. New code should drive it through sync / sync_encoded / clear_own.
pub struct Graphics {
    pub proto: Protocol,
    pub cell_w: u16,
    pub cell_h: u16,
    pub visible: bool,
    placed: Option<Placement>,
    last: Option<CoverKey>,
    id_base: u32,
    id_span: u32,
    next_image_id: u32,
    next_placement_id: u32,
    layout: u32,
    last_outcome: SyncOutcome,
    /// Kitty z layer for new uploads; `None` = no `z` key (legacy behaviour).
    z: Option<i32>,
}

impl Graphics {
    /// Production constructor. Image ids live in a per-process range so two
    /// instances never delete each other's images.
    pub fn new(proto: Protocol, cell_w: u16, cell_h: u16) -> Self {
        Self::with_id_range(proto, cell_w, cell_h, default_id_base(), DEFAULT_ID_SPAN)
    }

    /// Explicit id range [base_id, base_id + span) for tests or when a caller
    /// wants to pick its own namespace.
    pub fn with_id_range(
        proto: Protocol,
        cell_w: u16,
        cell_h: u16,
        base_id: u32,
        span: u32,
    ) -> Self {
        let base = base_id.max(1);
        let span = span.max(1);
        Self {
            proto,
            cell_w: cell_w.max(1),
            cell_h: cell_h.max(1),
            visible: true,
            placed: None,
            last: None,
            id_base: base,
            id_span: span,
            next_image_id: base,
            next_placement_id: 1,
            layout: 0,
            last_outcome: SyncOutcome::Unchanged,
            z: None,
        }
    }

    /// Builder: set the Kitty z layer for uploads made by this instance.
    pub fn with_z(mut self, z: Option<i32>) -> Self {
        self.z = z;
        self
    }

    /// Set the Kitty z layer (`None` = no `z` key). The next sync re-places the
    /// image because z is part of `CoverKey` (design §6.4 G2).
    pub fn set_z(&mut self, z: Option<i32>) {
        self.z = z;
    }

    /// Configured z layer, regardless of backend.
    pub fn z(&self) -> Option<i32> {
        self.z
    }

    /// z layer actually used: only Kitty supports it (design §6.6).
    pub fn effective_z(&self) -> Option<i32> {
        if self.proto == Protocol::Kitty {
            self.z
        } else {
            None
        }
    }

    /// z layer of the placement currently on screen, if any (design §6.4 G3).
    pub fn placed_z(&self) -> Option<i32> {
        self.placed.as_ref().and_then(|p| p.z)
    }

    /// Apply a resolved [`KittyZDecision`] (design §6.5).
    pub fn apply_kitty_z(&mut self, decision: &KittyZDecision) {
        self.set_z(decision.z());
    }

    pub fn is_graphics(&self) -> bool {
        self.proto.is_graphics()
    }

    /// Forget what is on screen so the next sync re-places the image. The old
    /// placement is still owned and will be deleted before the new upload.
    pub fn invalidate(&mut self) {
        self.last = None;
    }

    /// Terminal resize: new cell pixels and a new layout revision. The old
    /// placement (if any) is deleted on the next sync, which then re-places at
    /// the new geometry.
    pub fn on_resize(&mut self, cell_w: u16, cell_h: u16) {
        self.cell_w = cell_w.max(1);
        self.cell_h = cell_h.max(1);
        self.layout = self.layout.wrapping_add(1);
        self.last = None;
    }

    pub fn layout_version(&self) -> u32 {
        self.layout
    }

    pub fn set_layout_version(&mut self, version: u32) {
        if self.layout != version {
            self.layout = version;
            self.last = None;
        }
    }

    pub fn id_range(&self) -> (u32, u32) {
        (self.id_base, self.id_base.saturating_add(self.id_span))
    }

    pub fn last_key(&self) -> Option<CoverKey> {
        self.last
    }

    pub fn last_outcome(&self) -> SyncOutcome {
        self.last_outcome
    }

    pub fn has_placement(&self) -> bool {
        self.placed.is_some()
    }

    pub fn placed_rect(&self) -> Option<Rect> {
        self.placed.as_ref().map(|p| p.rect)
    }

    pub fn current_image_id(&self) -> Option<u32> {
        self.placed.as_ref().map(|p| p.image_id)
    }

    pub fn current_placement_id(&self) -> Option<u32> {
        self.placed.as_ref().map(|p| p.placement_id)
    }

    fn record(&mut self, outcome: SyncOutcome) -> SyncOutcome {
        self.last_outcome = outcome;
        outcome
    }

    fn alloc_image_id(&mut self) -> u32 {
        let end = self.id_base.saturating_add(self.id_span);
        if self.next_image_id < self.id_base || self.next_image_id >= end {
            self.next_image_id = self.id_base;
        }
        let id = self.next_image_id;
        let next = id.saturating_add(1);
        self.next_image_id = if next >= end || next < self.id_base {
            self.id_base
        } else {
            next
        };
        id
    }

    fn alloc_placement_id(&mut self) -> u32 {
        let id = self.next_placement_id.max(1);
        self.next_placement_id = id.wrapping_add(1).max(1);
        id
    }

    fn is_unchanged(&self, key: &CoverKey) -> bool {
        self.last.as_ref() == Some(key)
            && self.placed.as_ref().map(|p| &p.key == key).unwrap_or(false)
    }

    /// Explicit per-frame sync for a decoded image. Must be called every frame,
    /// with CoverTarget::None whenever no cover should be visible.
    pub fn sync<W: Write>(
        &mut self,
        out: &mut W,
        target: &CoverTarget,
        image: Option<&DynamicImage>,
    ) -> io::Result<SyncOutcome> {
        let key = if self.visible {
            target.key_with_z(
                self.proto,
                self.cell_w,
                self.cell_h,
                self.layout,
                self.effective_z(),
            )
        } else {
            None
        };
        let (Some(key), Some(img)) = (key, image) else {
            return self.sync_no_cover(out);
        };
        if let Some(outcome) = self.sync_text_backend(&key) {
            return Ok(outcome);
        }
        if self.is_unchanged(&key) {
            return Ok(self.record(SyncOutcome::Unchanged));
        }
        // Kitty / iTerm2: encode first so a failed encode still removes the old
        // placement (never leave the previous cover behind).
        let encoded = match encode_cover(self.proto, img, key.px_w, key.px_h) {
            Ok(encoded) => encoded,
            Err(_) => {
                self.remove_placement(out)?;
                self.last = None;
                return Ok(self.record(SyncOutcome::EncodeFailed));
            }
        };
        self.place_encoded(out, key, &encoded)
    }

    /// Same state machine, but using pre-encoded artwork from the cache/worker
    /// thread instead of resizing and encoding on the UI thread.
    pub fn sync_encoded<W: Write>(
        &mut self,
        out: &mut W,
        target: &CoverTarget,
        encoded: Option<&EncodedCover>,
    ) -> io::Result<SyncOutcome> {
        let key = if self.visible {
            target.key_with_z(
                self.proto,
                self.cell_w,
                self.cell_h,
                self.layout,
                self.effective_z(),
            )
        } else {
            None
        };
        let (Some(key), Some(encoded)) = (key, encoded) else {
            return self.sync_no_cover(out);
        };
        if let Some(outcome) = self.sync_text_backend(&key) {
            return Ok(outcome);
        }
        if self.is_unchanged(&key) {
            return Ok(self.record(SyncOutcome::Unchanged));
        }
        self.place_encoded(out, key, encoded)
    }

    /// Blocks/Off never write terminal escapes; they report what the text layer
    /// must redraw. Returns None for Kitty/iTerm2.
    fn sync_text_backend(&mut self, key: &CoverKey) -> Option<SyncOutcome> {
        match self.proto {
            Protocol::Blocks => {
                self.placed = Some(Placement {
                    image_id: 0,
                    placement_id: 0,
                    rect: key.rect(),
                    proto: Protocol::Blocks,
                    key: *key,
                    z: key.z,
                });
                self.last = Some(*key);
                Some(self.record(SyncOutcome::TextCover))
            }
            Protocol::Off => {
                self.placed = None;
                self.last = None;
                Some(self.record(SyncOutcome::Placeholder))
            }
            _ => None,
        }
    }

    fn sync_no_cover<W: Write>(&mut self, out: &mut W) -> io::Result<SyncOutcome> {
        match self.proto {
            Protocol::Kitty | Protocol::Iterm2 => {
                if self.placed.is_some() {
                    self.remove_placement(out)?;
                    Ok(self.record(SyncOutcome::Cleared))
                } else {
                    self.last = None;
                    Ok(self.record(SyncOutcome::Unchanged))
                }
            }
            Protocol::Blocks | Protocol::Off => {
                self.placed = None;
                self.last = None;
                Ok(self.record(SyncOutcome::Placeholder))
            }
        }
    }

    fn place_encoded<W: Write>(
        &mut self,
        out: &mut W,
        key: CoverKey,
        encoded: &EncodedCover,
    ) -> io::Result<SyncOutcome> {
        let EncodedCover::Png(png) = encoded else {
            self.remove_placement(out)?;
            self.last = None;
            return Ok(self.record(SyncOutcome::EncodeFailed));
        };
        match self.proto {
            Protocol::Kitty => {
                let old = self.placed.take();
                let had_old = old.is_some();
                self.last = None;
                if let Some(old) = old {
                    write_kitty_delete(out, old.image_id)?;
                }
                let image_id = self.alloc_image_id();
                let placement_id = self.alloc_placement_id();
                write_kitty_upload(
                    out,
                    &key,
                    image_id,
                    placement_id,
                    png.as_slice(),
                    key.z,
                )?;
                out.flush()?;
                self.placed = Some(Placement {
                    image_id,
                    placement_id,
                    rect: key.rect(),
                    proto: Protocol::Kitty,
                    key,
                    z: key.z,
                });
                self.last = Some(key);
                Ok(self.record(if had_old {
                    SyncOutcome::Replaced
                } else {
                    SyncOutcome::Placed
                }))
            }
            Protocol::Iterm2 => {
                let old = self.placed.take();
                let had_old = old.is_some();
                self.last = None;
                // iTerm2 cannot delete an inline image on its own: paint the
                // complete old rect with solid background cells first.
                if let Some(old) = old {
                    repaint_placeholder(out, old.rect)?;
                }
                let placement_id = self.alloc_placement_id();
                write_iterm_upload(out, &key, png.as_slice())?;
                out.flush()?;
                self.placed = Some(Placement {
                    image_id: 0,
                    placement_id,
                    rect: key.rect(),
                    proto: Protocol::Iterm2,
                    key,
                    z: key.z,
                });
                self.last = Some(key);
                Ok(self.record(if had_old {
                    SyncOutcome::Replaced
                } else {
                    SyncOutcome::Placed
                }))
            }
            Protocol::Blocks | Protocol::Off => {
                let outcome = self
                    .sync_text_backend(&key)
                    .unwrap_or(SyncOutcome::Unchanged);
                Ok(self.record(outcome))
            }
        }
    }

    fn remove_placement<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        let old = self.placed.take();
        self.last = None;
        let Some(old) = old else {
            return Ok(());
        };
        match old.proto {
            Protocol::Kitty => {
                write_kitty_delete(out, old.image_id)?;
                out.flush()?;
            }
            Protocol::Iterm2 => {
                repaint_placeholder(out, old.rect)?;
            }
            Protocol::Blocks | Protocol::Off => {}
        }
        Ok(())
    }

    /// Remove only the image/placement this object created. Never broadcasts
    /// d=A and never touches other sessions' images.
    pub fn clear_own<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        let had = self.placed.is_some();
        self.remove_placement(out)?;
        if had {
            self.last_outcome = match self.proto {
                Protocol::Kitty | Protocol::Iterm2 => SyncOutcome::Cleared,
                Protocol::Blocks | Protocol::Off => SyncOutcome::Placeholder,
            };
        }
        Ok(())
    }

    // ---- Legacy API kept for app.rs / ui.rs / selftest.rs -----------------

    /// Legacy delete: removes our own placement only (same as clear_own).
    pub fn delete<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        self.clear_own(out)
    }

    /// Legacy clear_all. It used to emit the d=A broadcast (D-10) and wipe
    /// every image in the terminal; it now clears only our own image.
    pub fn clear_all<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        self.clear_own(out)
    }

    /// Legacy present. The old UI passes a track index as key; it is mapped to
    /// an opaque CoverId so the new state machine can drive the placement.
    pub fn present<W: Write>(
        &mut self,
        out: &mut W,
        area: Rect,
        key: u64,
        img: Option<&DynamicImage>,
    ) -> io::Result<()> {
        match img {
            Some(img) => {
                let target = CoverTarget::Show {
                    cover_id: CoverId::from_u64(key),
                    rect: area,
                    scale: 0,
                };
                self.sync(out, &target, Some(img))?;
            }
            None => {
                self.sync(out, &CoverTarget::None, None)?;
            }
        }
        Ok(())
    }

    /// Render the cover with half block characters: two pixels per cell.
    pub fn blocks(
        &self,
        img: &DynamicImage,
        cols: u16,
        rows: u16,
        dim: bool,
    ) -> Vec<Line<'static>> {
        blocks_lines(img, cols, rows, dim)
    }
}

fn write_kitty_delete<W: Write>(out: &mut W, image_id: u32) -> io::Result<()> {
    write!(out, "\x1b_Ga=d,d=i,i={}\x1b\\", image_id)
}

/// Kitty transmit+place. `z` is inserted between `q=2` and `m=` so the
/// z-less command stays byte-identical to the previous behaviour
/// (design §6.4 G1).
fn write_kitty_upload<W: Write>(
    out: &mut W,
    key: &CoverKey,
    image_id: u32,
    placement_id: u32,
    png: &[u8],
    z: Option<i32>,
) -> io::Result<()> {
    write_kitty_upload_at(
        out,
        key.y,
        key.x,
        key.cols,
        key.rows,
        image_id,
        placement_id,
        png,
        z,
    )
}

/// Transmit and place a PNG on the Kitty graphics layer, positioned at cell
/// `(x, y)` and scaled to `cols x rows` cells. Shared by the cover path and
/// the background-image layer; `z` is omitted when `None`.
pub fn kitty_upload_png<W: Write>(
    out: &mut W,
    rect: Rect,
    image_id: u32,
    placement_id: u32,
    png: &[u8],
    z: Option<i32>,
) -> io::Result<()> {
    write_kitty_upload_at(
        out,
        rect.y,
        rect.x,
        rect.width,
        rect.height,
        image_id,
        placement_id,
        png,
        z,
    )
}

/// Delete one Kitty image by id. Never emits a global `d=A` delete.
pub fn kitty_delete_image<W: Write>(out: &mut W, image_id: u32) -> io::Result<()> {
    write_kitty_delete(out, image_id)
}

#[allow(clippy::too_many_arguments)]
fn write_kitty_upload_at<W: Write>(
    out: &mut W,
    y: u16,
    x: u16,
    cols: u16,
    rows: u16,
    image_id: u32,
    placement_id: u32,
    png: &[u8],
    z: Option<i32>,
) -> io::Result<()> {
    write!(out, "\x1b[{};{}H", y as u32 + 1, x as u32 + 1)?;
    let b64 = STANDARD.encode(png);
    let mut chunks = b64.as_bytes().chunks(KITTY_CHUNK_BYTES).peekable();
    let mut first = true;
    while let Some(chunk) = chunks.next() {
        let more = if chunks.peek().is_some() { 1 } else { 0 };
        if first {
            match z {
                Some(z) => write!(
                    out,
                    "\x1b_Ga=T,f=100,t=d,i={},p={},C=1,c={},r={},q=2,z={},m={};",
                    image_id, placement_id, cols, rows, z, more
                )?,
                None => write!(
                    out,
                    "\x1b_Ga=T,f=100,t=d,i={},p={},C=1,c={},r={},q=2,m={};",
                    image_id, placement_id, cols, rows, more
                )?,
            }
            first = false;
        } else {
            write!(out, "\x1b_Gm={};", more)?;
        }
        out.write_all(chunk)?;
        write!(out, "\x1b\\")?;
    }
    Ok(())
}

fn write_iterm_upload<W: Write>(out: &mut W, key: &CoverKey, png: &[u8]) -> io::Result<()> {
    write!(out, "\x1b[{};{}H", key.y as u32 + 1, key.x as u32 + 1)?;
    let b64 = STANDARD.encode(png);
    write!(
        out,
        "\x1b]1337;File=inline=1;width={};height={};preserveAspectRatio=0;doNotMoveCursor=1:{}\x07",
        key.cols, key.rows, b64
    )
}

/// Overwrite every cell of rect with opaque background spaces. Used by iTerm2
/// (which cannot delete an inline image) and as a fallback full-rect cover.
fn repaint_placeholder<W: Write>(out: &mut W, rect: Rect) -> io::Result<()> {
    if rect.width == 0 || rect.height == 0 {
        return Ok(());
    }
    out.write_all(PLACEHOLDER_BG_SGR.as_bytes())?;
    let spaces = " ".repeat(rect.width as usize);
    for row in 0..rect.height {
        write!(
            out,
            "\x1b[{};{}H{}",
            rect.y as u32 + row as u32 + 1,
            rect.x as u32 + 1,
            spaces
        )?;
    }
    out.write_all(SGR_RESET.as_bytes())?;
    out.flush()
}

// ---------------------------------------------------------------------------
// Kitty negative-z layering (design 6.4 / 6.5)
// ---------------------------------------------------------------------------

/// Terminals verified to honour negative z (design 6.5).
///
/// Intentionally empty until the real-terminal matrix (kitty / Ghostty /
/// WezTerm) has been measured, so `auto` resolves to `off` everywhere today.
/// Fill it in during design 9.3 stage 3 and keep the tests in sync.
pub const KITTY_Z_WHITELIST: &[&str] = &[];

/// Environment markers used to identify a terminal for the whitelist.
const KITTY_Z_MARKERS: &[(&str, &str)] = &[
    ("KITTY_WINDOW_ID", "kitty"),
    ("GHOSTTY_RESOURCES_DIR", "ghostty"),
    ("WEZTERM_PANE", "wezterm"),
];

/// Effective kitty_z state (design 6.4 G5: `on` | `off` | `unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KittyZState {
    On,
    Off,
    /// Not a Kitty-graphics terminal: z does not apply.
    Unknown,
}

impl KittyZState {
    pub fn as_str(self) -> &'static str {
        match self {
            KittyZState::On => "on",
            KittyZState::Off => "off",
            KittyZState::Unknown => "unknown",
        }
    }
}

/// Result of [`resolve_kitty_z`]: the state plus the reason behind it, so
/// `--probe` can print `kitty_z: on|off|unknown` together with its basis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyZDecision {
    pub state: KittyZState,
    /// Configured `kitty_z_index` (reported even when z is not sent).
    pub index: i32,
    pub reason: String,
}

impl KittyZDecision {
    pub fn enabled(&self) -> bool {
        self.state == KittyZState::On
    }

    /// z value for [`Graphics::set_z`] / [`CoverTarget::key_with_z`].
    pub fn z(&self) -> Option<i32> {
        if self.enabled() {
            Some(self.index)
        } else {
            None
        }
    }
}

fn terminal_markers<F>(caps: &Caps, env: &F) -> Vec<String>
where
    F: Fn(&str) -> Option<String>,
{
    let mut markers = Vec::new();
    if !caps.term_program.trim().is_empty() {
        markers.push(caps.term_program.trim().to_ascii_lowercase());
    }
    for (var, name) in KITTY_Z_MARKERS {
        if matches!(env(var), Some(value) if !value.trim().is_empty()) {
            markers.push((*name).to_string());
        }
    }
    markers
}

/// Resolve `kitty_z` against terminal capabilities (design 6.5).
///
/// - `off`: never send z.
/// - `on`: always send z (the user accepts the risk, including under tmux/SSH).
/// - `auto`: `on` only for whitelisted terminals; `off` under tmux/SSH and for
///   every other terminal.
/// - A terminal without Kitty graphics reports `unknown` (z does not apply).
pub fn resolve_kitty_z_with<F>(cfg: &GraphicsConfig, caps: &Caps, env: F) -> KittyZDecision
where
    F: Fn(&str) -> Option<String>,
{
    let index = cfg.kitty_z_index;
    let decision = |state: KittyZState, reason: String| KittyZDecision {
        state,
        index,
        reason,
    };
    if !caps.kitty {
        return decision(
            KittyZState::Unknown,
            "terminal does not support the Kitty graphics protocol".to_string(),
        );
    }
    match cfg.kitty_z {
        KittyZ::Off => decision(
            KittyZState::Off,
            "kitty_z = \"off\" in config".to_string(),
        ),
        KittyZ::On => decision(
            KittyZState::On,
            "kitty_z = \"on\" (forced by config)".to_string(),
        ),
        KittyZ::Auto => {
            if caps.tmux {
                return decision(
                    KittyZState::Off,
                    "auto: inside tmux/screen (z differs under passthrough)".to_string(),
                );
            }
            if caps.ssh {
                return decision(
                    KittyZState::Off,
                    "auto: over SSH (negative z not verified)".to_string(),
                );
            }
            let hit = terminal_markers(caps, &env).into_iter().find(|marker| {
                KITTY_Z_WHITELIST
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(marker))
            });
            match hit {
                Some(marker) => decision(
                    KittyZState::On,
                    format!("auto: {marker} is on the verified whitelist"),
                ),
                None => decision(
                    KittyZState::Off,
                    "auto: terminal is not on the verified whitelist (empty until the real-terminal matrix is filled)".to_string(),
                ),
            }
        }
    }
}

/// [`resolve_kitty_z_with`] using the process environment.
pub fn resolve_kitty_z(cfg: &GraphicsConfig, caps: &Caps) -> KittyZDecision {
    resolve_kitty_z_with(cfg, caps, |name| std::env::var(name).ok())
}
// ---------------------------------------------------------------------------
// Text rendering helpers (blocks / placeholder)
// ---------------------------------------------------------------------------

/// Render a cover with half block characters: two pixels per cell. Covers
/// exactly cols x rows cells.
pub fn blocks_lines(img: &DynamicImage, cols: u16, rows: u16, dim: bool) -> Vec<Line<'static>> {
    if cols == 0 || rows == 0 {
        return Vec::new();
    }
    let px_w = cols as u32;
    let px_h = rows as u32 * 2;
    let small = img
        .resize_exact(px_w, px_h, FilterType::Triangle)
        .to_rgba8();
    let mut lines = Vec::with_capacity(rows as usize);
    for r in 0..rows as u32 {
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(cols as usize);
        for c in 0..cols as u32 {
            let top = small.get_pixel(c, r * 2);
            let bot = small.get_pixel(c, (r * 2 + 1).min(px_h - 1));
            let mut fg = Color::Rgb(top[0], top[1], top[2]);
            let mut bg = Color::Rgb(bot[0], bot[1], bot[2]);
            if dim {
                fg = scale_color(fg, 0.55);
                bg = scale_color(bg, 0.55);
            }
            spans.push(Span::styled("▀", Style::default().fg(fg).bg(bg)));
        }
        lines.push(Line::from(spans));
    }
    lines
}

/// Choose the text lines for the current target: Blocks draws the half-block
/// cover, everything else (or no image) draws the placeholder covering the
/// whole rect.
pub fn cover_text_lines(
    proto: Protocol,
    image: Option<&DynamicImage>,
    cols: u16,
    rows: u16,
    accent: Color,
    dim: Color,
) -> Vec<Line<'static>> {
    match (proto, image) {
        (Protocol::Blocks, Some(img)) => blocks_lines(img, cols, rows, false),
        _ => placeholder(cols, rows, accent, dim),
    }
}

/// A neutral placeholder shown when a track has no artwork. Always returns
/// exactly rows lines, each exactly cols cells wide (so a text redraw fully
/// covers any previous cover area).
pub fn placeholder(cols: u16, rows: u16, accent: Color, dim: Color) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let cols = cols as usize;
    if cols == 0 || rows == 0 {
        return lines;
    }
    const LABELS: [&str; 3] = [" no artwork ", " no art ", " art "];
    let inner_w = cols.saturating_sub(2);
    let label = if rows > 4 {
        LABELS
            .iter()
            .copied()
            .find(|l| l.chars().count() <= inner_w)
    } else {
        None
    };
    for r in 0..rows {
        let is_border = r == 0 || r + 1 == rows;
        let is_mid = rows > 4 && r == rows / 2;
        let mut s = String::with_capacity(cols);
        if cols == 1 {
            s.push(if is_border { '·' } else { ' ' });
        } else if is_border {
            s.push(' ');
            for _ in 0..cols.saturating_sub(2) {
                s.push('·');
            }
            s.push(' ');
        } else if is_mid {
            if let Some(label) = label {
                let label_w = label.chars().count();
                let pad = inner_w.saturating_sub(label_w) / 2;
                s.push(' ');
                for _ in 0..pad {
                    s.push(' ');
                }
                s.push_str(label);
                let used = pad + label_w;
                for _ in 0..inner_w.saturating_sub(used) {
                    s.push(' ');
                }
                s.push(' ');
            } else {
                for _ in 0..cols {
                    s.push(' ');
                }
            }
        } else {
            for _ in 0..cols {
                s.push(' ');
            }
        }
        debug_assert_eq!(s.chars().count(), cols);
        let style = if is_mid && label.is_some() {
            Style::default().fg(accent)
        } else {
            Style::default().fg(dim)
        };
        lines.push(Line::from(Span::styled(s, style)));
    }
    lines
}

fn scale_color(c: Color, f: f32) -> Color {
    match c {
        Color::Rgb(r, g, b) => Color::Rgb(
            (r as f32 * f) as u8,
            (g as f32 * f) as u8,
            (b as f32 * f) as u8,
        ),
        other => other,
    }
}

// ---------------------------------------------------------------------------
// Async decode generations
// ---------------------------------------------------------------------------

/// One decode/encode request sent toward a worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverRequest {
    pub generation: u64,
    pub cover_id: CoverId,
    pub source: CoverRef,
    pub px_w: u32,
    pub px_h: u32,
    pub backend: Protocol,
}

/// Successfully decoded and pre-encoded artwork.
#[derive(Debug, Clone)]
pub struct CoverArt {
    pub content_hash: CoverId,
    pub decoded: Arc<DynamicImage>,
    pub encoded: Arc<EncodedCover>,
    pub cache_key: CacheKey,
}

/// Worker response. outcome may be an error (bad image / missing file); the
/// UI keeps the placeholder and toasts once for the current generation.
#[derive(Debug, Clone)]
pub struct CoverResult {
    pub generation: u64,
    pub cover_id: CoverId,
    pub px_w: u32,
    pub px_h: u32,
    pub backend: Protocol,
    pub outcome: Result<CoverArt, CoverError>,
}

impl CoverResult {
    /// True when this result still describes the current visual target (same
    /// cover, pixel size and backend). Geometry changes (resize) invalidate it.
    pub fn matches_target(
        &self,
        target: &CoverTarget,
        proto: Protocol,
        cell_w: u16,
        cell_h: u16,
        layout: u32,
    ) -> bool {
        match target.key(proto, cell_w, cell_h, layout) {
            Some(key) => {
                key.cover_id == self.cover_id
                    && key.px_w == self.px_w
                    && key.px_h == self.px_h
                    && key.backend == self.backend
            }
            None => false,
        }
    }
}

/// Tracks the one in-flight cover request. Results carrying an older
/// generation / cover id (or a different geometry) are dropped by accept, so a
/// slow decode can never paint an old cover over the current track.
#[derive(Debug, Clone, Default)]
pub struct CoverRequestTracker {
    next_generation: u64,
    current: Option<CoverRequest>,
}

impl CoverRequestTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn make_request(
        &mut self,
        cover_id: CoverId,
        source: CoverRef,
        px_w: u32,
        px_h: u32,
        backend: Protocol,
    ) -> CoverRequest {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let req = CoverRequest {
            generation: self.next_generation,
            cover_id,
            source,
            px_w,
            px_h,
            backend,
        };
        self.current = Some(req.clone());
        req
    }

    /// Always start a new generation for the given target.
    pub fn request(
        &mut self,
        cover_id: CoverId,
        source: CoverRef,
        px_w: u32,
        px_h: u32,
        backend: Protocol,
    ) -> CoverRequest {
        self.make_request(cover_id, source, px_w, px_h, backend)
    }

    /// Only start a generation when the wanted target differs from the request
    /// already in flight. Returns None while an identical request is pending.
    pub fn request_if_needed(
        &mut self,
        cover_id: CoverId,
        source: CoverRef,
        px_w: u32,
        px_h: u32,
        backend: Protocol,
    ) -> Option<CoverRequest> {
        if let Some(cur) = &self.current {
            if cur.cover_id == cover_id
                && cur.source == source
                && cur.px_w == px_w
                && cur.px_h == px_h
                && cur.backend == backend
            {
                return None;
            }
        }
        Some(self.make_request(cover_id, source, px_w, px_h, backend))
    }

    /// Target became None / hidden: any in-flight result is now stale.
    pub fn cancel(&mut self) {
        self.current = None;
    }

    pub fn current(&self) -> Option<&CoverRequest> {
        self.current.as_ref()
    }

    pub fn is_pending(&self) -> bool {
        self.current.is_some()
    }

    pub fn is_current(&self, result: &CoverResult) -> bool {
        match &self.current {
            Some(req) => {
                req.generation == result.generation
                    && req.cover_id == result.cover_id
                    && req.px_w == result.px_w
                    && req.px_h == result.px_h
                    && req.backend == result.backend
            }
            None => false,
        }
    }

    /// Accept a result only if it belongs to the current generation and
    /// target. Stale/late results return None and are silently discarded.
    pub fn accept(&mut self, result: CoverResult) -> Option<CoverResult> {
        if self.is_current(&result) {
            self.current = None;
            Some(result)
        } else {
            None
        }
    }
}

/// Read the raw cover bytes for a lazy CoverRef (loose sidecar or embedded
/// picture). Intended for worker threads.
pub fn read_cover_source(cover: &CoverRef) -> Result<Vec<u8>, CoverError> {
    match cover {
        CoverRef::None => Err(CoverError::Empty),
        CoverRef::Loose { path } => {
            fs::read(path).map_err(|e| CoverError::Io(format!("{}: {e}", path.display())))
        }
        CoverRef::Embedded { path, index } => {
            use lofty::prelude::*;
            use lofty::probe::Probe;
            let tagged = Probe::open(path)
                .and_then(|p| p.read())
                .map_err(|e| CoverError::Io(format!("{}: {e}", path.display())))?;
            for tag in tagged.tags() {
                if let Some(pic) = tag.pictures().get(*index as usize) {
                    let data = pic.data();
                    if data.is_empty() {
                        return Err(CoverError::Empty);
                    }
                    return Ok(data.to_vec());
                }
            }
            Err(CoverError::Empty)
        }
    }
}

/// Complete a request on a worker thread: read bytes, hash content, decode
/// into the cache, pre-encode for the requested backend/size. Always returns a
/// CoverResult echoing the request generation and target so the UI can drop
/// stale answers via CoverRequestTracker::accept.
pub fn load_cover_result(request: &CoverRequest, cache: &mut CoverCache) -> CoverResult {
    let outcome = (|| -> Result<CoverArt, CoverError> {
        let bytes = read_cover_source(&request.source)?;
        let content_hash = CoverId::from_bytes(&bytes);
        let decoded = cache.get_or_decode(content_hash, &bytes)?;
        let encoded = cache.get_or_encode(
            content_hash,
            decoded.as_ref(),
            request.px_w,
            request.px_h,
            request.backend,
        )?;
        Ok(CoverArt {
            content_hash,
            decoded,
            encoded,
            cache_key: CacheKey {
                content_hash,
                px_w: request.px_w,
                px_h: request.px_h,
                backend: request.backend,
            },
        })
    })();
    CoverResult {
        generation: request.generation,
        cover_id: request.cover_id,
        px_w: request.px_w,
        px_h: request.px_h,
        backend: request.backend,
        outcome,
    }
}

// ---------------------------------------------------------------------------
// Cover cache (decoded LRU + pre-encoded LRU, pinned against eviction)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CoverCacheStats {
    pub decoded_hits: u64,
    pub decoded_misses: u64,
    pub encoded_hits: u64,
    pub encoded_misses: u64,
    /// Number of times resize+encode actually ran (cache misses).
    pub encodes: u64,
    pub evictions: u64,
}

#[derive(Debug, Clone)]
struct CacheEntry<V> {
    value: V,
    bytes: usize,
    stamp: u64,
}

fn decoded_memory_bytes(img: &DynamicImage) -> usize {
    let px = img.width() as usize * img.height() as usize;
    px.saturating_mul(4).max(1)
}

/// Two-tier LRU cache: raw decoded images keyed by content hash, and
/// pre-scaled/pre-encoded results keyed by (content_hash, px_w, px_h, backend).
/// Entries referenced by a pinned (currently displayed) key are evicted last.
#[derive(Debug)]
pub struct CoverCache {
    max_items: usize,
    max_bytes: usize,
    decoded: HashMap<CoverId, CacheEntry<Arc<DynamicImage>>>,
    decoded_bytes: usize,
    encoded: HashMap<CacheKey, CacheEntry<Arc<EncodedCover>>>,
    encoded_bytes: usize,
    clock: u64,
    pinned: HashSet<CacheKey>,
    stats: CoverCacheStats,
}

impl CoverCache {
    /// Limits with an exact byte budget (useful for tests).
    pub fn with_limits(max_items: usize, max_bytes: usize) -> Self {
        Self {
            max_items,
            max_bytes,
            decoded: HashMap::new(),
            decoded_bytes: 0,
            encoded: HashMap::new(),
            encoded_bytes: 0,
            clock: 0,
            pinned: HashSet::new(),
            stats: CoverCacheStats::default(),
        }
    }

    /// Limits as item count and megabytes (config fields cover_cache_items /
    /// cover_cache_mb).
    pub fn new(max_items: usize, max_mb: usize) -> Self {
        Self::with_limits(max_items, max_mb.saturating_mul(1024).saturating_mul(1024))
    }

    pub fn from_config(cfg: &GraphicsConfig) -> Self {
        Self::new(cfg.cover_cache_items as usize, cfg.cover_cache_mb as usize)
    }

    pub fn max_items(&self) -> usize {
        self.max_items
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn decoded_len(&self) -> usize {
        self.decoded.len()
    }

    pub fn encoded_len(&self) -> usize {
        self.encoded.len()
    }

    pub fn decoded_bytes(&self) -> usize {
        self.decoded_bytes
    }

    pub fn encoded_bytes(&self) -> usize {
        self.encoded_bytes
    }

    pub fn total_bytes(&self) -> usize {
        self.decoded_bytes + self.encoded_bytes
    }

    pub fn stats(&self) -> CoverCacheStats {
        self.stats
    }

    pub fn reset_stats(&mut self) {
        self.stats = CoverCacheStats::default();
    }

    /// Drop every cached entry and pin (e.g. Ctrl+R refresh covers). Stats are
    /// kept; use reset_stats explicitly if needed.
    pub fn clear(&mut self) {
        self.decoded.clear();
        self.encoded.clear();
        self.decoded_bytes = 0;
        self.encoded_bytes = 0;
        self.pinned.clear();
    }

    /// Mark an encoded key as currently displayed so eviction keeps it.
    pub fn pin(&mut self, key: CacheKey) {
        self.pinned.insert(key);
    }

    pub fn unpin(&mut self, key: &CacheKey) {
        self.pinned.remove(key);
    }

    pub fn clear_pins(&mut self) {
        self.pinned.clear();
    }

    pub fn is_pinned(&self, key: &CacheKey) -> bool {
        self.pinned.contains(key)
    }

    pub fn enforce_limits(&mut self) {
        self.evict_decoded();
        self.evict_encoded();
    }

    // -- decoded tier ------------------------------------------------------

    pub fn lookup_decoded(&mut self, content_hash: &CoverId) -> Option<Arc<DynamicImage>> {
        self.clock += 1;
        let clock = self.clock;
        if let Some(entry) = self.decoded.get_mut(content_hash) {
            entry.stamp = clock;
            self.stats.decoded_hits += 1;
            return Some(entry.value.clone());
        }
        self.stats.decoded_misses += 1;
        None
    }

    pub fn get_or_decode(
        &mut self,
        content_hash: CoverId,
        bytes: &[u8],
    ) -> Result<Arc<DynamicImage>, CoverError> {
        if let Some(hit) = self.lookup_decoded(&content_hash) {
            return Ok(hit);
        }
        let img = decode_cover_bytes(bytes)?;
        let arc = Arc::new(img);
        self.insert_decoded(content_hash, arc.clone());
        Ok(arc)
    }

    pub fn insert_decoded(&mut self, content_hash: CoverId, img: Arc<DynamicImage>) {
        let bytes = decoded_memory_bytes(&img);
        self.clock += 1;
        let stamp = self.clock;
        if let Some(old) = self.decoded.insert(
            content_hash,
            CacheEntry {
                value: img,
                bytes,
                stamp,
            },
        ) {
            self.decoded_bytes = self.decoded_bytes.saturating_sub(old.bytes);
        }
        self.decoded_bytes += bytes;
        self.evict_decoded();
    }

    // -- encoded tier ------------------------------------------------------

    pub fn lookup_encoded(&mut self, key: &CacheKey) -> Option<Arc<EncodedCover>> {
        self.clock += 1;
        let clock = self.clock;
        if let Some(entry) = self.encoded.get_mut(key) {
            entry.stamp = clock;
            self.stats.encoded_hits += 1;
            return Some(entry.value.clone());
        }
        self.stats.encoded_misses += 1;
        None
    }

    pub fn get_or_encode(
        &mut self,
        content_hash: CoverId,
        img: &DynamicImage,
        px_w: u32,
        px_h: u32,
        backend: Protocol,
    ) -> Result<Arc<EncodedCover>, CoverError> {
        let key = CacheKey {
            content_hash,
            px_w,
            px_h,
            backend,
        };
        if let Some(hit) = self.lookup_encoded(&key) {
            return Ok(hit);
        }
        let encoded = encode_cover(backend, img, px_w, px_h)?;
        self.stats.encodes += 1;
        let arc = Arc::new(encoded);
        self.insert_encoded(key, arc.clone());
        Ok(arc)
    }

    pub fn insert_encoded(&mut self, key: CacheKey, encoded: Arc<EncodedCover>) {
        let bytes = encoded.byte_len();
        self.clock += 1;
        let stamp = self.clock;
        if let Some(old) = self.encoded.insert(
            key,
            CacheEntry {
                value: encoded,
                bytes,
                stamp,
            },
        ) {
            self.encoded_bytes = self.encoded_bytes.saturating_sub(old.bytes);
        }
        self.encoded_bytes += bytes;
        self.evict_encoded();
    }

    fn evict_decoded(&mut self) {
        loop {
            if self.decoded.len() <= self.max_items && self.decoded_bytes <= self.max_bytes {
                break;
            }
            let pinned_hashes: HashSet<CoverId> =
                self.pinned.iter().map(|k| k.content_hash).collect();
            let victim = self
                .decoded
                .iter()
                .filter(|(id, _)| !pinned_hashes.contains(*id))
                .min_by_key(|(_, entry)| entry.stamp)
                .map(|(id, _)| *id);
            let Some(id) = victim else { break };
            if let Some(entry) = self.decoded.remove(&id) {
                self.decoded_bytes = self.decoded_bytes.saturating_sub(entry.bytes);
                self.stats.evictions += 1;
            }
        }
    }

    fn evict_encoded(&mut self) {
        loop {
            if self.encoded.len() <= self.max_items && self.encoded_bytes <= self.max_bytes {
                break;
            }
            let pinned = &self.pinned;
            let victim = self
                .encoded
                .iter()
                .filter(|(key, _)| !pinned.contains(*key))
                .min_by_key(|(_, entry)| entry.stamp)
                .map(|(key, _)| *key);
            let Some(key) = victim else { break };
            if let Some(entry) = self.encoded.remove(&key) {
                self.encoded_bytes = self.encoded_bytes.saturating_sub(entry.bytes);
                self.stats.evictions += 1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[derive(Default)]
    struct RecordingSink {
        bytes: Vec<u8>,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self::default()
        }
        fn clear(&mut self) {
            self.bytes.clear();
        }
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.bytes).into_owned()
        }
        fn count(&self, needle: &str) -> usize {
            self.text().matches(needle).count()
        }
        fn is_empty(&self) -> bool {
            self.bytes.is_empty()
        }
    }

    impl Write for RecordingSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn pattern(w: u32, h: u32, seed: u8) -> DynamicImage {
        let mut img = RgbImage::new(w, h);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgb([
                (x as u8).wrapping_add(seed),
                (y as u8).wrapping_mul(3).wrapping_add(seed),
                seed.wrapping_add(17),
            ]);
        }
        DynamicImage::ImageRgb8(img)
    }

    fn cover_a() -> DynamicImage {
        pattern(12, 12, 10)
    }

    fn cover_b() -> DynamicImage {
        pattern(12, 12, 180)
    }

    fn png_bytes(img: &DynamicImage) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut cur = io::Cursor::new(&mut buf);
            img.write_to(&mut cur, ImageFormat::Png).unwrap();
        }
        buf
    }

    fn rect(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect::new(x, y, w, h)
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn line_width(line: &Line<'_>) -> usize {
        line.spans.iter().map(|s| s.content.chars().count()).sum()
    }

    fn ok_result_raw(
        generation: u64,
        cover_id: CoverId,
        px_w: u32,
        px_h: u32,
        backend: Protocol,
        img: &DynamicImage,
    ) -> CoverResult {
        let encoded = if backend.is_graphics() {
            EncodedCover::Png(png_bytes(img))
        } else {
            EncodedCover::Rgba {
                width: px_w,
                height: px_h,
                pixels: vec![0; (px_w * px_h * 4) as usize],
            }
        };
        CoverResult {
            generation,
            cover_id,
            px_w,
            px_h,
            backend,
            outcome: Ok(CoverArt {
                content_hash: cover_id,
                decoded: Arc::new(img.clone()),
                encoded: Arc::new(encoded),
                cache_key: CacheKey {
                    content_hash: cover_id,
                    px_w,
                    px_h,
                    backend,
                },
            }),
        }
    }

    fn ok_result(req: &CoverRequest, img: &DynamicImage) -> CoverResult {
        ok_result_raw(
            req.generation,
            req.cover_id,
            req.px_w,
            req.px_h,
            req.backend,
            img,
        )
    }

    // YMP-COV-01: T1 (cover A) -> T2 (no cover).
    #[test]
    fn kitty_t1_to_t2_no_cover_deletes_own_placement_and_shows_placeholder() {
        let mut g = Graphics::with_id_range(Protocol::Kitty, 8, 17, 100, 64);
        let mut sink = RecordingSink::new();
        let a = cover_a();
        let ida = CoverId::from_bytes(b"cover-A");
        let target_a = CoverTarget::show(ida, rect(2, 3, 14, 6));

        assert_eq!(
            g.sync(&mut sink, &target_a, Some(&a)).unwrap(),
            SyncOutcome::Placed
        );
        let first = sink.text();
        assert!(first.contains("\x1b_Ga=T,f=100,t=d,i=100,"));
        assert!(first.contains("p=1,"));
        assert!(first.contains("C=1,c=14,r=6,q=2,m=0;"));
        assert!(first.contains("\x1b[4;3H"));
        assert_eq!(g.current_image_id(), Some(100));
        assert_eq!(g.last_key(), target_a.key(Protocol::Kitty, 8, 17, 0));
        assert_eq!(sink.count("a=d"), 0);

        // T1 -> T2: track 2 has no cover, so the UI calls sync(None).
        sink.clear();
        let outcome = g.sync(&mut sink, &CoverTarget::None, None).unwrap();
        assert_eq!(outcome, SyncOutcome::Cleared);
        let out = sink.text();
        assert_eq!(out, "\x1b_Ga=d,d=i,i=100\x1b\\");
        assert!(!out.contains("d=A"));
        assert!(!out.contains("d=a"));
        assert!(!out.contains("a=T"));
        assert!(g.last_key().is_none());
        assert!(!g.has_placement());

        // Placeholder text covers the complete rect (no leftover A rows).
        let lines = placeholder(14, 6, Color::Rgb(1, 2, 3), Color::Rgb(4, 5, 6));
        assert_eq!(lines.len(), 6);
        for line in &lines {
            assert_eq!(line_width(line), 14);
        }
        assert!(lines.iter().any(|l| line_text(l).contains("no artwork")));

        // Repeated None stays zero traffic.
        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &CoverTarget::None, None).unwrap(),
            SyncOutcome::Unchanged
        );
        assert!(sink.is_empty());
    }

    // YMP-COV-02: T2 -> T3 (different cover B): delete old, upload new once.
    #[test]
    fn kitty_t2_to_t3_replaces_old_with_new_once() {
        let mut g = Graphics::with_id_range(Protocol::Kitty, 8, 17, 200, 64);
        let mut sink = RecordingSink::new();
        let a = cover_a();
        let b = cover_b();
        let ta = CoverTarget::show(CoverId::from_bytes(b"A"), rect(1, 2, 8, 5));
        let tb = CoverTarget::show(CoverId::from_bytes(b"B"), rect(1, 2, 8, 5));

        assert_eq!(
            g.sync(&mut sink, &ta, Some(&a)).unwrap(),
            SyncOutcome::Placed
        );
        let a_id = g.current_image_id().unwrap();
        assert_eq!(a_id, 200);

        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &tb, Some(&b)).unwrap(),
            SyncOutcome::Replaced
        );
        let out = sink.text();
        let del = format!("\x1b_Ga=d,d=i,i={a_id}\x1b\\");
        let del_pos = out.find(&del).expect("old placement must be deleted");
        let up_pos = out.find("a=T").expect("new image must be uploaded");
        assert!(del_pos < up_pos, "delete must come before the new upload");
        assert_eq!(out.matches("a=T").count(), 1);
        assert_eq!(out.matches("a=d").count(), 1);
        assert!(!out.contains("d=A"));
        assert!(out.contains("i=201,"));
        assert!(!out.contains(&format!("i={a_id},")));
        assert_eq!(g.current_image_id(), Some(201));
        assert_eq!(g.last_key(), tb.key(Protocol::Kitty, 8, 17, 0));

        // Unchanged frame: zero traffic, no duplicate upload.
        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &tb, Some(&b)).unwrap(),
            SyncOutcome::Unchanged
        );
        assert!(sink.is_empty());
        assert_eq!(out.matches("a=T").count(), 1);
    }

    // Same album cover on another track: same CoverId => zero graphic traffic.
    #[test]
    fn same_cover_on_different_tracks_sends_zero_traffic() {
        let mut g = Graphics::with_id_range(Protocol::Kitty, 8, 17, 300, 64);
        let mut sink = RecordingSink::new();
        let a = cover_a();
        let content = CoverId::from_bytes(&png_bytes(&a));
        let target = CoverTarget::show(content, rect(4, 1, 9, 5));
        assert_eq!(
            g.sync(&mut sink, &target, Some(&a)).unwrap(),
            SyncOutcome::Placed
        );
        assert_eq!(sink.count("a=T"), 1);
        sink.clear();

        // Track changed, but target key (content hash + geometry) is identical.
        assert_eq!(
            g.sync(&mut sink, &target, Some(&a)).unwrap(),
            SyncOutcome::Unchanged
        );
        assert!(sink.is_empty());
        assert_eq!(sink.count("a=d"), 0);
    }

    // YMP-COV-04 (state machine part): resize, hidden column, restore.
    #[test]
    fn resize_and_hidden_cover_column_delete_and_replay_at_new_size() {
        let mut g = Graphics::with_id_range(Protocol::Kitty, 8, 17, 400, 64);
        let mut sink = RecordingSink::new();
        let a = cover_a();
        let cid = CoverId::from_bytes(b"A");
        let t1 = CoverTarget::show(cid, rect(2, 3, 14, 6));
        assert_eq!(
            g.sync(&mut sink, &t1, Some(&a)).unwrap(),
            SyncOutcome::Placed
        );
        let id1 = g.current_image_id().unwrap();

        // Window narrowed: the layout hides the cover column => target None.
        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &CoverTarget::None, None).unwrap(),
            SyncOutcome::Cleared
        );
        assert_eq!(sink.text(), format!("\x1b_Ga=d,d=i,i={id1}\x1b\\"));
        assert!(!g.has_placement());

        // Window widened again: same cover, new rect and new cell pixels.
        g.on_resize(10, 20);
        sink.clear();
        let t2 = CoverTarget::show(cid, rect(1, 1, 12, 5));
        assert_eq!(
            g.sync(&mut sink, &t2, Some(&a)).unwrap(),
            SyncOutcome::Placed
        );
        let out = sink.text();
        assert!(out.contains("C=1,c=12,r=5,q=2"));
        let id2 = g.current_image_id().unwrap();
        assert_ne!(id1, id2);
        assert!((400..464).contains(&id2));
        let key2 = g.last_key().unwrap();
        assert_eq!((key2.px_w, key2.px_h), (120, 100));

        // Resize while the cover stays visible: old placement deleted first,
        // then replay with the new geometry (layout revision changes the key).
        sink.clear();
        g.on_resize(8, 17);
        assert_eq!(
            g.sync(&mut sink, &t2, Some(&a)).unwrap(),
            SyncOutcome::Replaced
        );
        let out = sink.text();
        let del = format!("\x1b_Ga=d,d=i,i={id2}\x1b\\");
        let del_pos = out.find(&del).unwrap();
        let up_pos = out.find("a=T").unwrap();
        assert!(del_pos < up_pos);
        assert_eq!(out.matches("a=T").count(), 1);
        let key3 = g.last_key().unwrap();
        assert_eq!((key3.px_w, key3.px_h), (12 * 8, 5 * 17));

        // Hiding via visible=false behaves exactly like target None.
        let id3 = g.current_image_id().unwrap();
        g.visible = false;
        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &t2, Some(&a)).unwrap(),
            SyncOutcome::Cleared
        );
        assert_eq!(sink.text(), format!("\x1b_Ga=d,d=i,i={id3}\x1b\\"));
        assert!(!g.has_placement());
        g.visible = true;
        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &t2, Some(&a)).unwrap(),
            SyncOutcome::Placed
        );
        assert_eq!(sink.count("a=T"), 1);
    }

    // YMP-COV-06: clear_own / clear_all only delete our own ids, never d=A.
    #[test]
    fn clear_own_and_clear_all_only_delete_our_own_image_never_broadcast() {
        let mut g = Graphics::with_id_range(Protocol::Kitty, 8, 17, 500, 32);
        let mut sink = RecordingSink::new();
        let a = cover_a();
        let ta = CoverTarget::show(CoverId::from_bytes(b"A"), rect(1, 1, 6, 4));
        g.sync(&mut sink, &ta, Some(&a)).unwrap();
        let id1 = g.current_image_id().unwrap();
        assert!((500..532).contains(&id1));

        sink.clear();
        g.clear_own(&mut sink).unwrap();
        assert_eq!(sink.text(), format!("\x1b_Ga=d,d=i,i={id1}\x1b\\"));
        assert!(!sink.text().contains("d=A"));
        assert!(!g.has_placement());

        // Nothing left to clear => no traffic at all.
        sink.clear();
        g.clear_all(&mut sink).unwrap();
        assert!(sink.is_empty());

        // Legacy clear_all is an alias of clear_own: still no broadcast.
        g.sync(&mut sink, &ta, Some(&a)).unwrap();
        let id2 = g.current_image_id().unwrap();
        sink.clear();
        g.clear_all(&mut sink).unwrap();
        let out = sink.text();
        assert!(out.contains(&format!("d=i,i={id2}")));
        assert!(!out.contains("d=A"));

        // Ids always stay inside our own namespace, even after many uploads.
        for i in 0..80u32 {
            let t = CoverTarget::show(CoverId::from_u64(i as u64), rect(1, 1, 6, 4));
            g.sync(&mut sink, &t, Some(&a)).unwrap();
            let id = g.current_image_id().unwrap();
            assert!((500..532).contains(&id), "id {id} escaped our namespace");
        }
        assert_eq!(g.id_range(), (500, 532));
    }

    // YMP-COV-03: late / out-of-order async results are dropped.
    #[test]
    fn late_and_out_of_order_results_are_dropped() {
        let mut tracker = CoverRequestTracker::new();
        let src_a = CoverRef::loose("/tmp/ymp-test-a.png");
        let src_b = CoverRef::loose("/tmp/ymp-test-b.png");
        let id_a = CoverId::from_cover_ref(&src_a);
        let id_b = CoverId::from_cover_ref(&src_b);
        assert_ne!(id_a, id_b);

        let req_a = tracker.request(id_a, src_a.clone(), 64, 64, Protocol::Kitty);
        assert_eq!(req_a.generation, 1);
        // Identical request already in flight => no duplicate generation.
        assert!(tracker
            .request_if_needed(id_a, src_a.clone(), 64, 64, Protocol::Kitty)
            .is_none());

        // User jumps to another track before A's decode finishes.
        let req_b = tracker
            .request_if_needed(id_b, src_b.clone(), 64, 64, Protocol::Kitty)
            .expect("new target needs a new request");
        assert_eq!(req_b.generation, 2);

        let target_b = CoverTarget::show(id_b, Rect::new(0, 0, 8, 4));
        let target_none = CoverTarget::None;
        let late_a = ok_result(&req_a, &cover_a());
        assert!(!tracker.is_current(&late_a));
        assert!(tracker.accept(late_a).is_none(), "late A must be dropped");
        assert!(tracker.current().is_some(), "B is still pending");

        let res_b = ok_result(&req_b, &cover_b());
        // Matches only while the target still has the same geometry (8x4 cells
        // at 8x16 px = 64x64) and content.
        assert!(res_b.matches_target(&target_b, Protocol::Kitty, 8, 16, 0));
        assert!(!res_b.matches_target(&target_b, Protocol::Kitty, 16, 16, 0));
        assert!(!res_b.matches_target(&target_none, Protocol::Kitty, 8, 16, 0));
        assert!(!res_b.matches_target(
            &CoverTarget::show(CoverId::from_label("other"), Rect::new(0, 0, 8, 4)),
            Protocol::Kitty,
            8,
            16,
            0
        ));
        assert!(tracker.is_current(&res_b));
        let accepted = tracker.accept(res_b).expect("current result accepted");
        assert_eq!(accepted.generation, 2);
        assert!(accepted.outcome.is_ok());
        assert!(tracker.current().is_none());

        // A duplicate/late copy of the consumed result is dropped as well.
        let dup = ok_result(&req_b, &cover_b());
        assert!(tracker.accept(dup).is_none());

        // Cancel (target None) invalidates in-flight results.
        let req_c = tracker.request(id_a, src_a.clone(), 64, 64, Protocol::Kitty);
        assert_eq!(req_c.generation, 3);
        tracker.cancel();
        assert!(tracker.accept(ok_result(&req_c, &cover_a())).is_none());

        // Error results are accepted for the current generation so the UI can
        // keep the placeholder and toast once (YMP-COV-07).
        let req_d = tracker.request(id_a, src_a, 64, 64, Protocol::Kitty);
        let err = CoverResult {
            generation: req_d.generation,
            cover_id: req_d.cover_id,
            px_w: 64,
            px_h: 64,
            backend: Protocol::Kitty,
            outcome: Err(CoverError::Decode("bad image".into())),
        };
        let accepted = tracker.accept(err).expect("error for current accepted");
        assert!(accepted.outcome.is_err());
    }

    // YMP-COV-05: content+size+backend cache keys, no duplicate encoding.
    #[test]
    fn cover_cache_hits_by_content_size_backend_and_counts_encodes() {
        let img = pattern(24, 24, 5);
        let png = png_bytes(&img);
        let content = CoverId::from_bytes(&png);
        let mut cache = CoverCache::with_limits(8, 64 * 1024 * 1024);

        let d1 = cache.get_or_decode(content, &png).unwrap();
        let d2 = cache.get_or_decode(content, &png).unwrap();
        assert!(Arc::ptr_eq(&d1, &d2));
        assert_eq!(cache.stats().decoded_misses, 1);
        assert_eq!(cache.stats().decoded_hits, 1);
        assert_eq!(cache.decoded_len(), 1);

        let e1 = cache
            .get_or_encode(content, &d2, 80, 80, Protocol::Kitty)
            .unwrap();
        assert_eq!(cache.stats().encodes, 1);
        assert_eq!(cache.stats().encoded_misses, 1);
        // Same content + size + backend (same album cover on another track):
        // cached, no second encode.
        let e2 = cache
            .get_or_encode(content, &d1, 80, 80, Protocol::Kitty)
            .unwrap();
        assert!(Arc::ptr_eq(&e1, &e2));
        assert_eq!(cache.stats().encodes, 1);
        assert_eq!(cache.stats().encoded_hits, 1);
        let png_out = e1.as_png().expect("kitty output is PNG");
        let decoded_out = image::load_from_memory(png_out).unwrap();
        assert_eq!((decoded_out.width(), decoded_out.height()), (80, 80));

        // Different target pixel size => new entry, new encode.
        let e3 = cache
            .get_or_encode(content, &d1, 64, 32, Protocol::Kitty)
            .unwrap();
        assert_eq!(cache.stats().encodes, 2);
        assert!(!Arc::ptr_eq(&e1, &e3));

        // Different backend is part of the key.
        let e4 = cache
            .get_or_encode(content, &d1, 80, 80, Protocol::Iterm2)
            .unwrap();
        assert_eq!(cache.stats().encodes, 3);
        assert!(!Arc::ptr_eq(&e1, &e4));
        let e5 = cache
            .get_or_encode(content, &d1, 80, 80, Protocol::Blocks)
            .unwrap();
        assert_eq!(cache.stats().encodes, 4);
        let (w, h, px) = e5.as_rgba().expect("blocks output is RGBA");
        assert_eq!((w, h), (80, 80));
        assert_eq!(px.len(), 80 * 80 * 4);

        // Different content, same size/backend => separate entry.
        let img2 = pattern(24, 24, 99);
        let png2 = png_bytes(&img2);
        let content2 = CoverId::from_bytes(&png2);
        assert_ne!(content, content2);
        let d3 = cache.get_or_decode(content2, &png2).unwrap();
        cache
            .get_or_encode(content2, &d3, 80, 80, Protocol::Kitty)
            .unwrap();
        assert_eq!(cache.stats().encodes, 5);
        let st = cache.stats();
        assert_eq!((st.decoded_hits, st.decoded_misses), (1, 2));
        assert_eq!((st.encoded_hits, st.encoded_misses), (1, 5));
        assert_eq!(st.encodes, 5);
    }

    // YMP-COV-05: limits + eviction prefers unpinned/LRU entries.
    #[test]
    fn cover_cache_evicts_unpinned_lru_first_and_respects_limits() {
        let img = pattern(32, 32, 3);
        let mut cache = CoverCache::with_limits(2, 64 * 1024 * 1024);
        let c = [
            CoverId::from_label("1"),
            CoverId::from_label("2"),
            CoverId::from_label("3"),
            CoverId::from_label("4"),
        ];
        let k = |i: usize| CacheKey {
            content_hash: c[i],
            px_w: 32,
            px_h: 32,
            backend: Protocol::Kitty,
        };
        cache
            .get_or_encode(c[0], &img, 32, 32, Protocol::Kitty)
            .unwrap();
        cache
            .get_or_encode(c[1], &img, 32, 32, Protocol::Kitty)
            .unwrap();
        assert_eq!(cache.encoded_len(), 2);

        // Touch 0 so 1 becomes LRU, then mark 1 as displayed (pinned). The
        // unpinned victim for the next insert must be 0, not the pinned 1.
        let _ = cache.lookup_encoded(&k(0));
        cache.pin(k(1));
        cache
            .get_or_encode(c[2], &img, 32, 32, Protocol::Kitty)
            .unwrap();
        assert_eq!(cache.encoded_len(), 2);
        assert!(cache.lookup_encoded(&k(1)).is_some());
        assert!(cache.lookup_encoded(&k(2)).is_some());
        assert!(
            cache.lookup_encoded(&k(0)).is_none(),
            "LRU unpinned evicted"
        );

        // Both cached entries pinned: a new unpinned entry cannot displace them
        // and is its own eviction victim.
        cache.pin(k(2));
        cache
            .get_or_encode(c[3], &img, 32, 32, Protocol::Kitty)
            .unwrap();
        assert_eq!(cache.encoded_len(), 2);
        assert!(cache.lookup_encoded(&k(1)).is_some());
        assert!(cache.lookup_encoded(&k(2)).is_some());
        assert!(cache.lookup_encoded(&k(3)).is_none());

        // Unpin 1 and insert 3 again: 1 is now evicted and 3 stays.
        cache.unpin(&k(1));
        cache
            .get_or_encode(c[3], &img, 32, 32, Protocol::Kitty)
            .unwrap();
        assert!(cache.lookup_encoded(&k(1)).is_none());
        assert!(cache.lookup_encoded(&k(2)).is_some());
        assert!(cache.lookup_encoded(&k(3)).is_some());

        // Byte cap: decoded images cost width*height*4 bytes (32x32 => 4096).
        let mut small = CoverCache::with_limits(100, 5000);
        let img_a = pattern(32, 32, 1);
        let img_b = pattern(32, 32, 2);
        let bytes_a = png_bytes(&img_a);
        let bytes_b = png_bytes(&img_b);
        let ha = CoverId::from_bytes(&bytes_a);
        let hb = CoverId::from_bytes(&bytes_b);
        small.get_or_decode(ha, &bytes_a).unwrap();
        small.get_or_decode(hb, &bytes_b).unwrap();
        assert_eq!(
            small.decoded_len(),
            1,
            "unpinned LRU decoded image evicted by MB cap"
        );
        assert!(small.total_bytes() <= 5000);
        assert!(small.lookup_decoded(&hb).is_some());
        assert!(small.lookup_decoded(&ha).is_none());
    }

    // YMP-COV-04: iTerm2 cannot delete inline images -> full-rect overlay.
    #[test]
    fn iterm2_placeholder_overlay_covers_full_rect_and_switch_repaints() {
        let mut g = Graphics::with_id_range(Protocol::Iterm2, 8, 17, 600, 32);
        let mut sink = RecordingSink::new();
        let a = cover_a();
        let b = cover_b();
        let ta = CoverTarget::show(CoverId::from_bytes(b"A"), rect(3, 2, 5, 3));
        let tb = CoverTarget::show(CoverId::from_bytes(b"B"), rect(3, 2, 5, 3));

        assert_eq!(
            g.sync(&mut sink, &ta, Some(&a)).unwrap(),
            SyncOutcome::Placed
        );
        let out = sink.text();
        assert!(out.contains("\x1b[3;4H"));
        assert!(out.contains(
            "\x1b]1337;File=inline=1;width=5;height=3;preserveAspectRatio=0;doNotMoveCursor=1:"
        ));
        assert!(out.ends_with('\x07'));
        assert!(!out.contains("\x1b_G"));
        assert!(g.has_placement());

        // None: repaint the complete old rect (3 rows x 5 columns of solid bg).
        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &CoverTarget::None, None).unwrap(),
            SyncOutcome::Cleared
        );
        let out = sink.text();
        assert!(!out.contains("\x1b_G"));
        assert!(!out.contains("1337;File"));
        assert!(out.starts_with(PLACEHOLDER_BG_SGR));
        assert!(out.ends_with(SGR_RESET));
        for row in 0..3u16 {
            let seq = format!("\x1b[{};4H{}", 2 + row + 1, " ".repeat(5));
            assert!(out.contains(&seq), "missing overlay row {row} in {out:?}");
        }
        assert_eq!(out.matches("     ").count(), 3);
        assert!(g.last_key().is_none());
        assert!(!g.has_placement());

        // Repeated None stays quiet.
        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &CoverTarget::None, None).unwrap(),
            SyncOutcome::Unchanged
        );
        assert!(sink.is_empty());

        // Switching covers: overlay old rect first, then inline-place new.
        g.sync(&mut sink, &ta, Some(&a)).unwrap();
        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &tb, Some(&b)).unwrap(),
            SyncOutcome::Replaced
        );
        let out = sink.text();
        let overlay = out
            .find(PLACEHOLDER_BG_SGR)
            .expect("placeholder overlay before upload");
        let upload = out.find("1337;File").expect("new iTerm2 upload");
        assert!(overlay < upload);
        assert_eq!(out.matches("1337;File").count(), 1);
        for row in 0..3u16 {
            let seq = format!("\x1b[{};4H{}", 2 + row + 1, " ".repeat(5));
            let pos = out.find(&seq).expect("overlay row");
            assert!(pos < upload);
        }

        // Moving to a different rect covers the old rect, not only the new one.
        let tc = CoverTarget::show(CoverId::from_bytes(b"C"), rect(9, 6, 4, 2));
        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &tc, Some(&a)).unwrap(),
            SyncOutcome::Replaced
        );
        let out = sink.text();
        for row in 0..3u16 {
            let seq = format!("\x1b[{};4H{}", 2 + row + 1, " ".repeat(5));
            assert!(out.contains(&seq), "old rect row {row} must be covered");
        }
        assert!(out.contains("\x1b[7;10H\x1b]1337;File=inline=1;width=4;height=2;"));

        // clear_own repaints the current rect and clears state.
        sink.clear();
        g.clear_own(&mut sink).unwrap();
        let out = sink.text();
        assert!(out.starts_with(PLACEHOLDER_BG_SGR));
        assert!(out.contains(&format!("\x1b[7;10H{}", " ".repeat(4))));
        assert!(out.contains(&format!("\x1b[8;10H{}", " ".repeat(4))));
        assert!(!g.has_placement());
        sink.clear();
        g.clear_own(&mut sink).unwrap();
        assert!(sink.is_empty());
    }

    // YMP-COV-04 / YMP-TERM-02: blocks and off text paths.
    #[test]
    fn blocks_and_off_paths_cover_rect_with_text_and_never_touch_escapes() {
        let a = cover_a();
        let mut sink = RecordingSink::new();

        let mut blocks = Graphics::with_id_range(Protocol::Blocks, 8, 17, 700, 8);
        let ta = CoverTarget::show(CoverId::from_bytes(b"A"), rect(0, 0, 6, 4));
        assert_eq!(
            blocks.sync(&mut sink, &ta, Some(&a)).unwrap(),
            SyncOutcome::TextCover
        );
        assert!(sink.is_empty());
        assert!(blocks.has_placement());
        let cover_lines =
            cover_text_lines(Protocol::Blocks, Some(&a), 6, 4, Color::Reset, Color::Reset);
        assert_eq!(cover_lines.len(), 4);
        for line in &cover_lines {
            assert_eq!(line_width(line), 6);
        }

        // Blocks -> None: full-rect placeholder text, no escapes.
        assert_eq!(
            blocks.sync(&mut sink, &CoverTarget::None, None).unwrap(),
            SyncOutcome::Placeholder
        );
        assert!(sink.is_empty());
        assert!(!blocks.has_placement());
        assert!(blocks.last_key().is_none());
        let ph = cover_text_lines(Protocol::Blocks, None, 14, 6, Color::Reset, Color::Reset);
        assert_eq!(ph.len(), 6);
        for line in &ph {
            assert_eq!(line_width(line), 14);
        }
        assert!(ph.iter().any(|l| line_text(l).contains("no artwork")));

        // Placeholder is exact at every narrow width / small height.
        for cols in 0..=16u16 {
            for rows in 0..=8u16 {
                let lines = placeholder(cols, rows, Color::Reset, Color::Reset);
                if cols == 0 || rows == 0 {
                    assert!(lines.is_empty());
                } else {
                    assert_eq!(lines.len(), rows as usize);
                    for line in &lines {
                        assert_eq!(line_width(line), cols as usize, "cols={cols} rows={rows}");
                    }
                }
            }
        }

        // Off: never places an image; always the text placeholder.
        let mut off = Graphics::with_id_range(Protocol::Off, 8, 17, 800, 8);
        assert_eq!(
            off.sync(&mut sink, &ta, Some(&a)).unwrap(),
            SyncOutcome::Placeholder
        );
        assert!(sink.is_empty());
        assert!(!off.has_placement());
        assert!(off.last_key().is_none());
        let off_lines =
            cover_text_lines(Protocol::Off, Some(&a), 14, 6, Color::Reset, Color::Reset);
        assert_eq!(off_lines.len(), 6);
        for line in &off_lines {
            assert_eq!(line_width(line), 14);
        }
        assert!(off_lines
            .iter()
            .any(|l| line_text(l).contains("no artwork")));
    }

    // YMP-COV-07: loading / failure removes the old cover; bad bytes error.
    #[test]
    fn decode_and_encode_failures_clear_old_cover_and_keep_placeholder() {
        let mut g = Graphics::with_id_range(Protocol::Kitty, 8, 17, 900, 32);
        let mut sink = RecordingSink::new();
        let a = cover_a();
        let ta = CoverTarget::show(CoverId::from_bytes(b"A"), rect(2, 2, 8, 5));
        assert_eq!(
            g.sync(&mut sink, &ta, Some(&a)).unwrap(),
            SyncOutcome::Placed
        );
        let id = g.current_image_id().unwrap();

        // Target changes to B, but B is still loading / failed (image None):
        // old A placement is deleted immediately, placeholder stays.
        sink.clear();
        let tb = CoverTarget::show(CoverId::from_bytes(b"B"), rect(2, 2, 8, 5));
        assert_eq!(g.sync(&mut sink, &tb, None).unwrap(), SyncOutcome::Cleared);
        assert_eq!(sink.text(), format!("\x1b_Ga=d,d=i,i={id}\x1b\\"));
        assert!(!g.has_placement());

        // A late result for A cannot match target B.
        let late_a = ok_result_raw(1, ta.cover_id().unwrap(), 64, 85, Protocol::Kitty, &a);
        assert!(!late_a.matches_target(&tb, Protocol::Kitty, 8, 17, 0));

        // Encoding failure path: non-PNG payload removes the old cover too.
        g.sync(&mut sink, &ta, Some(&a)).unwrap();
        let id2 = g.current_image_id().unwrap();
        sink.clear();
        let wrong = EncodedCover::Rgba {
            width: 2,
            height: 2,
            pixels: vec![0; 16],
        };
        assert_eq!(
            g.sync_encoded(&mut sink, &tb, Some(&wrong)).unwrap(),
            SyncOutcome::EncodeFailed
        );
        assert_eq!(sink.text(), format!("\x1b_Ga=d,d=i,i={id2}\x1b\\"));
        assert!(!g.has_placement());
        assert!(g.last_key().is_none());

        // Bad bytes never enter the cache and report a decode error.
        let mut cache = CoverCache::with_limits(4, 1024 * 1024);
        let bad = b"this is definitely not a png";
        let bad_id = CoverId::from_bytes(bad);
        assert!(matches!(
            cache.get_or_decode(bad_id, bad),
            Err(CoverError::Decode(_))
        ));
        assert_eq!(cache.decoded_len(), 0);
        assert!(matches!(decode_cover_bytes(&[]), Err(CoverError::Empty)));
        assert_eq!(cache.stats().decoded_misses, 1);
    }

    // Legacy app.rs / ui.rs / selftest.rs API compatibility.
    #[test]
    fn legacy_present_delete_and_clear_all_compatibility() {
        let mut g = Graphics::new(Protocol::Kitty, 8, 17);
        let mut sink = RecordingSink::new();
        let a = cover_a();
        let area = rect(4, 3, 8, 5);
        g.present(&mut sink, area, 7, Some(&a)).unwrap();
        assert_eq!(sink.count("a=T"), 1);
        let id = g.current_image_id().unwrap();
        let (lo, hi) = g.id_range();
        assert!(id >= lo && id < hi);

        sink.clear();
        g.present(&mut sink, area, 7, Some(&a)).unwrap();
        assert!(sink.is_empty(), "same legacy key + size => zero traffic");

        // Resize invalidates the legacy key; next present deletes old id and
        // uploads again at the new size.
        g.invalidate();
        sink.clear();
        let area2 = rect(4, 3, 6, 4);
        g.present(&mut sink, area2, 7, Some(&a)).unwrap();
        let out = sink.text();
        assert!(out.starts_with(&format!("\x1b_Ga=d,d=i,i={id}\x1b\\")));
        assert_eq!(out.matches("a=T").count(), 1);
        assert!(out.contains("C=1,c=6,r=4,q=2"));
        let id2 = g.current_image_id().unwrap();

        // present(None) deletes our own placement.
        sink.clear();
        g.present(&mut sink, area2, 7, None).unwrap();
        assert_eq!(sink.text(), format!("\x1b_Ga=d,d=i,i={id2}\x1b\\"));
        assert!(!g.has_placement());

        // Old delete() is also our-own-only.
        g.present(&mut sink, area, 3, Some(&a)).unwrap();
        let id3 = g.current_image_id().unwrap();
        sink.clear();
        g.delete(&mut sink).unwrap();
        assert_eq!(sink.text(), format!("\x1b_Ga=d,d=i,i={id3}\x1b\\"));
        assert!(!g.has_placement());

        // clear_all no longer broadcasts d=A; it deletes only our own image.
        g.present(&mut sink, area, 3, Some(&a)).unwrap();
        let id4 = g.current_image_id().unwrap();
        sink.clear();
        g.clear_all(&mut sink).unwrap();
        let out = sink.text();
        assert!(out.contains(&format!("d=i,i={id4}")));
        assert!(!out.contains("d=A"));
        assert!(!g.has_placement());

        // Old blocks() rendering still works.
        let lines = g.blocks(&a, 4, 2, false);
        assert_eq!(lines.len(), 2);
        for line in &lines {
            assert_eq!(line_width(line), 4);
        }

        // Backend resolution helper.
        assert_eq!(
            Protocol::from_backend(GraphicsBackend::Auto, true, false),
            Protocol::Kitty
        );
        assert_eq!(
            Protocol::from_backend(GraphicsBackend::Auto, false, true),
            Protocol::Iterm2
        );
        assert_eq!(
            Protocol::from_backend(GraphicsBackend::Auto, false, false),
            Protocol::Blocks
        );
        assert_eq!(
            Protocol::from_backend(GraphicsBackend::Off, true, true),
            Protocol::Off
        );
        assert_eq!(
            Protocol::from_backend(GraphicsBackend::Kitty, false, false),
            Protocol::Kitty
        );
        assert_eq!(
            Protocol::from_backend(GraphicsBackend::Iterm, false, false),
            Protocol::Iterm2
        );
    }

    // Worker-side helper: source read + cache reuse + error result.
    #[test]
    fn load_cover_result_reads_loose_source_and_reuses_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.png");
        let img = pattern(20, 20, 42);
        let png = png_bytes(&img);
        fs::write(&path, &png).unwrap();
        let source = CoverRef::loose(path.clone());
        let cover_id = CoverId::from_cover_ref(&source);

        let mut tracker = CoverRequestTracker::new();
        let req = tracker.request(cover_id, source.clone(), 80, 80, Protocol::Kitty);
        let mut cache = CoverCache::from_config(&GraphicsConfig::default());
        assert_eq!(cache.max_items(), 64);
        assert_eq!(cache.max_bytes(), 96 * 1024 * 1024);

        let result = load_cover_result(&req, &mut cache);
        assert!(tracker.is_current(&result));
        let art = tracker.accept(result).unwrap().outcome.expect("decode ok");
        assert_eq!(
            art.cache_key,
            CacheKey {
                content_hash: CoverId::from_bytes(&png),
                px_w: 80,
                px_h: 80,
                backend: Protocol::Kitty,
            }
        );
        assert_eq!(cache.stats().encodes, 1);
        assert_eq!(cache.stats().decoded_misses, 1);

        // A second track pointing at the same loose cover hits both tiers.
        let req2 = tracker.request(
            CoverId::from_label("track-2"),
            source,
            80,
            80,
            Protocol::Kitty,
        );
        let result2 = load_cover_result(&req2, &mut cache);
        let art2 = tracker.accept(result2).unwrap().outcome.unwrap();
        assert_eq!(art2.content_hash, art.content_hash);
        assert!(Arc::ptr_eq(&art.encoded, &art2.encoded));
        let st = cache.stats();
        assert_eq!(st.encodes, 1);
        assert_eq!(st.decoded_misses, 1);
        assert_eq!(st.decoded_hits, 1);
        assert_eq!(st.encoded_hits, 1);

        // Missing loose file yields an IO error result, still accepted for the
        // current generation so the UI can keep the placeholder and toast.
        let missing = CoverRef::loose(dir.path().join("nope.png"));
        let req3 = tracker.request(
            CoverId::from_cover_ref(&missing),
            missing,
            80,
            80,
            Protocol::Kitty,
        );
        let result3 = load_cover_result(&req3, &mut cache);
        let accepted3 = tracker.accept(result3).unwrap();
        assert!(matches!(accepted3.outcome, Err(CoverError::Io(_))));
    }

    // ---- Kitty negative z (design 6.4 / 6.5) ------------------------------

    fn kitty_caps() -> Caps {
        Caps {
            kitty: true,
            iterm: false,
            light: false,
            cell_w: 8,
            cell_h: 17,
            cell_detected: true,
            term: "xterm-kitty".to_string(),
            term_program: "kitty".to_string(),
            tmux: false,
            ssh: false,
        }
    }

    #[test]
    fn kitty_upload_carries_z_only_when_enabled() {
        let img = cover_a();
        let target = CoverTarget::show(CoverId::from_bytes(b"z"), rect(2, 3, 14, 6));

        let mut with_z = Graphics::with_id_range(Protocol::Kitty, 8, 17, 300, 64)
            .with_z(Some(GraphicsConfig::DEFAULT_KITTY_Z_INDEX));
        let mut sink = RecordingSink::new();
        assert_eq!(
            with_z.sync(&mut sink, &target, Some(&img)).unwrap(),
            SyncOutcome::Placed
        );
        let out = sink.text();
        assert!(out.contains("C=1,c=14,r=6,q=2,z=-1100000000,m=0;"), "{out}");
        assert_eq!(with_z.placed_z(), Some(-1_100_000_000));
        assert_eq!(with_z.last_key().unwrap().z, Some(-1_100_000_000));

        // z off: the legacy command stays byte-identical, no z key at all.
        let mut plain = Graphics::with_id_range(Protocol::Kitty, 8, 17, 400, 64);
        let mut sink = RecordingSink::new();
        assert_eq!(
            plain.sync(&mut sink, &target, Some(&img)).unwrap(),
            SyncOutcome::Placed
        );
        let out = sink.text();
        assert!(out.contains("C=1,c=14,r=6,q=2,m=0;"), "{out}");
        assert!(!out.contains(",z="), "{out}");
        assert_eq!(plain.placed_z(), None);
        assert_eq!(plain.last_key(), target.key(Protocol::Kitty, 8, 17, 0));
        assert_eq!(plain.last_key().unwrap().z, None);
    }

    #[test]
    fn changing_z_invalidates_the_placement_and_replaces_it() {
        let img = cover_a();
        let target = CoverTarget::show(CoverId::from_bytes(b"z2"), rect(1, 1, 8, 5));
        let mut g = Graphics::with_id_range(Protocol::Kitty, 8, 17, 500, 64);
        let mut sink = RecordingSink::new();
        assert_eq!(
            g.sync(&mut sink, &target, Some(&img)).unwrap(),
            SyncOutcome::Placed
        );
        let first_id = g.current_image_id().unwrap();

        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &target, Some(&img)).unwrap(),
            SyncOutcome::Unchanged
        );
        assert!(sink.is_empty());

        // Enabling z: delete our own image, re-upload on the new layer.
        sink.clear();
        g.set_z(Some(-1_200_000_000));
        assert_eq!(
            g.sync(&mut sink, &target, Some(&img)).unwrap(),
            SyncOutcome::Replaced
        );
        let out = sink.text();
        assert!(out.contains(&format!("\x1b_Ga=d,d=i,i={first_id}\x1b\\")), "{out}");
        assert!(out.contains("q=2,z=-1200000000,m=0;"), "{out}");
        assert!(!out.contains("d=A"));
        assert_eq!(g.placed_z(), Some(-1_200_000_000));

        // Turning it off again re-places without z.
        sink.clear();
        g.set_z(None);
        assert_eq!(
            g.sync(&mut sink, &target, Some(&img)).unwrap(),
            SyncOutcome::Replaced
        );
        let out = sink.text();
        assert!(out.contains("q=2,m=0;"), "{out}");
        assert!(!out.contains(",z="), "{out}");
        assert_eq!(g.placed_z(), None);

        sink.clear();
        assert_eq!(
            g.sync(&mut sink, &target, Some(&img)).unwrap(),
            SyncOutcome::Unchanged
        );
        assert!(sink.is_empty());
    }

    #[test]
    fn z_is_ignored_for_non_kitty_backends() {
        let img = cover_a();
        let target = CoverTarget::show(CoverId::from_bytes(b"it"), rect(1, 1, 8, 5));

        let mut iterm = Graphics::with_id_range(Protocol::Iterm2, 8, 17, 600, 64)
            .with_z(Some(GraphicsConfig::DEFAULT_KITTY_Z_INDEX));
        assert_eq!(iterm.effective_z(), None);
        let mut sink = RecordingSink::new();
        assert_eq!(
            iterm.sync(&mut sink, &target, Some(&img)).unwrap(),
            SyncOutcome::Placed
        );
        assert!(!sink.text().contains("z=-1100000000"));
        assert_eq!(iterm.placed_z(), None);
        assert_eq!(iterm.last_key().unwrap().z, None);

        let mut blocks =
            Graphics::with_id_range(Protocol::Blocks, 8, 17, 700, 64).with_z(Some(-1));
        assert_eq!(blocks.effective_z(), None);
        let mut sink = RecordingSink::new();
        assert_eq!(
            blocks.sync(&mut sink, &target, Some(&img)).unwrap(),
            SyncOutcome::TextCover
        );
        assert!(sink.is_empty());
        assert_eq!(blocks.last_key().unwrap().z, None);
    }

    #[test]
    fn resolve_kitty_z_follows_config_and_capabilities() {
        let no_env = |_: &str| -> Option<String> { None };
        let with_markers = |name: &str| -> Option<String> {
            match name {
                "KITTY_WINDOW_ID" => Some("1".to_string()),
                _ => None,
            }
        };
        let cfg = GraphicsConfig::default();
        assert_eq!(cfg.kitty_z, KittyZ::Auto);
        let mut caps = kitty_caps();

        // Not a Kitty terminal: z does not apply.
        let mut plain = caps.clone();
        plain.kitty = false;
        let d = resolve_kitty_z_with(&cfg, &plain, no_env);
        assert_eq!(d.state, KittyZState::Unknown);
        assert_eq!(d.state.as_str(), "unknown");
        assert_eq!(d.z(), None);
        assert!(d.reason.contains("Kitty graphics protocol"), "{}", d.reason);

        // auto + empty whitelist -> off (design 6.5).
        assert!(KITTY_Z_WHITELIST.is_empty());
        let d = resolve_kitty_z_with(&cfg, &caps, no_env);
        assert_eq!(d.state, KittyZState::Off);
        assert_eq!(d.index, GraphicsConfig::DEFAULT_KITTY_Z_INDEX);
        assert_eq!(d.z(), None);
        assert!(d.reason.contains("whitelist"), "{}", d.reason);
        assert_eq!(
            resolve_kitty_z_with(&cfg, &caps, with_markers).state,
            KittyZState::Off
        );

        // auto under tmux / over SSH -> off.
        caps.tmux = true;
        assert_eq!(resolve_kitty_z_with(&cfg, &caps, no_env).state, KittyZState::Off);
        caps.tmux = false;
        caps.ssh = true;
        assert_eq!(resolve_kitty_z_with(&cfg, &caps, no_env).state, KittyZState::Off);
        caps.ssh = false;

        // on forces z, even under tmux (the user accepts the risk).
        let mut on = cfg.clone();
        on.kitty_z = KittyZ::On;
        on.kitty_z_index = -1_200_000_000;
        caps.tmux = true;
        let d = resolve_kitty_z_with(&on, &caps, no_env);
        assert_eq!(d.state, KittyZState::On);
        assert_eq!(d.state.as_str(), "on");
        assert_eq!(d.z(), Some(-1_200_000_000));
        caps.tmux = false;

        // off never sends z.
        let mut off = cfg.clone();
        off.kitty_z = KittyZ::Off;
        let d = resolve_kitty_z_with(&off, &caps, no_env);
        assert_eq!(d.state, KittyZState::Off);
        assert_eq!(d.z(), None);

        // The decision drives Graphics.
        let mut g = Graphics::with_id_range(Protocol::Kitty, 8, 17, 800, 64);
        g.apply_kitty_z(&resolve_kitty_z_with(&on, &caps, no_env));
        assert_eq!(g.z(), Some(-1_200_000_000));
        assert_eq!(g.effective_z(), Some(-1_200_000_000));
        g.apply_kitty_z(&resolve_kitty_z_with(&off, &caps, no_env));
        assert_eq!(g.z(), None);
        assert_eq!(g.effective_z(), None);
    }
}

