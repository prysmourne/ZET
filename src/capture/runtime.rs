//! Load GStreamer's stable C ABI. Windows ships a private runtime. Linux uses
//! distro plugins including PipeWire, PulseAudio and VA-API. Video-only viewing
//! using H.264 works without GStreamer; H.265 playback uses the system decoder registry.
use libloading::Library;
#[cfg(windows)]
#[path = "gst_adapter.rs"]
mod adapter;
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr::{self, NonNull},
    sync::OnceLock,
};

pub(crate) type Obj = *mut c_void;
#[repr(C)]
pub(crate) struct Error {
    domain: u32,
    code: c_int,
    message: *mut c_char,
}

// Public GstMiniObject and GstBuffer layouts in gstminiobject.h/gstbuffer.h.
// GST_BUFFER_PTS is a C macro; its prefix is part of the GStreamer 1.x ABI.
#[repr(C)]
struct MiniObject {
    ty: usize,
    refcount: i32,
    lockstate: i32,
    flags: u32,
    copy: Obj,
    dispose: Obj,
    free: Obj,
    private_uint: u32,
    private_ptr: Obj,
}
#[repr(C)]
pub(crate) struct Buffer {
    mini: MiniObject,
    pool: Obj,
    pub pts: u64,
}
#[cfg(all(windows, feature = "qa"))]
impl Buffer {
    pub fn ends_picture(&self) -> bool {
        // GST_VIDEO_BUFFER_FLAG_MARKER = GST_MINI_OBJECT_FLAG_LAST << 5.
        self.mini.flags & (1 << 9) != 0
    }
}
#[repr(C)]
pub(crate) struct Message {
    mini: MiniObject,
    pub kind: c_int,
}

type Probe = unsafe extern "C" fn(Obj, Obj, Obj) -> c_int;
type Notify = unsafe extern "C" fn(Obj);

pub(crate) struct Object {
    pub api: &'static Api,
    ptr: NonNull<std::ffi::c_void>,
}
impl Object {
    pub fn new(api: &'static Api, ptr: Obj) -> Option<Self> {
        Some(Self {
            api,
            ptr: NonNull::new(ptr)?,
        })
    }
    pub fn parse(api: &'static Api, description: String) -> Result<Self, String> {
        let description = CString::new(description).map_err(|e| e.to_string())?;
        let mut error = ptr::null_mut();
        let pipeline = Self::new(api, unsafe {
            (api.gst_parse_launch)(description.as_ptr(), &mut error)
        });
        if !error.is_null() {
            return Err(api.error(error, "Could not create the media pipeline."));
        }
        pipeline.ok_or_else(|| "GStreamer did not create a media pipeline.".into())
    }
    pub fn raw(&self) -> Obj {
        self.ptr.as_ptr()
    }
    pub fn named(&self, name: &CStr) -> Result<Self, String> {
        Self::new(self.api, unsafe {
            (self.api.gst_bin_get_by_name)(self.raw(), name.as_ptr())
        })
        .ok_or_else(|| "The GStreamer pipeline is missing an element.".into())
    }
    pub fn check_bus(&self, error: &str, eos: &str) -> Result<(), String> {
        let api = self.api;
        let msg = unsafe { (api.gst_bus_timed_pop_filtered)(self.raw(), 0, 3) }; // EOS | ERROR
        if msg.is_null() {
            return Ok(());
        }
        let reason = unsafe {
            let result = if (*msg).kind == 2 {
                let mut e = ptr::null_mut();
                (api.gst_message_parse_error)(msg, &mut e, ptr::null_mut());
                api.error(e, error)
            } else {
                eos.to_owned()
            };
            (api.gst_mini_object_unref)(msg.cast());
            result
        };
        Err(reason)
    }
    pub fn pad(&self) -> Result<Self, String> {
        self.pad_named(c"src")
    }
    pub fn pad_named(&self, name: &CStr) -> Result<Self, String> {
        Self::new(self.api, unsafe {
            (self.api.gst_element_get_static_pad)(self.raw(), name.as_ptr())
        })
        .ok_or_else(|| {
            format!(
                "The GStreamer element is missing the {} pad.",
                name.to_string_lossy()
            )
        })
    }
}
impl Drop for Object {
    fn drop(&mut self) {
        unsafe { (self.api.gst_object_unref)(self.raw()) }
    }
}

struct Libs {
    core: Library,
    app: Library,
    video: Library,
    glib: Library,
    gobject: Library,
}

#[cfg(windows)]
struct CaptureCounters<'a> {
    api: &'a Api,
    fields: NonNull<c_void>,
}

#[cfg(windows)]
impl CaptureCounters<'_> {
    fn read(&self, name: &CStr) -> Option<u64> {
        let mut value = 0;
        (unsafe {
            (self.api.gst_structure_get_uint64)(self.fields.as_ptr(), name.as_ptr(), &mut value)
        } != 0)
            .then_some(value)
    }
}

#[cfg(windows)]
impl Drop for CaptureCounters<'_> {
    fn drop(&mut self) {
        // g_object_get copies the boxed GstStructure for the caller.
        unsafe { (self.api.gst_structure_free)(self.fields.as_ptr()) }
    }
}

macro_rules! functions {
    ($( $(#[$attr:meta])* $lib:ident $name:ident ( $( $arg:ty ),* ) -> $ret:ty; )+) => {
        pub(crate) struct Api {
            $( $(#[$attr])* pub $name: unsafe extern "C" fn($( $arg ),*) -> $ret,)+
            _libs: Libs,
        }
        impl Api {
            unsafe fn bind(libs: Libs) -> Result<Self,String> {
                // Every symbol uses its signature from the public 1.x headers.
                // Libraries remain owned by Api as long as any pointer is used.
                Ok(Self {
                    $( $(#[$attr])* $name: *unsafe { libs.$lib.get(concat!(stringify!($name), "\0").as_bytes()) }
                        .map_err(|e| format!("Missing GStreamer symbol: {e}"))?,)+
                    _libs:libs
                })
            }
        }
    }
}

functions! {
    core gst_init_check(*mut c_int,*mut *mut *mut c_char,*mut *mut Error) -> c_int;
    #[cfg(windows)] core gst_registry_fork_set_enabled(c_int) -> ();
    core gst_parse_launch(*const c_char,*mut *mut Error) -> Obj;
    core gst_element_factory_find(*const c_char) -> Obj;
    core gst_bin_get_by_name(Obj,*const c_char) -> Obj;
    core gst_element_set_state(Obj,c_int) -> c_int;
    core gst_element_get_bus(Obj) -> Obj;
    core gst_bus_timed_pop_filtered(Obj,u64,u32) -> *mut Message;
    core gst_message_parse_error(*mut Message,*mut *mut Error,*mut *mut c_char) -> ();
    core gst_element_get_current_running_time(Obj) -> u64;
    core gst_element_get_static_pad(Obj,*const c_char) -> Obj;
    core gst_pad_add_probe(Obj,u32,Probe,Obj,Notify) -> std::ffi::c_ulong;
    core gst_pad_probe_info_get_buffer(Obj) -> *mut Buffer;
    core gst_pad_get_parent_element(Obj) -> Obj;
    core gst_event_parse_segment(Obj,*mut Obj) -> ();
    core gst_segment_copy(Obj) -> Obj;
    core gst_segment_free(Obj) -> ();
    core gst_pad_probe_info_get_event(Obj) -> Obj;
    core gst_event_has_name(Obj,*const c_char) -> c_int;
    core gst_event_parse_caps(Obj,*mut Obj) -> ();
    core gst_pad_send_event(Obj,Obj) -> c_int;
    #[cfg(target_os="linux")] core gst_buffer_new_wrapped_full(u32,Obj,usize,usize,usize,Obj,Notify) -> *mut Buffer;
    core gst_buffer_new_allocate(Obj,usize,Obj) -> *mut Buffer;
    core gst_buffer_fill(*mut Buffer,usize,*const u8,usize) -> usize;
    core gst_buffer_get_size(*mut Buffer) -> usize;
    core gst_buffer_extract(*mut Buffer,usize,*mut u8,usize) -> usize;
    core gst_sample_get_buffer(Obj) -> *mut Buffer;
    core gst_sample_get_caps(Obj) -> Obj;
    core gst_sample_get_segment(Obj) -> Obj;
    core gst_segment_to_running_time(Obj,c_int,u64) -> u64;
    core gst_caps_get_structure(Obj,u32) -> Obj;
    core gst_structure_get_int(Obj,*const c_char,*mut c_int) -> c_int;
    #[cfg(windows)] core gst_structure_get_uint(Obj,*const c_char,*mut u32) -> c_int;
    #[cfg(windows)] core gst_structure_get_uint64(Obj,*const c_char,*mut u64) -> c_int;
    #[cfg(windows)] core gst_structure_free(Obj) -> ();
    core gst_structure_get_fraction(Obj,*const c_char,*mut c_int,*mut c_int) -> c_int;
    core gst_util_set_object_arg(Obj,*const c_char,*const c_char) -> ();
    core gst_object_unref(Obj) -> ();
    core gst_mini_object_unref(Obj) -> ();
    core gst_caps_from_string(*const c_char) -> Obj;
    core gst_element_factory_list_get_elements(u64,c_int) -> Obj;
    core gst_element_factory_list_filter(Obj,Obj,c_int,c_int) -> Obj;
    core gst_plugin_feature_list_free(Obj) -> ();
    core gst_object_get_name(Obj) -> *mut c_char;
    video gst_video_info_from_caps(Obj,Obj) -> c_int;
    video gst_video_frame_map(Obj,Obj,*mut Buffer,c_int) -> c_int;
    video gst_video_frame_unmap(Obj) -> ();
    // GstAppSink::new-sample uses (GstAppSink*, gpointer) -> GstFlowReturn.
    gobject g_signal_connect_data(Obj,*const c_char,unsafe extern "C" fn(Obj,Obj)->c_int,Obj,Option<unsafe extern "C" fn(Obj,Obj)>,c_int) -> std::ffi::c_ulong;
    app gst_app_sink_try_pull_sample(Obj,u64) -> Obj;
    app gst_app_src_push_buffer(Obj,*mut Buffer) -> c_int;
    video gst_video_event_new_upstream_force_key_unit(u64,c_int,u32) -> Obj;
    glib g_error_free(*mut Error) -> ();
    glib g_free(Obj) -> ();
    #[cfg(windows)] gobject g_object_class_find_property(Obj,*const c_char) -> Obj;
    #[cfg(windows)] core gst_query_new_context(*const c_char) -> Obj;
    #[cfg(windows)] core gst_pad_query(Obj,Obj) -> c_int;
    #[cfg(windows)] core gst_query_parse_context(Obj,*mut Obj) -> ();
    #[cfg(windows)] core gst_context_get_structure(Obj) -> Obj;
    #[cfg(windows)] core gst_structure_get_int64(Obj,*const c_char,*mut i64) -> c_int;
    #[cfg(windows)] core gst_structure_get_boolean(Obj,*const c_char,*mut c_int) -> c_int;
    #[cfg(windows)] core gst_structure_get_string(Obj,*const c_char) -> *const c_char;
}

impl Api {
    /// GstQueue::overrun has a void return, unlike GstAppSink::new-sample.
    pub unsafe fn connect_queue_overrun(
        &self,
        queue: Obj,
        callback: unsafe extern "C" fn(Obj, Obj),
        data: Obj,
        release: unsafe extern "C" fn(Obj, Obj),
    ) -> Result<(), String> {
        type Connect = unsafe extern "C" fn(
            Obj,
            *const c_char,
            unsafe extern "C" fn(Obj, Obj),
            Obj,
            unsafe extern "C" fn(Obj, Obj),
            c_int,
        ) -> std::ffi::c_ulong;
        let connect = unsafe {
            self._libs
                .gobject
                .get::<Connect>(b"g_signal_connect_data\0")
        }
        .map_err(|e| e.to_string())?;
        let id = unsafe { connect(queue, c"overrun".as_ptr(), callback, data, release, 0) };
        if id == 0 {
            return Err("Could not observe capture queue overruns.".into());
        }
        Ok(())
    }

    #[cfg(windows)]
    pub fn capture_stats_active(&self, source: Obj, property: &CStr) -> bool {
        self.has_property(source, property) && self.capture_counters(source, property).is_some()
    }

    #[cfg(windows)]
    pub fn has_property(&self, object: Obj, property: &CStr) -> bool {
        // GTypeInstance starts with its GTypeClass pointer (G_OBJECT_GET_CLASS).
        let class = unsafe { *object.cast::<Obj>() };
        !unsafe { (self.g_object_class_find_property)(class, property.as_ptr()) }.is_null()
    }

    #[cfg(windows)]
    pub fn dxgi_startup(&self, source: Obj) -> Option<String> {
        use std::fmt::Write;
        let property = c"dxgi-capture-stats";
        if !self.has_property(source, property) {
            return None;
        }
        let snapshot = self.capture_counters(source, property)?;
        let fields = snapshot.fields.as_ptr();
        let stage = unsafe { (self.gst_structure_get_string)(fields, c"capture-stage".as_ptr()) };
        let stage = NonNull::new(stage.cast_mut())?;
        let stage = unsafe { CStr::from_ptr(stage.as_ptr()) }.to_str().ok()?;
        let uint = |key: &CStr| {
            let mut value = 0;
            (unsafe { (self.gst_structure_get_uint)(fields, key.as_ptr(), &mut value) } != 0)
                .then_some(value)
        };
        let attempts = uint(c"acquire-attempts")?;
        let unseeded = uint(c"unseeded-polls")?;
        let retries = uint(c"capture-retries")?;
        let mut message = format!(
            "DXGI stage {stage} ({attempts} acquisition attempts, {unseeded} polls awaiting the first image, {retries} capture retries)."
        );
        if let Some(hr) = uint(c"last-acquire-hr") {
            let _ = write!(message, " AcquireNextFrame HRESULT=0x{hr:08X}.");
        }
        Some(message)
    }

    #[cfg(windows)]
    fn capture_counters(&self, source: Obj, property: &CStr) -> Option<CaptureCounters<'_>> {
        type Get = unsafe extern "C" fn(Obj, *const c_char, ...);
        let get = unsafe { self._libs.gobject.get::<Get>(b"g_object_get\0").ok()? };
        let mut fields: Obj = ptr::null_mut();
        unsafe {
            get(
                source,
                property.as_ptr(),
                &mut fields,
                ptr::null::<c_char>(),
            )
        };
        Some(CaptureCounters {
            api: self,
            fields: NonNull::new(fields)?,
        })
    }

    #[cfg(windows)]
    pub fn wgc_stats(&self, source: Obj) -> Option<super::WgcStats> {
        let counters = self.capture_counters(source, c"wgc-capture-stats")?;
        Some(super::WgcStats {
            arrivals: counters.read(c"arrivals")?,
            frames: counters.read(c"frames")?,
            superseded: counters.read(c"superseded")?,
            clock_us: counters.read(c"clock-us")?,
            pool_us: counters.read(c"pool-us")?,
            wait_us: counters.read(c"wait-us")?,
            device_lock_us: counters.read(c"device-lock-us")?,
            copy_submit_us: counters.read(c"copy-submit-us")?,
            frame_age_us: counters.read(c"frame-age-us")?,
            age_samples: counters.read(c"age-samples")?,
        })
    }

    #[cfg(windows)]
    pub fn dxgi_stats(&self, source: Obj) -> Option<(super::DxgiStats, Option<bool>)> {
        let counters = self.capture_counters(source, c"dxgi-capture-stats")?;
        let mut active = 0;
        let event_active = (unsafe {
            (self.gst_structure_get_boolean)(
                counters.fields.as_ptr(),
                c"event-active".as_ptr(),
                &mut active,
            )
        } != 0)
            .then_some(active != 0);
        let counts = super::DxgiStats {
            frames: counters.read(c"frames")?,
            desktop_frames: counters.read(c"desktop-frames")?,
            cursor_only_frames: counters.read(c"cursor-only-frames")?,
            repeated_frames: counters.read(c"repeated-frames")?,
            timeouts: counters.read(c"timeouts")?,
            acquired_desktop_frames: counters.read(c"acquired-desktop-frames")?,
            accumulated_frames: counters.read(c"accumulated-frames")?,
            coalesced_frames: counters.read(c"coalesced-frames")?,
            protected_masked_frames: counters.read(c"protected-masked-frames")?,
        };
        Some((counts, event_active))
    }

    #[cfg(windows)]
    pub fn wgc_high_rate_active(&self, source: Obj) -> Option<bool> {
        // A developer using a stock GStreamer runtime has no such property.
        let property = c"wgc-high-rate-active";
        if !self.has_property(source, property) {
            return None;
        }
        type Get = unsafe extern "C" fn(Obj, *const c_char, ...);
        let get = unsafe { self._libs.gobject.get::<Get>(b"g_object_get\0").ok()? };
        let mut active: c_int = 0;
        unsafe {
            get(
                source,
                property.as_ptr(),
                &mut active,
                ptr::null::<c_char>(),
            )
        };
        Some(active != 0)
    }

    #[cfg(windows)]
    pub fn set_capture_device(&self, source: Obj, path: &CStr) -> Result<(), String> {
        // Pass the exact opaque MF symbolic link to GObject. Shell/pipeline
        // escaping would change backslashes in valid Windows device paths.
        type Set = unsafe extern "C" fn(Obj, *const c_char, ...);
        let set = unsafe { self._libs.gobject.get::<Set>(b"g_object_set\0") }
            .map_err(|e| e.to_string())?;
        unsafe {
            set(
                source,
                c"device-path".as_ptr(),
                path.as_ptr(),
                ptr::null::<c_char>(),
            )
        };
        Ok(())
    }

    fn initialize() -> Result<Self, String> {
        let libs = libraries()?;
        let api = unsafe { Api::bind(libs)? };
        let mut error = ptr::null_mut();
        // The bundled scanner would be a separate process without the
        // app's DLL search path. Register the private plugins in-process.
        #[cfg(windows)]
        unsafe {
            (api.gst_registry_fork_set_enabled)(0)
        };
        if unsafe { (api.gst_init_check)(ptr::null_mut(), ptr::null_mut(), &mut error) } == 0 {
            return Err(api.error(error, "Could not start GStreamer."));
        }
        Ok(api)
    }

    pub fn get() -> Result<&'static Self, String> {
        static INSTANCE: OnceLock<Result<Api, String>> = OnceLock::new();
        INSTANCE
            .get_or_init(Self::initialize)
            .as_ref()
            .map_err(Clone::clone)
    }

    pub fn error(&self, error: *mut Error, context: &str) -> String {
        if error.is_null() {
            return context.into();
        }
        unsafe {
            let detail = CStr::from_ptr((*error).message).to_string_lossy();
            let message = if detail.is_empty() {
                context.to_owned()
            } else {
                format!("{context} {detail}")
            };
            (self.g_error_free)(error);
            message
        }
    }
}

#[cfg(target_os = "linux")]
fn libraries() -> Result<Libs, String> {
    // The SONAME refers to the stable 1.x ABI. No current-directory search.
    let load = |name: &str| {
        unsafe { Library::new(name) }
            .map_err(|e| format!("Install GStreamer and its base, good and bad plugin sets: {e}"))
    };
    Ok(Libs {
        core: load("libgstreamer-1.0.so.0")?,
        app: load("libgstapp-1.0.so.0")?,
        video: load("libgstvideo-1.0.so.0")?,
        glib: load("libglib-2.0.so.0")?,
        gobject: load("libgobject-2.0.so.0")?,
    })
}

#[cfg(windows)]
fn libraries() -> Result<Libs, String> {
    use std::{os::windows::ffi::OsStrExt, path::PathBuf};
    use windows_sys::Win32::System::LibraryLoader::{
        AddDllDirectory, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        SetDefaultDllDirectories,
    };
    let bundled = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .parent()
        .ok_or("Could not locate the Zet installation folder.")?
        .join("gstreamer/bin");
    let bin = if bundled.join("gstreamer-1.0-0.dll").is_file() {
        bundled
    } else {
        std::env::var_os("GSTREAMER_1_0_ROOT_MSVC_X86_64")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|p| p.join("bin"))
            .ok_or("Extract the entire Zet archive so the gstreamer folder is next to Zet.exe.")?
    };
    let wide: Vec<u16> = bin.as_os_str().encode_wide().chain(Some(0)).collect();
    // GModule opens the encoder/capture plugin DLLs later. Register exactly
    // their known dependency directory; do not search the working directory.
    let flags = LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;
    if unsafe { SetDefaultDllDirectories(flags) } == 0
        || unsafe { AddDllDirectory(wide.as_ptr()) }.is_null()
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let load = |name: &str| {
        unsafe {
            libloading::os::windows::Library::load_with_flags(
                bin.join(name),
                flags | LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            )
        }
        .map(Into::into)
        .map_err(|e| format!("Could not load the GStreamer library {name}: {e}. Check the gstreamer folder next to Zet.exe and make sure the Microsoft Visual C++ Redistributable (x64) is installed."))
    };
    Ok(Libs {
        core: load("gstreamer-1.0-0.dll")?,
        app: load("gstapp-1.0-0.dll")?,
        video: load("gstvideo-1.0-0.dll")?,
        glib: load("glib-2.0-0.dll")?,
        gobject: load("gobject-2.0-0.dll")?,
    })
}
