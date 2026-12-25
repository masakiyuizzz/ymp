//! Test fixtures shared by the core library/index/lyrics tests.
//! Only compiled under `#[cfg(test)]`. Everything is synthesized on the fly so
//! no binary fixtures or real HOME directories are needed.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Encode an ID3v2 synchsafe integer.
pub fn synchsafe(n: u32) -> [u8; 4] {
    [
        ((n >> 21) & 0x7f) as u8,
        ((n >> 14) & 0x7f) as u8,
        ((n >> 7) & 0x7f) as u8,
        (n & 0x7f) as u8,
    ]
}

/// UTF-16LE-with-BOM bytes (ID3v2 encoding 1).
fn utf16_bom(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// ID3v2.3 text frame payload (UTF-16 with BOM).
pub fn id3_text_payload(text: &str) -> Vec<u8> {
    let mut out = vec![1u8];
    out.extend_from_slice(&utf16_bom(text));
    out
}

/// ID3v2.3 APIC payload with a fake image of `data` bytes.
pub fn id3_apic_payload(mime: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(0); // ISO-8859-1
    out.extend_from_slice(mime.as_bytes());
    out.push(0);
    out.push(3); // front cover
    out.push(0); // empty description
    out.extend_from_slice(data);
    out
}

/// ID3v2.3 USLT payload (ISO-8859-1 lyrics; use ASCII text).
pub fn id3_uslt_payload(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(0); // ISO-8859-1
    out.extend_from_slice(b"eng");
    out.push(0); // empty content descriptor
    out.extend_from_slice(text.as_bytes());
    out
}

/// Build an ID3v2.3 tag from `(frame_id, payload)` pairs.
pub fn id3v2_3(frames: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (id, payload) in frames {
        let mut id_bytes = id.as_bytes().to_vec();
        while id_bytes.len() < 4 {
            id_bytes.push(b' ');
        }
        body.extend_from_slice(&id_bytes[..4]);
        body.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(payload);
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"ID3");
    out.extend_from_slice(&[3, 0, 0]); // v2.3.0, no flags
    out.extend_from_slice(&synchsafe(body.len() as u32));
    out.extend_from_slice(&body);
    out
}

fn flac_streaminfo(total_samples: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(34);
    out.extend_from_slice(&4096u16.to_be_bytes()); // min block size
    out.extend_from_slice(&4096u16.to_be_bytes()); // max block size
    out.extend_from_slice(&[0, 0, 0]); // min frame size
    out.extend_from_slice(&[0, 0, 0]); // max frame size
    let sample_rate: u64 = 44_100;
    let channels_minus_1: u64 = 2 - 1;
    let bps_minus_1: u64 = 16 - 1;
    let packed: u64 = (sample_rate << 44)
        | (channels_minus_1 << 41)
        | (bps_minus_1 << 36)
        | (total_samples & 0x0F_FFFF_FFFF);
    out.extend_from_slice(&packed.to_be_bytes());
    out.extend_from_slice(&[0u8; 16]); // MD5
    debug_assert_eq!(out.len(), 34);
    out
}

fn flac_vorbis_comment(comments: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    let vendor = b"ymp-test";
    out.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    out.extend_from_slice(vendor);
    out.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for (k, v) in comments {
        let item = format!("{k}={v}");
        out.extend_from_slice(&(item.len() as u32).to_le_bytes());
        out.extend_from_slice(item.as_bytes());
    }
    out
}

fn flac_picture_block(data: &[u8]) -> Vec<u8> {
    let mut pic = Vec::new();
    pic.extend_from_slice(&3u32.to_be_bytes()); // front cover
    let mime = b"image/png";
    pic.extend_from_slice(&(mime.len() as u32).to_be_bytes());
    pic.extend_from_slice(mime);
    pic.extend_from_slice(&0u32.to_be_bytes()); // description
    pic.extend_from_slice(&1u32.to_be_bytes()); // width
    pic.extend_from_slice(&1u32.to_be_bytes()); // height
    pic.extend_from_slice(&24u32.to_be_bytes()); // depth
    pic.extend_from_slice(&0u32.to_be_bytes()); // colors
    pic.extend_from_slice(&(data.len() as u32).to_be_bytes());
    pic.extend_from_slice(data);
    pic
}

/// Synthesize a minimal FLAC file: STREAMINFO + optional VORBIS_COMMENT +
/// optional PICTURE metadata block, with no audio frames. Duration comes from
/// STREAMINFO's total-sample count.
pub fn flac_bytes(
    comments: &[(&str, &str)],
    picture: Option<&[u8]>,
    duration_ms: u64,
) -> Vec<u8> {
    let total_samples = duration_ms.saturating_mul(44_100) / 1000;
    let mut blocks: Vec<(u8, Vec<u8>)> = Vec::new();
    blocks.push((0, flac_streaminfo(total_samples)));
    if !comments.is_empty() {
        blocks.push((4, flac_vorbis_comment(comments)));
    }
    if let Some(pic) = picture {
        blocks.push((6, flac_picture_block(pic)));
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"fLaC");
    let last_idx = blocks.len() - 1;
    for (i, (ty, content)) in blocks.iter().enumerate() {
        let last = if i == last_idx { 0x80 } else { 0 };
        out.push(last | ty);
        let len = content.len() as u32;
        out.push(((len >> 16) & 0xff) as u8);
        out.push(((len >> 8) & 0xff) as u8);
        out.push((len & 0xff) as u8);
        out.extend_from_slice(content);
    }
    out
}

/// Write a synthesized FLAC file (creating parent directories).
pub fn write_flac(
    path: &Path,
    comments: &[(&str, &str)],
    picture: Option<&[u8]>,
    duration_ms: u64,
) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, flac_bytes(comments, picture, duration_ms)).unwrap();
}

fn pcm_wav(duration_ms: u32, id3: Option<&[u8]>) -> Vec<u8> {
    let sample_rate: u32 = 8000;
    let channels: u16 = 1;
    let bits: u16 = 16;
    let num_samples = (sample_rate as u64 * duration_ms as u64 / 1000) as u32;
    let data_len = num_samples * (channels as u32) * (bits as u32 / 8);

    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    // fmt chunk
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes()); // PCM
    body.extend_from_slice(&channels.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    body.extend_from_slice(&(channels * bits / 8).to_le_bytes()); // block align
    body.extend_from_slice(&bits.to_le_bytes());
    // data chunk (silence)
    body.extend_from_slice(b"data");
    body.extend_from_slice(&data_len.to_le_bytes());
    body.resize(body.len() + data_len as usize, 0);
    // optional id3 chunk
    if let Some(id3) = id3 {
        body.extend_from_slice(b"id3 ");
        body.extend_from_slice(&(id3.len() as u32).to_le_bytes());
        body.extend_from_slice(id3);
        if id3.len() % 2 == 1 {
            body.push(0);
        }
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Synthesize a silent 8 kHz mono 16-bit PCM WAV with no tags.
pub fn wav_bytes(duration_ms: u32) -> Vec<u8> {
    pcm_wav(duration_ms, None)
}

/// Synthesize a PCM WAV carrying an embedded ID3v2.3 tag chunk.
pub fn wav_with_id3_bytes(duration_ms: u32, id3: &[u8]) -> Vec<u8> {
    pcm_wav(duration_ms, Some(id3))
}

/// Set a file's modification time (seconds since the Unix epoch) so tests can
/// simulate mtime-only changes without touching content or size.
pub fn set_mtime(path: &Path, unix_secs: u64) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(unix_secs))
        .unwrap();
}

/// Current time as a `SystemTime` shifted by `secs` (for mtime bumps).
pub fn epoch_plus(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}
