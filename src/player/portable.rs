//! The window owns its OS event loop and receives physical key codes before any
//! UI shortcut processing. Its only connection to the session is two inherited
//! anonymous pipes. Video crosses that boundary in compressed form.
use super::{Event, EventSender, FrameQueue, MAX_FRAME, PlayerStats, slice_kind};
use crate::video_codec::VideoCodec;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Condvar, Mutex},
    thread,
};
use tokio::sync::{mpsc, watch};

#[path = "controls.rs"]
mod controls;
#[path = "debug_bar.rs"]
mod debug_bar;
#[path = "display.rs"]
mod display;
#[path = "window.rs"]
mod window;
#[cfg(target_os = "linux")]
#[path = "x11_motion.rs"]
mod x11_motion;

const FRAME: u8 = 1;
const GRANT: u8 = 2;
const DEBUG_INFO: u8 = 3;
const VSYNC: u8 = 4;

#[derive(Serialize, Deserialize)]
enum Reply {
    InputNotice(String),
    Input { grant: String, event: Value },
    Keyframe,
    Stats(PlayerStats),
    Closed,
    Error(String),
}

struct Outbox {
    video: FrameQueue,
    grant: Option<Option<String>>,
    debug_info: Option<String>,
    vsync: Option<bool>,
}

type Queue = Arc<(Mutex<Outbox>, Condvar)>;

impl Outbox {
    fn new(codec: VideoCodec) -> Self {
        Self {
            video: FrameQueue::new(codec),
            grant: None,
            debug_info: None,
            vsync: None,
        }
    }
    fn take_packet(&mut self) -> Option<(u8, Vec<u8>)> {
        if let Some(grant) = self.grant.take() {
            Some((GRANT, grant.unwrap_or_default().into_bytes()))
        } else if let Some(text) = self.debug_info.take() {
            Some((DEBUG_INFO, text.into_bytes()))
        } else if let Some(enabled) = self.vsync.take() {
            Some((VSYNC, vec![u8::from(enabled)]))
        } else {
            self.video
                .frames
                .pop_front()
                .map(|(bytes, _)| (FRAME, bytes))
        }
    }
}

pub struct Player {
    _child: ChildOwner,
    outgoing: Queue,
    stats: Arc<Mutex<PlayerStats>>,
}

// A partial construction error, cancellation or ordinary stop has the same
// ownership rule. Never leave a process retaining a camera grab or a pipe.
struct ChildOwner(Child);
impl Drop for ChildOwner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn stop_once(stop: &watch::Sender<Option<String>>, reason: String) {
    stop.send_if_modified(|slot| {
        if slot.is_some() {
            false
        } else {
            *slot = Some(reason);
            true
        }
    });
}

impl Player {
    pub fn supports_hevc() -> bool {
        window::hevc::available()
    }

    pub fn new(
        stop: watch::Sender<Option<String>>,
        events: mpsc::Sender<Event>,
        host_name: &str,
        show_on_first_frame: bool,
        codec: VideoCodec,
    ) -> Result<Self, String> {
        let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
        command.arg("--play-window").arg(host_name);
        if codec == VideoCodec::H265 {
            command.arg("--hevc");
        }
        if show_on_first_frame {
            command.arg("--await-frame");
        }
        let mut child = ChildOwner(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| format!("Could not open the game window: {e}"))?,
        );
        let stdin = child.0.stdin.take().unwrap();
        let stdout = child.0.stdout.take().unwrap();
        let outgoing = Arc::new((Mutex::new(Outbox::new(codec)), Condvar::new()));
        let stats = Arc::new(Mutex::new(PlayerStats::default()));
        let reader_stats = stats.clone();
        let reader_stop = stop.clone();
        let inbox = EventSender::new(events);
        thread::Builder::new()
            .name("play-window-events".into())
            .spawn(move || {
                let closed = || "Lost connection to the game window.".to_string();
                let mut reason = closed();
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let Ok(reply) = serde_json::from_str(&line) else {
                        break;
                    };
                    let event = match reply {
                        Reply::Input { grant, event } => Event::Input { grant, event },
                        Reply::Keyframe => Event::Keyframe,
                        Reply::InputNotice(message) => Event::InputNotice(message),
                        Reply::Stats(s) => {
                            *reader_stats.lock().unwrap() = s;
                            continue;
                        }
                        Reply::Error(message) => {
                            reason = message;
                            break;
                        }
                        Reply::Closed => {
                            reason.clear();
                            break;
                        }
                    };
                    inbox.send(event);
                }
                stop_once(&reader_stop, reason);
            })
            .map_err(|e| e.to_string())?;
        let writer = outgoing.clone();
        thread::Builder::new()
            .name("play-window-video".into())
            .spawn(move || {
                if send_packets(&writer, stdin).is_err() {
                    // The reader reports the child's own close/failure reason. A
                    // broken stdin also wakes teardown if stdout is already gone.
                    let (state, changed) = &*writer;
                    state.lock().unwrap().video.closed = true;
                    changed.notify_one();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            _child: child,
            outgoing,
            stats,
        })
    }

    pub fn video_full(&self) -> bool {
        self.outgoing.0.lock().unwrap().video.full()
    }
    pub fn submit(&self, bytes: &mut Vec<u8>, stamp: u32) -> bool {
        let (state, changed) = &*self.outgoing;
        let recover = state.lock().unwrap().video.enqueue(stamp, bytes);
        changed.notify_one();
        recover
    }
    pub fn grant(&self, grant: Option<String>) {
        let (q, changed) = &*self.outgoing;
        q.lock().unwrap().grant = Some(grant);
        changed.notify_one();
    }
    pub fn set_debug_info(&self, text: Option<&str>) {
        let (q, changed) = &*self.outgoing;
        q.lock().unwrap().debug_info = Some(text.unwrap_or_default().to_owned());
        changed.notify_one();
    }
    pub fn set_vsync(&self, enabled: bool) {
        let (q, changed) = &*self.outgoing;
        q.lock().unwrap().vsync = Some(enabled);
        changed.notify_one();
    }
    pub fn stats(&self) -> PlayerStats {
        let mut stats = *self.stats.lock().unwrap();
        stats.dropped += self.outgoing.0.lock().unwrap().video.dropped;
        stats
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        let (state, changed) = &*self.outgoing;
        state.lock().unwrap().video.closed = true;
        changed.notify_one();
        // ChildOwner closes even if the video pipe is blocked on a stalled renderer.
    }
}

fn send_packets(queue: &Queue, mut pipe: ChildStdin) -> io::Result<()> {
    let (state, changed) = &**queue;
    let mut finished = Vec::new();
    loop {
        let (kind, data) = {
            let mut state = state.lock().unwrap();
            state.video.recycle(finished);
            loop {
                if state.video.closed {
                    return Ok(());
                }
                if let Some(packet) = state.take_packet() {
                    break packet;
                }
                state = changed.wait(state).unwrap();
            }
        };
        let mut header = [kind, 0, 0, 0, 0];
        header[1..].copy_from_slice(&(data.len() as u32).to_be_bytes());
        pipe.write_all(&header)?;
        pipe.write_all(&data)?;
        finished = if kind == FRAME { data } else { Vec::new() };
    }
}

fn read_packet(pipe: &mut impl Read, bytes: &mut Vec<u8>) -> io::Result<u8> {
    let mut header = [0; 5];
    pipe.read_exact(&mut header)?;
    let kind = header[0];
    let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
    if !matches!(
        (kind, len),
        (FRAME, 1..=MAX_FRAME) | (GRANT, 0 | 36) | (DEBUG_INFO, 0..=MAX_FRAME) | (VSYNC, 1)
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid game window message.",
        ));
    }
    bytes.resize(len, 0);
    pipe.read_exact(bytes)?;
    Ok(kind)
}

fn reply(message: Reply) {
    // Both the decoder and the UI may report to the parent. Write a whole
    // event under one stdout lock, so diagnostics can never split key events.
    let mut out = io::stdout().lock();
    if serde_json::to_writer(&mut out, &message).is_ok() {
        let _ = out.write_all(b"\n").and_then(|()| out.flush());
    }
}

pub fn game_main() {
    let mut args = std::env::args().skip(2);
    let Some(host_name) = args.next() else {
        reply(Reply::Error("Missing host name.".into()));
        return;
    };
    let mut codec = VideoCodec::H264;
    let mut defer = false;
    for flag in args {
        match flag.as_str() {
            "--hevc" => codec = VideoCodec::H265,
            "--await-frame" => defer = true,
            _ => {
                reply(Reply::Error(format!("Unknown player option {flag}")));
                return;
            }
        }
    }
    match window::run(host_name, defer, codec) {
        Ok(()) => reply(Reply::Closed),
        Err(why) => reply(Reply::Error(why)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggling_diagnostics_keeps_grants_first_and_frames_in_order() {
        let mut q = Outbox::new(VideoCodec::H264);
        assert!(!q.video.push(0, &[1]));
        q.debug_info = Some("previous sample".into());
        assert!(!q.video.push(0, &[2]));
        q.debug_info = Some(String::new());
        q.grant = Some(None);
        assert_eq!(q.take_packet(), Some((GRANT, vec![])));
        assert_eq!(q.take_packet(), Some((DEBUG_INFO, vec![])));
        assert_eq!(q.take_packet(), Some((FRAME, vec![1])));
        assert_eq!(q.take_packet(), Some((FRAME, vec![2])));
        assert_eq!(q.take_packet(), None);
        let mut buf = Vec::new();
        for text in ["RTT 8.3 ms  ·  60 FPS", ""] {
            let mut packet = vec![DEBUG_INFO];
            packet.extend_from_slice(&(text.len() as u32).to_be_bytes());
            packet.extend_from_slice(text.as_bytes());
            assert_eq!(read_packet(&mut &packet[..], &mut buf).unwrap(), DEBUG_INFO);
            assert_eq!(buf, text.as_bytes());
        }
    }
}
