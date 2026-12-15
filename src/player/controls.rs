use super::{Reply, display::Screen, reply};
#[cfg(target_os = "linux")]
use super::{window::Notice, x11_motion::RawMotion};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use winit::event_loop::EventLoopProxy;
use winit::{
    dpi::PhysicalPosition,
    event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent},
    keyboard::{KeyCode, PhysicalKey},
    window::{CursorGrabMode, Fullscreen},
};

const BURST: Duration = Duration::from_millis(1);

#[derive(Default)]
pub(super) struct Controls {
    grant: Option<String>,
    focused: bool,
    game: bool,
    captured: bool,
    position: Option<PhysicalPosition<f64>>,
    buttons: u8,
    modifiers: HashSet<KeyCode>,
    keys: HashSet<KeyCode>,
    motion: [f64; 2],
    wheel: [f64; 2],
    next_motion: Option<Instant>,
    #[cfg(target_os = "linux")]
    x11_events: Option<EventLoopProxy<Notice>>,
    #[cfg(target_os = "linux")]
    x11: Option<RawMotion>,
}
impl Controls {
    #[cfg(target_os = "linux")]
    pub fn on_linux(x11_events: Option<EventLoopProxy<Notice>>) -> Self {
        Self {
            x11_events,
            ..Self::default()
        }
    }
    pub fn uses_winit_motion(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.x11_events.is_none()
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    }
    #[cfg(target_os = "linux")]
    pub fn x11_motion(&mut self, screen: &Screen) {
        // A notice from a previous capture can only wake the new queue. It
        // carries no deltas or grants across a release/recapture boundary.
        if let Some(source) = &self.x11 {
            match source.take() {
                Ok(Some([x, y])) => self.motion(x, y),
                Ok(None) => {}
                Err(error) => {
                    self.release(screen);
                    reply(Reply::InputNotice(error));
                }
            }
        }
    }
    pub fn set_grant(&mut self, screen: &Screen, grant: Option<String>) {
        if grant != self.grant {
            self.release(screen);
            self.grant = grant;
        }
    }
    fn send(&self, event: Value) {
        if self.captured
            && self.focused
            && let Some(grant) = &self.grant
        {
            reply(Reply::Input {
                grant: grant.clone(),
                event,
            });
        }
    }
    fn release(&mut self, screen: &Screen) {
        // Reset precedes dropping the local capture. The host also resets on
        // revocation or disconnect, even if this window dies between messages.
        self.send(json!({"type":"reset"}));
        if self.captured && self.game {
            let _ = screen.window.set_cursor_grab(CursorGrabMode::None);
            screen.window.set_cursor_visible(true);
        }
        self.captured = false;
        #[cfg(target_os = "linux")]
        {
            self.x11.take();
        }
        self.keys.clear();
        self.buttons = 0;
        self.motion = [0.; 2];
        self.wheel = [0.; 2];
        self.next_motion = None;
    }
    fn capture(&mut self, screen: &Screen) -> bool {
        if self.game {
            #[cfg(target_os = "linux")]
            let raw = match &self.x11_events {
                Some(events) => match RawMotion::start(events.clone()) {
                    Ok(raw) => Some(raw),
                    Err(e) => {
                        reply(Reply::InputNotice(e));
                        return false;
                    }
                },
                None => None,
            };
            // Windows supports confinement and Wayland supports locking. Raw
            // device motion drives the camera in both cases.
            if screen
                .window
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| screen.window.set_cursor_grab(CursorGrabMode::Confined))
                .is_err()
            {
                reply(Reply::InputNotice(
                    "Could not capture the mouse. Press Ctrl+Shift+M to switch to pointer mode."
                        .into(),
                ));
                return false;
            }
            screen.window.set_cursor_visible(false);
            #[cfg(target_os = "linux")]
            {
                self.x11 = raw;
            }
        }
        self.captured = true;
        for code in self.modifiers.clone() {
            self.key(code, true, false);
        }
        if self.game {
            self.send(json!({"type":"relative","dx":0,"dy":0}));
        }
        true
    }
    fn delta<F: FnMut(i32, i32)>(v: &mut [f64; 2], limit: i32, mut emit: F) {
        while v[0].abs() >= 1. || v[1].abs() >= 1. {
            let step = v.map(|n| n.clamp(-f64::from(limit), f64::from(limit)) as i32);
            emit(step[0], step[1]);
            v[0] -= f64::from(step[0]);
            v[1] -= f64::from(step[1]);
        }
    }
    pub fn motion(&mut self, dx: f64, dy: f64) {
        if !self.captured || !self.game || !self.focused {
            return;
        }
        self.motion[0] += dx;
        self.motion[1] += dy;
        if self
            .next_motion
            .is_none_or(|deadline| Instant::now() >= deadline)
        {
            self.flush_motion();
        }
    }
    fn flush_motion(&mut self) {
        // Keys and buttons flush movement for ordering. An empty flush must
        // not postpone the first real mouse delta or schedule a timer.
        if !self.motion.iter().any(|d| d.abs() >= 1.) {
            return;
        }
        let mut counts = self.motion;
        Self::delta(&mut counts, 32767, |dx, dy| {
            self.send(json!({"type":"relative","dx":dx,"dy":dy}))
        });
        self.motion = counts;
        self.next_motion = Some(Instant::now() + BURST);
    }
    pub fn wakeup(&mut self, now: Instant) -> Option<Instant> {
        if self.next_motion.is_some_and(|t| now >= t) {
            self.next_motion = None;
            self.flush_motion();
        }
        self.next_motion
    }
    fn move_absolute(&self, screen: &Screen, clamp: bool) -> bool {
        if !self.focused || !self.captured {
            return false;
        }
        if self.game {
            return true;
        }
        let pos = self
            .position
            .and_then(|p| screen.rect()?.position(p, clamp));
        if let Some((x, y)) = pos {
            self.send(json!({"type":"move","x":x,"y":y}));
            true
        } else {
            false
        }
    }
    fn key(&mut self, key: KeyCode, down: bool, repeat: bool) {
        let forward = if repeat {
            down && self.keys.contains(&key)
        } else if down {
            self.keys.insert(key)
        } else {
            self.keys.remove(&key)
        };
        if forward {
            // Winit's physical key names follow UI Events codes. Super is the
            // sole naming difference for our supported host scan codes.
            let code = match key {
                KeyCode::SuperLeft => "MetaLeft".into(),
                KeyCode::SuperRight => "MetaRight".into(),
                _ => format!("{key:?}"),
            };
            let mut event = json!({"type":"key","code":code,"down":down});
            if repeat {
                event["repeat"] = true.into();
            }
            self.send(event);
        }
    }
    pub fn handle(&mut self, screen: &Screen, event: &WindowEvent) {
        match event {
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.release(screen);
                    self.modifiers.clear();
                    self.position = None;
                }
                self.focused = *focused;
            }
            WindowEvent::KeyboardInput { event, .. } if self.focused => {
                let PhysicalKey::Code(code) = event.physical_key else {
                    return;
                };
                if event.repeat {
                    if self.captured {
                        self.flush_motion();
                        self.key(code, true, true);
                    }
                    return;
                }
                let down = event.state == ElementState::Pressed;
                if matches!(
                    code,
                    KeyCode::ShiftLeft
                        | KeyCode::ShiftRight
                        | KeyCode::ControlLeft
                        | KeyCode::ControlRight
                        | KeyCode::SuperLeft
                        | KeyCode::SuperRight
                        | KeyCode::AltLeft
                        | KeyCode::AltRight
                ) {
                    if down {
                        self.modifiers.insert(code);
                    } else {
                        self.modifiers.remove(&code);
                    }
                }
                let shift = self.modifiers.contains(&KeyCode::ShiftLeft)
                    || self.modifiers.contains(&KeyCode::ShiftRight);
                let ctrl = self.modifiers.contains(&KeyCode::ControlLeft)
                    || self.modifiers.contains(&KeyCode::ControlRight);
                let others = self.modifiers.iter().any(|k| {
                    matches!(
                        k,
                        KeyCode::AltLeft
                            | KeyCode::AltRight
                            | KeyCode::SuperLeft
                            | KeyCode::SuperRight
                    )
                });
                if down
                    && !others
                    && shift
                    && ((code == KeyCode::Escape && !ctrl && self.captured)
                        || (ctrl && matches!(code, KeyCode::KeyM | KeyCode::KeyF)))
                {
                    self.release(screen);
                    if code == KeyCode::KeyM {
                        self.game = !self.game;
                    }
                    if code == KeyCode::KeyF {
                        let full = screen
                            .window
                            .fullscreen()
                            .is_none()
                            .then(|| Fullscreen::Borderless(screen.window.current_monitor()));
                        screen.window.set_fullscreen(full);
                    }
                    return;
                }
                if self.captured {
                    self.flush_motion();
                    self.key(code, down, false);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.position = Some(*position);
                if !self.game {
                    self.move_absolute(screen, self.buttons != 0);
                }
            }
            WindowEvent::CursorLeft { .. } if self.buttons == 0 && !self.game => {
                self.position = None
            }
            WindowEvent::MouseInput { state, button, .. }
                if self.grant.is_some() && self.focused =>
            {
                let button = match button {
                    MouseButton::Left => 0,
                    MouseButton::Middle => 1,
                    MouseButton::Right => 2,
                    MouseButton::Back => 3,
                    MouseButton::Forward => 4,
                    _ => return,
                };
                let down = *state == ElementState::Pressed;
                if !self.captured {
                    if button != 0
                        || !down
                        || self
                            .position
                            .and_then(|p| screen.rect()?.position(p, false))
                            .is_none()
                        || !self.capture(screen)
                    {
                        return;
                    }
                    if self.game {
                        return;
                    } // Acquiring the pointer must not fire in the game.
                }
                if !self.move_absolute(screen, self.buttons != 0) {
                    return;
                }
                let mask = 1 << button;
                if (self.buttons & mask != 0) == down {
                    return;
                }
                if down {
                    self.buttons |= mask;
                } else {
                    self.buttons &= !mask;
                }
                self.flush_motion();
                self.send(json!({"type":"button","button":button,"down":down}));
            }
            WindowEvent::MouseWheel { delta, .. }
                if self.captured && self.move_absolute(screen, false) =>
            {
                let (x, y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (f64::from(*x), f64::from(*y)),
                    MouseScrollDelta::PixelDelta(p) => (p.x / 80., p.y / 80.),
                };
                self.flush_motion();
                let mut steps = [self.wheel[0] + x, self.wheel[1] - y];
                Self::delta(&mut steps, 273, |x, y| {
                    self.send(json!({"type":"wheel","x":x,"y":y}))
                });
                self.wheel = steps;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_flush_does_not_delay_motion_or_extend_a_burst() {
        let mut controls = Controls::default();
        controls.flush_motion();
        assert!(controls.next_motion.is_none());
        controls.motion = [0.5, 0.];
        controls.flush_motion();
        assert!(controls.next_motion.is_none());
        controls.motion[0] += 1.;
        controls.flush_motion();
        let due = controls.next_motion.unwrap();
        controls.flush_motion();
        assert_eq!(controls.next_motion, Some(due));
        assert_eq!(controls.wakeup(due), None);
        assert_eq!(controls.motion, [0.5, 0.]);
    }

    #[test]
    fn movement_preserves_fractional_counts_and_honors_wire_limits() {
        let mut v = [66001.25, -0.5];
        let mut steps = Vec::new();
        Controls::delta(&mut v, 32767, |x, y| steps.push((x, y)));
        assert_eq!(steps, [(32767, 0), (32767, 0), (467, 0)]);
        assert_eq!(v, [0.25, -0.5]);
    }
}
