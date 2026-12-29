//! Dual background planning for App::frame (design §5.3, W5 API).
//!
//! The normal slot (background_normal / background_dim_normal) is used by the
//! base room and sheets; the stage slot (background_stage /
//! background_dim_stage) only while the stage full-window page is active. A
//! custom image picked from `backgrounds/` per slot overrides the preset
//! without touching the other slot.
//!
//! Precedence: custom slot image (when the file exists) > explicitly
//! configured theme background_image (the imported-picture feature) > preset
//! slot > none (plain bg.base). Preset PNGs are rendered per theme token set,
//! dim, and pixel canvas and cached under backgrounds/.kitty as
//! bgpreset-*.png (W5); custom images are transcoded by BackgroundEngine with
//! the slot fit/scale/x/y and dim baked in.

use std::path::Path;

use crate::config::validate_background_image_name;
use crate::i18n::Lang;
use crate::theme::{BackgroundFit, BackgroundSpec, ThemeTokens};

use super::background::{preset_background_spec_with_theme, source_fingerprint};
use super::bg_presets::{theme_fingerprint, BgPreset, PresetSlot};
use super::model::Model;
use super::strings::tr_owned;

#[derive(Debug, Clone, PartialEq)]
pub struct BackdropPlan {
    pub stage: bool,
    pub slot: PresetSlot,
    pub preset: BgPreset,
    pub dim_pct: u8,
    pub px_w: u32,
    pub px_h: u32,
    pub theme_name: String,
    pub theme_fp: u64,
    /// True when the explicit theme background_image is the effective image.
    pub explicit_image: bool,
    /// Effective fit for the explicit image (`cfg.graphics.background_fit`).
    /// Presets are baked per pixel canvas and keep their own cover fit.
    pub fit: BackgroundFit,
    /// Effective custom slot image (file exists) with fit/scale/x/y and the
    /// dim baked into `dim`.
    pub custom: Option<BackgroundSpec>,
    /// Custom image file name configured for the slot but missing on disk
    /// (the plan falls back to explicit/preset and the UI warns once).
    pub missing_custom: Option<String>,
    /// True while the backdrop-only preview mode drives the slot choice.
    pub preview: bool,
    pub key: u64,
}

fn fnv(mut hash: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Active slot for the current frame: preview mode picks its own slot, the
/// stage page uses the stage slot, everything else the normal slot.
fn active_slot(model: &Model) -> (bool, bool) {
    if model.bg_preview.active {
        let stage = model.bg_preview.slot == 1;
        (stage, true)
    } else {
        (model.stage_is_base(), false)
    }
}

/// Compute the active slot, preset and cache key for the current frame.
/// Custom images are looked up relative to an empty backgrounds dir, so they
/// are treated as missing unless [`plan_for_in`] is used.
#[allow(dead_code)]
pub fn plan_for(model: &Model, cols: u16, rows: u16, cell_w: u16, cell_h: u16) -> BackdropPlan {
    plan_for_in(model, cols, rows, cell_w, cell_h, Path::new(""))
}

/// Like [`plan_for`] but resolves custom slot images against `backgrounds_dir`.
pub fn plan_for_in(
    model: &Model,
    cols: u16,
    rows: u16,
    cell_w: u16,
    cell_h: u16,
    backgrounds_dir: &Path,
) -> BackdropPlan {
    let (stage, preview) = active_slot(model);
    let g = &model.cfg.graphics;
    let (slot, preset, dim_pct, configured_image, slot_fit, slot_scale, slot_x, slot_y) = if stage {
        let preset = BgPreset::parse_for_slot(PresetSlot::Stage, g.background_stage.as_str())
            .unwrap_or(BgPreset::Spot);
        (
            PresetSlot::Stage,
            preset,
            g.background_dim_stage,
            g.background_stage_image.clone(),
            g.background_stage_fit,
            g.background_stage_scale,
            g.background_stage_x,
            g.background_stage_y,
        )
    } else {
        let preset = BgPreset::parse_for_slot(PresetSlot::Normal, g.background_normal.as_str())
            .unwrap_or(BgPreset::Yun);
        (
            PresetSlot::Normal,
            preset,
            g.background_dim_normal,
            g.background_normal_image.clone(),
            g.background_normal_fit,
            g.background_normal_scale,
            g.background_normal_x,
            g.background_normal_y,
        )
    };
    let px_w = (cols as u32).saturating_mul(cell_w.max(1) as u32);
    let px_h = (rows as u32).saturating_mul(cell_h.max(1) as u32);
    let theme_fp = theme_fingerprint(model.palette.tokens(), &model.theme_name);

    // Custom slot image: only effective when the plain file name is valid and
    // the file exists directly inside backgrounds/ (a missing file falls back
    // to the explicit theme image / preset and is reported to the UI).
    let mut custom: Option<BackgroundSpec> = None;
    let mut missing_custom: Option<String> = None;
    if !configured_image.is_empty() {
        let valid_name = validate_background_image_name(&configured_image).is_ok();
        let exists = valid_name
            && !backgrounds_dir.as_os_str().is_empty()
            && backgrounds_dir.join(&configured_image).is_file();
        if exists {
            custom = Some(BackgroundSpec {
                image: configured_image.clone(),
                fit: slot_fit,
                scale: slot_scale.clamp(0.1, 10.0),
                x: slot_x.clamp(-100.0, 100.0),
                y: slot_y.clamp(-100.0, 100.0),
                dim: (dim_pct as f32 / 100.0).clamp(0.0, 1.0),
            });
        } else {
            missing_custom = Some(configured_image.clone());
        }
    }
    let explicit_image = custom.is_none() && model.background.is_some();
    let fit = g.background_fit;

    let mut key = fnv(0xcbf2_9ce4_8422_2325, if stage { b"stage" } else { b"normal" });
    key = fnv(key, preset.id().as_bytes());
    key = fnv(key, &[dim_pct]);
    key = fnv(key, &px_w.to_le_bytes());
    key = fnv(key, &px_h.to_le_bytes());
    key = fnv(key, &theme_fp.to_le_bytes());
    key = fnv(key, model.theme_name.as_bytes());
    key = fnv(key, &[explicit_image as u8]);
    // Fit only affects explicit imported images; presets are rendered per
    // canvas and keep their baked cover fit, so changing fit must not force a
    // preset re-bake (M-1).
    if explicit_image {
        key = fnv(key, fit.as_str().as_bytes());
    }
    if let Some(custom) = &custom {
        key = fnv(key, b"custom-v1");
        key = fnv(key, custom.image.as_bytes());
        let fp = source_fingerprint(&backgrounds_dir.join(&custom.image)).unwrap_or(0);
        key = fnv(key, &fp.to_le_bytes());
        key = fnv(key, custom.fit.as_str().as_bytes());
        key = fnv(key, &custom.scale.to_bits().to_le_bytes());
        key = fnv(key, &custom.x.to_bits().to_le_bytes());
        key = fnv(key, &custom.y.to_bits().to_le_bytes());
        key = fnv(key, &custom.dim.to_bits().to_le_bytes());
    }
    if let Some(missing) = &missing_custom {
        key = fnv(key, b"missing-v1");
        key = fnv(key, missing.as_bytes());
    }
    BackdropPlan {
        stage,
        slot,
        preset,
        dim_pct,
        px_w,
        px_h,
        theme_name: model.theme_name.clone(),
        theme_fp,
        explicit_image,
        fit,
        custom,
        missing_custom,
        preview,
        key,
    }
}

/// Resolve the BackgroundSpec for a plan (pure, no cache state).
pub fn spec_for_plan(
    cache_dir: &Path,
    tokens: &ThemeTokens,
    plan: &BackdropPlan,
    explicit: Option<&BackgroundSpec>,
) -> Result<Option<BackgroundSpec>, String> {
    if let Some(custom) = &plan.custom {
        return Ok(Some(custom.clone()));
    }
    if plan.explicit_image {
        // Explicit imported images follow `[graphics] background_fit` (the
        // theme's own fit is overridden here). Presets ignore it: they are
        // generated for the exact pixel canvas with a baked cover fit.
        let mut spec = explicit.cloned().ok_or_else(|| "显式背景图缺失".to_string())?;
        spec.fit = plan.fit;
        return Ok(Some(spec));
    }
    preset_background_spec_with_theme(cache_dir, tokens, &plan.theme_name, plan.preset, plan.dim_pct, plan.px_w, plan.px_h)
}

/// Per-App cache so the preset is regenerated only when the plan changes
/// (room, preset, dim, theme, canvas, custom image, or explicit image).
pub struct BackdropCache {
    last_key: Option<u64>,
    spec: Option<BackgroundSpec>,
    pub generated: u64,
    error_key: Option<u64>,
}

impl Default for BackdropCache {
    fn default() -> Self {
        Self::new()
    }
}

impl BackdropCache {
    pub fn new() -> Self {
        Self { last_key: None, spec: None, generated: 0, error_key: None }
    }

    /// Resolve the spec once per plan. Returns (spec, warning, regenerated).
    /// The warning is produced at most once per failing plan key.
    pub fn resolve(
        &mut self,
        cache_dir: &Path,
        tokens: &ThemeTokens,
        plan: &BackdropPlan,
        explicit: Option<&BackgroundSpec>,
        lang: Lang,
    ) -> (Option<BackgroundSpec>, Option<String>, bool) {
        if self.last_key == Some(plan.key) {
            return (self.spec.clone(), None, false);
        }
        self.last_key = Some(plan.key);
        self.generated = self.generated.wrapping_add(1);
        match spec_for_plan(cache_dir, tokens, plan, explicit) {
            Ok(spec) => {
                self.spec = spec.clone();
                let warning = if let Some(missing) = &plan.missing_custom {
                    if self.error_key != Some(plan.key) {
                        self.error_key = Some(plan.key);
                        let _ = missing;
                        Some(tr_owned(
                            lang,
                            "背景图片缺失 · 已改用预设".to_string(),
                            "Backdrop image missing · using the preset".to_string(),
                        ))
                    } else {
                        None
                    }
                } else {
                    self.error_key = None;
                    None
                };
                (spec, warning, true)
            }
            Err(_) => {
                self.spec = None;
                let warning = if self.error_key != Some(plan.key) {
                    self.error_key = Some(plan.key);
                    Some(tr_owned(lang, "背景预设暂不可用 · 已回退纯色".to_string(), "Backdrop unavailable · using plain surface".to_string()))
                } else {
                    None
                };
                (None, warning, true)
            }
        }
    }
}
