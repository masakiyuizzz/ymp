//! Cover state machine: async decode, per-frame sync and z layering
//! (design §4.6, §6.3–§6.6).
//!
//! Contract kept from `ymp.md` §5.1: the UI calls `Graphics::sync*` on
//! **every** frame, passing `CoverTarget::None` whenever nothing should be
//! visible, and never sends `d=A`.

use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use image::DynamicImage;
use ratatui::layout::Rect;

use crate::config::GraphicsConfig;
use crate::core::CoverRef;
use crate::graphics::{
    load_cover_result, resolve_kitty_z, CoverArt, CoverCache, CoverId, CoverKey, CoverRequest,
    CoverRequestTracker, CoverResult, CoverTarget, Graphics, KittyZDecision, KittyZState, Protocol,
    SyncOutcome,
};
use crate::term::Caps;

/// What the UI wants to show this frame.
#[derive(Debug, Clone, PartialEq)]
pub struct CoverWant {
    /// Lazy cover reference of the current track (`None` = no artwork).
    pub source: Option<CoverRef>,
    /// Rectangle reserved by the layout (`None` = cover column hidden).
    pub rect: Option<Rect>,
    /// Plan B / C: an overlay intersects the rectangle, so the image must go.
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverState {
    /// No rectangle (narrow layout, cover disabled, overlay hiding).
    Hidden,
    /// Decode in flight.
    Loading { since: Instant },
    /// Encoded artwork ready for the current key.
    Ready,
    /// The track has no artwork.
    NoCover,
    /// Decode / read failure (already reported once).
    Failed(String),
}

/// Result of one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct CoverSync {
    pub outcome: SyncOutcome,
    /// Bytes written to the terminal by this sync (zero = no traffic).
    pub bytes: u64,
    /// One-shot error message the UI should toast.
    pub error: Option<String>,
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

pub struct CoverEngine {
    pub graphics: Graphics,
    pub z: KittyZDecision,
    tracker: CoverRequestTracker,
    tx: Option<Sender<CoverRequest>>,
    rx: Receiver<CoverResult>,
    art: Option<CoverArt>,
    state: CoverState,
    /// Cover id + geometry the current art was encoded for.
    art_key: Option<(CoverId, u32, u32, Protocol)>,
    reported: Option<CoverId>,
    pub bytes_written: u64,
    pub last_outcome: SyncOutcome,
}

impl CoverEngine {
    pub fn new(proto: Protocol, cell_w: u16, cell_h: u16, cfg: &GraphicsConfig, caps: &Caps) -> Self {
        let z = resolve_kitty_z(cfg, caps);
        let mut graphics = Graphics::new(proto, cell_w, cell_h);
        graphics.apply_kitty_z(&z);
        let (tx, rx) = spawn_worker(cfg);
        Self {
            graphics,
            z,
            tracker: CoverRequestTracker::new(),
            tx,
            rx,
            art: None,
            state: CoverState::Hidden,
            art_key: None,
            reported: None,
            bytes_written: 0,
            last_outcome: SyncOutcome::Unchanged,
        }
    }

    pub fn state(&self) -> &CoverState {
        &self.state
    }

    #[allow(dead_code)]
    pub fn art(&self) -> Option<&CoverArt> {
        self.art.as_ref()
    }

    /// Decoded image for the blocks / text fallback.
    #[allow(dead_code)]
    pub fn decoded(&self) -> Option<Arc<DynamicImage>> {
        self.art.as_ref().map(|art| art.decoded.clone())
    }

    pub fn z_enabled(&self) -> bool {
        self.z.state == KittyZState::On
    }

    /// Re-resolve `[graphics] kitty_z` against the live config and terminal
    /// capabilities and apply a changed decision without restarting the UI.
    /// Returns `true` when the decision changed; z is part of `CoverKey`, so
    /// the next sync re-places the image on the new layer automatically.
    pub fn refresh_kitty_z(&mut self, cfg: &GraphicsConfig, caps: &Caps) -> bool {
        let decision = resolve_kitty_z(cfg, caps);
        if decision == self.z {
            return false;
        }
        self.z = decision;
        self.graphics.apply_kitty_z(&self.z);
        true
    }

    /// Plan B/C applies when the image is drawn above the text layer.
    pub fn needs_overlay_hiding(&self) -> bool {
        !self.z_enabled() && self.graphics.is_graphics()
    }

    pub fn on_resize(&mut self, cell_w: u16, cell_h: u16) {
        self.graphics.on_resize(cell_w, cell_h);
        self.art = None;
        self.art_key = None;
        self.state = CoverState::Hidden;
    }

    /// `ctrl+r`: forget the cached artwork and request it again.
    pub fn invalidate(&mut self) {
        self.art = None;
        self.art_key = None;
        self.tracker.cancel();
        self.graphics.invalidate();
        self.state = CoverState::Hidden;
    }

    pub fn clear_own<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        self.graphics.clear_own(out)
    }

    /// Per-frame sync. Must be called on every frame.
    pub fn sync<W: Write>(
        &mut self,
        out: &mut W,
        want: &CoverWant,
        now: Instant,
    ) -> io::Result<CoverSync> {
        let mut sink = Counting {
            inner: out,
            count: 0,
        };
        let (outcome, error) = self.sync_inner(&mut sink, want, now)?;
        let bytes = sink.count;
        self.bytes_written += bytes;
        self.last_outcome = outcome;
        Ok(CoverSync {
            outcome,
            bytes,
            error,
        })
    }

    fn sync_inner<W: Write>(
        &mut self,
        out: &mut W,
        want: &CoverWant,
        now: Instant,
    ) -> io::Result<(SyncOutcome, Option<String>)> {
        let mut error: Option<String> = None;
        let rect = match (want.rect, want.hidden) {
            (Some(rect), false) => Some(rect),
            _ => None,
        };
        let source = want.source.clone().filter(|cover| !cover.is_none());

        let Some(rect) = rect else {
            self.reset_art();
            self.state = CoverState::Hidden;
            let outcome = self.graphics.sync_encoded(out, &CoverTarget::None, None)?;
            return Ok((outcome, error));
        };

        let Some(source) = source else {
            self.reset_art();
            self.state = CoverState::NoCover;
            let outcome = self.graphics.sync_encoded(out, &CoverTarget::None, None)?;
            return Ok((outcome, error));
        };

        let cover_id = CoverId::from_cover_ref(&source);
        let target = CoverTarget::show(cover_id, rect);
        let key: Option<CoverKey> = target.key_with_z(
            self.graphics.proto,
            self.graphics.cell_w,
            self.graphics.cell_h,
            self.graphics.layout_version(),
            self.graphics.effective_z(),
        );
        let Some(key) = key else {
            // Rect too small for a picture: nothing is placed, nothing remains.
            self.reset_art();
            self.state = CoverState::Hidden;
            let outcome = self.graphics.sync_encoded(out, &CoverTarget::None, None)?;
            return Ok((outcome, error));
        };

        let wanted = (cover_id, key.px_w, key.px_h, key.backend);
        let art_ready = self.art_key == Some(wanted) && self.art.is_some();
        if !art_ready {
            let pending = self
                .tracker
                .current()
                .map(|request| {
                    request.cover_id == cover_id
                        && request.px_w == key.px_w
                        && request.px_h == key.px_h
                        && request.backend == key.backend
                })
                .unwrap_or(false);
            if !pending {
                self.art = None;
                self.art_key = None;
                if let Some(request) = self.tracker.request_if_needed(
                    cover_id,
                    source.clone(),
                    key.px_w,
                    key.px_h,
                    key.backend,
                ) {
                    if let Some(tx) = &self.tx {
                        let _ = tx.send(request);
                    }
                    self.state = CoverState::Loading { since: now };
                }
            }
        }

        // Collect finished work; stale generations are dropped by the tracker.
        while let Ok(result) = self.rx.try_recv() {
            let Some(result) = self.tracker.accept(result) else {
                continue;
            };
            match result.outcome {
                Ok(art) => {
                    self.art_key = Some((result.cover_id, result.px_w, result.px_h, result.backend));
                    self.art = Some(art);
                    self.state = CoverState::Ready;
                    self.reported = None;
                }
                Err(failure) => {
                    self.art = None;
                    self.art_key = None;
                    self.state = CoverState::Failed(failure.to_string());
                    if self.reported != Some(result.cover_id) {
                        self.reported = Some(result.cover_id);
                        error = Some(failure.to_string());
                    }
                }
            }
        }

        let encoded = match (&self.art, self.art_key == Some(wanted)) {
            (Some(art), true) => Some(art.encoded.clone()),
            _ => None,
        };
        let outcome = match encoded {
            Some(encoded) => self.graphics.sync_encoded(out, &target, Some(encoded.as_ref()))?,
            None => {
                if !matches!(self.state, CoverState::Loading { .. }) {
                    self.state = CoverState::Loading { since: now };
                }
                self.graphics.sync_encoded(out, &CoverTarget::None, None)?
            }
        };
        Ok((outcome, error))
    }

    fn reset_art(&mut self) {
        self.tracker.cancel();
        self.art = None;
        self.art_key = None;
    }
}

fn spawn_worker(cfg: &GraphicsConfig) -> (Option<Sender<CoverRequest>>, Receiver<CoverResult>) {
    let (req_tx, req_rx) = mpsc::channel::<CoverRequest>();
    let (res_tx, res_rx) = mpsc::channel::<CoverResult>();
    let cfg = cfg.clone();
    let handle = thread::Builder::new()
        .name("ymp-cover".to_string())
        .spawn(move || {
            let mut cache = CoverCache::from_config(&cfg);
            while let Ok(request) = req_rx.recv() {
                let result = load_cover_result(&request, &mut cache);
                if res_tx.send(result).is_err() {
                    break;
                }
            }
        });
    let tx = if handle.is_ok() { Some(req_tx) } else { None };
    (tx, res_rx)
}
