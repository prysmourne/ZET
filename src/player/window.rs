use super::{
    DEBUG_INFO, FRAME, GRANT, Reply, VSYNC,
    controls::Controls,
    display::{Colors, Layout, Picture, Screen},
    read_packet, reply,
};
use crate::{player::PlayerStats, video_codec::VideoCodec};

#[path = "hevc.rs"]
pub(super) mod hevc;
use openh264::{decoder::Decoder, formats::YUVSource};
use std::{
    io::{self, IsTerminal},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    event::{DeviceEvent, DeviceId, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop, EventLoopProxy},
    window::WindowId,
};

pub(super) enum Notice {
    Frame,
    Grant(Option<String>),
    DebugInfo(String),
    Vsync(bool),
    #[cfg(target_os = "linux")]
    X11Motion,
    End(Result<(), String>),
}

#[derive(Default)]
struct Movie {
    latest: Option<Picture>,
    recycle: Option<Picture>,
    wake_pending: bool,
    stats: PlayerStats,
}

fn annex_b(
    mut data: &mut [u8],
    codec: VideoCodec,
    colors: &mut Colors,
) -> Result<(bool, bool), String> {
    let mut picture = false;
    let mut idr = false;
    while !data.is_empty() {
        let (header, tail) = data
            .split_first_chunk_mut::<4>()
            .ok_or("Truncated NAL unit length field.")?;
        let len = u32::from_be_bytes(*header) as usize;
        let (nal, rest) = tail
            .split_at_mut_checked(len)
            .ok_or("Invalid NAL unit length.")?;
        let first = *nal.first().ok_or("Empty NAL unit.")?;
        if codec == VideoCodec::H264 && first & 31 == 7 {
            *colors = Colors::read_sps(nal)?;
        }
        if codec == VideoCodec::H265 && nal.len() < 2 {
            return Err("Incomplete H.265 NAL header.".into());
        }
        let (vcl, intra) = super::slice_kind(codec, nal);
        picture |= vcl;
        idr |= intra;
        *header = [0, 0, 0, 1];
        data = rest;
    }
    Ok((picture, idr))
}

enum Backend {
    Avc(Decoder),
    Gst(hevc::Decoder),
}

fn open_decoder(
    codec: VideoCodec,
    candidates: &mut hevc::Candidates,
    movie: &Arc<Mutex<Movie>>,
    events: &EventLoopProxy<Notice>,
) -> Result<Backend, String> {
    let mut last_error = None;
    loop {
        match candidates.next(codec) {
            Ok(Some(name)) => {
                match hevc::Decoder::open(codec, &name, movie.clone(), events.clone()) {
                    Ok(decoder) => return Ok(Backend::Gst(decoder)),
                    Err(why) => {
                        last_error = Some(format!("{name}: {why}"));
                        candidates.reject(name);
                    }
                }
            }
            Ok(None) => break,
            Err(why) => {
                last_error = Some(why);
                break;
            }
        }
    }
    match codec {
        VideoCodec::H264 => Decoder::new()
            .map(Backend::Avc)
            .map_err(|e| format!("Could not open the H.264 decoder: {e}")),
        VideoCodec::H265 => {
            Err(last_error.unwrap_or_else(|| "No usable GStreamer H.265 decoder.".into()))
        }
    }
}

fn read_frames(
    movie: &Arc<Mutex<Movie>>,
    events: &EventLoopProxy<Notice>,
    codec: VideoCodec,
) -> Result<(), String> {
    let mut pipe = io::stdin().lock();
    let mut candidates = hevc::Candidates::default();
    let mut decoder = open_decoder(codec, &mut candidates, movie, events)?;
    let mut bytes = Vec::new();
    let mut colors = Colors::default();
    let mut need_idr = false;
    loop {
        let kind = match read_packet(&mut pipe, &mut bytes) {
            Ok(tag) => tag,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        if kind == GRANT || kind == DEBUG_INFO {
            let text = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
            let notice = if kind == GRANT {
                Notice::Grant((!text.is_empty()).then(|| text.to_owned()))
            } else {
                Notice::DebugInfo(text.to_owned())
            };
            if events.send_event(notice).is_err() {
                return Ok(());
            }
            continue;
        }
        if kind == VSYNC {
            if events.send_event(Notice::Vsync(bytes[0] != 0)).is_err() {
                return Ok(());
            }
            continue;
        }
        debug_assert_eq!(kind, FRAME);
        let start = Instant::now();
        let (picture, idr) = annex_b(&mut bytes, codec, &mut colors)?;
        if need_idr && picture && !idr {
            movie.lock().unwrap().stats.dropped += 1;
            reply(Reply::Keyframe);
            continue;
        }
        let avc = match &mut decoder {
            Backend::Gst(gst) => {
                let Err(why) = gst.submit(&bytes, start) else {
                    need_idr &= !idr;
                    continue;
                };
                // Reopen once after a stream error. A second failure before any
                // new output excludes this factory from every fallback path.
                candidates.decode_error(&gst.element, movie.lock().unwrap().stats.decoded);
                drop(decoder);
                decoder = open_decoder(codec, &mut candidates, movie, events)
                    .map_err(|fallback| format!("{why}: {fallback}"))?;
                need_idr = true;
                movie.lock().unwrap().stats.dropped += u64::from(picture);
                reply(Reply::Keyframe);
                continue;
            }
            Backend::Avc(avc) => avc,
        };
        let yuv = match avc.decode(&bytes) {
            Ok(Some(yuv)) => yuv,
            Ok(None) => continue,
            Err(_) => {
                need_idr = true;
                movie.lock().unwrap().stats.dropped += u64::from(picture);
                reply(Reply::Keyframe);
                continue;
            }
        };
        need_idr = false;
        let decoded = start.elapsed();
        let (w, h) = yuv.dimensions();
        let (sy, su, sv) = yuv.strides();
        // OpenH264 exposes I420's chroma with half-height rows. Validate the
        // lengths handed to the native GL driver before it can read any plane.
        if w == 0
            || h == 0
            || w % 2 != 0
            || h % 2 != 0
            || ![
                (w, h, sy, yuv.y().len()),
                (w / 2, h / 2, su, yuv.u().len()),
                (w / 2, h / 2, sv, yuv.v().len()),
            ]
            .into_iter()
            .all(|(cols, rows, stride, len)| {
                stride >= cols
                    && stride
                        .checked_mul(rows)
                        .is_some_and(|required| len >= required)
            })
        {
            return Err("The decoder returned an unsupported I420 surface.".into());
        }
        let mut frame = movie
            .lock()
            .unwrap()
            .recycle
            .take()
            .unwrap_or_else(Picture::new);
        frame.set(
            (w, h),
            Layout::I420,
            &[(yuv.y(), sy), (yuv.u(), su), (yuv.v(), sv)],
            colors,
            start,
        );
        if !publish(movie, events, frame, decoded) {
            return Ok(());
        }
    }
}

fn publish(
    movie: &Mutex<Movie>,
    events: &EventLoopProxy<Notice>,
    frame: Picture,
    decoded: Duration,
) -> bool {
    let notify = {
        let mut state = movie.lock().unwrap();
        state.stats.decoded += 1;
        state.stats.decode_us += decoded.as_micros() as u64;
        state.stats.width = frame.size.0 as u32;
        state.stats.height = frame.size.1 as u32;
        if let Some(old) = state.latest.replace(frame) {
            state.stats.dropped += 1;
            state.recycle = Some(old);
        }
        !std::mem::replace(&mut state.wake_pending, true)
    };
    !notify || events.send_event(Notice::Frame).is_ok()
}

struct Game {
    host_name: String,
    screen: Option<Screen>,
    controls: Controls,
    movie: Arc<Mutex<Movie>>,
    error: Option<String>,
    next_report: Instant,
    show_on_first_frame: bool,
    pending_grant: Option<String>,
    pending_debug_info: String,
    vsync: bool,
}
impl Game {
    fn report_stats(&self) {
        // A blocked pipe must not keep the decoder from publishing frames.
        let stats = self.movie.lock().unwrap().stats;
        reply(Reply::Stats(stats));
    }

    fn open_window(&mut self, event_loop: &ActiveEventLoop) {
        if self.screen.is_some() {
            return;
        }
        match Screen::new(event_loop, &self.host_name, self.vsync) {
            Ok(mut screen) => {
                self.controls.set_grant(&screen, self.pending_grant.take());
                screen.set_debug_info(std::mem::take(&mut self.pending_debug_info));
                self.screen = Some(screen);
            }
            Err(e) => {
                self.error = Some(e);
                event_loop.exit();
            }
        }
    }
}
impl ApplicationHandler<Notice> for Game {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.listen_device_events(if self.controls.uses_winit_motion() {
            DeviceEvents::WhenFocused
        } else {
            DeviceEvents::Never
        });
        if !self.show_on_first_frame {
            self.open_window(event_loop);
        }
    }
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Notice) {
        match event {
            Notice::End(result) => {
                self.error = result.err();
                event_loop.exit();
            }
            Notice::Grant(grant) => {
                if let Some(screen) = &self.screen {
                    self.controls.set_grant(screen, grant)
                } else {
                    self.pending_grant = grant;
                }
            }
            Notice::DebugInfo(text) => {
                if let Some(screen) = &mut self.screen {
                    screen.set_debug_info(text);
                } else {
                    self.pending_debug_info = text;
                }
            }
            Notice::Vsync(enabled) => {
                self.vsync = enabled;
                if let Some(screen) = &self.screen {
                    screen.set_vsync(enabled);
                }
            }
            #[cfg(target_os = "linux")]
            Notice::X11Motion => {
                if let Some(screen) = &self.screen {
                    self.controls.x11_motion(screen);
                }
            }
            Notice::Frame => {
                self.open_window(event_loop);
                if let Some(screen) = &self.screen {
                    screen.window.request_redraw()
                }
            }
        }
    }
    fn device_event(&mut self, _: &ActiveEventLoop, _: DeviceId, event: DeviceEvent) {
        if self.controls.uses_winit_motion()
            && let DeviceEvent::MouseMotion { delta: (x, y) } = event
        {
            self.controls.motion(x, y);
        }
    }
    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(screen) = &mut self.screen else {
            return;
        };
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => event_loop.exit(),
            WindowEvent::Resized(_) => {
                screen.resize();
                screen.window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => screen.window.request_redraw(),
            WindowEvent::RedrawRequested => {
                let frame = {
                    let mut state = self.movie.lock().unwrap();
                    state.wake_pending = false;
                    state.latest.take()
                };
                match screen.draw(frame.as_ref()) {
                    Ok(shown) => {
                        if let Some(frame) = frame {
                            let mut state = self.movie.lock().unwrap();
                            if shown {
                                state.stats.presented += 1;
                                state.stats.present_us +=
                                    frame.started.elapsed().as_micros() as u64;
                            } else {
                                state.stats.dropped += 1;
                            }
                            state.recycle = Some(frame);
                        }
                    }
                    Err(e) => {
                        self.error = Some(e);
                        event_loop.exit();
                    }
                }
            }
            _ => self.controls.handle(screen, &event),
        }
    }
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if now >= self.next_report {
            self.report_stats();
            self.next_report = now + Duration::from_millis(250);
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            self.controls
                .wakeup(now)
                .map_or(self.next_report, |t| t.min(self.next_report)),
        ));
    }
    fn exiting(&mut self, _: &ActiveEventLoop) {
        if let Some(screen) = &self.screen {
            self.controls.set_grant(screen, None);
        }
        self.report_stats();
    }
}

pub(super) fn run(
    host_name: String,
    show_on_first_frame: bool,
    codec: VideoCodec,
) -> Result<(), String> {
    if io::stdin().is_terminal() || io::stdout().is_terminal() {
        return Err("Open the game window from Zet.".into());
    }
    let event_loop = EventLoop::<Notice>::with_user_event()
        .build()
        .map_err(|e| e.to_string())?;
    let notifier = event_loop.create_proxy();
    #[cfg(target_os = "linux")]
    let controls = {
        use winit::platform::x11::EventLoopExtX11;
        Controls::on_linux(event_loop.is_x11().then(|| notifier.clone()))
    };
    #[cfg(not(target_os = "linux"))]
    let controls = Controls::default();
    let movie = Arc::new(Mutex::new(Movie::default()));
    let incoming = movie.clone();
    thread::Builder::new()
        .name("play-video".into())
        .spawn(move || {
            let result = read_frames(&incoming, &notifier, codec);
            let _ = notifier.send_event(Notice::End(result));
        })
        .map_err(|e| e.to_string())?;
    let mut game = Game {
        host_name,
        screen: None,
        controls,
        movie,
        error: None,
        next_report: Instant::now(),
        show_on_first_frame,
        pending_grant: None,
        pending_debug_info: String::new(),
        vsync: true,
    };
    event_loop.run_app(&mut game).map_err(|e| e.to_string())?;
    game.error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn annex_b_preserves_slice_payloads_and_detects_partial_units() {
        let mut bytes = vec![0, 0, 0, 4, 0x65, 0, 0, 0, 0, 0, 0, 2, 0x06, 0xff];
        assert_eq!(
            annex_b(&mut bytes, VideoCodec::H264, &mut Colors::default()).unwrap(),
            (true, true)
        );
        assert_eq!(bytes, [0, 0, 0, 1, 0x65, 0, 0, 0, 0, 0, 0, 1, 0x06, 0xff]);
        assert!(
            annex_b(
                &mut [0, 0, 0, 9, 0x65],
                VideoCodec::H264,
                &mut Colors::default()
            )
            .is_err()
        );
    }
}
