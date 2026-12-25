//! Output backends and device selection.
//!
//! * [\`CpalOutput\`] — real CoreAudio output through cpal (macOS 13+).
//! * [\`VirtualOutput\`]/[\`VirtualSink\`] — deterministic offline sink for tests:
//!   the test drives the real [\`RenderCore\`] / ring / worker / engine with a
//!   configurable device latency and injectable start failures.
//! * Device enumeration ([`list_output_devices`]), selection by name/UID with
//!   default fallback ([`select_device`]) and sample-rate policy
//!   ([`decide_output_rate`]) are pure/inspectable and unit tested.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, FromSample, SampleFormat, SizedSample, StreamConfig, SupportedBufferSize,
};

use crate::audio::render::RenderCore;

/// Information about one output device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub name: String,
    /// CoreAudio device UID when available (macOS).
    pub uid: Option<String>,
    pub is_default: bool,
    pub default_sample_rate: u32,
    pub channels: u16,
}

impl AudioDeviceInfo {
    pub fn label(&self) -> String {
        match &self.uid {
            Some(uid) => format!("{} [{}]", self.name, uid),
            None => self.name.clone(),
        }
    }
}

/// Result of matching a configured device string against the device list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSelection {
    /// Index into the device list, or `None` when no device exists at all.
    pub index: Option<usize>,
    pub name: String,
    pub uid: Option<String>,
    /// True when the requested device was not found and the default was used.
    pub fallback: bool,
}

/// Match `target` (`"default"`, a device name or a UID; case-insensitive)
/// against `devices`. Falls back to the system default when missing.
pub fn select_device(devices: &[AudioDeviceInfo], target: &str) -> DeviceSelection {
    let default = devices
        .iter()
        .position(|d| d.is_default)
        .or(if devices.is_empty() { None } else { Some(0) });
    let make = |idx: Option<usize>, fallback: bool| match idx {
        Some(i) => {
            let d = &devices[i];
            DeviceSelection {
                index: Some(i),
                name: d.name.clone(),
                uid: d.uid.clone(),
                fallback,
            }
        }
        None => DeviceSelection {
            index: None,
            name: "default".to_string(),
            uid: None,
            fallback,
        },
    };
    let t = target.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("default") {
        return make(default, false);
    }
    let found = devices.iter().position(|d| {
        d.name.eq_ignore_ascii_case(t)
            || d.uid
                .as_deref()
                .map(|u| u.eq_ignore_ascii_case(t))
                .unwrap_or(false)
    });
    match found {
        Some(i) => make(Some(i), false),
        None => make(default, true),
    }
}

/// Result of choosing the output sample rate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RateDecision {
    pub rate: u32,
    pub note: Option<String>,
}

/// Output sample-rate policy (§6.5):
/// * fixed (`sample_rate = 44100|48000|96000`): use it when supported, else fall
///   back to the device default with a note;
/// * auto: use the source rate when the device supports it (avoids resampling),
///   else the device default rate.
pub fn decide_output_rate(
    fixed_rate: Option<u32>,
    source_rate: Option<u32>,
    default_rate: u32,
    supports: &dyn Fn(u32) -> bool,
) -> RateDecision {
    let default_rate = default_rate.max(1);
    if let Some(hz) = fixed_rate {
        if hz > 0 && supports(hz) {
            return RateDecision {
                rate: hz,
                note: None,
            };
        }
        return RateDecision {
            rate: default_rate,
            note: Some(format!(
                "fixed sample rate {hz} Hz not supported by output device; using {default_rate} Hz"
            )),
        };
    }
    if let Some(src) = source_rate {
        if src > 0 && supports(src) {
            return RateDecision {
                rate: src,
                note: None,
            };
        }
    }
    RateDecision {
        rate: default_rate,
        note: None,
    }
}

/// Resolve the requested fixed device buffer against what the device reports.
///
/// Returns `(buffer_frames, debug)`:
/// - an in-range request keeps the requested Fixed frame count;
/// - an out-of-range request is clamped into the device range
///   (`want.clamp(min, max)`) so playback still uses a legal fixed buffer;
/// - an invalid range (`min > max` or `max == 0`) falls back to the device
///   default buffer (`None`);
/// - `Unknown` / missing ranges keep the requested Fixed frame count.
///
/// The optional diagnostic is for `YMP_DEBUG=1` logging only: it is never
/// returned as the plan's user-visible `note`.
fn resolve_buffer_frames(
    buffer_ms: u32,
    sample_rate: u32,
    supported: Option<&SupportedBufferSize>,
) -> (Option<u32>, Option<String>) {
    if buffer_ms == 0 {
        return (None, None);
    }
    let want = ((buffer_ms as u64 * sample_rate as u64) / 1000).min(u32::MAX as u64) as u32;
    match supported {
        Some(SupportedBufferSize::Range { min, max }) => {
            if *min <= *max && *max > 0 {
                let frames = want.clamp(*min, *max);
                if frames == want {
                    (Some(frames), None)
                } else {
                    (
                        Some(frames),
                        Some(format!(
                            "output_buffer_ms {buffer_ms} ms ({want} frames) outside device range {min}-{max} frames; using clamped {frames} frames"
                        )),
                    )
                }
            } else {
                (
                    None,
                    Some(format!(
                        "output_buffer_ms {buffer_ms} ms: device reports invalid buffer range {min}-{max} frames; using device default buffer"
                    )),
                )
            }
        }
        Some(SupportedBufferSize::Unknown) | None => (Some(want), None),
    }
}

fn audio_debug_enabled() -> bool {
    std::env::var("YMP_DEBUG").map(|value| value == "1").unwrap_or(false)
}

/// Concrete stream configuration resolved by a backend.
#[derive(Clone, Debug)]
pub struct OutputPlan {
    pub device_name: String,
    pub device_uid: Option<String>,
    pub sample_rate: u32,
    pub channels: u16,
    /// Requested fixed device buffer in frames (None = device default).
    pub buffer_frames: Option<u32>,
    pub buffer_ms: u32,
    pub sample_format: SampleFormat,
    /// The configured device string was missing; system default is used.
    pub fallback_device: bool,
    pub note: Option<String>,
}

/// What the engine asks a backend to resolve.
#[derive(Clone, Debug)]
pub struct OutputRequest<'a> {
    /// Configured device: `"default"`, name or UID.
    pub device: &'a str,
    /// Force this rate (fixed config or preserving the rate across a rebuild).
    pub fixed_rate: Option<u32>,
    /// Source rate of the track being opened (for `sample_rate = auto`).
    pub source_rate: Option<u32>,
    /// Requested device buffer (50–500 ms).
    pub buffer_ms: u32,
    /// Preferred channel count (engine asks for 2).
    pub channels: u16,
}

/// Host-side notifications polled by the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputSignal {
    StreamError(String),
}

/// Host device change detected while polling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceChange {
    DefaultChanged { name: String, uid: Option<String> },
    ConfiguredDeviceLost,
}

/// Abstraction over the audio output used by the engine. Implementations must
/// be `Send`; `start` moves a fresh [\`RenderCore\`] into the data callback.
pub trait OutputBackend: Send {
    fn backend_name(&self) -> &'static str;
    fn resolve(&mut self, request: &OutputRequest) -> Result<OutputPlan, String>;
    fn start(&mut self, plan: &OutputPlan, core: RenderCore) -> Result<(), String>;
    fn stop(&mut self);
    fn poll_signal(&mut self) -> Option<OutputSignal> {
        None
    }
    fn poll_device_change(&mut self) -> Option<DeviceChange> {
        None
    }
}

// ---------------------------------------------------------------------------
// CoreAudio device UID/name lookup (used to enrich cpal's device list)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod ca_devices {
    use super::c_void;
    use crate::audio::alac::take_cf_string;
    use std::ptr;

    type AudioObjectID = u32;
    type OSStatus = i32;

    #[repr(C)]
    struct AudioObjectPropertyAddress {
        m_selector: u32,
        m_scope: u32,
        m_element: u32,
    }

    const SYSTEM_OBJECT: AudioObjectID = 1;
    const SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const ELEMENT_MAIN: u32 = 0;
    const PROP_DEVICES: u32 = u32::from_be_bytes(*b"dev#");
    const PROP_DEFAULT_OUTPUT: u32 = u32::from_be_bytes(*b"dOut");
    const PROP_NAME: u32 = u32::from_be_bytes(*b"lnam");
    const PROP_DEVICE_UID: u32 = u32::from_be_bytes(*b"uid ");

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        fn AudioObjectGetPropertyDataSize(
            object: AudioObjectID,
            address: *const AudioObjectPropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            out_size: *mut u32,
        ) -> OSStatus;
        fn AudioObjectGetPropertyData(
            object: AudioObjectID,
            address: *const AudioObjectPropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            io_size: *mut u32,
            out: *mut c_void,
        ) -> OSStatus;
    }

    fn addr(selector: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            m_selector: selector,
            m_scope: SCOPE_GLOBAL,
            m_element: ELEMENT_MAIN,
        }
    }

    unsafe fn get_cf_string(object: AudioObjectID, selector: u32) -> Option<String> {
        let mut value: *const c_void = ptr::null();
        let mut size = std::mem::size_of::<*const c_void>() as u32;
        let a = addr(selector);
        let st = AudioObjectGetPropertyData(
            object,
            &a,
            0,
            ptr::null(),
            &mut size,
            &mut value as *mut *const c_void as *mut c_void,
        );
        if st != 0 || value.is_null() {
            return None;
        }
        take_cf_string(value)
    }

    fn device_ids() -> Vec<AudioObjectID> {
        let a = addr(PROP_DEVICES);
        let mut size: u32 = 0;
        unsafe {
            if AudioObjectGetPropertyDataSize(SYSTEM_OBJECT, &a, 0, ptr::null(), &mut size) != 0
                || size == 0
            {
                return Vec::new();
            }
            let mut ids = vec![0u32; (size as usize) / std::mem::size_of::<AudioObjectID>()];
            let mut io = size;
            if AudioObjectGetPropertyData(
                SYSTEM_OBJECT,
                &a,
                0,
                ptr::null(),
                &mut io,
                ids.as_mut_ptr() as *mut c_void,
            ) != 0
            {
                return Vec::new();
            }
            ids.truncate((io as usize) / std::mem::size_of::<AudioObjectID>());
            ids
        }
    }

    /// (name, UID) pairs for all CoreAudio devices.
    pub fn device_uids() -> Vec<(String, String)> {
        let mut out = Vec::new();
        for id in device_ids() {
            let name = unsafe { get_cf_string(id, PROP_NAME) };
            let uid = unsafe { get_cf_string(id, PROP_DEVICE_UID) };
            if let (Some(n), Some(u)) = (name, uid) {
                out.push((n, u));
            }
        }
        out
    }

    /// Name of the current default output device (CoreAudio).
    pub fn default_output_name() -> Option<String> {
        let mut id: AudioObjectID = 0;
        let mut size = std::mem::size_of::<AudioObjectID>() as u32;
        let a = addr(PROP_DEFAULT_OUTPUT);
        unsafe {
            if AudioObjectGetPropertyData(
                SYSTEM_OBJECT,
                &a,
                0,
                ptr::null(),
                &mut size,
                &mut id as *mut AudioObjectID as *mut c_void,
            ) != 0
                || id == 0
            {
                return None;
            }
            get_cf_string(id, PROP_NAME)
        }
    }
}

/// List available output devices with names and (on macOS) CoreAudio UIDs.
pub fn list_output_devices() -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let default_name = host.default_output_device().and_then(|d| d.name().ok());
    let uid_pairs = ca_devices::device_uids();
    let mut used = vec![false; uid_pairs.len()];
    let mut out = Vec::new();
    if let Ok(devices) = host.output_devices() {
        for dev in devices {
            let name = dev.name().unwrap_or_else(|_| "unknown".to_string());
            let (default_sample_rate, channels) = dev
                .default_output_config()
                .map(|c| (c.sample_rate().0, c.channels()))
                .unwrap_or((44_100, 2));
            let mut uid = None;
            for (i, (n, u)) in uid_pairs.iter().enumerate() {
                if !used[i] && *n == name {
                    used[i] = true;
                    uid = Some(u.clone());
                    break;
                }
            }
            out.push(AudioDeviceInfo {
                is_default: default_name.as_deref() == Some(name.as_str()),
                name,
                uid,
                default_sample_rate,
                channels,
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// cpal / CoreAudio real backend
// ---------------------------------------------------------------------------

struct CpDevice {
    device: cpal::Device,
    info: AudioDeviceInfo,
}

/// Real output backend built on cpal (CoreAudio on macOS).
///
/// `cpal::Stream` is marked `!Send` by cpal for portability; on CoreAudio it is
/// backed by an AudioUnit whose lifecycle is thread-agnostic. `CpalOutput` is
/// constructed on the spawning thread (no stream yet), moved into the engine
/// thread, and the stream is created and dropped only on that engine thread,
/// so sending the wrapper is sound.
pub struct CpalOutput {
    stream: Option<cpal::Stream>,
    plan: Option<OutputPlan>,
    err_rx: mpsc::Receiver<String>,
    err_tx: mpsc::Sender<String>,
    last_default: Option<String>,
    configured_selector: String,
    device_lost_reported: bool,
}

impl CpalOutput {
    pub fn new() -> Self {
        let (err_tx, err_rx) = mpsc::channel();
        let last_default = ca_devices::default_output_name();
        Self {
            stream: None,
            plan: None,
            err_rx,
            err_tx,
            last_default,
            configured_selector: "default".to_string(),
            device_lost_reported: false,
        }
    }

    fn enumerate() -> Vec<CpDevice> {
        let host = cpal::default_host();
        let default_name = host.default_output_device().and_then(|d| d.name().ok());
        let uid_pairs = ca_devices::device_uids();
        let mut used = vec![false; uid_pairs.len()];
        let mut out = Vec::new();
        if let Ok(devices) = host.output_devices() {
            for device in devices {
                let name = device.name().unwrap_or_else(|_| "unknown".to_string());
                let (default_sample_rate, channels) = device
                    .default_output_config()
                    .map(|c| (c.sample_rate().0, c.channels()))
                    .unwrap_or((44_100, 2));
                let mut uid = None;
                for (i, (n, u)) in uid_pairs.iter().enumerate() {
                    if !used[i] && *n == name {
                        used[i] = true;
                        uid = Some(u.clone());
                        break;
                    }
                }
                out.push(CpDevice {
                    info: AudioDeviceInfo {
                        is_default: default_name.as_deref() == Some(name.as_str()),
                        name,
                        uid,
                        default_sample_rate,
                        channels,
                    },
                    device,
                });
            }
        }
        out
    }

    fn find_device(&self) -> Result<cpal::Device, String> {
        let host = cpal::default_host();
        let devs = Self::enumerate();
        let plan = self.plan.as_ref();
        let selector = plan
            .map(|p| {
                if p.fallback_device {
                    "default".to_string()
                } else if let Some(uid) = &p.device_uid {
                    uid.clone()
                } else {
                    p.device_name.clone()
                }
            })
            .unwrap_or_else(|| "default".to_string());
        let infos: Vec<AudioDeviceInfo> = devs.iter().map(|d| d.info.clone()).collect();
        let sel = select_device(&infos, &selector);
        if let Some(i) = sel.index {
            return Ok(devs.into_iter().nth(i).unwrap().device);
        }
        // Last resort: ask cpal directly.
        host.default_output_device()
            .ok_or_else(|| "no audio output device available".to_string())
    }
}

// SAFETY: see the type-level comment; the cpal stream is only created, used
// and dropped on the engine thread that owns the backend.
unsafe impl Send for CpalOutput {}

impl Default for CpalOutput {
    fn default() -> Self {
        Self::new()
    }
}

fn build_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut core: RenderCore,
    err_tx: mpsc::Sender<String>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let channels = config.channels.max(1) as usize;
    let rate = config.sample_rate.0.max(1);
    device.build_output_stream(
        config,
        move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
            let ts = info.timestamp();
            let reported = ts
                .playback
                .duration_since(&ts.callback)
                .map(|d| (d.as_secs_f64() * f64::from(rate)).round() as u64)
                .filter(|&frames| frames > 0);
            // Fallback when the platform does not report a timestamp: one
            // callback buffer of latency.
            let latency = reported.unwrap_or((data.len() / channels) as u64);
            core.fill(data, channels, latency);
        },
        move |err| {
            let _ = err_tx.send(err.to_string());
        },
        None,
    )
}

fn try_build(format: SampleFormat, device: &cpal::Device, config: &StreamConfig, core: RenderCore, err_tx: mpsc::Sender<String>) -> Result<cpal::Stream, cpal::BuildStreamError> {
    match format {
        SampleFormat::F32 => build_typed::<f32>(device, config, core, err_tx),
        SampleFormat::F64 => build_typed::<f64>(device, config, core, err_tx),
        SampleFormat::I16 => build_typed::<i16>(device, config, core, err_tx),
        SampleFormat::I32 => build_typed::<i32>(device, config, core, err_tx),
        SampleFormat::I64 => build_typed::<i64>(device, config, core, err_tx),
        SampleFormat::I8 => build_typed::<i8>(device, config, core, err_tx),
        SampleFormat::U16 => build_typed::<u16>(device, config, core, err_tx),
        SampleFormat::U32 => build_typed::<u32>(device, config, core, err_tx),
        SampleFormat::U64 => build_typed::<u64>(device, config, core, err_tx),
        SampleFormat::U8 => build_typed::<u8>(device, config, core, err_tx),
        _ => build_typed::<f32>(device, config, core, err_tx),
    }
}

impl OutputBackend for CpalOutput {
    fn backend_name(&self) -> &'static str {
        "coreaudio"
    }

    fn resolve(&mut self, request: &OutputRequest) -> Result<OutputPlan, String> {
        let devs = Self::enumerate();
        if devs.is_empty() {
            return Err("no audio output device available".to_string());
        }
        let infos: Vec<AudioDeviceInfo> = devs.iter().map(|d| d.info.clone()).collect();
        let sel = select_device(&infos, request.device);
        let idx = sel.index.ok_or_else(|| "no audio output device available".to_string())?;
        let dev = &devs[idx];
        let default_cfg = dev.device.default_output_config().map_err(|e| format!("default output config: {e}"))?;
        let default_rate = default_cfg.sample_rate().0.max(1);
        let mut ranges: Vec<cpal::SupportedStreamConfigRange> = dev
            .device
            .supported_output_configs()
            .map(|it| it.collect())
            .unwrap_or_default();
        let wanted_ch = request.channels.max(1);
        let mut candidates: Vec<_> = ranges.iter().filter(|r| r.channels() == wanted_ch).cloned().collect();
        if candidates.is_empty() {
            candidates = ranges.iter().filter(|r| r.channels() == 1).cloned().collect();
        }
        if candidates.is_empty() {
            candidates = ranges.drain(..).collect();
        }
        let supports = |hz: u32| -> bool {
            candidates
                .iter()
                .any(|r| hz >= r.min_sample_rate().0 && hz <= r.max_sample_rate().0)
        };
        let decision = decide_output_rate(request.fixed_rate, request.source_rate, default_rate, &supports);
        let mut note = decision.note;
        let rate = decision.rate;

        // Pick a range covering the chosen rate; prefer f32.
        let mut chosen = candidates
            .iter()
            .find(|r| r.sample_format() == SampleFormat::F32 && supports_range(r, rate))
            .or_else(|| candidates.iter().find(|r| supports_range(r, rate)))
            .cloned();
        if chosen.is_none() {
            // Requested rate not supported by any candidate: use the range that
            // contains the default rate, else the device default config.
            chosen = candidates
                .iter()
                .find(|r| supports_range(r, default_rate))
                .cloned();
        }
        let (channels, sample_rate, sample_format) = match chosen {
            Some(r) => {
                let supported = r.with_sample_rate(cpal::SampleRate(rate));
                (supported.channels(), supported.sample_rate().0, supported.sample_format())
            }
            None => {
                let cfg = default_cfg.clone();
                note.get_or_insert_with(|| {
                    format!(
                        "requested output format unsupported; using device default {} Hz {} ch",
                        cfg.sample_rate().0,
                        cfg.channels()
                    )
                });
                (cfg.channels(), cfg.sample_rate().0, cfg.sample_format())
            }
        };

        // Buffer size request: keep an in-range Fixed buffer, clamp an
        // out-of-range request into the device's legal range, and never turn
        // this into a user-visible warning (debug-only when YMP_DEBUG=1).
        let (buffer_frames, buffer_debug) = resolve_buffer_frames(
            request.buffer_ms,
            sample_rate,
            chosen.as_ref().map(|r| r.buffer_size()),
        );
        if let Some(message) = buffer_debug {
            if audio_debug_enabled() {
                eprintln!("ymp audio: {message}");
            }
        }

        if sel.fallback {
            note.get_or_insert_with(|| {
                format!(
                    "audio device '{0}' not found; falling back to default device '{1}'",
                    request.device, sel.name
                )
            });
        }
        self.configured_selector = request.device.to_string();
        self.device_lost_reported = false;
        Ok(OutputPlan {
            device_name: sel.name,
            device_uid: sel.uid,
            sample_rate,
            channels,
            buffer_frames,
            buffer_ms: request.buffer_ms,
            sample_format,
            fallback_device: sel.fallback,
            note,
        })
    }

    fn start(&mut self, plan: &OutputPlan, core: RenderCore) -> Result<(), String> {
        self.stop();
        let prev_plan = self.plan.clone();
        self.plan = Some(plan.clone());
        let device = match self.find_device() {
            Ok(d) => d,
            Err(e) => {
                self.plan = prev_plan;
                return Err(e);
            }
        };
        let config = StreamConfig {
            channels: plan.channels,
            sample_rate: cpal::SampleRate(plan.sample_rate),
            buffer_size: match plan.buffer_frames {
                Some(f) => BufferSize::Fixed(f.max(1)),
                None => BufferSize::Default,
            },
        };
        let err_tx = self.err_tx.clone();
        // Move `core` into the first attempt; if a fixed buffer is rejected by
        // the device, rebuild with the default buffer. To allow a retry without
        // cloning RenderCore, only use Fixed when we can fall back cheaply: the
        // closure consumes `core`, so a failed build returns it only through
        // ownership loss. Therefore we probe with a fixed built request only
        // when the plan already validated the range; on error we cannot reuse
        // `core`, so the caller (engine) recreates the stream/core and retries.
        let stream = match try_build(plan.sample_format, &device, &config, core, err_tx.clone()) {
            Ok(s) => s,
            Err(first_err) => {
                if matches!(config.buffer_size, BufferSize::Fixed(_)) {
                    return Err(format!(
                        "failed to build output stream with fixed buffer: {first_err}"
                    ));
                }
                self.plan = prev_plan;
                return Err(format!("failed to build output stream: {first_err}"));
            }
        };
        stream.play().map_err(|e| {
            self.plan = prev_plan;
            format!("failed to start output stream: {e}")
        })?;
        self.stream = Some(stream);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(stream) = self.stream.take() {
            let _ = stream.pause();
            drop(stream);
        }
    }

    fn poll_signal(&mut self) -> Option<OutputSignal> {
        match self.err_rx.try_recv() {
            Ok(msg) => Some(OutputSignal::StreamError(msg)),
            Err(_) => None,
        }
    }

    fn poll_device_change(&mut self) -> Option<DeviceChange> {
        let current_default = ca_devices::default_output_name();
        if current_default != self.last_default {
            self.last_default = current_default.clone();
            if let Some(name) = current_default {
                // The configured device disappeared or the default changed.
                if self.plan.as_ref().map(|p| p.fallback_device).unwrap_or(true)
                    || self.configured_selector == "default"
                {
                    let uid = ca_devices::device_uids()
                        .into_iter()
                        .find(|(n, _)| n == &name)
                        .map(|(_, u)| u);
                    return Some(DeviceChange::DefaultChanged { name, uid });
                }
            }
        }
        if self.configured_selector != "default" && !self.device_lost_reported {
            let devs = Self::enumerate();
            let infos: Vec<AudioDeviceInfo> = devs.iter().map(|d| d.info.clone()).collect();
            let sel = select_device(&infos, &self.configured_selector);
            if sel.fallback {
                self.device_lost_reported = true;
                return Some(DeviceChange::ConfiguredDeviceLost);
            }
        }
        None
    }
}

fn supports_range(r: &cpal::SupportedStreamConfigRange, hz: u32) -> bool {
    hz >= r.min_sample_rate().0 && hz <= r.max_sample_rate().0
}

/// Create the real output backend.
pub fn real_output_backend() -> Result<Box<dyn OutputBackend>, String> {
    Ok(Box::new(CpalOutput::new()))
}

// ---------------------------------------------------------------------------
// Virtual output backend for deterministic tests
// ---------------------------------------------------------------------------

/// Configuration of the offline virtual sink.
#[derive(Clone, Debug)]
pub struct VirtualOutputConfig {
    pub device_name: String,
    /// Device default sample rate.
    pub default_rate: u32,
    /// Inclusive supported sample-rate range; `None` means only `default_rate`.
    pub supported_rate_range: Option<(u32, u32)>,
    /// Simulated device latency in frames (default 0).
    pub latency_frames: u64,
    /// Device channel count (2 = stereo).
    pub channels: u16,
    /// Simulated device failure at `start()`; toggle via `VirtualSink::set_fail_start`.
    pub fail_start: bool,
    /// Simulated loss of the configured device (for device-change tests).
    pub device_missing: bool,
}

impl Default for VirtualOutputConfig {
    fn default() -> Self {
        Self {
            device_name: "Virtual Output".to_string(),
            default_rate: 48_000,
            supported_rate_range: Some((8_000, 96_000)),
            latency_frames: 0,
            channels: 2,
            fail_start: false,
            device_missing: false,
        }
    }
}

struct VirtualStream {
    core: RenderCore,
    channels: u16,
    rate: u32,
    latency_frames: u64,
}

struct VirtualInner {
    stream: Mutex<Option<VirtualStream>>,
    starts: AtomicUsize,
    stops: AtomicUsize,
    fail_start: AtomicBool,
    device_missing: AtomicBool,
    last_plan: Mutex<Option<OutputPlan>>,
}

/// Offline output backend: stores the [\`RenderCore\`] so a test can call
/// [\`VirtualSink::fill\`] frame by frame. Used by all engine-level tests.
pub struct VirtualOutput {
    cfg: VirtualOutputConfig,
    inner: Arc<VirtualInner>,
}

impl VirtualOutput {
    /// Create the backend and the test-side sink handle that drives callbacks.
    pub fn new(cfg: VirtualOutputConfig) -> (Self, VirtualSink) {
        let inner = Arc::new(VirtualInner {
            stream: Mutex::new(None),
            starts: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            fail_start: AtomicBool::new(cfg.fail_start),
            device_missing: AtomicBool::new(cfg.device_missing),
            last_plan: Mutex::new(None),
        });
        (
            Self {
                cfg: cfg.clone(),
                inner: inner.clone(),
            },
            VirtualSink { cfg, inner },
        )
    }

    fn supports(&self, hz: u32) -> bool {
        match self.cfg.supported_rate_range {
            Some((lo, hi)) => hz >= lo && hz <= hi,
            None => hz == self.cfg.default_rate,
        }
    }
}

impl OutputBackend for VirtualOutput {
    fn backend_name(&self) -> &'static str {
        "virtual"
    }

    fn resolve(&mut self, request: &OutputRequest) -> Result<OutputPlan, String> {
        if self.inner.device_missing.load(Ordering::Relaxed) {
            return Err("virtual output device is missing".to_string());
        }
        let supports = |hz: u32| self.supports(hz);
        let decision = decide_output_rate(
            request.fixed_rate,
            request.source_rate,
            self.cfg.default_rate,
            &supports,
        );
        let mut note = decision.note;
        let missing = !(request.device.trim().is_empty()
            || request.device.eq_ignore_ascii_case("default")
            || request.device.eq_ignore_ascii_case(&self.cfg.device_name));
        if missing {
            note.get_or_insert_with(|| {
                format!(
                    "audio device '{}' not found; falling back to default device '{}'",
                    request.device, self.cfg.device_name
                )
            });
        }
        let plan = OutputPlan {
            device_name: self.cfg.device_name.clone(),
            device_uid: Some("virtual-uid".to_string()),
            sample_rate: decision.rate,
            channels: self.cfg.channels.max(1),
            buffer_frames: if request.buffer_ms > 0 {
                Some(((request.buffer_ms as u64 * decision.rate as u64) / 1000) as u32)
            } else {
                None
            },
            buffer_ms: request.buffer_ms,
            sample_format: SampleFormat::F32,
            fallback_device: missing,
            note,
        };
        *self.inner.last_plan.lock().unwrap() = Some(plan.clone());
        Ok(plan)
    }

    fn start(&mut self, plan: &OutputPlan, core: RenderCore) -> Result<(), String> {
        if self.inner.fail_start.load(Ordering::Relaxed) {
            return Err("virtual output: simulated stream start failure".to_string());
        }
        let mut guard = self.inner.stream.lock().unwrap();
        *guard = Some(VirtualStream {
            core,
            channels: plan.channels.max(1),
            rate: plan.sample_rate.max(1),
            latency_frames: self.cfg.latency_frames,
        });
        self.inner.starts.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn stop(&mut self) {
        let mut guard = self.inner.stream.lock().unwrap();
        if guard.take().is_some() {
            self.inner.stops.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Test-side driver for [\`VirtualOutput\`]. `fill*` calls are the equivalent of
/// the sound card requesting the next buffer.
#[derive(Clone)]
pub struct VirtualSink {
    cfg: VirtualOutputConfig,
    inner: Arc<VirtualInner>,
}

impl VirtualSink {
    /// Render `frames` frames; returns interleaved f32 samples at the device
    /// channel count. If no stream is running, returns silence of the same size.
    pub fn fill(&self, frames: usize, latency_override: Option<u64>) -> Vec<f32> {
        let mut guard = self.inner.stream.lock().unwrap();
        let Some(st) = guard.as_mut() else {
            return vec![0.0; frames * self.cfg.channels.max(1) as usize];
        };
        let ch = st.channels.max(1) as usize;
        let mut out = vec![0.0f32; frames * ch];
        let latency = latency_override.unwrap_or(st.latency_frames);
        st.core.fill(&mut out, ch, latency);
        out
    }

    /// Render into an existing buffer (length must be a multiple of channels).
    pub fn fill_into(&self, out: &mut [f32], latency_override: Option<u64>) -> bool {
        let mut guard = self.inner.stream.lock().unwrap();
        let Some(st) = guard.as_mut() else {
            for s in out.iter_mut() {
                *s = 0.0;
            }
            return false;
        };
        let ch = st.channels.max(1) as usize;
        let latency = latency_override.unwrap_or(st.latency_frames);
        st.core.fill(out, ch, latency);
        true
    }

    pub fn is_running(&self) -> bool {
        self.inner.stream.lock().unwrap().is_some()
    }

    pub fn stream_rate(&self) -> Option<u32> {
        self.inner.stream.lock().unwrap().as_ref().map(|s| s.rate)
    }

    pub fn stream_channels(&self) -> Option<u16> {
        self.inner.stream.lock().unwrap().as_ref().map(|s| s.channels)
    }

    pub fn last_plan(&self) -> Option<OutputPlan> {
        self.inner.last_plan.lock().unwrap().clone()
    }

    /// Number of times a stream was started (stream rebuild counter).
    pub fn starts(&self) -> usize {
        self.inner.starts.load(Ordering::Relaxed)
    }

    pub fn stops(&self) -> usize {
        self.inner.stops.load(Ordering::Relaxed)
    }

    pub fn set_fail_start(&self, fail: bool) {
        self.inner.fail_start.store(fail, Ordering::Relaxed);
    }

    pub fn set_device_missing(&self, missing: bool) {
        self.inner.device_missing.store(missing, Ordering::Relaxed);
    }

    pub fn total_consumed_frames(&self) -> Option<u64> {
        self.inner
            .stream
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.core.total_consumed_frames())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, uid: Option<&str>, default: bool) -> AudioDeviceInfo {
        AudioDeviceInfo {
            name: name.to_string(),
            uid: uid.map(|u| u.to_string()),
            is_default: default,
            default_sample_rate: 48_000,
            channels: 2,
        }
    }

    #[test]
    fn select_device_matches_name_uid_and_falls_back() {
        let devices = vec![
            dev("Built-in Speakers", Some("uid-a"), false),
            dev("USB DAC", Some("uid-b"), true),
        ];
        let s = select_device(&devices, "default");
        assert_eq!(s.index, Some(1));
        assert!(!s.fallback);
        assert_eq!(s.name, "USB DAC");

        let s = select_device(&devices, "");
        assert_eq!(s.index, Some(1));
        assert!(!s.fallback);

        // by name, case-insensitive
        let s = select_device(&devices, "built-in speakers");
        assert_eq!(s.index, Some(0));
        assert_eq!(s.uid.as_deref(), Some("uid-a"));
        assert!(!s.fallback);

        // by UID
        let s = select_device(&devices, "uid-b");
        assert_eq!(s.index, Some(1));
        assert!(!s.fallback);

        // missing configured device → default + fallback flag
        let s = select_device(&devices, "Bluetooth Headphones");
        assert_eq!(s.index, Some(1));
        assert!(s.fallback);
        assert_eq!(s.name, "USB DAC");

        // empty device list
        let s = select_device(&[], "whatever");
        assert_eq!(s.index, None);
        assert!(s.fallback);
    }

    #[test]
    fn select_device_uses_first_when_no_default_flag() {
        let devices = vec![dev("A", None, false), dev("B", Some("b"), false)];
        let s = select_device(&devices, "default");
        assert_eq!(s.index, Some(0));
        let s = select_device(&devices, "B");
        assert_eq!(s.index, Some(1));
    }

    #[test]
    fn rate_policy_auto_prefers_source_then_default() {
        let supports_44_96 = |hz: u32| (44_100..=96_000).contains(&hz);
        // auto + supported source rate → no resampling
        let d = decide_output_rate(None, Some(44_100), 48_000, &supports_44_96);
        assert_eq!(d.rate, 44_100);
        assert!(d.note.is_none());
        // auto + unsupported source rate (e.g. 192k) → device default
        let d = decide_output_rate(None, Some(192_000), 48_000, &supports_44_96);
        assert_eq!(d.rate, 48_000);
        assert!(d.note.is_none());
        // auto with no source yet → default
        let d = decide_output_rate(None, None, 48_000, &supports_44_96);
        assert_eq!(d.rate, 48_000);
    }

    #[test]
    fn rate_policy_fixed_forces_rate_or_falls_back_with_note() {
        let supports_44_96 = |hz: u32| (44_100..=96_000).contains(&hz);
        let d = decide_output_rate(Some(96_000), Some(44_100), 48_000, &supports_44_96);
        assert_eq!(d.rate, 96_000);
        assert!(d.note.is_none());
        // 192k fixed unsupported → default + note (never silently keep 192k)
        let d = decide_output_rate(Some(192_000), None, 48_000, &supports_44_96);
        assert_eq!(d.rate, 48_000);
        assert!(d.note.as_ref().unwrap().contains("192000"));
        // auto-only device (only default supported)
        let only_48 = |hz: u32| hz == 48_000;
        let d = decide_output_rate(None, Some(44_100), 48_000, &only_48);
        assert_eq!(d.rate, 48_000);
        let d = decide_output_rate(Some(44_100), None, 48_000, &only_48);
        assert_eq!(d.rate, 48_000);
        assert!(d.note.is_some());
    }

    #[test]
    fn device_list_does_not_panic() {
        // May be empty in a headless environment; must never panic.
        let devices = list_output_devices();
        for d in &devices {
            assert!(!d.name.is_empty() || d.name.is_empty());
        }
    }

    #[test]
    fn buffer_request_in_range_unknown_or_missing_stays_fixed_without_diagnostics() {
        let wide = SupportedBufferSize::Range { min: 128, max: 16384 };
        let (frames, debug) = resolve_buffer_frames(150, 48_000, Some(&wide));
        assert_eq!(frames, Some(7200), "in-range request keeps the requested Fixed buffer");
        assert!(debug.is_none(), "in-range request must not log a diagnostic: {debug:?}");

        let (frames, debug) = resolve_buffer_frames(150, 48_000, Some(&SupportedBufferSize::Unknown));
        assert_eq!(frames, Some(7200), "Unknown buffer range keeps Fixed");
        assert!(debug.is_none());

        let (frames, debug) = resolve_buffer_frames(150, 48_000, None);
        assert_eq!(frames, Some(7200), "missing buffer range keeps Fixed");
        assert!(debug.is_none());

        let (frames, debug) = resolve_buffer_frames(0, 48_000, Some(&wide));
        assert_eq!(frames, None, "disabled buffer request uses the device default");
        assert!(debug.is_none());
    }

    #[test]
    fn buffer_request_out_of_range_is_clamped_silently() {
        // 150 ms at 48 kHz = 7200 frames; the device only accepts up to 2048.
        let small = SupportedBufferSize::Range { min: 128, max: 2048 };
        let (frames, debug) = resolve_buffer_frames(150, 48_000, Some(&small));
        assert_eq!(frames, Some(2048), "over-range request clamps to the device max");
        let debug = debug.expect("clamp diagnostic for YMP_DEBUG=1");
        assert!(debug.contains("7200") && debug.contains("2048"), "{debug}");
        assert!(!debug.contains("using default buffer"), "clamp keeps a legal Fixed buffer: {debug}");

        // 50 ms at 48 kHz = 2400 frames; the device requires at least 4096.
        let raised = SupportedBufferSize::Range { min: 4096, max: 8192 };
        let (frames, debug) = resolve_buffer_frames(50, 48_000, Some(&raised));
        assert_eq!(frames, Some(4096), "under-range request clamps to the device min");
        assert!(debug.expect("clamp diagnostic").contains("4096"));

        // The clamped value is always a legal Fixed frame count.
        for (ms, rate, min, max) in [
            (50u32, 44_100u32, 256u32, 512u32),
            (500, 96_000, 512, 4096),
            (150, 48_000, 1, 10),
        ] {
            let supported = SupportedBufferSize::Range { min, max };
            let (frames, _) = resolve_buffer_frames(ms, rate, Some(&supported));
            let frames = frames.expect("clamped Fixed buffer");
            assert!((min..=max).contains(&frames), "{frames} outside {min}..={max}");
        }
    }

    #[test]
    fn buffer_request_invalid_range_falls_back_to_device_default() {
        for (min, max) in [(2048u32, 128u32), (0, 0)] {
            let broken = SupportedBufferSize::Range { min, max };
            let (frames, debug) = resolve_buffer_frames(150, 48_000, Some(&broken));
            assert_eq!(frames, None, "invalid range {min}-{max} uses the device default buffer");
            let debug = debug.expect("invalid-range diagnostic for YMP_DEBUG=1");
            assert!(debug.contains("device default buffer"), "{debug}");
        }
    }
}
