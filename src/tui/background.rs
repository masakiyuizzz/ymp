// Public background-image helpers kept for the theme import path and tests.
#![allow(dead_code)]

//! Theme background image layer (Kitty graphics protocol).
//!
//! A user theme may point at an image (`background_image`). For Kitty
//! terminals with negative-z layering enabled (`kitty_z = "on"`), the image is
//! transcoded once into a cached PNG sized to the terminal's pixel canvas,
//! uploaded on its own image id below the cover layer, and then left alone
//! until the terminal size or background parameters change. The cache lives
//! inside the config directory (`backgrounds/.kitty/`), never in `~/.cache`.
//!
//! Contract: zero bytes per unchanged frame, only our own image id is ever
//! deleted (never `d=A`), and every failure degrades to "no background" with a
//! one-shot warning instead of exiting or covering the text.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, RgbaImage};
use ratatui::layout::Rect;

use crate::graphics::{kitty_delete_image, kitty_upload_png, Protocol};
use crate::theme::{resolve_background, BackgroundFit, BackgroundSpec, ThemeTokens};
use super::bg_presets::{ensure_preset_cached_with_theme, theme_tokens_for_name, BgPreset};

/// Bump when the transcode output changes in a way that invalidates old files.
pub const BACKGROUND_CACHE_VERSION: u32 = 1;
/// Maximum number of cached background PNGs kept in `backgrounds/.kitty`.
pub const MAX_CACHE_FILES: usize = 24;
/// Maximum number of size/parameter variants kept for one source image.
pub const MAX_VARIANTS_PER_IMAGE: usize = 4;
/// The background layer sits this far below the cover's z index.
pub const BACKGROUND_Z_OFFSET: i32 = 900_000_000;
/// Largest pixel edge we will transcode (guards against absurd canvases).
pub const MAX_BACKGROUND_PX: u32 = 16_384;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn fnv(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn fnv_str(seed: u64, value: &str) -> u64 {
    fnv(seed, value.as_bytes())
}

/// Stable identity of the source path (used to group cache variants).
pub fn image_key(path: &Path) -> u64 {
    fnv_str(FNV_OFFSET, &path.to_string_lossy())
}

/// Fingerprint of the source file content: path + length + mtime.
pub fn source_fingerprint(path: &Path) -> Result<u64, String> {
    let meta = fs::metadata(path)
        .map_err(|error| format!("background image {} is unreadable: {error}", path.display()))?;
    let mut hash = fnv_str(FNV_OFFSET, &path.to_string_lossy());
    hash = fnv(hash, &meta.len().to_le_bytes());
    if let Ok(modified) = meta.modified() {
        if let Ok(duration) = modified.duration_since(UNIX_EPOCH) {
            hash = fnv(hash, &duration.as_secs().to_le_bytes());
            hash = fnv(hash, &duration.subsec_nanos().to_le_bytes());
        }
    }
    Ok(hash)
}

/// Cache variant hash: content fingerprint + target pixel size + fit / scale /
/// position / dim + transcode format version.
pub fn variant_key(
    content_fp: u64,
    px_w: u32,
    px_h: u32,
    fit: BackgroundFit,
    scale: f32,
    x: f32,
    y: f32,
    dim: f32,
) -> u64 {
    let mut hash = fnv(FNV_OFFSET, &BACKGROUND_CACHE_VERSION.to_le_bytes());
    hash = fnv(hash, &content_fp.to_le_bytes());
    hash = fnv(hash, &px_w.to_le_bytes());
    hash = fnv(hash, &px_h.to_le_bytes());
    hash = fnv_str(hash, fit.as_str());
    hash = fnv(hash, &scale.to_bits().to_le_bytes());
    hash = fnv(hash, &x.to_bits().to_le_bytes());
    hash = fnv(hash, &y.to_bits().to_le_bytes());
    hash = fnv(hash, &dim.to_bits().to_le_bytes());
    hash
}

/// Path of the transcoded cache file for one source image and parameter set.
pub fn cache_file_path(
    cache_dir: &Path,
    source: &Path,
    cfg: &crate::theme::ResolvedBackground,
    px_w: u32,
    px_h: u32,
) -> Result<PathBuf, String> {
    let content_fp = source_fingerprint(source)?;
    let key = image_key(source);
    let variant = variant_key(content_fp, px_w, px_h, cfg.fit, cfg.scale, cfg.x, cfg.y, cfg.dim);
    Ok(cache_dir.join(format!("bg-{key:016x}-{variant:016x}.png")))
}

fn valid_cached_png(bytes: &[u8], px_w: u32, px_h: u32) -> bool {
    if bytes.len() < 24 || &bytes[..8] != PNG_SIGNATURE || &bytes[12..16] != b"IHDR" {
        return false;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    width == px_w && height == px_h
}

fn layout_size(
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
    fit: BackgroundFit,
    scale: f32,
    x: f32,
    y: f32,
) -> (i64, i64, u32, u32) {
    let iw = src_w.max(1) as f64;
    let ih = src_h.max(1) as f64;
    let tw = target_w.max(1) as f64;
    let th = target_h.max(1) as f64;
    let scale = (scale as f64).max(0.01);
    let (sw, sh) = match fit {
        BackgroundFit::Stretch => (tw * scale, th * scale),
        BackgroundFit::Cover => {
            let s0 = (tw / iw).max(th / ih);
            (iw * s0 * scale, ih * s0 * scale)
        }
        BackgroundFit::Contain => {
            let s0 = (tw / iw).min(th / ih);
            (iw * s0 * scale, ih * s0 * scale)
        }
        BackgroundFit::Center => (iw * scale, ih * scale),
    };
    let sw = (sw.round() as i64).clamp(1, MAX_BACKGROUND_PX as i64) as u32;
    let sh = (sh.round() as i64).clamp(1, MAX_BACKGROUND_PX as i64) as u32;
    let ax = ((x as f64 + 100.0) / 200.0).clamp(0.0, 1.0);
    let ay = ((y as f64 + 100.0) / 200.0).clamp(0.0, 1.0);
    let slack_x = target_w as f64 - sw as f64;
    let slack_y = target_h as f64 - sh as f64;
    let ox = (slack_x * ax).round() as i64;
    let oy = (slack_y * ay).round() as i64;
    (ox, oy, sw, sh)
}

/// Decode, fit/scale/position and encode one background PNG.
///
/// `px_w x px_h` is the terminal pixel canvas. Areas not covered by the image
/// stay transparent (alpha 0), so `contain` / `center` / `scale < 1` keep the
/// terminal background visible around the picture.
pub fn transcode_background(
    source: &Path,
    cfg: &crate::theme::ResolvedBackground,
    px_w: u32,
    px_h: u32,
) -> Result<Vec<u8>, String> {
    if px_w == 0 || px_h == 0 {
        return Err("background canvas is empty".to_string());
    }
    let px_w = px_w.min(MAX_BACKGROUND_PX);
    let px_h = px_h.min(MAX_BACKGROUND_PX);
    let decoded = image::open(source)
        .map_err(|error| format!("cannot decode background image {}: {error}", source.display()))?;
    let rgba = decoded.to_rgba8();
    let (src_w, src_h) = (rgba.width().max(1), rgba.height().max(1));
    let (ox, oy, sw, sh) = layout_size(
        src_w,
        src_h,
        px_w,
        px_h,
        cfg.fit,
        cfg.scale,
        cfg.x,
        cfg.y,
    );
    let mut scaled = image::imageops::resize(&rgba, sw, sh, FilterType::Lanczos3);
    if cfg.dim > 0.0 {
        let keep = (1.0 - cfg.dim.clamp(0.0, 1.0)) as f32;
        for pixel in scaled.pixels_mut() {
            let [r, g, b, a] = pixel.0;
            pixel.0 = [
                (r as f32 * keep).round().clamp(0.0, 255.0) as u8,
                (g as f32 * keep).round().clamp(0.0, 255.0) as u8,
                (b as f32 * keep).round().clamp(0.0, 255.0) as u8,
                a,
            ];
        }
    }
    let mut canvas = RgbaImage::new(px_w, px_h);
    image::imageops::overlay(&mut canvas, &scaled, ox, oy);
    let mut cursor = io::Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(canvas)
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|error| format!("cannot encode background PNG: {error}"))?;
    Ok(cursor.into_inner())
}

/// Build a `BackgroundSpec` that feeds one background preset into the
/// existing Kitty background engine.
///
/// The preset PNG is rendered (or reused from cache) at the exact terminal
/// pixel canvas `px_w x px_h` with `theme_name`'s colours and `dim_pct`
/// baked in, so the returned spec uses `fit = Cover`, `scale = 1`, centred,
/// and `dim = 0.0` (the engine's own dim pass is a no-op; the preset image is
/// already the right shape, so cover maps it 1:1).
///
/// - `preset == BgPreset::None` returns `Ok(None)`: hide the layer and paint
///   plain `bg.base` (the caller passes `spec: None` / clears its own id).
/// - `cache_dir` can be `backgrounds/.kitty` (the engine's cache directory):
///   preset files are named `bgpreset-*.png` and are never pruned by the
///   imported-image `bg-*.png` cache or vice versa.
/// - Any failure (empty canvas, cache write failure, encode error) is an
///   ordinary `Err(String)`: warn once and fall back to no background.
/// - Tokens come from `theme_tokens_for_name(theme_name)` (built-ins resolve
///   directly; unknown/custom names fall back to the midnight palette). When a
///   custom theme was loaded, call [`preset_background_spec_with_theme`] so its
///   loaded tokens are used for rendering and the cache fingerprint.
///
/// Wiring for the renderer:
/// ```ignore
/// let px_w = cols as u32 * cell_w as u32;
/// let px_h = rows as u32 * cell_h as u32;
/// let spec = background::preset_background_spec(
///     &cache_dir, theme_name, active_preset, dim_pct, px_w, px_h,
/// )?;
/// let want = BackgroundWant {
///     spec: spec.as_ref(), // None preset -> layer cleared
///     cols, rows, cell_w, cell_h,
///     z_cover: if kitty_z { Some(cover_z) } else { None },
/// };
/// let sync = engine.sync(out, Some(&want), now)?;
/// ```
pub fn preset_background_spec(
    cache_dir: &Path,
    theme_name: &str,
    preset: BgPreset,
    dim_pct: u8,
    px_w: u32,
    px_h: u32,
) -> Result<Option<BackgroundSpec>, String> {
    let theme = theme_tokens_for_name(theme_name);
    preset_background_spec_with_theme(cache_dir, &theme, theme_name, preset, dim_pct, px_w, px_h)
}

/// Like [`preset_background_spec`] but renders with already-loaded
/// [`ThemeTokens`] (custom user themes / live token previews).
///
/// `theme_name` is used for palette flavour and the cache key; the token
/// colours come from `theme`, and a fingerprint of every token is part of the
/// cache file name, so overrides never collide with built-in cache entries.
/// `preset == BgPreset::None`, the empty-canvas check and the >MAX canvas
/// clamping match [`preset_background_spec`].
pub fn preset_background_spec_with_theme(
    cache_dir: &Path,
    theme: &ThemeTokens,
    theme_name: &str,
    preset: BgPreset,
    dim_pct: u8,
    px_w: u32,
    px_h: u32,
) -> Result<Option<BackgroundSpec>, String> {
    if preset.is_none() {
        return Ok(None);
    }
    if px_w == 0 || px_h == 0 {
        return Err("background canvas is empty".to_string());
    }
    let px_w = px_w
        .min(MAX_BACKGROUND_PX)
        .min(super::bg_presets::MAX_PRESET_SIDE);
    let px_h = px_h
        .min(MAX_BACKGROUND_PX)
        .min(super::bg_presets::MAX_PRESET_SIDE);
    let path = ensure_preset_cached_with_theme(
        cache_dir, theme, theme_name, preset, dim_pct, px_w, px_h,
    )?;
    Ok(Some(BackgroundSpec {
        image: path.to_string_lossy().into_owned(),
        fit: BackgroundFit::Cover,
        scale: 1.0,
        x: 0.0,
        y: 0.0,
        // Dim is baked into the preset PNG; the engine must not dim again.
        dim: 0.0,
    }))
}

/// Cached transcode for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedBackground {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    /// True when the cache file was (re)built by this call.
    pub created: bool,
}

fn prune_cache(cache_dir: &Path, keep_image_key: u64, keep_name: &str) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(String, std::time::SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("bg-") || !name.ends_with(".png") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(UNIX_EPOCH);
        files.push((name, mtime));
    }
    // Drop stale variants of the same source image (keeping the fresh one).
    let prefix = format!("bg-{keep_image_key:016x}-");
    let mut same: Vec<(String, std::time::SystemTime)> = files
        .iter()
        .filter(|(name, _)| name.starts_with(&prefix))
        .cloned()
        .collect();
    same.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut kept_same = 0usize;
    for (name, _) in &same {
        if name == keep_name {
            kept_same = kept_same.max(1);
            continue;
        }
        if kept_same >= MAX_VARIANTS_PER_IMAGE {
            let _ = fs::remove_file(cache_dir.join(name));
        } else {
            kept_same += 1;
        }
    }
    // Global cap: keep the most recently modified files.
    let mut all = files;
    all.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for (name, _) in all.into_iter().skip(MAX_CACHE_FILES) {
        let _ = fs::remove_file(cache_dir.join(name));
    }
}

/// Return the cached transcoded PNG, rebuilding it when missing or corrupt.
/// A broken cache file (bad signature or wrong dimensions) is removed and
/// regenerated from the source image.
pub fn ensure_cached(
    source: &Path,
    cache_dir: &Path,
    cfg: &crate::theme::ResolvedBackground,
    px_w: u32,
    px_h: u32,
) -> Result<CachedBackground, String> {
    let px_w = px_w.min(MAX_BACKGROUND_PX);
    let px_h = px_h.min(MAX_BACKGROUND_PX);
    let path = cache_file_path(cache_dir, source, cfg, px_w, px_h)?;
    let img_key = image_key(source);
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Ok(bytes) = fs::read(&path) {
        if valid_cached_png(&bytes, px_w, px_h) {
            prune_cache(cache_dir, img_key, &name);
            return Ok(CachedBackground {
                path,
                bytes,
                created: false,
            });
        }
        // Corrupt or stale cache entry: drop it and rebuild below.
        let _ = fs::remove_file(&path);
    }
    let bytes = transcode_background(source, cfg, px_w, px_h)?;
    if fs::create_dir_all(cache_dir).is_ok() {
        if let Ok(mut file) = fs::File::create(&path) {
            let _ = file.write_all(&bytes);
            let _ = file.flush();
            prune_cache(cache_dir, img_key, &name);
        }
    }
    Ok(CachedBackground {
        path,
        bytes,
        created: true,
    })
}

/// What the UI wants on this frame. `None` (or `spec: None`) hides the layer.
pub struct BackgroundWant<'a> {
    pub spec: Option<&'a BackgroundSpec>,
    pub cols: u16,
    pub rows: u16,
    pub cell_w: u16,
    pub cell_h: u16,
    /// Effective cover z (Some only when Kitty negative-z layering is on).
    pub z_cover: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundOutcome {
    Unchanged,
    Placed,
    Replaced,
    Cleared,
    /// Not drawn (unsupported backend, z off, missing image, decode error).
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundSync {
    pub outcome: BackgroundOutcome,
    /// Bytes written to the terminal by this sync (zero = no traffic).
    pub bytes: u64,
    /// One-shot notice to show as a toast (never repeated for the same cause).
    pub notice: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UploadKey {
    content_fp: u64,
    px_w: u32,
    px_h: u32,
    cols: u16,
    rows: u16,
    fit: BackgroundFit,
    scale_bits: u32,
    x_bits: u32,
    y_bits: u32,
    dim_bits: u32,
    z: i32,
}

#[derive(Debug, Clone)]
struct Placed {
    key: UploadKey,
    image_id: u32,
    placement_id: u32,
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

/// Kitty background layer state machine.
pub struct BackgroundEngine {
    proto: Protocol,
    cache_dir: PathBuf,
    backgrounds_dir: PathBuf,
    home: Option<PathBuf>,
    image_id: u32,
    next_placement_id: u32,
    placed: Option<Placed>,
    reported: Vec<String>,
    pub bytes_written: u64,
    pub last_outcome: BackgroundOutcome,
}

impl BackgroundEngine {
    /// `cover_id_base` is the base of the cover id range; the background image
    /// id lives just past the cover span so the two can never collide.
    pub fn new(
        proto: Protocol,
        cache_dir: PathBuf,
        backgrounds_dir: PathBuf,
        cover_id_base: u32,
        home: Option<PathBuf>,
    ) -> Self {
        let image_id = cover_id_base.wrapping_add(0x8000).wrapping_add(1).max(1);
        Self {
            proto,
            cache_dir,
            backgrounds_dir,
            home,
            image_id,
            next_placement_id: 1,
            placed: None,
            reported: Vec::new(),
            bytes_written: 0,
            last_outcome: BackgroundOutcome::Unchanged,
        }
    }

    #[allow(dead_code)]
    pub fn image_id(&self) -> u32 {
        self.image_id
    }

    #[allow(dead_code)]
    pub fn has_placement(&self) -> bool {
        self.placed.is_some()
    }

    #[allow(dead_code)]
    pub fn current_placement_id(&self) -> Option<u32> {
        self.placed.as_ref().map(|p| p.placement_id)
    }

    /// Background z for a cover z: always strictly below the cover layer.
    pub fn background_z(cover_z: i32) -> Option<i32> {
        let z = cover_z.saturating_sub(BACKGROUND_Z_OFFSET);
        if z < cover_z {
            Some(z)
        } else {
            None
        }
    }

    /// True when a frame with this want would show the image. Used by the
    /// renderer to make the body transparent to the terminal background.
    pub fn will_show(&self, want: Option<&BackgroundWant>) -> bool {
        let Some(want) = want else {
            return false;
        };
        let Some(spec) = want.spec else {
            return false;
        };
        if self.proto != Protocol::Kitty {
            return false;
        }
        let Some(cover_z) = want.z_cover else {
            return false;
        };
        if Self::background_z(cover_z).is_none() {
            return false;
        }
        if want.cols == 0 || want.rows == 0 {
            return false;
        }
        resolve_background(spec, &self.backgrounds_dir, self.home.as_deref()).is_ok()
    }

    fn notice_once(&mut self, key: &str, message: String) -> Option<String> {
        if self.reported.iter().any(|item| item == key) {
            return None;
        }
        self.reported.push(key.to_string());
        Some(message)
    }

    fn record(&mut self, outcome: BackgroundOutcome) -> BackgroundOutcome {
        self.last_outcome = outcome;
        outcome
    }

    /// Clear our own background placement (never sends `d=A`).
    pub fn clear_own<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if let Some(placed) = self.placed.take() {
            kitty_delete_image(out, placed.image_id)?;
            out.flush()?;
            self.record(BackgroundOutcome::Cleared);
        }
        Ok(())
    }

    /// Per-frame sync. Call on every frame; an unchanged target writes zero
    /// bytes.
    pub fn sync<W: Write>(
        &mut self,
        out: &mut W,
        want: Option<&BackgroundWant>,
        _now: Instant,
    ) -> io::Result<BackgroundSync> {
        let mut sink = Counting {
            inner: out,
            count: 0,
        };
        let (outcome, notice) = self.sync_inner(&mut sink, want)?;
        let bytes = sink.count;
        self.bytes_written += bytes;
        self.last_outcome = outcome;
        Ok(BackgroundSync {
            outcome,
            bytes,
            notice,
        })
    }

    fn sync_inner<W: Write>(
        &mut self,
        out: &mut W,
        want: Option<&BackgroundWant>,
    ) -> io::Result<(BackgroundOutcome, Option<String>)> {
        let Some(want) = want else {
            self.clear_own(out)?;
            return Ok((self.record(BackgroundOutcome::Skipped), None));
        };
        let Some(spec) = want.spec else {
            let had = self.placed.is_some();
            self.clear_own(out)?;
            return Ok((
                self.record(if had {
                    BackgroundOutcome::Cleared
                } else {
                    BackgroundOutcome::Unchanged
                }),
                None,
            ));
        };

        // Unsupported backends / negative-z disabled: degrade gracefully.
        let skip = if self.proto != Protocol::Kitty {
            Some((
                "bg-skip-proto",
                format!(
                    "background image needs the Kitty graphics protocol (current backend: {}); skipped",
                    self.proto.label()
                ),
            ))
        } else if want.z_cover.is_none() {
            Some((
                "bg-skip-z",
                "background image needs kitty_z = \"on\" (negative-z layering); skipped"
                    .to_string(),
            ))
        } else {
            None
        };
        if let Some((key, message)) = skip {
            let had = self.placed.is_some();
            self.clear_own(out)?;
            let notice = self.notice_once(key, message);
            return Ok((
                self.record(if had {
                    BackgroundOutcome::Cleared
                } else {
                    BackgroundOutcome::Skipped
                }),
                notice,
            ));
        }
        let cover_z = want.z_cover.unwrap_or(0);
        let Some(z_bg) = Self::background_z(cover_z) else {
            let had = self.placed.is_some();
            self.clear_own(out)?;
            let notice = self.notice_once(
                "bg-skip-z-range",
                "background image z index cannot be placed below the cover; skipped".to_string(),
            );
            return Ok((
                self.record(if had {
                    BackgroundOutcome::Cleared
                } else {
                    BackgroundOutcome::Skipped
                }),
                notice,
            ));
        };
        let px_w = (want.cols as u32).saturating_mul(want.cell_w.max(1) as u32);
        let px_h = (want.rows as u32).saturating_mul(want.cell_h.max(1) as u32);
        if px_w == 0 || px_h == 0 {
            let had = self.placed.is_some();
            self.clear_own(out)?;
            return Ok((
                self.record(if had {
                    BackgroundOutcome::Cleared
                } else {
                    BackgroundOutcome::Unchanged
                }),
                None,
            ));
        }

        let resolved = match resolve_background(spec, &self.backgrounds_dir, self.home.as_deref()) {
            Ok(resolved) => resolved,
            Err(message) => {
                let had = self.placed.is_some();
                self.clear_own(out)?;
                let key = format!("bg-missing:{}:{message}", spec.image);
                let notice = self.notice_once(&key, message);
                return Ok((
                    self.record(if had {
                        BackgroundOutcome::Cleared
                    } else {
                        BackgroundOutcome::Skipped
                    }),
                    notice,
                ));
            }
        };
        let content_fp = match source_fingerprint(&resolved.path) {
            Ok(fp) => fp,
            Err(message) => {
                let had = self.placed.is_some();
                self.clear_own(out)?;
                let key = format!("bg-meta:{message}");
                let notice = self.notice_once(&key, message);
                return Ok((
                    self.record(if had {
                        BackgroundOutcome::Cleared
                    } else {
                        BackgroundOutcome::Skipped
                    }),
                    notice,
                ));
            }
        };
        let key = UploadKey {
            content_fp,
            px_w,
            px_h,
            cols: want.cols,
            rows: want.rows,
            fit: resolved.fit,
            scale_bits: resolved.scale.to_bits(),
            x_bits: resolved.x.to_bits(),
            y_bits: resolved.y.to_bits(),
            dim_bits: resolved.dim.to_bits(),
            z: z_bg,
        };
        if self.placed.as_ref().map(|p| p.key == key).unwrap_or(false) {
            return Ok((self.record(BackgroundOutcome::Unchanged), None));
        }
        let cached = match ensure_cached(&resolved.path, &self.cache_dir, &resolved, px_w, px_h) {
            Ok(cached) => cached,
            Err(message) => {
                let had = self.placed.is_some();
                self.clear_own(out)?;
                let key = format!("bg-transcode:{}:{message}", resolved.path.display());
                let notice = self.notice_once(&key, message);
                return Ok((
                    self.record(if had {
                        BackgroundOutcome::Cleared
                    } else {
                        BackgroundOutcome::Skipped
                    }),
                    notice,
                ));
            }
        };
        let had_old = self.placed.is_some();
        if let Some(old) = self.placed.take() {
            kitty_delete_image(out, old.image_id)?;
        }
        let placement_id = self.next_placement_id.max(1);
        self.next_placement_id = placement_id.wrapping_add(1).max(1);
        let rect = Rect::new(0, 0, want.cols, want.rows);
        kitty_upload_png(out, rect, self.image_id, placement_id, &cached.bytes, Some(z_bg))?;
        out.flush()?;
        self.placed = Some(Placed {
            key,
            image_id: self.image_id,
            placement_id,
        });
        Ok((
            self.record(if had_old {
                BackgroundOutcome::Replaced
            } else {
                BackgroundOutcome::Placed
            }),
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ResolvedBackground;

    fn source_png(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
        let path = dir.join(name);
        // Left half red, right half transparent-ish blue.
        let mut img = RgbaImage::new(w, h);
        for (x, _y, px) in img.enumerate_pixels_mut() {
            if x < w / 2 {
                *px = image::Rgba([220, 40, 40, 255]);
            } else {
                *px = image::Rgba([40, 60, 220, 255]);
            }
        }
        DynamicImage::ImageRgba8(img)
            .save(&path)
            .expect("write source png");
        path
    }

    fn resolved(path: &Path, fit: BackgroundFit, scale: f32, x: f32, y: f32, dim: f32) -> ResolvedBackground {
        ResolvedBackground {
            path: path.to_path_buf(),
            fit,
            scale,
            x,
            y,
            dim,
        }
    }

    fn decode_cached(bytes: &[u8]) -> RgbaImage {
        image::load_from_memory(bytes).expect("valid png").to_rgba8()
    }

    #[test]
    fn fit_scale_and_position_geometry() {
        // 100x100 source into a 40x20 canvas.
        // cover: scale = max(0.4, 0.2) = 0.4 => 40x40, centred crops 10px top.
        let (ox, oy, sw, sh) = layout_size(100, 100, 40, 20, BackgroundFit::Cover, 1.0, 0.0, 0.0);
        assert_eq!((sw, sh), (40, 40));
        assert_eq!((ox, oy), (0, -10));
        // top alignment shows the top of the image (offset 0).
        let (_, oy, _, _) = layout_size(100, 100, 40, 20, BackgroundFit::Cover, 1.0, 0.0, -100.0);
        assert_eq!(oy, 0);
        // bottom alignment shows the bottom (offset -20).
        let (_, oy, _, _) = layout_size(100, 100, 40, 20, BackgroundFit::Cover, 1.0, 0.0, 100.0);
        assert_eq!(oy, -20);
        // contain: scale 0.2 => 20x20, centred horizontally at x=10.
        let (ox, oy, sw, sh) = layout_size(100, 100, 40, 20, BackgroundFit::Contain, 1.0, 0.0, 0.0);
        assert_eq!((sw, sh), (20, 20));
        assert_eq!((ox, oy), (10, 0));
        // left alignment puts the contained image at x=0.
        let (ox, _, _, _) = layout_size(100, 100, 40, 20, BackgroundFit::Contain, 1.0, -100.0, 0.0);
        assert_eq!(ox, 0);
        // center keeps 1:1 pixels (cropped around the midpoint).
        let (ox, oy, sw, sh) = layout_size(100, 100, 40, 20, BackgroundFit::Center, 1.0, 0.0, 0.0);
        assert_eq!((sw, sh), (100, 100));
        assert_eq!((ox, oy), (-30, -40));
        // scale multiplies the fitted size; 0.5 letterboxes a contained image.
        let (ox, oy, sw, sh) = layout_size(100, 100, 40, 20, BackgroundFit::Contain, 0.5, 0.0, 0.0);
        assert_eq!((sw, sh), (10, 10));
        assert_eq!((ox, oy), (15, 5));
        // stretch fills the canvas regardless of aspect.
        let (ox, oy, sw, sh) = layout_size(100, 50, 40, 20, BackgroundFit::Stretch, 1.0, 0.0, 0.0);
        assert_eq!((sw, sh, ox, oy), (40, 20, 0, 0));
    }

    #[test]
    fn transcode_fits_retains_alpha_and_applies_dim() {
        let dir = tempfile::tempdir().unwrap();
        let src = source_png(dir.path(), "wall.png", 40, 20);

        // Stretch to 40x20: left half red, right half blue, fully opaque.
        let bytes = transcode_background(&src, &resolved(&src, BackgroundFit::Stretch, 1.0, 0.0, 0.0, 0.0), 40, 20)
            .unwrap();
        let img = decode_cached(&bytes);
        assert_eq!((img.width(), img.height()), (40, 20));
        assert_eq!(img.get_pixel(5, 5).0, [220, 40, 40, 255]);
        assert_eq!(img.get_pixel(35, 5).0, [40, 60, 220, 255]);

        // Contain into 80x80: image stays 80x40 at rows 20..60, transparent elsewhere.
        let bytes = transcode_background(&src, &resolved(&src, BackgroundFit::Contain, 1.0, 0.0, 0.0, 0.0), 80, 80)
            .unwrap();
        let img = decode_cached(&bytes);
        assert_eq!((img.width(), img.height()), (80, 80));
        assert_eq!(img.get_pixel(10, 5).0[3], 0, "top band is transparent");
        assert_eq!(img.get_pixel(10, 40).0, [220, 40, 40, 255]);
        assert_eq!(img.get_pixel(70, 40).0, [40, 60, 220, 255]);

        // Dim darkens RGB but keeps alpha.
        let bytes = transcode_background(&src, &resolved(&src, BackgroundFit::Stretch, 1.0, 0.0, 0.0, 0.5), 40, 20)
            .unwrap();
        let img = decode_cached(&bytes);
        assert_eq!(img.get_pixel(5, 5).0, [110, 20, 20, 255]);
    }

    #[test]
    fn cache_hits_reuse_files_and_parameter_changes_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let walls = dir.path().join("backgrounds");
        let cache = walls.join(".kitty");
        fs::create_dir_all(&walls).unwrap();
        let src = source_png(&walls, "night.png", 40, 20);
        let cfg = resolved(&src, BackgroundFit::Cover, 1.0, 0.0, 0.0, 0.0);

        let first = ensure_cached(&src, &cache, &cfg, 64, 34).unwrap();
        assert!(first.created, "first call builds the cache");
        assert!(first.path.starts_with(&cache));
        assert!(first.path.is_file());
        let first_name = first.path.clone();
        assert!(valid_cached_png(&first.bytes, 64, 34));

        let second = ensure_cached(&src, &cache, &cfg, 64, 34).unwrap();
        assert!(!second.created, "second call reuses the cached file");
        assert_eq!(second.path, first_name);
        assert_eq!(second.bytes, first.bytes);

        // Same source with a different pixel canvas -> new cache file.
        let resized = ensure_cached(&src, &cache, &cfg, 80, 34).unwrap();
        assert!(resized.created);
        assert_ne!(resized.path, first_name);
        assert!(valid_cached_png(&resized.bytes, 80, 34));

        // Parameter changes -> new cache files.
        let scaled = ensure_cached(&src, &cache, &resolved(&src, BackgroundFit::Cover, 1.5, 0.0, 0.0, 0.0), 64, 34)
            .unwrap();
        assert!(scaled.created);
        assert_ne!(scaled.path, first_name);
        let positioned = ensure_cached(&src, &cache, &resolved(&src, BackgroundFit::Cover, 1.0, 50.0, 0.0, 0.0), 64, 34)
            .unwrap();
        assert!(positioned.created);
        assert_ne!(positioned.path, first_name);
        let dimmed = ensure_cached(&src, &cache, &resolved(&src, BackgroundFit::Cover, 1.0, 0.0, 0.0, 0.3), 64, 34)
            .unwrap();
        assert!(dimmed.created);

        // The cache stays inside the config backgrounds dir and is bounded.
        let files: Vec<_> = fs::read_dir(&cache).unwrap().flatten().collect();
        assert!(files.len() <= MAX_CACHE_FILES);
        assert!(files.len() <= MAX_VARIANTS_PER_IMAGE, "old variants are pruned: {}", files.len());
    }

    #[test]
    fn corrupt_cache_is_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let src = source_png(dir.path(), "wall.png", 20, 10);
        let cfg = resolved(&src, BackgroundFit::Stretch, 1.0, 0.0, 0.0, 0.0);
        let first = ensure_cached(&src, &cache, &cfg, 32, 16).unwrap();
        assert!(first.created);
        fs::write(&first.path, b"not a png at all").unwrap();
        let rebuilt = ensure_cached(&src, &cache, &cfg, 32, 16).unwrap();
        assert!(rebuilt.created, "corrupt cache must be rebuilt");
        assert!(valid_cached_png(&rebuilt.bytes, 32, 16));
        // Wrong dimensions also count as corrupt.
        fs::write(&first.path, &rebuilt.bytes).unwrap();
        let other = ensure_cached(&src, &cache, &cfg, 64, 32).unwrap();
        assert!(other.created);
        fs::copy(&other.path, &first.path).unwrap();
        let fixed = ensure_cached(&src, &cache, &cfg, 32, 16).unwrap();
        assert!(fixed.created);
        assert!(valid_cached_png(&fixed.bytes, 32, 16));
    }

    #[test]
    fn cache_size_is_capped_and_old_files_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        fs::create_dir_all(&cache).unwrap();
        let src = source_png(dir.path(), "wall.png", 20, 10);
        let cfg = resolved(&src, BackgroundFit::Stretch, 1.0, 0.0, 0.0, 0.0);
        for i in 0..12u32 {
            let out = ensure_cached(&src, &cache, &cfg, 20 + i, 10 + i).unwrap();
            assert!(out.created);
        }
        let mut entries: Vec<String> = fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert!(
            entries.len() <= MAX_VARIANTS_PER_IMAGE,
            "same-image variants bounded: {entries:?}"
        );
    }

    struct EngineFixture {
        _dir: tempfile::TempDir,
        walls: PathBuf,
        cache: PathBuf,
        spec: BackgroundSpec,
    }

    fn fixture() -> EngineFixture {
        let dir = tempfile::tempdir().unwrap();
        let walls = dir.path().join("backgrounds");
        let cache = walls.join(".kitty");
        fs::create_dir_all(&walls).unwrap();
        let _src = source_png(&walls, "night.png", 30, 20);
        let spec = BackgroundSpec::new("night.png");
        EngineFixture {
            _dir: dir,
            walls,
            cache,
            spec,
        }
    }

    fn kitty_engine(fx: &EngineFixture, cover_base: u32) -> BackgroundEngine {
        BackgroundEngine::new(
            Protocol::Kitty,
            fx.cache.clone(),
            fx.walls.clone(),
            cover_base,
            None,
        )
    }

    fn want<'a>(_fx: &'a EngineFixture, spec: Option<&'a BackgroundSpec>, cols: u16, rows: u16, z: Option<i32>) -> BackgroundWant<'a> {
        BackgroundWant {
            spec,
            cols,
            rows,
            cell_w: 8,
            cell_h: 17,
            z_cover: z,
        }
    }

    #[test]
    fn engine_uploads_once_at_the_background_z_and_clears_own_id() {
        let fx = fixture();
        let cover_base = 0x0001_0000u32;
        let mut engine = kitty_engine(&fx, cover_base);
        assert_ne!(engine.image_id(), cover_base);
        assert!(
            engine.image_id() < cover_base || engine.image_id() >= cover_base + 0x8000,
            "background image id must be outside the cover id span"
        );
        let cover_z = -1_100_000_000i32;
        let bg_z = BackgroundEngine::background_z(cover_z).unwrap();
        assert_eq!(bg_z, -2_000_000_000);
        assert!(bg_z < cover_z);
        let w = want(&fx, Some(&fx.spec), 80, 24, Some(cover_z));
        assert!(engine.will_show(Some(&w)));

        let mut sink: Vec<u8> = Vec::new();
        let first = engine.sync(&mut sink, Some(&w), Instant::now()).unwrap();
        assert_eq!(first.outcome, BackgroundOutcome::Placed);
        assert!(first.bytes > 0);
        assert!(first.notice.is_none());
        let text = String::from_utf8_lossy(&sink).into_owned();
        assert!(text.contains(&format!("i={}", engine.image_id())), "own image id");
        assert!(text.contains(&format!("z={bg_z}")), "background z below cover");
        assert!(text.contains("c=80,r=24"), "covers the full terminal: {text}");
        assert!(text.contains("p=1"));
        assert!(!text.contains("d=A"), "never global delete");
        assert!(fx.cache.is_dir());
        assert!(fs::read_dir(&fx.cache).unwrap().flatten().count() >= 1);

        // Unchanged frame: zero traffic, no re-upload.
        let before = sink.len();
        let second = engine.sync(&mut sink, Some(&w), Instant::now()).unwrap();
        assert_eq!(second.outcome, BackgroundOutcome::Unchanged);
        assert_eq!(second.bytes, 0);
        assert_eq!(sink.len(), before);

        // Resize: re-transcodes and re-places once, deleting the old id first.
        let resized = want(&fx, Some(&fx.spec), 100, 30, Some(cover_z));
        let third = engine.sync(&mut sink, Some(&resized), Instant::now()).unwrap();
        assert_eq!(third.outcome, BackgroundOutcome::Replaced);
        let added = String::from_utf8_lossy(&sink[before..]).into_owned();
        assert!(added.contains(&format!("a=d,d=i,i={}", engine.image_id())));
        assert!(added.contains("c=100,r=30"));
        assert!(!added.contains("d=A"));
        let again = engine.sync(&mut sink, Some(&resized), Instant::now()).unwrap();
        assert_eq!(again.bytes, 0);

        // Teardown clears only our own image id.
        let mark = sink.len();
        engine.clear_own(&mut sink).unwrap();
        let tail = String::from_utf8_lossy(&sink[mark..]).into_owned();
        assert!(tail.contains(&format!("a=d,d=i,i={}", engine.image_id())));
        assert!(!tail.contains("d=A"));
        assert!(!engine.has_placement());
        assert!(engine.sync(&mut sink, None, Instant::now()).unwrap().bytes == 0);
    }

    #[test]
    fn engine_degrades_gracefully_on_non_kitty_or_z_off() {
        let fx = fixture();
        // Non-Kitty backend: zero bytes + one notice only.
        let mut off = BackgroundEngine::new(
            Protocol::Iterm2,
            fx.cache.clone(),
            fx.walls.clone(),
            0x10000,
            None,
        );
        let w = want(&fx, Some(&fx.spec), 80, 24, Some(-1_100_000_000));
        assert!(!off.will_show(Some(&w)));
        let mut sink = Vec::new();
        let first = off.sync(&mut sink, Some(&w), Instant::now()).unwrap();
        assert_eq!(first.outcome, BackgroundOutcome::Skipped);
        assert_eq!(first.bytes, 0);
        assert!(sink.is_empty());
        let msg = first.notice.expect("one-shot backend notice");
        assert!(msg.contains("Kitty"), "{msg}");
        let second = off.sync(&mut sink, Some(&w), Instant::now()).unwrap();
        assert!(second.notice.is_none(), "notice is one-shot");
        assert_eq!(second.bytes, 0);

        // kitty_z off (z_cover None): skipped with a kitty_z notice.
        let mut engine = kitty_engine(&fx, 0x10000);
        let w_off = want(&fx, Some(&fx.spec), 80, 24, None);
        assert!(!engine.will_show(Some(&w_off)));
        let skipped = engine.sync(&mut sink, Some(&w_off), Instant::now()).unwrap();
        assert_eq!(skipped.outcome, BackgroundOutcome::Skipped);
        assert_eq!(skipped.bytes, 0);
        let msg = skipped.notice.expect("one-shot z notice");
        assert!(msg.contains("kitty_z"), "{msg}");
        let repeat = engine.sync(&mut sink, Some(&w_off), Instant::now()).unwrap();
        assert!(repeat.notice.is_none());
        assert!(sink.is_empty());
    }

    #[test]
    fn engine_missing_or_broken_source_never_crashes() {
        let fx = fixture();
        let mut engine = kitty_engine(&fx, 0x10000);
        let mut sink = Vec::new();
        let missing = BackgroundSpec::new("nope.png");
        let w = want(&fx, Some(&missing), 80, 24, Some(-1_100_000_000));
        assert!(!engine.will_show(Some(&w)));
        let out = engine.sync(&mut sink, Some(&w), Instant::now()).unwrap();
        assert_eq!(out.outcome, BackgroundOutcome::Skipped);
        assert_eq!(out.bytes, 0);
        let msg = out.notice.expect("missing-image notice");
        assert!(msg.contains("not found"), "{msg}");
        let again = engine.sync(&mut sink, Some(&w), Instant::now()).unwrap();
        assert!(again.notice.is_none());

        // A file that is not an image: skipped with a decode notice, no crash.
        fs::write(fx.walls.join("broken.png"), b"garbage").unwrap();
        let broken = BackgroundSpec::new("broken.png");
        let wb = want(&fx, Some(&broken), 80, 24, Some(-1_100_000_000));
        let out = engine.sync(&mut sink, Some(&wb), Instant::now()).unwrap();
        assert_eq!(out.outcome, BackgroundOutcome::Skipped);
        let msg = out.notice.expect("decode notice");
        assert!(msg.contains("decode"), "{msg}");
        assert!(sink.is_empty());
    }

    #[test]
    fn engine_replaces_source_when_parameters_change() {
        let fx = fixture();
        let mut engine = kitty_engine(&fx, 0x10000);
        let mut sink = Vec::new();
        let z = Some(-1_100_000_000);
        let w1 = want(&fx, Some(&fx.spec), 80, 24, z);
        engine.sync(&mut sink, Some(&w1), Instant::now()).unwrap();
        let mut spec2 = fx.spec.clone();
        spec2.fit = BackgroundFit::Contain;
        spec2.scale = 0.5;
        let w2 = want(&fx, Some(&spec2), 80, 24, z);
        let before = sink.len();
        let out = engine.sync(&mut sink, Some(&w2), Instant::now()).unwrap();
        assert_eq!(out.outcome, BackgroundOutcome::Replaced);
        assert!(out.bytes > 0);
        let added = String::from_utf8_lossy(&sink[before..]).into_owned();
        assert!(added.contains(&format!("a=d,d=i,i={}", engine.image_id())));
        assert!(!added.contains("d=A"));
    }

    #[test]
    fn preset_background_spec_feeds_the_existing_engine() {
        let dir = tempfile::tempdir().unwrap();
        let walls = dir.path().join("backgrounds");
        let cache = walls.join(".kitty");
        // None preset -> no spec, nothing cached.
        assert!(preset_background_spec(&cache, "paper", BgPreset::None, 50, 64, 32)
            .unwrap()
            .is_none());
        assert!(!cache.exists());

        // Stage preset -> absolute cached PNG + a spec the engine accepts as-is.
        let spec = preset_background_spec(&cache, "paper", BgPreset::Spot, 50, 64, 32)
            .unwrap()
            .expect("spotlight spec");
        assert_eq!(spec.fit, BackgroundFit::Cover);
        assert_eq!(spec.scale, 1.0);
        assert_eq!((spec.x, spec.y), (0.0, 0.0));
        assert_eq!(spec.dim, 0.0, "dim is baked into the preset PNG");
        let path = PathBuf::from(&spec.image);
        assert!(path.is_absolute(), "spec image must be an absolute path: {}", spec.image);
        assert!(path.is_file());
        assert!(spec.image.contains("bgpreset-"), "preset cache file: {}", spec.image);
        let bytes = fs::read(&path).unwrap();
        assert!(valid_cached_png(&bytes, 64, 32));

        // The existing engine uploads it once and reuses the placement on the
        // next unchanged frame (imported-image semantics untouched).
        let mut engine = BackgroundEngine::new(
            Protocol::Kitty,
            cache.clone(),
            walls.clone(),
            0x10000,
            None,
        );
        let want = BackgroundWant {
            spec: Some(&spec),
            cols: 8,
            rows: 4,
            cell_w: 8,
            cell_h: 8,
            z_cover: Some(-1_100_000_000),
        };
        let mut sink = Vec::new();
        let first = engine.sync(&mut sink, Some(&want), Instant::now()).unwrap();
        assert_eq!(first.outcome, BackgroundOutcome::Placed);
        assert!(first.bytes > 0);
        assert!(first.notice.is_none());
        let mark = sink.len();
        let second = engine.sync(&mut sink, Some(&want), Instant::now()).unwrap();
        assert_eq!(second.outcome, BackgroundOutcome::Unchanged);
        assert_eq!(second.bytes, 0);
        assert_eq!(sink.len(), mark);

        // Empty canvas is an ordinary error for a drawable preset.
        assert!(preset_background_spec(&cache, "paper", BgPreset::Spot, 50, 0, 32).is_err());
    }

    #[test]
    fn preset_background_spec_with_theme_uses_loaded_tokens_and_keeps_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("backgrounds").join(".kitty");
        let builtin_paper = crate::theme::builtin("paper").unwrap();
        let mut custom_paper = builtin_paper.clone();
        custom_paper.override_rgb(crate::theme::TokenId::AccentSecondary, [0x12, 0x34, 0x56]);

        let custom = preset_background_spec_with_theme(
            &cache,
            &custom_paper,
            "paper",
            BgPreset::Yun,
            35,
            64,
            32,
        )
        .unwrap()
        .expect("custom theme spec");
        let custom_path = PathBuf::from(&custom.image);
        assert!(custom_path.is_file());
        assert_eq!(
            custom_path,
            crate::tui::bg_presets::preset_cache_path_with_theme(
                &cache,
                &custom_paper,
                "paper",
                BgPreset::Yun,
                35,
                64,
                32,
            )
        );
        assert_eq!(
            fs::read(&custom_path).unwrap(),
            crate::tui::bg_presets::preset_png_bytes(
                &custom_paper,
                "paper",
                BgPreset::Yun,
                35,
                64,
                32,
            )
            .unwrap(),
            "cached PNG is rendered with the loaded tokens"
        );
        // Same theme name but different tokens -> distinct cache entry.
        let builtin = preset_background_spec(&cache, "paper", BgPreset::Yun, 35, 64, 32)
            .unwrap()
            .expect("builtin spec");
        assert_ne!(PathBuf::from(&builtin.image), custom_path);

        // Unknown theme names still fall back to the midnight tokens through
        // the built-in entry point; the explicit-tokens entry point renders
        // with whatever tokens the caller loaded.
        let unknown = preset_background_spec(&cache, "no-such-theme", BgPreset::Yun, 35, 64, 32)
            .unwrap()
            .expect("fallback spec");
        let unknown_path = PathBuf::from(&unknown.image);
        assert!(unknown_path.is_file());
        let fallback_tokens = crate::tui::bg_presets::theme_tokens_for_name("no-such-theme");
        assert_eq!(
            unknown_path,
            crate::tui::bg_presets::preset_cache_path_with_theme(
                &cache,
                &fallback_tokens,
                "no-such-theme",
                BgPreset::Yun,
                35,
                64,
                32,
            )
        );

        // None preset / empty canvas contracts match preset_background_spec.
        assert!(preset_background_spec_with_theme(
            &cache,
            &custom_paper,
            "paper",
            BgPreset::None,
            35,
            64,
            32,
        )
        .unwrap()
        .is_none());
        assert!(preset_background_spec_with_theme(
            &cache,
            &custom_paper,
            "paper",
            BgPreset::Yun,
            35,
            0,
            32,
        )
        .is_err());
    }
}
