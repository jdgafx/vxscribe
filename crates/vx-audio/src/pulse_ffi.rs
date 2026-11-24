use std::ffi::{CStr, c_char, c_int, c_void};

use libloading::Library;
use vx_core::{VxError, VxResult};

/// PulseAudio sample format `PA_SAMPLE_S16LE` (stable ABI since PulseAudio 0.9).
pub const PA_SAMPLE_S16LE: c_int = 3;
/// PulseAudio stream direction `PA_STREAM_RECORD` (strictly passive read-only capture).
pub const PA_STREAM_RECORD: c_int = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PaSampleSpec {
    pub format: c_int,
    pub rate: u32,
    pub channels: u8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PaBufferAttr {
    pub maxlength: u32,
    pub tlength: u32,
    pub prebuf: u32,
    pub minreq: u32,
    pub fragsize: u32,
}

#[repr(C)]
pub struct PaSimple {
    _private: [u8; 0],
}

pub type PaSimpleNewFn = unsafe extern "C" fn(
    server: *const c_char,
    name: *const c_char,
    dir: c_int,
    dev: *const c_char,
    stream_name: *const c_char,
    ss: *const PaSampleSpec,
    map: *const c_void,
    attr: *const PaBufferAttr,
    error: *mut c_int,
) -> *mut PaSimple;

pub type PaSimpleReadFn = unsafe extern "C" fn(
    s: *mut PaSimple,
    data: *mut c_void,
    bytes: usize,
    error: *mut c_int,
) -> c_int;

pub type PaSimpleFreeFn = unsafe extern "C" fn(s: *mut PaSimple);
pub type PaStrerrorFn = unsafe extern "C" fn(error: c_int) -> *const c_char;

/// Diagnostic report confirming native PulseAudio/PipeWire shared libraries are loadable in-process.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PulseRuntimeProbe {
    pub libpulse_simple_loaded: bool,
    pub libpulse_core_loaded: bool,
    pub libopus_loaded: bool,
}

impl PulseRuntimeProbe {
    /// Dynamically probe `libpulse-simple.so.0`, `libpulse.so.0`, and optional `libopus.so.0`
    /// via `dlopen` without touching or mutating any PipeWire/PulseAudio state.
    pub fn probe() -> Self {
        let libpulse_simple_loaded = unsafe { Library::new("libpulse-simple.so.0") }.is_ok();
        let libpulse_core_loaded = unsafe { Library::new("libpulse.so.0") }.is_ok();
        let libopus_loaded = unsafe { Library::new("libopus.so.0") }.is_ok();
        Self {
            libpulse_simple_loaded,
            libpulse_core_loaded,
            libopus_loaded,
        }
    }
}

/// Loaded handle to `libpulse-simple.so.0` for passive read-only PCM recording.
pub struct PulseSimpleLib {
    _lib: Library,
    pub pa_simple_new: PaSimpleNewFn,
    pub pa_simple_read: PaSimpleReadFn,
    pub pa_simple_free: PaSimpleFreeFn,
    pub pa_strerror: PaStrerrorFn,
}

impl PulseSimpleLib {
    /// Load `libpulse-simple.so.0` at runtime; fails closed if unavailable.
    pub fn load() -> VxResult<Self> {
        // SAFETY: Loading standard system shared library by SONAME and resolving documented C ABI symbols.
        unsafe {
            let lib = Library::new("libpulse-simple.so.0").map_err(|e| {
                VxError::Audio(format!(
                    "failed to dlopen libpulse-simple.so.0 (PipeWire-Pulse/PulseAudio runtime required): {e}"
                ))
            })?;
            let pa_simple_new = *lib
                .get::<PaSimpleNewFn>(b"pa_simple_new\0")
                .map_err(|e| VxError::Audio(format!("missing symbol pa_simple_new: {e}")))?;
            let pa_simple_read = *lib
                .get::<PaSimpleReadFn>(b"pa_simple_read\0")
                .map_err(|e| VxError::Audio(format!("missing symbol pa_simple_read: {e}")))?;
            let pa_simple_free = *lib
                .get::<PaSimpleFreeFn>(b"pa_simple_free\0")
                .map_err(|e| VxError::Audio(format!("missing symbol pa_simple_free: {e}")))?;
            let pa_strerror = *lib
                .get::<PaStrerrorFn>(b"pa_strerror\0")
                .map_err(|e| VxError::Audio(format!("missing symbol pa_strerror: {e}")))?;

            Ok(Self {
                _lib: lib,
                pa_simple_new,
                pa_simple_read,
                pa_simple_free,
                pa_strerror,
            })
        }
    }

    pub fn format_error(&self, code: c_int) -> String {
        // SAFETY: `pa_strerror` returns a static NUL-terminated string pointer for any error code.
        unsafe {
            let ptr = (self.pa_strerror)(code);
            if ptr.is_null() {
                format!("PulseAudio error code {code}")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }
}
