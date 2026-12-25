//! Embedded-cover *presence* probe (YMP-SCAN-02, docs/ymp.md §7).
//!
//! Scanning must only record `CoverRef`s and must never pull picture bytes into
//! memory. Lofty is configured with `read_cover_art(false)` for metadata; this
//! module answers "is there an embedded picture?" by walking container headers
//! and seeking over payloads, counting every byte actually read. Picture data is
//! left for the lazy cover loader.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Cumulative counters for the cover-presence probe (used by tests to verify
/// that scanning does not read cover payload bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoverProbeStats {
    /// Number of files probed.
    pub files_probed: u64,
    /// Total bytes read from disk by the probe.
    pub bytes_read: u64,
}

/// Returns `true` when `path` appears to contain an embedded picture.
///
/// The probe only reads container/frame headers and seeks over picture payloads.
/// Malformed or unreadable files simply report `false`.
pub fn has_embedded_cover(path: &Path, stats: &mut CoverProbeStats) -> bool {
    stats.files_probed += 1;
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut reader = CountingReader {
        inner: file,
        read_bytes: 0,
    };
    let found = probe(&mut reader).unwrap_or(false);
    stats.bytes_read += reader.read_bytes;
    found
}

/// Counted reader: only `read_exact` counts bytes; `seek` skips payloads for free.
struct CountingReader {
    inner: File,
    read_bytes: u64,
}

impl CountingReader {
    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact(buf)?;
        self.read_bytes += buf.len() as u64;
        Ok(())
    }

    fn seek_to(&mut self, pos: u64) -> io::Result<()> {
        self.inner.seek(SeekFrom::Start(pos))?;
        Ok(())
    }

    fn skip(&mut self, n: u64) -> io::Result<()> {
        if n == 0 {
            return Ok(());
        }
        self.inner.seek(SeekFrom::Current(n as i64))?;
        Ok(())
    }

    fn len(&mut self) -> io::Result<u64> {
        let end = self.inner.seek(SeekFrom::End(0))?;
        Ok(end)
    }
}

fn probe(r: &mut CountingReader) -> io::Result<bool> {
    let file_len = r.len()?;
    if file_len < 4 {
        return Ok(false);
    }
    r.seek_to(0)?;
    let mut head = [0u8; 12];
    let want = (file_len.min(12)) as usize;
    r.read_exact(&mut head[..want])?;

    if want >= 4 && &head[0..4] == b"fLaC" {
        r.seek_to(4)?;
        return probe_flac(r);
    }
    if want >= 3 && &head[0..3] == b"ID3" {
        return probe_id3v2_at(r, 0);
    }
    if want >= 8 && &head[4..8] == b"ftyp" {
        return probe_mp4(r, 0, file_len, 0);
    }
    if want >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        return probe_riff(r, file_len);
    }
    if want >= 12 && &head[0..4] == b"FORM" && (&head[8..12] == b"AIFF" || &head[8..12] == b"AIFC")
    {
        return probe_aiff(r, file_len);
    }
    if want >= 4 && &head[0..4] == b"OggS" {
        return probe_ogg(r, file_len);
    }
    Ok(false)
}

/// FLAC: metadata blocks follow the `fLaC` marker; block type 6 is PICTURE.
fn probe_flac(r: &mut CountingReader) -> io::Result<bool> {
    let mut header = [0u8; 4];
    for _ in 0..512 {
        if r.read_exact(&mut header).is_err() {
            return Ok(false);
        }
        let last = header[0] & 0x80 != 0;
        let block_type = header[0] & 0x7f;
        let len = ((header[1] as u64) << 16) | ((header[2] as u64) << 8) | header[3] as u64;
        if block_type == 6 {
            return Ok(true);
        }
        if last {
            return Ok(false);
        }
        r.skip(len)?;
    }
    Ok(false)
}

fn synchsafe(b: [u8; 4]) -> u32 {
    ((b[0] as u32 & 0x7f) << 21)
        | ((b[1] as u32 & 0x7f) << 14)
        | ((b[2] as u32 & 0x7f) << 7)
        | (b[3] as u32 & 0x7f)
}

/// ID3v2 at an absolute file offset: walk frames, look for APIC (v2.3/v2.4) or
/// PIC (v2.2), seeking over every frame body.
fn probe_id3v2_at(r: &mut CountingReader, tag_start: u64) -> io::Result<bool> {
    r.seek_to(tag_start)?;
    let mut header = [0u8; 10];
    if r.read_exact(&mut header).is_err() {
        return Ok(false);
    }
    if &header[0..3] != b"ID3" {
        return Ok(false);
    }
    let major = header[3];
    if !(2..=4).contains(&major) {
        return Ok(false);
    }
    let flags = header[5];
    let size = synchsafe([header[6], header[7], header[8], header[9]]) as u64;
    let mut pos = tag_start + 10;
    let tag_end = pos + size;

    // Extended header.
    if flags & 0x40 != 0 && major >= 3 {
        let mut ext = [0u8; 4];
        if r.read_exact(&mut ext).is_err() {
            return Ok(false);
        }
        pos += 4;
        if major == 3 {
            let ext_size = u32::from_be_bytes(ext) as u64;
            r.skip(ext_size)?;
            pos += ext_size;
        } else {
            let ext_size = synchsafe(ext) as u64;
            if ext_size >= 4 {
                r.skip(ext_size - 4)?;
                pos += ext_size - 4;
            } else if ext_size == 0 {
                r.skip(0)?;
            }
        }
    }

    let frame_header_len: u64 = if major == 2 { 6 } else { 10 };
    let mut buf = [0u8; 10];
    for _ in 0..4096 {
        if pos + frame_header_len > tag_end {
            break;
        }
        r.seek_to(pos)?;
        if r.read_exact(&mut buf[..frame_header_len as usize]).is_err() {
            break;
        }
        if buf[0] == 0 {
            break; // padding
        }
        if major == 2 {
            let id = &buf[0..3];
            let frame_size =
                ((buf[3] as u64) << 16) | ((buf[4] as u64) << 8) | buf[5] as u64;
            if id == b"PIC" {
                return Ok(true);
            }
            if frame_size == 0 {
                break;
            }
            pos += 6 + frame_size;
        } else {
            let id = &buf[0..4];
            let frame_size = if major == 4 {
                synchsafe([buf[4], buf[5], buf[6], buf[7]]) as u64
            } else {
                u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as u64
            };
            if id == b"APIC" {
                return Ok(true);
            }
            if frame_size == 0 {
                break;
            }
            pos += 10 + frame_size;
        }
    }
    Ok(false)
}

/// ISO-BMFF / MP4 (m4a, alac, aac-in-mp4): look for a `covr` atom inside
/// `moov/udta/meta/ilst` (or `moov/meta/ilst`), seeking over `mdat` and other
/// payload atoms.
fn probe_mp4(r: &mut CountingReader, start: u64, end: u64, depth: usize) -> io::Result<bool> {
    if depth > 6 {
        return Ok(false);
    }
    let mut pos = start;
    let mut hdr = [0u8; 8];
    for _ in 0..4096 {
        if pos + 8 > end {
            break;
        }
        r.seek_to(pos)?;
        if r.read_exact(&mut hdr).is_err() {
            break;
        }
        let mut size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let mut header_len = 8u64;
        if size == 1 {
            let mut ext = [0u8; 8];
            if r.read_exact(&mut ext).is_err() {
                break;
            }
            size = u64::from_be_bytes(ext);
            header_len = 16;
        } else if size == 0 {
            size = end.saturating_sub(pos);
        }
        if size < header_len {
            break;
        }
        let payload_start = pos + header_len;
        let atom_end = pos.saturating_add(size).min(end);
        if &typ == b"covr" {
            return Ok(true);
        }
        match &typ {
            b"moov" | b"udta" | b"ilst" => {
                if probe_mp4(r, payload_start, atom_end, depth + 1)? {
                    return Ok(true);
                }
            }
            b"meta" => {
                // `meta` is a full box: 4 bytes of version/flags before children.
                if payload_start + 4 <= atom_end
                    && probe_mp4(r, payload_start + 4, atom_end, depth + 1)?
                {
                    return Ok(true);
                }
            }
            _ => {}
        }
        pos = pos.saturating_add(size);
    }
    Ok(false)
}

/// RIFF WAVE: walk chunks, look for an `id3 `/`ID3 ` chunk and inspect its ID3v2
/// frames; all other chunk payloads (including `data`) are skipped.
fn probe_riff(r: &mut CountingReader, file_len: u64) -> io::Result<bool> {
    let mut pos = 12u64;
    let mut hdr = [0u8; 8];
    for _ in 0..4096 {
        if pos + 8 > file_len {
            break;
        }
        r.seek_to(pos)?;
        if r.read_exact(&mut hdr).is_err() {
            break;
        }
        let size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        let payload = pos + 8;
        if &hdr[0..4] == b"id3 " || &hdr[0..4] == b"ID3 " {
            if probe_id3v2_at(r, payload)? {
                return Ok(true);
            }
        }
        pos = payload.saturating_add(size).saturating_add(size & 1);
    }
    Ok(false)
}

/// AIFF / AIFC: big-endian chunks, look for an `ID3 ` chunk.
fn probe_aiff(r: &mut CountingReader, file_len: u64) -> io::Result<bool> {
    let mut pos = 12u64;
    let mut hdr = [0u8; 8];
    for _ in 0..4096 {
        if pos + 8 > file_len {
            break;
        }
        r.seek_to(pos)?;
        if r.read_exact(&mut hdr).is_err() {
            break;
        }
        let size = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        let payload = pos + 8;
        if &hdr[0..4] == b"ID3 " || &hdr[0..4] == b"id3 " {
            if probe_id3v2_at(r, payload)? {
                return Ok(true);
            }
        }
        pos = payload.saturating_add(size).saturating_add(size & 1);
    }
    Ok(false)
}

/// Ogg (Vorbis / Opus / FLAC-in-Ogg): best-effort search of the bounded header
/// area for the ASCII field keys `METADATA_BLOCK_PICTURE=` / `COVERART=`.
/// Stops as soon as a key is found so huge base64 payloads are not read.
fn probe_ogg(r: &mut CountingReader, file_len: u64) -> io::Result<bool> {
    const LIMIT: u64 = 128 * 1024;
    const CHUNK: usize = 4096;
    let limit = file_len.min(LIMIT);
    r.seek_to(0)?;
    let mut buf = [0u8; CHUNK];
    let mut offset = 0u64;
    let mut tail: Vec<u8> = Vec::new();
    let mut window: Vec<u8> = Vec::new();
    while offset < limit {
        let want = ((limit - offset).min(CHUNK as u64)) as usize;
        if r.read_exact(&mut buf[..want]).is_err() {
            break;
        }
        window.clear();
        window.extend_from_slice(&tail);
        window.extend_from_slice(&buf[..want]);
        if contains(&window, b"METADATA_BLOCK_PICTURE=") || contains(&window, b"COVERART=") {
            return Ok(true);
        }
        let keep = window.len().min(24);
        tail.clear();
        tail.extend_from_slice(&window[window.len() - keep..]);
        offset += want as u64;
    }
    Ok(false)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.bin");
        fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    fn flac_with_picture(pic_len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"fLaC");
        // STREAMINFO (last = false)
        out.push(0);
        out.extend_from_slice(&[0, 0, 34]);
        out.extend_from_slice(&[0u8; 34]);
        // PICTURE (last = true)
        let mut pic = Vec::new();
        pic.extend_from_slice(&3u32.to_be_bytes()); // front cover
        pic.extend_from_slice(&9u32.to_be_bytes());
        pic.extend_from_slice(b"image/png");
        pic.extend_from_slice(&0u32.to_be_bytes()); // description
        pic.extend_from_slice(&1u32.to_be_bytes());
        pic.extend_from_slice(&1u32.to_be_bytes());
        pic.extend_from_slice(&24u32.to_be_bytes());
        pic.extend_from_slice(&0u32.to_be_bytes());
        pic.extend_from_slice(&(pic_len as u32).to_be_bytes());
        pic.extend(std::iter::repeat(0xAB).take(pic_len));
        out.push(0x80 | 6);
        let len = pic.len();
        out.push(((len >> 16) & 0xff) as u8);
        out.push(((len >> 8) & 0xff) as u8);
        out.push((len & 0xff) as u8);
        out.extend_from_slice(&pic);
        out
    }

    fn id3_with_apic(pic_len: usize) -> Vec<u8> {
        let mut body = Vec::new();
        // TIT2 frame
        body.extend_from_slice(b"TIT2");
        let text_payload: &[u8] = &[0, b'h', b'e', b'l', b'l', b'o'];
        body.extend_from_slice(&(text_payload.len() as u32).to_be_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(text_payload);
        // APIC frame with large payload
        let mut apic = vec![0u8, b'i', b'm', b'a', b'g', b'e', b'/', b'p', b'n', b'g', 0, 3, 0];
        apic.extend(std::iter::repeat(0xCD).take(pic_len));
        body.extend_from_slice(b"APIC");
        body.extend_from_slice(&(apic.len() as u32).to_be_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(&apic);

        let mut out = Vec::new();
        out.extend_from_slice(b"ID3");
        out.extend_from_slice(&[3, 0, 0]);
        let n = body.len() as u32;
        out.push(((n >> 21) & 0x7f) as u8);
        out.push(((n >> 14) & 0x7f) as u8);
        out.push(((n >> 7) & 0x7f) as u8);
        out.push((n & 0x7f) as u8);
        out.extend_from_slice(&body);
        out
    }

    fn mp4_with_covr(pic_len: usize) -> Vec<u8> {
        fn atom(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + payload.len());
            out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            out.extend_from_slice(typ);
            out.extend_from_slice(payload);
            out
        }
        let covr = atom(b"covr", &vec![0xEEu8; pic_len]);
        let ilst = atom(b"ilst", &covr);
        let mut meta_payload = vec![0u8; 4];
        meta_payload.extend_from_slice(&ilst);
        let meta = atom(b"meta", &meta_payload);
        let udta = atom(b"udta", &meta);
        let moov = atom(b"moov", &udta);
        let ftyp = atom(b"ftyp", b"M4A     M4A mp42");
        let mdat = atom(b"mdat", &vec![0x99u8; 64 * 1024]);
        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&mdat);
        out.extend_from_slice(&moov);
        out
    }

    fn wav_with_id3(id3: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"WAVE");
        // fmt chunk
        body.extend_from_slice(b"fmt ");
        body.extend_from_slice(&16u32.to_le_bytes());
        body.extend_from_slice(&[0u8; 16]);
        // id3 chunk
        body.extend_from_slice(b"id3 ");
        body.extend_from_slice(&(id3.len() as u32).to_le_bytes());
        body.extend_from_slice(id3);
        if id3.len() % 2 == 1 {
            body.push(0);
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn ogg_with_picture_token() -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"OggS");
        v.extend_from_slice(&[0u8; 24]);
        v.extend_from_slice(b"\x03vorbis");
        v.extend_from_slice(b"TITLE=Song\x00METADATA_BLOCK_PICTURE=");
        v.extend(std::iter::repeat(b'A').take(100_000));
        v
    }

    #[test]
    fn flac_picture_found_without_reading_payload() {
        let (dir, path) = tmp(&flac_with_picture(200_000));
        let mut stats = CoverProbeStats::default();
        assert!(has_embedded_cover(&path, &mut stats));
        assert_eq!(stats.files_probed, 1);
        // Only the 12-byte signature probe and the two 4-byte block headers.
        assert!(stats.bytes_read <= 24, "read {} bytes", stats.bytes_read);
        assert!(fs::metadata(&path).unwrap().len() > 200_000);
        drop(dir);
    }

    #[test]
    fn flac_without_picture_is_false() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"fLaC");
        bytes.push(0x80);
        bytes.extend_from_slice(&[0, 0, 34]);
        bytes.extend_from_slice(&[0u8; 34]);
        let (_dir, path) = tmp(&bytes);
        let mut stats = CoverProbeStats::default();
        assert!(!has_embedded_cover(&path, &mut stats));
        assert!(stats.bytes_read <= 24);
    }

    #[test]
    fn id3v2_apic_found_without_reading_payload() {
        let (_dir, path) = tmp(&id3_with_apic(120_000));
        let mut stats = CoverProbeStats::default();
        assert!(has_embedded_cover(&path, &mut stats));
        assert!(stats.bytes_read <= 64, "read {} bytes", stats.bytes_read);
    }

    #[test]
    fn id3v2_without_apic_is_false() {
        let mut body = Vec::new();
        body.extend_from_slice(b"TIT2");
        body.extend_from_slice(&2u32.to_be_bytes());
        body.extend_from_slice(&[0, 0, 0, b'x']);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"ID3");
        bytes.extend_from_slice(&[3, 0, 0, 0, 0, 0, (body.len() as u8) & 0x7f]);
        bytes.extend_from_slice(&body);
        let (_dir, path) = tmp(&bytes);
        let mut stats = CoverProbeStats::default();
        assert!(!has_embedded_cover(&path, &mut stats));
    }

    #[test]
    fn mp4_covr_found_and_mdat_skipped() {
        let (_dir, path) = tmp(&mp4_with_covr(100_000));
        let mut stats = CoverProbeStats::default();
        assert!(has_embedded_cover(&path, &mut stats));
        // ftyp header + mdat header + moov/udta/meta/ilst/covr headers only.
        assert!(stats.bytes_read <= 160, "read {} bytes", stats.bytes_read);
    }

    #[test]
    fn mp4_without_covr_is_false() {
        let mut ftyp = Vec::new();
        ftyp.extend_from_slice(&16u32.to_be_bytes());
        ftyp.extend_from_slice(b"ftypM4A ");
        let mut moov = Vec::new();
        moov.extend_from_slice(&16u32.to_be_bytes());
        moov.extend_from_slice(b"moovudtaabcd");
        let mut bytes = ftyp.clone();
        bytes.extend_from_slice(&moov);
        let (_dir, path) = tmp(&bytes);
        let mut stats = CoverProbeStats::default();
        assert!(!has_embedded_cover(&path, &mut stats));
    }

    #[test]
    fn wav_id3_chunk_apic_found() {
        let (_dir, path) = tmp(&wav_with_id3(&id3_with_apic(80_000)));
        let mut stats = CoverProbeStats::default();
        assert!(has_embedded_cover(&path, &mut stats));
        assert!(stats.bytes_read <= 160, "read {} bytes", stats.bytes_read);
    }

    #[test]
    fn wav_without_id3_chunk_is_false() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&20u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 16]);
        let (_dir, path) = tmp(&bytes);
        let mut stats = CoverProbeStats::default();
        assert!(!has_embedded_cover(&path, &mut stats));
    }

    #[test]
    fn ogg_picture_token_found_and_bounded() {
        let (_dir, path) = tmp(&ogg_with_picture_token());
        let mut stats = CoverProbeStats::default();
        assert!(has_embedded_cover(&path, &mut stats));
        assert!(
            stats.bytes_read <= 8192,
            "probe should stop once the token is seen, read {} bytes",
            stats.bytes_read
        );
    }

    #[test]
    fn ogg_without_picture_token_is_false() {
        let mut v = Vec::new();
        v.extend_from_slice(b"OggS");
        v.extend_from_slice(&[0u8; 24]);
        v.extend_from_slice(b"\x03vorbisTITLE=No Cover\x00ARTIST=Someone");
        let (_dir, path) = tmp(&v);
        let mut stats = CoverProbeStats::default();
        assert!(!has_embedded_cover(&path, &mut stats));
    }

    #[test]
    fn empty_garbage_and_missing_files_are_false() {
        let (_dir1, empty) = tmp(b"");
        let (_dir2, garbage) = tmp(b"this is definitely not an audio container at all");
        let dir3 = tempfile::tempdir().unwrap();
        let missing = dir3.path().join("nope.mp3");
        let mut stats = CoverProbeStats::default();
        assert!(!has_embedded_cover(&empty, &mut stats));
        assert!(!has_embedded_cover(&garbage, &mut stats));
        assert!(!has_embedded_cover(&missing, &mut stats));
        assert_eq!(stats.files_probed, 3);
    }
}
