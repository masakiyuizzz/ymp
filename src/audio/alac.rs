//! macOS native ALAC decoding through AudioToolbox `ExtAudioFile` (D2).
//!
//! Thin C-ABI shim: no extra crates are needed. The file is opened through
//! `ExtAudioFileOpenURL`; the client format is set to interleaved 32-bit float
//! PCM at the file's own sample rate and channel count (AudioToolbox does not
//! resample here); channel downmix to stereo happens in Rust via
//! `dsp::downmix_positional`. Seeking uses `ExtAudioFileSeek` which is
//! sample-accurate for ALAC.
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::os::raw::{c_char, c_long};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use anyhow::{anyhow, bail, Result};

use crate::audio::dsp::downmix_positional;

type OSStatus = i32;
type CFURLRef = *const c_void;
type CFStringRef = *const c_void;
type CFStringEncoding = u32;
type ExtAudioFileRef = *mut c_void;
type Boolean = u8;

const KCF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
const KEXT_AUDIO_FILE_PROPERTY_FILE_DATA_FORMAT: u32 = u32::from_be_bytes(*b"ffmt");
const KEXT_AUDIO_FILE_PROPERTY_CLIENT_DATA_FORMAT: u32 = u32::from_be_bytes(*b"cfmt");
const KEXT_AUDIO_FILE_PROPERTY_FILE_LENGTH_FRAMES: u32 = u32::from_be_bytes(*b"#frm");
const KAUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const KAUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
const KAUDIO_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct AudioStreamBasicDescription {
    m_sample_rate: f64,
    m_format_id: u32,
    m_format_flags: u32,
    m_bytes_per_packet: u32,
    m_frames_per_packet: u32,
    m_bytes_per_frame: u32,
    m_channels_per_frame: u32,
    m_bits_per_channel: u32,
    m_reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    m_number_channels: u32,
    m_data_byte_size: u32,
    m_data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    m_number_buffers: u32,
    m_buffers: [AudioBuffer; 1],
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: *const c_void,
        buffer: *const u8,
        buf_len: c_long,
        is_directory: Boolean,
    ) -> CFURLRef;
    fn CFRelease(cf: *const c_void);
    fn CFStringGetLength(s: CFStringRef) -> c_long;
    fn CFStringGetCString(
        s: CFStringRef,
        buffer: *mut c_char,
        buffer_size: c_long,
        encoding: CFStringEncoding,
    ) -> Boolean;
    fn CFStringGetCStringPtr(s: CFStringRef, encoding: CFStringEncoding) -> *const c_char;
}

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn ExtAudioFileOpenURL(url: CFURLRef, out: *mut ExtAudioFileRef) -> OSStatus;
    fn ExtAudioFileDispose(file: ExtAudioFileRef) -> OSStatus;
    fn ExtAudioFileGetProperty(
        file: ExtAudioFileRef,
        property_id: u32,
        io_size: *mut u32,
        out: *mut c_void,
    ) -> OSStatus;
    fn ExtAudioFileSetProperty(
        file: ExtAudioFileRef,
        property_id: u32,
        size: u32,
        data: *const c_void,
    ) -> OSStatus;
    fn ExtAudioFileRead(
        file: ExtAudioFileRef,
        io_frames: *mut u32,
        data: *mut AudioBufferList,
    ) -> OSStatus;
    fn ExtAudioFileSeek(file: ExtAudioFileRef, frame: i64) -> OSStatus;
}

/// Convert a CoreFoundation string to a Rust String (does not release `s`).
unsafe fn cf_string_to_rust(s: CFStringRef) -> Option<String> {
    if s.is_null() {
        return None;
    }
    let ptr = CFStringGetCStringPtr(s, KCF_STRING_ENCODING_UTF8);
    if !ptr.is_null() {
        return Some(std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned());
    }
    let len = CFStringGetLength(s);
    let cap = (len as usize).saturating_mul(4).saturating_add(4).max(8);
    let mut buf = vec![0u8; cap];
    let ok = CFStringGetCString(
        s,
        buf.as_mut_ptr() as *mut c_char,
        cap as c_long,
        KCF_STRING_ENCODING_UTF8,
    );
    if ok == 0 {
        return None;
    }
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..nul]).into_owned())
}

/// Native ALAC decoder backed by `ExtAudioFile`.
pub struct AlacDecoder {
    file: ExtAudioFileRef,
    pub rate: u32,
    /// Channel count of the file.
    pub channels: u32,
    /// Total frames at the file's sample rate (0 if unknown).
    pub file_frames: u64,
    pos_frames: u64,
    raw: Vec<f32>,
}

// SAFETY: ExtAudioFileRef is only used by the owning decoder; the decode worker
// thread moves the decoder between threads but never shares it.
unsafe impl Send for AlacDecoder {}

impl Drop for AlacDecoder {
    fn drop(&mut self) {
        if !self.file.is_null() {
            // SAFETY: file is a valid ExtAudioFileRef owned by self.
            unsafe {
                ExtAudioFileDispose(self.file);
            }
            self.file = ptr::null_mut();
        }
    }
}

impl AlacDecoder {
    /// Open any file AudioToolbox can decode (used for ALAC and as a fallback).
    pub fn open(path: &Path) -> Result<Self> {
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: path bytes are borrowed for the call; URL is released below.
        let url = unsafe {
            CFURLCreateFromFileSystemRepresentation(
                ptr::null(),
                bytes.as_ptr(),
                bytes.len() as c_long,
                0,
            )
        };
        if url.is_null() {
            bail!("cannot create file URL for {}", path.display());
        }
        let mut file: ExtAudioFileRef = ptr::null_mut();
        // SAFETY: out pointer is valid; URL is released after the call returns.
        let status = unsafe { ExtAudioFileOpenURL(url, &mut file) };
        unsafe {
            CFRelease(url);
        }
        if status != 0 || file.is_null() {
            bail!(
                "AudioToolbox cannot open {}: OSStatus {}",
                path.display(),
                status
            );
        }

        let mut decoder = AlacDecoder {
            file,
            rate: 0,
            channels: 0,
            file_frames: 0,
            pos_frames: 0,
            raw: Vec::new(),
        };

        // File data format.
        let mut fmt = AudioStreamBasicDescription::default();
        let mut size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
        let st = unsafe {
            ExtAudioFileGetProperty(
                decoder.file,
                KEXT_AUDIO_FILE_PROPERTY_FILE_DATA_FORMAT,
                &mut size,
                &mut fmt as *mut AudioStreamBasicDescription as *mut c_void,
            )
        };
        if st != 0 {
            bail!("ExtAudioFileGetProperty(FileDataFormat) failed: {st}");
        }
        let rate = fmt.m_sample_rate.round();
        if !(1.0..=768_000.0).contains(&rate) {
            bail!("unsupported ALAC sample rate {rate}");
        }
        let channels = fmt.m_channels_per_frame.max(1);
        decoder.rate = rate as u32;
        decoder.channels = channels;

        // Total length in frames (optional).
        let mut frames: i64 = 0;
        let mut fsize = std::mem::size_of::<i64>() as u32;
        let st = unsafe {
            ExtAudioFileGetProperty(
                decoder.file,
                KEXT_AUDIO_FILE_PROPERTY_FILE_LENGTH_FRAMES,
                &mut fsize,
                &mut frames as *mut i64 as *mut c_void,
            )
        };
        if st == 0 && frames > 0 {
            decoder.file_frames = frames as u64;
        }

        // Client format: interleaved f32 at the file's rate and channel count.
        let bytes_per_frame = 4u32.saturating_mul(channels);
        let client = AudioStreamBasicDescription {
            m_sample_rate: fmt.m_sample_rate,
            m_format_id: KAUDIO_FORMAT_LINEAR_PCM,
            m_format_flags: KAUDIO_FORMAT_FLAG_IS_FLOAT | KAUDIO_FORMAT_FLAG_IS_PACKED,
            m_bytes_per_packet: bytes_per_frame,
            m_frames_per_packet: 1,
            m_bytes_per_frame: bytes_per_frame,
            m_channels_per_frame: channels,
            m_bits_per_channel: 32,
            m_reserved: 0,
        };
        let st = unsafe {
            ExtAudioFileSetProperty(
                decoder.file,
                KEXT_AUDIO_FILE_PROPERTY_CLIENT_DATA_FORMAT,
                std::mem::size_of::<AudioStreamBasicDescription>() as u32,
                &client as *const AudioStreamBasicDescription as *const c_void,
            )
        };
        if st != 0 {
            bail!("ExtAudioFileSetProperty(ClientDataFormat) failed: {st}");
        }
        Ok(decoder)
    }

    pub fn duration_secs(&self) -> Option<f64> {
        if self.file_frames > 0 && self.rate > 0 {
            Some(self.file_frames as f64 / f64::from(self.rate))
        } else {
            None
        }
    }

    pub fn position_frames(&self) -> u64 {
        self.pos_frames
    }

    /// Decode up to `max_frames` source frames into interleaved stereo f32
    /// (appended to `out`). Returns the number of stereo frames appended; 0
    /// means EOF.
    pub fn read_stereo(&mut self, max_frames: usize, out: &mut Vec<f32>) -> Result<usize> {
        if self.file.is_null() {
            return Ok(0);
        }
        let want = max_frames.max(1);
        let ch = self.channels.max(1) as usize;
        let need = want.saturating_mul(ch);
        self.raw.resize(need, 0.0);
        let mut frames = want as u32;
        let mut list = AudioBufferList {
            m_number_buffers: 1,
            m_buffers: [AudioBuffer {
                m_number_channels: self.channels,
                m_data_byte_size: (need * 4) as u32,
                m_data: self.raw.as_mut_ptr() as *mut c_void,
            }],
        };
        // SAFETY: raw buffer is valid for `need` floats; list describes one buffer.
        let st = unsafe { ExtAudioFileRead(self.file, &mut frames, &mut list) };
        if st != 0 {
            return Err(anyhow!("ExtAudioFileRead failed: OSStatus {st}"));
        }
        let n = (frames as usize).min(want);
        if n == 0 {
            return Ok(0);
        }
        out.reserve(n * 2);
        match ch {
            1 => {
                for i in 0..n {
                    let s = self.raw[i];
                    out.push(s);
                    out.push(s);
                }
            }
            2 => {
                out.extend_from_slice(&self.raw[..n * 2]);
            }
            _ => {
                for i in 0..n {
                    let base = i * ch;
                    let [l, r] = downmix_positional(&self.raw[base..base + ch]);
                    out.push(l);
                    out.push(r);
                }
            }
        }
        self.pos_frames = self.pos_frames.saturating_add(n as u64);
        Ok(n)
    }

    /// Seek to `frame` (sample-accurate); returns the frame actually seeked to.
    pub fn seek_frame(&mut self, frame: u64) -> Result<u64> {
        let target = match self.file_frames {
            0 => frame,
            total => frame.min(total.saturating_sub(1)),
        };
        // SAFETY: file is valid.
        let st = unsafe { ExtAudioFileSeek(self.file, target as i64) };
        if st != 0 {
            return Err(anyhow!("ExtAudioFileSeek failed: OSStatus {st}"));
        }
        self.pos_frames = target;
        Ok(target)
    }
}

/// True when AudioToolbox can open a known system audio file (sanity probe).
pub fn native_decoder_available() -> bool {
    let path = Path::new("/System/Library/Sounds/Ping.aiff");
    AlacDecoder::open(path).is_ok()
}

/// Convert a retained CoreFoundation string pointer to Rust and release it.
pub(crate) unsafe fn take_cf_string(ptr: *const c_void) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let out = cf_string_to_rust(ptr as CFStringRef);
    CFRelease(ptr);
    out
}
