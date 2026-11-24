//! Minimal runtime-loaded PulseAudio ABI bindings.
//!
//! This module deliberately exposes only read-only server introspection and the
//! simple record stream API.  There are no symbols here for loading modules,
//! moving streams, changing defaults, or changing profiles.

use std::cell::UnsafeCell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::time::{Duration, Instant};

use libloading::Library;
use serde::{Deserialize, Serialize};
use vx_core::{VxError, VxResult};

/// PulseAudio sample format `PA_SAMPLE_S16LE` (stable ABI since PulseAudio 0.9).
pub const PA_SAMPLE_S16LE: c_int = 3;
/// PulseAudio stream direction `PA_STREAM_RECORD` (strictly passive read-only capture).
pub const PA_STREAM_RECORD: c_int = 2;
const PA_CONTEXT_READY: c_int = 4;
const PA_CONTEXT_FAILED: c_int = 5;
const PA_CONTEXT_TERMINATED: c_int = 6;
const PA_OPERATION_RUNNING: c_int = 0;
const PA_CHANNELS_MAX: usize = 32;
const QUERY_TIMEOUT: Duration = Duration::from_secs(6);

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

type PaMainloopNew = unsafe extern "C" fn() -> *mut PaMainloop;
type PaMainloopGetApi = unsafe extern "C" fn(*mut PaMainloop) -> *mut PaMainloopApi;
type PaMainloopIterate = unsafe extern "C" fn(*mut PaMainloop, c_int, *mut c_int) -> c_int;
type PaMainloopFree = unsafe extern "C" fn(*mut PaMainloop);
type PaContextNew = unsafe extern "C" fn(*mut PaMainloopApi, *const c_char) -> *mut PaContext;
type PaContextConnect =
    unsafe extern "C" fn(*mut PaContext, *const c_char, c_int, *const c_void) -> c_int;
type PaContextGetState = unsafe extern "C" fn(*const PaContext) -> c_int;
type PaContextDisconnect = unsafe extern "C" fn(*mut PaContext);
type PaContextUnref = unsafe extern "C" fn(*mut PaContext);
type PaContextErrno = unsafe extern "C" fn(*const PaContext) -> c_int;
type PaOperationGetState = unsafe extern "C" fn(*const PaOperation) -> c_int;
type PaOperationCancel = unsafe extern "C" fn(*mut PaOperation);
type PaOperationUnref = unsafe extern "C" fn(*mut PaOperation);
type PaProplistGets = unsafe extern "C" fn(*const PaProplist, *const c_char) -> *const c_char;

type ServerInfoCallback = unsafe extern "C" fn(*mut PaContext, *const PaServerInfo, *mut c_void);
type SourceInfoCallback =
    unsafe extern "C" fn(*mut PaContext, *const PaSourceInfo, c_int, *mut c_void);
type SinkInfoCallback = unsafe extern "C" fn(*mut PaContext, *const PaSinkInfo, c_int, *mut c_void);
type SourceOutputInfoCallback =
    unsafe extern "C" fn(*mut PaContext, *const PaSourceOutputInfo, c_int, *mut c_void);
type SinkInputInfoCallback =
    unsafe extern "C" fn(*mut PaContext, *const PaSinkInputInfo, c_int, *mut c_void);
type GetServerInfo =
    unsafe extern "C" fn(*mut PaContext, ServerInfoCallback, *mut c_void) -> *mut PaOperation;
type GetSourceInfoList =
    unsafe extern "C" fn(*mut PaContext, SourceInfoCallback, *mut c_void) -> *mut PaOperation;
type GetSinkInfoList =
    unsafe extern "C" fn(*mut PaContext, SinkInfoCallback, *mut c_void) -> *mut PaOperation;
type GetSourceOutputInfoList =
    unsafe extern "C" fn(*mut PaContext, SourceOutputInfoCallback, *mut c_void) -> *mut PaOperation;
type GetSinkInputInfoList =
    unsafe extern "C" fn(*mut PaContext, SinkInputInfoCallback, *mut c_void) -> *mut PaOperation;

#[repr(C)]
struct PaMainloop {
    _private: [u8; 0],
}
#[repr(C)]
struct PaMainloopApi {
    _private: [u8; 0],
}
#[repr(C)]
struct PaContext {
    _private: [u8; 0],
}
#[repr(C)]
struct PaOperation {
    _private: [u8; 0],
}
#[repr(C)]
struct PaProplist {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PaChannelMap {
    channels: u8,
    map: [c_int; PA_CHANNELS_MAX],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PaCVolume {
    channels: u8,
    values: [u32; PA_CHANNELS_MAX],
}

#[repr(C)]
struct PaServerInfo {
    user_name: *const c_char,
    host_name: *const c_char,
    server_version: *const c_char,
    server_name: *const c_char,
    sample_spec: PaSampleSpec,
    default_sink_name: *const c_char,
    default_source_name: *const c_char,
    cookie: u32,
    channel_map: PaChannelMap,
}

#[repr(C)]
struct PaSourceInfo {
    name: *const c_char,
    index: u32,
    description: *const c_char,
    sample_spec: PaSampleSpec,
    channel_map: PaChannelMap,
    owner_module: u32,
    volume: PaCVolume,
    mute: c_int,
    monitor_of_sink: u32,
    monitor_of_sink_name: *const c_char,
    latency: u64,
    driver: *const c_char,
    flags: u32,
    proplist: *const PaProplist,
    configured_latency: u64,
    base_volume: u32,
    state: c_int,
    n_volume_steps: u32,
    card: u32,
    n_ports: u32,
    ports: *const *const c_void,
    active_port: *const c_void,
    n_formats: u8,
    formats: *const *const c_void,
}

#[repr(C)]
struct PaSinkInfo {
    name: *const c_char,
    index: u32,
    description: *const c_char,
    sample_spec: PaSampleSpec,
    channel_map: PaChannelMap,
    owner_module: u32,
    volume: PaCVolume,
    mute: c_int,
    monitor_source: u32,
    monitor_source_name: *const c_char,
    latency: u64,
    driver: *const c_char,
    flags: u32,
    proplist: *const PaProplist,
    configured_latency: u64,
    base_volume: u32,
    state: c_int,
    n_volume_steps: u32,
    card: u32,
    n_ports: u32,
    ports: *const *const c_void,
    active_port: *const c_void,
    n_formats: u8,
    formats: *const *const c_void,
}

#[repr(C)]
struct PaSourceOutputInfo {
    index: u32,
    name: *const c_char,
    owner_module: u32,
    client: u32,
    source: u32,
    sample_spec: PaSampleSpec,
    channel_map: PaChannelMap,
    buffer_usec: u64,
    source_usec: u64,
    resample_method: *const c_char,
    driver: *const c_char,
    proplist: *const PaProplist,
    corked: c_int,
    volume: PaCVolume,
    mute: c_int,
    has_volume: c_int,
    volume_writable: c_int,
    format: *const c_void,
}

#[repr(C)]
struct PaSinkInputInfo {
    index: u32,
    name: *const c_char,
    owner_module: u32,
    client: u32,
    sink: u32,
    sample_spec: PaSampleSpec,
    channel_map: PaChannelMap,
    volume: PaCVolume,
    buffer_usec: u64,
    sink_usec: u64,
    resample_method: *const c_char,
    driver: *const c_char,
    mute: c_int,
    proplist: *const PaProplist,
    corked: c_int,
    has_volume: c_int,
    volume_writable: c_int,
    format: *const c_void,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PulseSource {
    pub index: u32,
    pub name: String,
    pub monitor_of_sink_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PulseSink {
    pub index: u32,
    pub name: String,
    pub monitor_source_name: Option<String>,
}

/// A passive view of a PulseAudio/PipeWire-Pulse client stream.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PulseAudioClient {
    pub client_index: u32,
    /// Source index for a source-output, or sink index for a sink-input.
    pub device_index: u32,
    pub stream_name: String,
    pub application_name: Option<String>,
    pub process_binary: Option<String>,
    pub process_id: Option<String>,
    pub corked: bool,
}

/// Native, read-only server/device/stream snapshot from `libpulse.so.0`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PulseSnapshot {
    pub server_name: Option<String>,
    pub server_version: Option<String>,
    pub default_source_name: Option<String>,
    pub default_sink_name: Option<String>,
    pub default_monitor_name: Option<String>,
    pub sources: Vec<PulseSource>,
    pub sinks: Vec<PulseSink>,
    pub source_outputs: Vec<PulseAudioClient>,
    pub sink_inputs: Vec<PulseAudioClient>,
}

/// Diagnostic report confirming native PulseAudio/PipeWire shared libraries and server state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PulseRuntimeProbe {
    pub libpulse_simple_loaded: bool,
    pub libpulse_core_loaded: bool,
    pub libopus_loaded: bool,
    pub server_available: bool,
    pub server_name: Option<String>,
    pub server_version: Option<String>,
    pub default_source_name: Option<String>,
    pub default_sink_name: Option<String>,
    pub default_monitor_name: Option<String>,
    pub available_sources: Vec<String>,
    pub available_sinks: Vec<String>,
    pub active_source_output_clients: Vec<PulseAudioClient>,
    pub active_sink_input_clients: Vec<PulseAudioClient>,
    pub error: Option<String>,
}

impl PulseRuntimeProbe {
    /// Dynamically inspect system libraries and the active server without changing server state.
    pub fn probe() -> Self {
        let libpulse_simple_loaded = unsafe { Library::new("libpulse-simple.so.0") }.is_ok();
        let libpulse_core_loaded = unsafe { Library::new("libpulse.so.0") }.is_ok();
        let libopus_loaded = unsafe { Library::new("libopus.so.0") }.is_ok();
        match query_pulse_snapshot() {
            Ok(snapshot) => Self {
                libpulse_simple_loaded,
                libpulse_core_loaded,
                libopus_loaded,
                server_available: true,
                server_name: snapshot.server_name,
                server_version: snapshot.server_version,
                default_source_name: snapshot.default_source_name,
                default_sink_name: snapshot.default_sink_name,
                default_monitor_name: snapshot.default_monitor_name,
                available_sources: snapshot
                    .sources
                    .into_iter()
                    .map(|source| source.name)
                    .collect(),
                available_sinks: snapshot.sinks.into_iter().map(|sink| sink.name).collect(),
                active_source_output_clients: snapshot
                    .source_outputs
                    .into_iter()
                    .filter(|client| !client.corked)
                    .collect(),
                active_sink_input_clients: snapshot
                    .sink_inputs
                    .into_iter()
                    .filter(|client| !client.corked)
                    .collect(),
                error: None,
            },
            Err(error) => Self {
                libpulse_simple_loaded,
                libpulse_core_loaded,
                libopus_loaded,
                server_available: false,
                server_name: None,
                server_version: None,
                default_source_name: None,
                default_sink_name: None,
                default_monitor_name: None,
                available_sources: Vec::new(),
                available_sinks: Vec::new(),
                active_source_output_clients: Vec::new(),
                active_sink_input_clients: Vec::new(),
                error: Some(error.to_string()),
            },
        }
    }

    /// Returns the live server snapshot or a clear error if runtime libraries/server are absent.
    pub fn inspect() -> VxResult<PulseSnapshot> {
        query_pulse_snapshot()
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
        // SAFETY: Loading standard system SONAME and resolving documented simple-API C symbols.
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
        // SAFETY: pa_strerror returns a static NUL-terminated message for an error value.
        unsafe {
            let ptr = (self.pa_strerror)(code);
            if ptr.is_null() {
                format!("PulseAudio error code {code}")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }

    /// Open an independent passive record stream on one named source.
    pub fn open_record_stream(&self, source: &str, stream_name: &str) -> VxResult<PaSimpleStream> {
        let app_name = CString::new("vxscribe").expect("static string has no NUL");
        let source =
            CString::new(source).map_err(|_| VxError::Audio("source name contains NUL".into()))?;
        let stream_name = CString::new(stream_name)
            .map_err(|_| VxError::Audio("stream name contains NUL".into()))?;
        let sample_spec = PaSampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: 16_000,
            channels: 1,
        };
        // Default record fragsize is ~2 s (pipewire-pulse `pulse.default.frag`); the startup
        // burst it causes runs the wall-clock tick mixer 2 s behind and loses the tail at stop.
        let buffer_attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: 640, // 20 ms of s16le mono at 16 kHz
        };
        let mut error = 0;
        // SAFETY: Arguments match libpulse-simple ABI; direction is strictly PA_STREAM_RECORD.
        let stream = unsafe {
            (self.pa_simple_new)(
                ptr::null(),
                app_name.as_ptr(),
                PA_STREAM_RECORD,
                source.as_ptr(),
                stream_name.as_ptr(),
                &sample_spec,
                ptr::null(),
                &buffer_attr,
                &mut error,
            )
        };
        if stream.is_null() {
            return Err(VxError::Audio(format!(
                "failed to open passive record source '{source:?}': {}",
                self.format_error(error)
            )));
        }
        Ok(PaSimpleStream {
            stream,
            read: self.pa_simple_read,
            free: self.pa_simple_free,
            strerror: self.pa_strerror,
        })
    }
}

/// A stream created only with `PA_STREAM_RECORD`. Move to one owner thread and drop there.
pub struct PaSimpleStream {
    stream: *mut PaSimple,
    read: PaSimpleReadFn,
    free: PaSimpleFreeFn,
    strerror: PaStrerrorFn,
}

// libpulse's simple stream handle is an opaque pointer and all operations are synchronous.  It is
// moved once into its owning reader thread and never accessed concurrently.
unsafe impl Send for PaSimpleStream {}

impl PaSimpleStream {
    /// Read exactly the supplied PCM byte count, blocking until available or disconnected.
    pub fn read(&mut self, bytes: &mut [u8]) -> Result<(), String> {
        let mut error = 0;
        // SAFETY: The buffer is valid and writable for the exact byte count requested.
        let result = unsafe {
            (self.read)(
                self.stream,
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                &mut error,
            )
        };
        if result < 0 {
            // SAFETY: pa_strerror returns a static NUL-terminated string.
            let ptr = unsafe { (self.strerror)(error) };
            let message = if ptr.is_null() {
                format!("PulseAudio error code {error}")
            } else {
                unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
            };
            Err(message)
        } else {
            Ok(())
        }
    }
}

impl Drop for PaSimpleStream {
    fn drop(&mut self) {
        if !self.stream.is_null() {
            // SAFETY: The stream is valid and uniquely owned by this wrapper.
            unsafe { (self.free)(self.stream) };
            self.stream = ptr::null_mut();
        }
    }
}

struct PulseCoreLib {
    _lib: Library,
    mainloop_new: PaMainloopNew,
    mainloop_get_api: PaMainloopGetApi,
    mainloop_iterate: PaMainloopIterate,
    mainloop_free: PaMainloopFree,
    context_new: PaContextNew,
    context_connect: PaContextConnect,
    context_get_state: PaContextGetState,
    context_disconnect: PaContextDisconnect,
    context_unref: PaContextUnref,
    context_errno: PaContextErrno,
    operation_get_state: PaOperationGetState,
    operation_cancel: PaOperationCancel,
    operation_unref: PaOperationUnref,
    proplist_gets: PaProplistGets,
    get_server_info: GetServerInfo,
    get_source_info_list: GetSourceInfoList,
    get_sink_info_list: GetSinkInfoList,
    get_source_output_info_list: GetSourceOutputInfoList,
    get_sink_input_info_list: GetSinkInputInfoList,
    strerror: PaStrerrorFn,
}

impl PulseCoreLib {
    fn load() -> VxResult<Self> {
        // SAFETY: All symbols are resolved from the documented libpulse SONAME and retained with it.
        unsafe {
            let lib = Library::new("libpulse.so.0")
                .map_err(|e| VxError::Detection(format!("failed to dlopen libpulse.so.0: {e}")))?;
            macro_rules! sym {
                ($ty:ty, $name:literal) => {
                    *lib.get::<$ty>(concat!($name, "\0").as_bytes())
                        .map_err(|e| {
                            VxError::Detection(format!("missing libpulse symbol {}: {e}", $name))
                        })?
                };
            }
            Ok(Self {
                mainloop_new: sym!(PaMainloopNew, "pa_mainloop_new"),
                mainloop_get_api: sym!(PaMainloopGetApi, "pa_mainloop_get_api"),
                mainloop_iterate: sym!(PaMainloopIterate, "pa_mainloop_iterate"),
                mainloop_free: sym!(PaMainloopFree, "pa_mainloop_free"),
                context_new: sym!(PaContextNew, "pa_context_new"),
                context_connect: sym!(PaContextConnect, "pa_context_connect"),
                context_get_state: sym!(PaContextGetState, "pa_context_get_state"),
                context_disconnect: sym!(PaContextDisconnect, "pa_context_disconnect"),
                context_unref: sym!(PaContextUnref, "pa_context_unref"),
                context_errno: sym!(PaContextErrno, "pa_context_errno"),
                operation_get_state: sym!(PaOperationGetState, "pa_operation_get_state"),
                operation_cancel: sym!(PaOperationCancel, "pa_operation_cancel"),
                operation_unref: sym!(PaOperationUnref, "pa_operation_unref"),
                proplist_gets: sym!(PaProplistGets, "pa_proplist_gets"),
                get_server_info: sym!(GetServerInfo, "pa_context_get_server_info"),
                get_source_info_list: sym!(GetSourceInfoList, "pa_context_get_source_info_list"),
                get_sink_info_list: sym!(GetSinkInfoList, "pa_context_get_sink_info_list"),
                get_source_output_info_list: sym!(
                    GetSourceOutputInfoList,
                    "pa_context_get_source_output_info_list"
                ),
                get_sink_input_info_list: sym!(
                    GetSinkInputInfoList,
                    "pa_context_get_sink_input_info_list"
                ),
                strerror: sym!(PaStrerrorFn, "pa_strerror"),
                _lib: lib,
            })
        }
    }

    fn format_error(&self, code: c_int) -> String {
        // SAFETY: pa_strerror returns a static NUL-terminated string.
        unsafe {
            let ptr = (self.strerror)(code);
            if ptr.is_null() {
                format!("PulseAudio error code {code}")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }
}

struct PulseQuery<'a> {
    core: &'a PulseCoreLib,
    mainloop: *mut PaMainloop,
    context: *mut PaContext,
    operations: Vec<*mut PaOperation>,
}

impl<'a> PulseQuery<'a> {
    fn connect(core: &'a PulseCoreLib) -> VxResult<Self> {
        // SAFETY: The opaque objects are created and destroyed with their matching libpulse APIs.
        unsafe {
            let mainloop = (core.mainloop_new)();
            if mainloop.is_null() {
                return Err(VxError::Detection("pa_mainloop_new returned null".into()));
            }
            let api = (core.mainloop_get_api)(mainloop);
            if api.is_null() {
                (core.mainloop_free)(mainloop);
                return Err(VxError::Detection(
                    "pa_mainloop_get_api returned null".into(),
                ));
            }
            let app_name = CString::new("vxscribe").expect("static string has no NUL");
            let context = (core.context_new)(api, app_name.as_ptr());
            if context.is_null() {
                (core.mainloop_free)(mainloop);
                return Err(VxError::Detection("pa_context_new returned null".into()));
            }
            if (core.context_connect)(context, ptr::null(), 0, ptr::null()) < 0 {
                let code = (core.context_errno)(context);
                (core.context_unref)(context);
                (core.mainloop_free)(mainloop);
                return Err(VxError::Detection(format!(
                    "PulseAudio server connection failed: {}",
                    core.format_error(code)
                )));
            }
            let mut query = Self {
                core,
                mainloop,
                context,
                operations: Vec::new(),
            };
            query.wait_context_ready()?;
            Ok(query)
        }
    }

    fn wait_context_ready(&mut self) -> VxResult<()> {
        let started = Instant::now();
        loop {
            // SAFETY: The context and mainloop remain alive for this query.
            let state = unsafe { (self.core.context_get_state)(self.context) };
            match state {
                PA_CONTEXT_READY => return Ok(()),
                PA_CONTEXT_FAILED | PA_CONTEXT_TERMINATED => {
                    let code = unsafe { (self.core.context_errno)(self.context) };
                    return Err(VxError::Detection(format!(
                        "PulseAudio context failed to become ready: {}",
                        self.core.format_error(code)
                    )));
                }
                _ => {}
            }
            if started.elapsed() > QUERY_TIMEOUT {
                return Err(VxError::Detection(
                    "timed out connecting to the PulseAudio/PipeWire server".into(),
                ));
            }
            let mut retval = 0;
            // Nonblocking iteration plus a small sleep gives this query a finite timeout.
            let result = unsafe { (self.core.mainloop_iterate)(self.mainloop, 0, &mut retval) };
            if result < 0 {
                return Err(VxError::Detection(
                    "PulseAudio mainloop iteration failed while connecting".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn request(&mut self, op: *mut PaOperation, label: &str) -> VxResult<()> {
        if op.is_null() {
            return Err(VxError::Detection(format!(
                "PulseAudio {label} introspection request returned null"
            )));
        }
        self.operations.push(op);
        Ok(())
    }

    fn wait_operations(&mut self, state: *mut QueryState) -> VxResult<()> {
        let started = Instant::now();
        loop {
            // Never hold a Rust reference into callback state while PulseAudio dispatches callbacks.
            let (done, error) = unsafe {
                let state = &*state;
                (state.done(), state.callback_error.clone())
            };
            if done {
                return error.map_or(Ok(()), |error| Err(VxError::Detection(error)));
            }
            if started.elapsed() > QUERY_TIMEOUT {
                return Err(VxError::Detection(
                    "timed out querying PulseAudio server info and devices".into(),
                ));
            }
            let mut retval = 0;
            // SAFETY: Mainloop remains live. No state-changing Pulse API is called.
            let result = unsafe { (self.core.mainloop_iterate)(self.mainloop, 0, &mut retval) };
            if result < 0 {
                return Err(VxError::Detection(
                    "PulseAudio mainloop iteration failed during introspection".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for PulseQuery<'_> {
    fn drop(&mut self) {
        // SAFETY: Every pointer was obtained from the corresponding live libpulse object.
        unsafe {
            for operation in self.operations.drain(..) {
                if !operation.is_null() {
                    if (self.core.operation_get_state)(operation) == PA_OPERATION_RUNNING {
                        (self.core.operation_cancel)(operation);
                    }
                    (self.core.operation_unref)(operation);
                }
            }
            if !self.context.is_null() {
                (self.core.context_disconnect)(self.context);
                (self.core.context_unref)(self.context);
            }
            if !self.mainloop.is_null() {
                (self.core.mainloop_free)(self.mainloop);
            }
        }
    }
}

#[derive(Default)]
struct QueryState {
    server_done: bool,
    sources_done: bool,
    sinks_done: bool,
    source_outputs_done: bool,
    sink_inputs_done: bool,
    callback_error: Option<String>,
    server_name: Option<String>,
    server_version: Option<String>,
    default_source_name: Option<String>,
    default_sink_name: Option<String>,
    sources: Vec<PulseSource>,
    sinks: Vec<PulseSink>,
    source_outputs: Vec<PulseAudioClient>,
    sink_inputs: Vec<PulseAudioClient>,
    proplist_gets: Option<PaProplistGets>,
}

impl QueryState {
    fn done(&self) -> bool {
        self.server_done
            && self.sources_done
            && self.sinks_done
            && self.source_outputs_done
            && self.sink_inputs_done
    }

    fn snapshot(self) -> PulseSnapshot {
        let default_monitor_name = self.default_sink_name.as_deref().and_then(|sink| {
            self.sinks
                .iter()
                .find(|candidate| candidate.name == sink)
                .and_then(|candidate| candidate.monitor_source_name.clone())
                .or_else(|| {
                    self.sources
                        .iter()
                        .find(|source| source.monitor_of_sink_name.as_deref() == Some(sink))
                        .map(|source| source.name.clone())
                })
                .or_else(|| Some(format!("{sink}.monitor")))
        });
        PulseSnapshot {
            server_name: self.server_name,
            server_version: self.server_version,
            default_source_name: self.default_source_name,
            default_sink_name: self.default_sink_name,
            default_monitor_name,
            sources: self.sources,
            sinks: self.sinks,
            source_outputs: self.source_outputs,
            sink_inputs: self.sink_inputs,
        }
    }
}

fn query_pulse_snapshot() -> VxResult<PulseSnapshot> {
    let core = PulseCoreLib::load()?;
    let mut query = PulseQuery::connect(&core)?;
    let state = UnsafeCell::new(QueryState {
        proplist_gets: Some(core.proplist_gets),
        ..QueryState::default()
    });
    let state_ptr = state.get().cast::<c_void>();
    // SAFETY: Callback userdata points to `state`, which remains on the stack until all callbacks finish.
    unsafe {
        let op = (core.get_server_info)(query.context, server_info_callback, state_ptr);
        query.request(op, "server info")?;
        let op = (core.get_source_info_list)(query.context, source_info_callback, state_ptr);
        query.request(op, "source list")?;
        let op = (core.get_sink_info_list)(query.context, sink_info_callback, state_ptr);
        query.request(op, "sink list")?;
        let op = (core.get_source_output_info_list)(
            query.context,
            source_output_info_callback,
            state_ptr,
        );
        query.request(op, "source output list")?;
        let op =
            (core.get_sink_input_info_list)(query.context, sink_input_info_callback, state_ptr);
        query.request(op, "sink input list")?;
    }
    query.wait_operations(state.get())?;
    // All operations are complete; no callback can run after this point.
    Ok(state.into_inner().snapshot())
}

unsafe fn optional_string(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        None
    } else {
        // SAFETY: PulseAudio documents these fields as borrowed NUL-terminated UTF-8 strings.
        Some(
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

unsafe fn proplist_value(
    gets: PaProplistGets,
    proplist: *const PaProplist,
    key: &'static [u8],
) -> Option<String> {
    if proplist.is_null() {
        return None;
    }
    // SAFETY: The proplist belongs to the callback and key is a NUL-terminated static string.
    let value = unsafe { gets(proplist, key.as_ptr().cast()) };
    unsafe { optional_string(value) }
}

fn callback_state<'a>(userdata: *mut c_void) -> Option<&'a mut QueryState> {
    if userdata.is_null() {
        None
    } else {
        // SAFETY: query_pulse_snapshot keeps one uniquely borrowed QueryState alive through dispatch.
        Some(unsafe { &mut *userdata.cast::<QueryState>() })
    }
}

unsafe extern "C" fn server_info_callback(
    _context: *mut PaContext,
    info: *const PaServerInfo,
    userdata: *mut c_void,
) {
    if let Some(state) = callback_state(userdata) {
        if info.is_null() {
            state
                .callback_error
                .get_or_insert_with(|| "PulseAudio server info callback returned no data".into());
        } else {
            // SAFETY: libpulse supplies a live pa_server_info object for the duration of this callback.
            let info = unsafe { &*info };
            state.server_name = unsafe { optional_string(info.server_name) };
            state.server_version = unsafe { optional_string(info.server_version) };
            state.default_source_name = unsafe { optional_string(info.default_source_name) };
            state.default_sink_name = unsafe { optional_string(info.default_sink_name) };
        }
        state.server_done = true;
    }
}

unsafe extern "C" fn source_info_callback(
    _context: *mut PaContext,
    info: *const PaSourceInfo,
    eol: c_int,
    userdata: *mut c_void,
) {
    if let Some(state) = callback_state(userdata) {
        if eol < 0 {
            state
                .callback_error
                .get_or_insert_with(|| "PulseAudio source list callback failed".into());
        } else if !info.is_null() {
            // SAFETY: libpulse supplies a live pa_source_info object for the duration of this callback.
            let info = unsafe { &*info };
            if let Some(name) = unsafe { optional_string(info.name) } {
                state.sources.push(PulseSource {
                    index: info.index,
                    name,
                    monitor_of_sink_name: unsafe { optional_string(info.monitor_of_sink_name) },
                });
            }
        }
        if eol != 0 {
            state.sources_done = true;
        }
    }
}

unsafe extern "C" fn sink_info_callback(
    _context: *mut PaContext,
    info: *const PaSinkInfo,
    eol: c_int,
    userdata: *mut c_void,
) {
    if let Some(state) = callback_state(userdata) {
        if eol < 0 {
            state
                .callback_error
                .get_or_insert_with(|| "PulseAudio sink list callback failed".into());
        } else if !info.is_null() {
            // SAFETY: libpulse supplies a live pa_sink_info object for the duration of this callback.
            let info = unsafe { &*info };
            if let Some(name) = unsafe { optional_string(info.name) } {
                state.sinks.push(PulseSink {
                    index: info.index,
                    name,
                    monitor_source_name: unsafe { optional_string(info.monitor_source_name) },
                });
            }
        }
        if eol != 0 {
            state.sinks_done = true;
        }
    }
}

unsafe fn audio_client(
    state: &QueryState,
    client: u32,
    device_index: u32,
    name: *const c_char,
    proplist: *const PaProplist,
    corked: c_int,
) -> Option<PulseAudioClient> {
    let gets = state.proplist_gets?;
    let stream_name =
        unsafe { optional_string(name) }.unwrap_or_else(|| "Unknown audio stream".into());
    Some(PulseAudioClient {
        client_index: client,
        device_index,
        stream_name,
        application_name: unsafe { proplist_value(gets, proplist, b"application.name\0") },
        process_binary: unsafe { proplist_value(gets, proplist, b"application.process.binary\0") },
        process_id: unsafe { proplist_value(gets, proplist, b"application.process.id\0") },
        corked: corked != 0,
    })
}

unsafe extern "C" fn source_output_info_callback(
    _context: *mut PaContext,
    info: *const PaSourceOutputInfo,
    eol: c_int,
    userdata: *mut c_void,
) {
    if let Some(state) = callback_state(userdata) {
        if eol < 0 {
            state
                .callback_error
                .get_or_insert_with(|| "PulseAudio source output list callback failed".into());
        } else if !info.is_null() {
            // SAFETY: libpulse supplies a live pa_source_output_info object for the duration of this callback.
            let info = unsafe { &*info };
            if let Some(client) = unsafe {
                audio_client(
                    state,
                    info.client,
                    info.source,
                    info.name,
                    info.proplist,
                    info.corked,
                )
            } {
                state.source_outputs.push(client);
            }
        }
        if eol != 0 {
            state.source_outputs_done = true;
        }
    }
}

unsafe extern "C" fn sink_input_info_callback(
    _context: *mut PaContext,
    info: *const PaSinkInputInfo,
    eol: c_int,
    userdata: *mut c_void,
) {
    if let Some(state) = callback_state(userdata) {
        if eol < 0 {
            state
                .callback_error
                .get_or_insert_with(|| "PulseAudio sink input list callback failed".into());
        } else if !info.is_null() {
            // SAFETY: libpulse supplies a live pa_sink_input_info object for the duration of this callback.
            let info = unsafe { &*info };
            if let Some(client) = unsafe {
                audio_client(
                    state,
                    info.client,
                    info.sink,
                    info.name,
                    info.proplist,
                    info.corked,
                )
            } {
                state.sink_inputs.push(client);
            }
        }
        if eol != 0 {
            state.sink_inputs_done = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_probe_reports_library_and_server_state_without_mutation() {
        let probe = PulseRuntimeProbe::probe();
        assert!(
            probe.libpulse_core_loaded,
            "libpulse.so.0 must be discoverable on this test host"
        );
        if probe.server_available {
            assert!(
                probe
                    .default_source_name
                    .as_ref()
                    .is_some_and(|name| !name.is_empty())
            );
            assert!(
                probe
                    .default_sink_name
                    .as_ref()
                    .is_some_and(|name| !name.is_empty())
            );
        } else {
            assert!(probe.error.is_some());
        }
    }
}
