//! One owner of the Cocoa window. Objective-C keeps callback context valid until
//! destroy returns. Frames move into a bounded queue and are submitted by one
//! thread, because a submission can wait for a decode slot.
use std::{
    ffi::{CStr, CString, c_char, c_void},
    ptr::NonNull,
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread,
};
use tokio::sync::{mpsc, watch};

use super::{Event, EventSender, FrameQueue, PlayerStats};
use crate::video_codec::VideoCodec;

unsafe extern "C" {
    fn nuv_player_create(
        ctx: *mut c_void,
        event: extern "C" fn(*mut c_void, i32, *const c_char, *const c_char),
        show_on_first_frame: bool,
        host_name: *const c_char,
        hevc: bool,
    ) -> *mut c_void;
    fn nuv_player_supports_hevc() -> bool;
    fn nuv_player_supports_metalfx() -> bool;
    fn nuv_player_supports_frame_generation() -> bool;
    fn nuv_player_set_frame_generation(p: *mut c_void, enabled: bool);
    fn nuv_player_set_metalfx(p: *mut c_void, enabled: bool);
    fn nuv_player_set_vsync(p: *mut c_void, enabled: bool);
    fn nuv_player_submit(p: *mut c_void, data: *const u8, len: usize, stamp: u32) -> i32;
    fn nuv_player_prepare(p: *mut c_void, data: *const u8, len: usize);
    fn nuv_player_set_control(p: *mut c_void, grant: *const c_char);
    fn nuv_player_set_debug_info(p: *mut c_void, text: *const u8, length: usize);
    fn nuv_player_timed_stats(p: *mut c_void, out: *mut PlayerStats);
    fn nuv_player_destroy(p: *mut c_void);
}

struct Bridge {
    events: Arc<EventSender>,
    stop: watch::Sender<Option<String>>,
}

fn stop_once(stop: &watch::Sender<Option<String>>, reason: String) {
    stop.send_if_modified(|old| {
        if old.is_some() {
            return false;
        }
        *old = Some(reason);
        true
    });
}

extern "C" fn callback(context: *mut c_void, kind: i32, data: *const c_char, grant: *const c_char) {
    // The owning Player waits for callbacks before releasing this allocation.
    let bridge = unsafe { &*context.cast::<Bridge>() };
    let message = if data.is_null() {
        ""
    } else {
        unsafe { CStr::from_ptr(data) }.to_str().unwrap_or("")
    };
    let event = match kind {
        1 | 2 => {
            let reason = if kind == 1 {
                String::new()
            } else {
                message.to_owned()
            };
            stop_once(&bridge.stop, reason);
            return;
        }
        3 => {
            // Stamp the input with the native capture's grant. A revoke or
            // replacement may already be queued on the AppKit thread;
            // peer.input independently checks this ID before transmission.
            if grant.is_null() {
                return;
            }
            let (Ok(grant), Ok(event)) = (
                unsafe { CStr::from_ptr(grant) }.to_str(),
                serde_json::from_str(message),
            ) else {
                return;
            };
            Event::Input {
                grant: grant.to_owned(),
                event,
            }
        }
        4 => Event::Keyframe,
        5 => Event::InputNotice(message.to_owned()),
        _ => return,
    };
    bridge.events.send(event);
}

type Frames = Arc<(Mutex<FrameQueue>, Condvar)>;

struct Handle(NonNull<c_void>);
// Player::drop joins the decode thread before destroying the native player.
unsafe impl Send for Handle {}

fn decode(
    player: Handle,
    frames: Frames,
    events: Arc<EventSender>,
    stop: watch::Sender<Option<String>>,
) {
    let (queue, changed) = &*frames;
    let mut finished = Vec::new();
    loop {
        let (bytes, stamp) = {
            let mut queue = queue.lock().unwrap();
            queue.recycle(finished);
            loop {
                if queue.closed {
                    return;
                }
                if let Some((bytes, stamp)) = queue.frames.pop_front() {
                    break (bytes, Some(stamp));
                }
                if let Some(parameters) = queue.initial_parameters.take() {
                    break (parameters, None);
                }
                queue = changed.wait(queue).unwrap();
            }
        };
        let Some(stamp) = stamp else {
            unsafe { nuv_player_prepare(player.0.as_ptr(), bytes.as_ptr(), bytes.len()) };
            finished = bytes;
            continue;
        };
        let status =
            unsafe { nuv_player_submit(player.0.as_ptr(), bytes.as_ptr(), bytes.len(), stamp) };
        finished = bytes;
        if status < 0 {
            stop_once(&stop, "Hardware video decoding failed.".into());
        } else if status == 1 {
            events.send(Event::Keyframe);
        }
    }
}

pub struct Player {
    ptr: NonNull<c_void>,
    bridge: Box<Bridge>,
    frames: Frames,
    decoder: Option<thread::JoinHandle<()>>,
}

// Only the decode thread submits frames. Player.m dispatches UI mutations to the
// main queue and synchronizes its snapshot. Drop requires exclusive ownership.
unsafe impl Send for Player {}
unsafe impl Sync for Player {}

impl Player {
    pub fn supports_hevc() -> bool {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(|| unsafe { nuv_player_supports_hevc() })
    }

    pub fn frame_generation_supported() -> bool {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(|| unsafe { nuv_player_supports_frame_generation() })
    }

    pub fn metalfx_supported() -> bool {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(|| unsafe { nuv_player_supports_metalfx() })
    }

    pub fn new(
        stop: watch::Sender<Option<String>>,
        events: mpsc::Sender<Event>,
        host_name: &str,
        show_on_first_frame: bool,
        codec: VideoCodec,
    ) -> Result<Self, String> {
        let mut bridge = Box::new(Bridge {
            events: EventSender::new(events),
            stop,
        });
        let context = (&mut *bridge as *mut Bridge).cast();
        let title = CString::new(host_name).map_err(|_| "Invalid computer name.")?;
        let hevc = codec == VideoCodec::H265;
        let ptr = NonNull::new(unsafe {
            nuv_player_create(context, callback, show_on_first_frame, title.as_ptr(), hevc)
        })
        .ok_or_else(|| "Could not open the Metal player on this Mac.".to_owned())?;
        let mut player = Self {
            ptr,
            frames: Arc::new((Mutex::new(FrameQueue::new(codec)), Condvar::new())),
            decoder: None,
            bridge,
        };
        let (handle, frames) = (Handle(ptr), player.frames.clone());
        let (events, stop) = (player.bridge.events.clone(), player.bridge.stop.clone());
        player.decoder = Some(
            thread::Builder::new()
                .name("player-decode".into())
                .spawn(move || decode(handle, frames, events, stop))
                .map_err(|e| e.to_string())?,
        );
        Ok(player)
    }
    pub fn prepare_decoder(&self, parameters: Vec<u8>) {
        let (state, changed) = &*self.frames;
        let mut queue = state.lock().unwrap();
        if !queue.closed && queue.frames.is_empty() {
            queue.initial_parameters = Some(parameters);
            changed.notify_one();
        }
    }
    pub fn video_full(&self) -> bool {
        self.frames.0.lock().unwrap().full()
    }
    pub fn submit(&self, bytes: &mut Vec<u8>, timestamp: u32) -> bool {
        let (queue, changed) = &*self.frames;
        let recover = queue.lock().unwrap().enqueue(timestamp, bytes);
        changed.notify_one();
        recover
    }
    pub fn grant(&self, id: Option<String>) {
        let grant = id.and_then(|value| CString::new(value).ok());
        unsafe {
            nuv_player_set_control(
                self.ptr.as_ptr(),
                grant.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            )
        }
    }
    pub fn stats(&self) -> PlayerStats {
        let mut stats = PlayerStats::default();
        unsafe { nuv_player_timed_stats(self.ptr.as_ptr(), &mut stats) };
        stats.dropped += self.frames.0.lock().unwrap().dropped;
        stats
    }
    pub fn set_debug_info(&self, text: Option<&str>) {
        let (bytes, len) = text.map_or((std::ptr::null(), 0), |s| (s.as_ptr(), s.len()));
        unsafe { nuv_player_set_debug_info(self.ptr.as_ptr(), bytes, len) };
    }
    pub fn set_video_effects(&self, metalfx: bool, frame_generation: bool) {
        unsafe {
            nuv_player_set_metalfx(self.ptr.as_ptr(), metalfx);
            nuv_player_set_frame_generation(self.ptr.as_ptr(), frame_generation);
        }
    }
    pub fn set_vsync(&self, enabled: bool) {
        unsafe { nuv_player_set_vsync(self.ptr.as_ptr(), enabled) };
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let (queue, changed) = &*self.frames;
        queue.lock().unwrap().closed = true;
        changed.notify_one();
        if let Some(decoder) = self.decoder.take() {
            let _ = decoder.join();
        }
        unsafe { nuv_player_destroy(self.ptr.as_ptr()) }
    }
}
