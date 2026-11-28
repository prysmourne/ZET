//! Xorg sends duplicate XI_RawMotion events to the client holding a confined
//! pointer grab (winit #3773). A separate XI2 connection subscribed to master
//! motion receives each event once, including while a button is held. It lives
//! only for the duration of a focused, locally captured control grant.
use super::window::Notice;
use socket2::SockRef;
use std::{
    net::Shutdown,
    sync::{Arc, Mutex},
    thread,
};
use winit::event_loop::EventLoopProxy;
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xinput::{ConnectionExt, Device, EventMask, Fp3232, XIEventMask},
    },
    rust_connection::RustConnection,
};

type Pending = Result<Option<[f64; 2]>, String>;

pub(super) struct RawMotion {
    connection: Arc<RustConnection>,
    pending: Arc<Mutex<Pending>>,
}
impl RawMotion {
    pub fn start(events: EventLoopProxy<Notice>) -> Result<Self, String> {
        let err =
            |e: &dyn std::fmt::Display| format!("Could not enable raw mouse input on X11: {e}");
        let (connection, screen) = x11rb::connect(None).map_err(|e| err(&e))?;
        let version = connection
            .xinput_xi_query_version(2, 1)
            .map_err(|e| err(&e))?
            .reply()
            .map_err(|e| err(&e))?;
        if (version.major_version, version.minor_version) < (2, 1) {
            return Err("Game mode requires XInput 2.1.".into());
        }
        let root = connection.setup().roots[screen].root;
        connection
            .xinput_xi_select_events(
                root,
                &[EventMask {
                    deviceid: Device::ALL_MASTER.into(),
                    mask: vec![XIEventMask::RAW_MOTION],
                }],
            )
            .map_err(|e| err(&e))?
            .check()
            .map_err(|e| err(&e))?;
        let raw = Self {
            connection: Arc::new(connection),
            pending: Arc::new(Mutex::new(Ok(None))),
        };
        let pending = raw.pending.clone();
        let connection = raw.connection.clone();
        thread::Builder::new()
            .name("play-xinput".into())
            .spawn(move || {
                loop {
                    let event = match connection.wait_for_event() {
                        Ok(Event::XinputRawMotion(e)) => e,
                        Ok(_) => continue,
                        Err(e) => {
                            *pending.lock().unwrap() =
                                Err(format!("Could not read mouse input from X11: {e}"));
                            let _ = events.send_event(Notice::X11Motion);
                            break;
                        }
                    };
                    let mask = event.valuator_mask.first().copied().unwrap_or(0);
                    if mask & 3 == 0 {
                        continue;
                    }
                    let mut values = event.axisvalues_raw.into_iter();
                    let mut axis = |bit: u32| {
                        if mask & (1_u32 << bit) == 0 {
                            return 0.0;
                        }
                        values.next().map_or(0., |v: Fp3232| {
                            f64::from(v.integral) + f64::from(v.frac) / 4294967296.
                        })
                    };
                    let (x, y) = (axis(0), axis(1));
                    let wake = {
                        let mut state = pending.lock().unwrap();
                        let Ok(counts) = &mut *state else { break };
                        let fresh = counts.is_none();
                        let sum = counts.get_or_insert([0., 0.]);
                        sum[0] += x;
                        sum[1] += y;
                        fresh
                    };
                    if wake && events.send_event(Notice::X11Motion).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| err(&e))?;
        Ok(raw)
    }
    pub fn take(&self) -> Pending {
        std::mem::replace(&mut *self.pending.lock().unwrap(), Ok(None))
    }
}
impl Drop for RawMotion {
    fn drop(&mut self) {
        // Wake the blocked reader and close its XI2 subscription even when the
        // user revokes control while the mouse is completely still.
        let _ = SockRef::from(self.connection.stream()).shutdown(Shutdown::Both);
    }
}
