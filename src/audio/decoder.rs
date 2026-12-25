//! Unified audio decoder: Symphonia for mp3/flac/m4a(AAC)/wav/aiff/ogg…
//! plus the macOS native ALAC path (AudioToolbox `ExtAudioFile`, see
//! `alac.rs`). ALAC files prefer the native decoder and fall back to
//! Symphonia's ALAC codec if AudioToolbox refuses the file. If Symphonia cannot
//! open a file at all, AudioToolbox is tried as a last resort.
//!
//! Output is always interleaved stereo f32. Mono is duplicated; >2 channels are
//! downmixed with the standard matrix (`dsp::downmix_frame_layout` /
//! `dsp::downmix_positional`).

use std::fs::File;
use std::path::Path;

use anyhow::{anyhow, Result};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{
    CodecParameters, Decoder as SymphoniaDecode, DecoderOptions, CODEC_TYPE_ALAC, CODEC_TYPE_NULL,
};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

use crate::audio::alac::AlacDecoder;
use crate::audio::dsp::downmix_frame_layout;

/// Extensions the scanner and decoder agree on (verified by fixture tests, see
/// `tests.rs` and `format_support_report`).
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "m4a", "aac", "alac", "wav", "aiff", "ogg", "oga", "opus",
];

/// Capability list for the library/scanner: extensions this decoder can
/// actually open in this build.
pub fn supported_extensions() -> &'static [&'static str] {
    SUPPORTED_EXTENSIONS
}

/// Errors after this many consecutive bad packets abort the track.
const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 16;
/// Frames read per AudioToolbox call.
const ALAC_CHUNK_FRAMES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderBackend {
    Symphonia,
    /// macOS AudioToolbox / ExtAudioFile (native ALAC path).
    NativeAudioToolbox,
}

struct SymphoniaState {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn SymphoniaDecode>,
    track_id: u32,
    time_base: Option<TimeBase>,
    has_pending: bool,
    consecutive_errors: usize,
}

struct AlacState {
    dec: AlacDecoder,
}

enum Inner {
    Symphonia(SymphoniaState),
    Alac(AlacState),
}

impl Inner {
    fn backend(&self) -> DecoderBackend {
        match self {
            Inner::Symphonia(_) => DecoderBackend::Symphonia,
            Inner::Alac(_) => DecoderBackend::NativeAudioToolbox,
        }
    }
}

/// Test-only access to the Symphonia-only path (for fallback verification).
#[cfg(test)]
pub(crate) fn open_symphonia_only(path: &Path) -> Result<AudioDecoder> {
    open_symphonia(path)
}

/// Open a file and report which backend decodes it.
pub fn open_backend(path: &Path) -> Option<DecoderBackend> {
    AudioDecoder::open(path).ok().map(|d| d.backend())
}

/// Whether Symphonia's probe recognizes the file as ALAC (diagnostics/tests).
pub fn symphonia_detects_alac(path: &Path) -> Option<bool> {
    open_symphonia(path).ok().map(|d| d.is_alac_codec)
}

pub struct AudioDecoder {
    inner: Inner,
    /// Source sample rate (Hz).
    pub rate: u32,
    /// Source channel count.
    pub channels: usize,
    /// Duration in seconds when known.
    pub duration: Option<f64>,
    is_alac_codec: bool,
    scratch: Vec<f32>,
}

impl AudioDecoder {
    /// Open an audio file, picking the best available backend.
    pub fn open(path: &Path) -> Result<Self> {
        match open_symphonia(path) {
            Ok(dec) => {
                if dec.is_alac_codec {
                    // D2: ALAC goes through the macOS native path when possible;
                    // fall back to Symphonia's pure-Rust ALAC decoder otherwise.
                    if let Ok(alac) = AlacDecoder::open(path) {
                        return Ok(Self::from_alac(alac));
                    }
                }
                Ok(dec)
            }
            Err(sym_err) => {
                // Last resort: anything AudioToolbox can decode (e.g. containers
                // Symphonia lacks), which also keeps ALAC working if the probe
                // fails for an unusual m4a layout.
                match AlacDecoder::open(path) {
                    Ok(alac) => Ok(Self::from_alac(alac)),
                    Err(_) => Err(sym_err),
                }
            }
        }
    }

    fn from_alac(dec: AlacDecoder) -> Self {
        let rate = dec.rate.max(1);
        let channels = dec.channels.max(1) as usize;
        let duration = dec.duration_secs();
        Self {
            inner: Inner::Alac(AlacState { dec }),
            rate,
            channels,
            duration,
            is_alac_codec: true,
            scratch: Vec::new(),
        }
    }

    pub fn backend(&self) -> DecoderBackend {
        self.inner.backend()
    }

    /// True when this file is ALAC (native or Symphonia fallback).
    pub fn is_alac(&self) -> bool {
        self.is_alac_codec
    }

    /// Decode the next chunk as interleaved stereo f32 (`[L, R, L, R, …]`).
    /// Returns `Ok(None)` at end of stream. The slice is reused by the next call.
    pub fn next_chunk(&mut self) -> Result<Option<&[f32]>> {
        let AudioDecoder {
            inner, scratch, ..
        } = self;
        match inner {
            Inner::Symphonia(st) => {
                if st.has_pending {
                    st.has_pending = false;
                    if !scratch.is_empty() {
                        return Ok(Some(scratch));
                    }
                }
                if decode_symphonia(st, scratch)? {
                    Ok(Some(scratch))
                } else {
                    Ok(None)
                }
            }
            Inner::Alac(st) => {
                scratch.clear();
                let n = st.dec.read_stereo(ALAC_CHUNK_FRAMES, scratch)?;
                if n == 0 {
                    Ok(None)
                } else {
                    Ok(Some(scratch))
                }
            }
        }
    }

    /// Seek the open decoder to `secs` (reusing the open reader/decoder).
    /// Returns the actual position reached in seconds. Symphonia uses
    /// `SeekMode::Accurate` and trims frames when the container landed on an
    /// earlier packet boundary; the native ALAC path seeks by exact frame.
    pub fn seek(&mut self, secs: f64) -> Result<f64> {
        let target = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
        let rate = self.rate;
        let AudioDecoder {
            inner, scratch, ..
        } = self;
        match inner {
            Inner::Alac(st) => {
                let frame = (target * f64::from(st.dec.rate)).round().max(0.0) as u64;
                let actual = st.dec.seek_frame(frame)?;
                scratch.clear();
                Ok(actual as f64 / f64::from(st.dec.rate))
            }
            Inner::Symphonia(st) => {
                let seeked = st.reader.seek(
                    SeekMode::Accurate,
                    SeekTo::Time {
                        time: Time::from(target),
                        track_id: Some(st.track_id),
                    },
                )?;
                st.decoder.reset();
                st.has_pending = false;
                st.consecutive_errors = 0;
                scratch.clear();
                let mut actual = match st.time_base {
                    Some(tb) if tb.numer > 0 && tb.denom > 0 => {
                        let t = tb.calc_time(seeked.actual_ts);
                        t.seconds as f64 + t.frac
                    }
                    _ => target,
                };
                // Trim frames when the accurate seek landed before the target
                // (e.g. MP3 packet granularity). Never decode past the target.
                let mut remaining = ((target - actual) * f64::from(rate)).round();
                while remaining > 0.0 {
                    if !decode_symphonia(st, scratch)? {
                        break;
                    }
                    let frames = (scratch.len() / 2) as f64;
                    if frames <= 0.0 {
                        break;
                    }
                    if frames <= remaining {
                        remaining -= frames;
                        actual += frames / f64::from(rate);
                        scratch.clear();
                    } else {
                        let drop = remaining as usize;
                        scratch.drain(..drop * 2);
                        actual += drop as f64 / f64::from(rate);
                        remaining = 0.0;
                    }
                }
                if !scratch.is_empty() {
                    st.has_pending = true;
                }
                Ok(actual)
            }
        }
    }
}

fn open_symphonia(path: &Path) -> Result<AudioDecoder> {
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(&ext.to_ascii_lowercase());
    }
    let probed = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions {
            enable_gapless: true,
            ..Default::default()
        },
        &MetadataOptions::default(),
    )?;
    let reader = probed.format;
    let track = reader
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("no decodable audio track"))?;
    let track_id = track.id;
    let params: CodecParameters = track.codec_params.clone();
    let rate = params.sample_rate.unwrap_or(44_100).max(1);
    let channels = params.channels.map(|c| c.count()).unwrap_or(2).max(1);
    let duration = params
        .n_frames
        .map(|n| n as f64 / f64::from(rate))
        .filter(|d| d.is_finite() && *d > 0.0);
    let is_alac = params.codec == CODEC_TYPE_ALAC;
    let time_base = params.time_base;
    let decoder = symphonia::default::get_codecs().make(&params, &DecoderOptions::default())?;
    Ok(AudioDecoder {
        inner: Inner::Symphonia(SymphoniaState {
            reader,
            decoder,
            track_id,
            time_base,
            has_pending: false,
            consecutive_errors: 0,
        }),
        rate,
        channels,
        duration,
        is_alac_codec: is_alac,
        scratch: Vec::new(),
    })
}

/// Decode one packet into `scratch` (stereo interleaved f32). Returns
/// `Ok(true)` when samples were produced, `Ok(false)` at end of stream.
fn decode_symphonia(st: &mut SymphoniaState, scratch: &mut Vec<f32>) -> Result<bool> {
    loop {
        let packet = match st.reader.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(ref e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(false)
            }
            Err(SymError::ResetRequired) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if packet.track_id() != st.track_id {
            continue;
        }
        let decoded = match st.decoder.decode(&packet) {
            Ok(d) => {
                st.consecutive_errors = 0;
                d
            }
            Err(SymError::DecodeError(msg)) => {
                st.consecutive_errors += 1;
                if st.consecutive_errors > MAX_CONSECUTIVE_DECODE_ERRORS {
                    return Err(anyhow!("decode error: {msg}"));
                }
                continue;
            }
            Err(SymError::IoError(ref e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(false)
            }
            Err(e) => return Err(e.into()),
        };
        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }
        let spec = *decoded.spec();
        let layout = spec.channels;
        let ch = layout.count().max(1);
        let mut sbuf = SampleBuffer::<f32>::new(frames as u64, spec);
        sbuf.copy_interleaved_ref(decoded);
        let samples = sbuf.samples();

        scratch.clear();
        scratch.reserve(frames * 2);
        if ch == 2 {
            // Two-channel sources map 1:1 to stereo regardless of labels.
            scratch.extend_from_slice(&samples[..frames * 2]);
        } else if ch == 1 {
            for i in 0..frames {
                let s = samples[i];
                scratch.push(s);
                scratch.push(s);
            }
        } else {
            for i in 0..frames {
                let base = i * ch;
                let [l, r] = downmix_frame_layout(&samples[base..base + ch], layout);
                scratch.push(l);
                scratch.push(r);
            }
        }
        return Ok(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_an_error() {
        assert!(AudioDecoder::open(Path::new("/nonexistent/definitely-not-audio.flac")).is_err());
    }

    #[test]
    fn garbage_file_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("bad.mp3");
        std::fs::write(&p, vec![0xABu8; 4096]).unwrap();
        assert!(AudioDecoder::open(&p).is_err());
        let p2 = dir.path().join("empty.flac");
        std::fs::write(&p2, b"").unwrap();
        assert!(AudioDecoder::open(&p2).is_err());
    }

    #[test]
    fn supported_extensions_cover_common_formats() {
        let exts = supported_extensions();
        for e in ["mp3", "flac", "m4a", "wav", "aiff", "ogg", "oga"] {
            assert!(exts.contains(&e), "missing {e}");
        }
    }
}
