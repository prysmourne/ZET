//! Native input for a locally approved full-monitor session.
use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
#[path = "input/macos.rs"]
mod native;
#[cfg(windows)]
#[path = "input/windows.rs"]
mod native;
#[cfg(not(any(target_os = "macos", windows)))]
#[path = "input/view_only.rs"]
mod native;

/// Advisory capture status for the launcher and statistics. Only a live host
/// grant authorizes input, even when a peer reports a ready display.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ControlStatus {
    #[default]
    WaitingForFrame,
    Demonstration,
    UnsupportedHost,
    Window,
    Device,
    MultipleDisplays,
    DisplayUnavailable,
    Ready,
}

impl ControlStatus {
    pub fn from_report(value: &serde_json::Value) -> Option<Self> {
        Self::deserialize(value).ok()
    }

    pub fn reason(self) -> Option<&'static str> {
        Some(match self {
            Self::Ready => return None,
            Self::WaitingForFrame => "Waiting for the first video frame.",
            Self::Demonstration => {
                "The host is in Demonstration mode. Select Remote Access on the host to allow control."
            }
            Self::UnsupportedHost => "Linux hosts currently support viewing only.",
            Self::Window => {
                "This is a shared window. To allow control, share a monitor under Displays."
            }
            Self::Device => {
                "This is a camera or capture device. To allow control, share a monitor under Displays."
            }
            Self::MultipleDisplays => {
                "More than one display is active on the host. Control requires one active display."
            }
            Self::DisplayUnavailable => {
                "The shared display could not be matched to the active desktop. Select the active monitor again on the host."
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum InputEvent {
    Move {
        x: f64,
        y: f64,
    },
    /// Signed movement in host input units. Zero motion enters relative mode.
    Relative {
        dx: i32,
        dy: i32,
    },
    /// Whole wheel steps. Positive X scrolls right, positive Y scrolls down.
    Wheel {
        x: i32,
        y: i32,
    },
    Button {
        button: u8,
        down: bool,
    },
    Key {
        code: String,
        down: bool,
        /// A system autorepeat keydown, injected again while the key is held.
        #[serde(default)]
        repeat: bool,
    },
    Reset,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Display {
    id: usize,
    width: u32,
    height: u32,
}

impl Display {
    fn matches_frame(self, width: u32, height: u32) -> bool {
        if width == 0 || height == 0 {
            return false;
        }
        // Screen capture may downscale to even codec dimensions. Compare the
        // shorter dimension at the submitted scale, allowing two pixels of rounding.
        let difference = (u64::from(self.width) * u64::from(height))
            .abs_diff(u64::from(self.height) * u64::from(width));
        difference <= 2 * u64::from(self.width.max(self.height))
    }
}

#[derive(Clone, Copy, Debug, Default)]
enum Pointer {
    #[default]
    Unset,
    Absolute(f64, f64),
    Relative,
}

impl Pointer {
    fn target(self, control: Control, down: bool) -> Result<Option<(f64, f64)>, String> {
        match self {
            Self::Unset if down && matches!(control, Control::Button(_)) => {
                Err("Move the pointer over the video before clicking.".into())
            }
            Self::Absolute(x, y) => Ok(Some((x, y))),
            Self::Unset | Self::Relative => Ok(None),
        }
    }
}

fn relative_delta(dx: i32, dy: i32) -> Result<(i16, i16), String> {
    // Quartz stores the movement fields in signed 16 bits; allowing larger
    // values silently reverses/truncates movement when the event is created.
    let axis = |delta| {
        i16::try_from(delta)
            .map_err(|_| "Relative mouse movement exceeds the range of a single event.")
    };
    Ok((axis(dx)?, axis(dy)?))
}

fn check_wheel_steps(x: i32, y: i32) -> Result<(), String> {
    // The signed high word of WM_MOUSEWHEEL carries 120 units per notch.
    // Validate both axes before dispatch so a rejected packet has no effect.
    const MAX_STEPS: i32 = i16::MAX as i32 / 120;
    if !(-MAX_STEPS..=MAX_STEPS).contains(&x) || !(-MAX_STEPS..=MAX_STEPS).contains(&y) {
        return Err("Scroll distance exceeds the range of a single event.".into());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
    Key(u16),
    Button(u8),
}

#[derive(Default)]
struct Held(Vec<Control>);

impl Held {
    fn update(
        &mut self,
        control: Control,
        down: bool,
        mut emit: impl FnMut(Control, bool, &[Control]) -> Result<(), String>,
    ) -> Result<(), String> {
        let index = self.0.iter().position(|held| *held == control);
        if index.is_some() == down {
            return Ok(());
        }
        emit(control, down, &self.0)?;
        if let Some(index) = index {
            self.0.remove(index);
        } else {
            self.0.push(control);
        }
        Ok(())
    }

    fn release(
        &mut self,
        mut emit: impl FnMut(Control, bool, &[Control]) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut error = None;
        // Release keys before modifiers pressed earlier. Keep failed releases
        // for another attempt and continue releasing unrelated controls.
        for index in (0..self.0.len()).rev() {
            match emit(self.0[index], false, &self.0) {
                Ok(()) => {
                    self.0.remove(index);
                }
                Err(cause) => {
                    error.get_or_insert(cause);
                }
            }
        }
        error.map_or(Ok(()), Err)
    }
}

pub struct InputSession {
    display: Display,
    cursor: Pointer,
    held: Held,
}

impl InputSession {
    pub fn open() -> Result<Self, String> {
        native::check_permission()?;
        Ok(Self {
            display: native::display()?,
            cursor: Pointer::Unset,
            held: Held::default(),
        })
    }

    pub fn validate_display(&self, width: u32, height: u32) -> Result<(), String> {
        native::check_permission()?;
        self.check_topology()?;
        if !self.display.matches_frame(width, height) {
            return Err("The video aspect ratio does not match the selected monitor. Share the entire monitor to enable control.".into());
        }
        Ok(())
    }

    fn check_topology(&self) -> Result<(), String> {
        if native::display()? != self.display {
            return Err(
                "The host display layout changed. Select the monitor to share again.".into(),
            );
        }
        Ok(())
    }

    pub fn apply(&mut self, event: InputEvent) -> Result<(), String> {
        let cursor = self.cursor;
        let display = self.display;
        let send_control = |control, down, held: &[Control]| {
            native::control(control, down, cursor.target(control, down)?, display, held)
        };
        if !matches!(event, InputEvent::Reset) {
            self.check_topology()?;
        }
        match event {
            InputEvent::Move { x, y } => {
                if !((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)) {
                    return Err("The pointer is outside the selected monitor.".into());
                }
                native::move_pointer((x, y), display, &self.held.0)?;
                self.cursor = Pointer::Absolute(x, y);
            }
            InputEvent::Relative { dx, dy } => {
                let (dx, dy) = relative_delta(dx, dy)?;
                if dx != 0 || dy != 0 {
                    native::move_relative(dx, dy, display, &self.held.0)?;
                }
                self.cursor = Pointer::Relative;
            }
            InputEvent::Wheel { x, y } => {
                check_wheel_steps(x, y)?;
                if x != 0 || y != 0 {
                    native::wheel(x, y, &self.held.0)?;
                }
            }
            InputEvent::Button { button, down } => {
                // DOM button IDs: left, middle, right, back, forward.
                if button > 4 {
                    return Ok(());
                }
                self.held
                    .update(Control::Button(button), down, send_control)?;
            }
            InputEvent::Key { code, down, repeat } => {
                if let Some(code) = key_code(&code) {
                    if repeat {
                        if down && self.held.0.contains(&Control::Key(code)) {
                            native::repeat_key(code, &self.held.0)?;
                        }
                    } else {
                        self.held.update(Control::Key(code), down, send_control)?;
                    }
                }
            }
            InputEvent::Reset => {
                // A revocation or topology change may follow local mouse motion.
                // Release at the current pointer without restoring a stale position.
                self.cursor = Pointer::Unset;
                self.release()?;
            }
        }
        Ok(())
    }

    /// Releases held keys and buttons but keeps the pointer mode.
    pub fn release(&mut self) -> Result<(), String> {
        let display = self.display;
        self.held
            .release(|control, down, held| native::control(control, down, None, display, held))
    }
}

impl Drop for InputSession {
    fn drop(&mut self) {
        if let Err(error) = self.apply(InputEvent::Reset) {
            eprintln!("Failed to release remote input: {error}");
        }
    }
}

// DOM KeyboardEvent.code is a physical position, independent of the client
// layout. The pair is the macOS virtual key and Windows set-1 scan code.
// The high byte E0 marks extended Windows keys; E1 marks Pause.
fn key_code(code: &str) -> Option<u16> {
    let (mac, windows) = match code {
        "KeyA" => (0x00, 0x1e),
        "KeyB" => (0x0b, 0x30),
        "KeyC" => (0x08, 0x2e),
        "KeyD" => (0x02, 0x20),
        "KeyE" => (0x0e, 0x12),
        "KeyF" => (0x03, 0x21),
        "KeyG" => (0x05, 0x22),
        "KeyH" => (0x04, 0x23),
        "KeyI" => (0x22, 0x17),
        "KeyJ" => (0x26, 0x24),
        "KeyK" => (0x28, 0x25),
        "KeyL" => (0x25, 0x26),
        "KeyM" => (0x2e, 0x32),
        "KeyN" => (0x2d, 0x31),
        "KeyO" => (0x1f, 0x18),
        "KeyP" => (0x23, 0x19),
        "KeyQ" => (0x0c, 0x10),
        "KeyR" => (0x0f, 0x13),
        "KeyS" => (0x01, 0x1f),
        "KeyT" => (0x11, 0x14),
        "KeyU" => (0x20, 0x16),
        "KeyV" => (0x09, 0x2f),
        "KeyW" => (0x0d, 0x11),
        "KeyX" => (0x07, 0x2d),
        "KeyY" => (0x10, 0x15),
        "KeyZ" => (0x06, 0x2c),
        "Digit1" => (0x12, 0x02),
        "Digit2" => (0x13, 0x03),
        "Digit3" => (0x14, 0x04),
        "Digit4" => (0x15, 0x05),
        "Digit5" => (0x17, 0x06),
        "Digit6" => (0x16, 0x07),
        "Digit7" => (0x1a, 0x08),
        "Digit8" => (0x1c, 0x09),
        "Digit9" => (0x19, 0x0a),
        "Digit0" => (0x1d, 0x0b),
        "Minus" => (0x1b, 0x0c),
        "Equal" => (0x18, 0x0d),
        "BracketLeft" => (0x21, 0x1a),
        "BracketRight" => (0x1e, 0x1b),
        "Backslash" => (0x2a, 0x2b),
        "Semicolon" => (0x29, 0x27),
        "Quote" => (0x27, 0x28),
        "Backquote" => (0x32, 0x29),
        "Comma" => (0x2b, 0x33),
        "Period" => (0x2f, 0x34),
        "Slash" => (0x2c, 0x35),
        "Tab" => (0x30, 0x0f),
        "Enter" => (0x24, 0x1c),
        "Backspace" => (0x33, 0x0e),
        "Escape" => (0x35, 0x01),
        "Space" => (0x31, 0x39),
        "ShiftLeft" => (0x38, 0x2a),
        "ShiftRight" => (0x3c, 0x36),
        "ControlLeft" => (0x3b, 0x1d),
        "ControlRight" => (0x3e, 0xe01d),
        "AltLeft" => (0x3a, 0x38),
        "AltRight" => (0x3d, 0xe038),
        "MetaLeft" => (0x37, 0xe05b),
        "MetaRight" => (0x36, 0xe05c),
        "ArrowLeft" => (0x7b, 0xe04b),
        "ArrowRight" => (0x7c, 0xe04d),
        "ArrowUp" => (0x7e, 0xe048),
        "ArrowDown" => (0x7d, 0xe050),
        "Home" => (0x73, 0xe047),
        "End" => (0x77, 0xe04f),
        "PageUp" => (0x74, 0xe049),
        "PageDown" => (0x79, 0xe051),
        "Delete" => (0x75, 0xe053),
        "F1" => (0x7a, 0x3b),
        "F2" => (0x78, 0x3c),
        "F3" => (0x63, 0x3d),
        "F4" => (0x76, 0x3e),
        "F5" => (0x60, 0x3f),
        "F6" => (0x61, 0x40),
        "F7" => (0x62, 0x41),
        "F8" => (0x64, 0x42),
        "F9" => (0x65, 0x43),
        "F10" => (0x6d, 0x44),
        "F11" => (0x67, 0x57),
        "F12" => (0x6f, 0x58),
        "F13" => (0x69, 0x64),
        "F14" => (0x6b, 0x65),
        "F15" => (0x71, 0x66),
        "F16" => (0x6a, 0x67),
        "F17" => (0x40, 0x68),
        "F18" => (0x4f, 0x69),
        "F19" => (0x50, 0x6a),
        "F20" => (0x5a, 0x6b),
        "Numpad0" => (0x52, 0x52),
        "Numpad1" => (0x53, 0x4f),
        "Numpad2" => (0x54, 0x50),
        "Numpad3" => (0x55, 0x51),
        "Numpad4" => (0x56, 0x4b),
        "Numpad5" => (0x57, 0x4c),
        "Numpad6" => (0x58, 0x4d),
        "Numpad7" => (0x59, 0x47),
        "Numpad8" => (0x5b, 0x48),
        "Numpad9" => (0x5c, 0x49),
        "NumpadDecimal" => (0x41, 0x53),
        "NumpadAdd" => (0x45, 0x4e),
        "NumpadSubtract" => (0x4e, 0x4a),
        "NumpadMultiply" => (0x43, 0x37),
        "NumpadDivide" => (0x4b, 0xe035),
        "NumpadEnter" => (0x4c, 0xe01c),
        "NumpadEqual" => (0x51, 0x59),
        // Apple's Clear and Help occupy the PC NumLock and Insert positions.
        "NumLock" => (0x47, 0xe045),
        "Insert" => (0x72, 0xe052),
        "CapsLock" => (0x39, 0x3a),
        "IntlBackslash" => (0x0a, 0x56),
        "ContextMenu" => (0x6e, 0xe05d),
        "PrintScreen" if cfg!(windows) => return Some(0xe037),
        "ScrollLock" if cfg!(windows) => return Some(0x46),
        "Pause" if cfg!(windows) => return Some(0xe11d),
        _ => return None,
    };
    Some(if cfg!(windows) { windows } else { mac })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn extended_keys_keep_their_physical_positions() {
        for (key, code) in [
            ("F13", 0x69),
            ("F20", 0x5a),
            ("IntlBackslash", 0x0a),
            ("CapsLock", 0x39),
            ("NumLock", 0x47),
            ("NumpadEnter", 0x4c),
        ] {
            assert_eq!(key_code(key), Some(code), "{key}");
        }
        assert_ne!(key_code("Enter"), key_code("NumpadEnter"));
    }

    #[cfg(windows)]
    #[test]
    fn extended_positions_round_trip_to_the_windows_client_scancodes() {
        use winit::{keyboard::KeyCode::*, platform::scancode::PhysicalKeyExtScancode};

        for key in [
            F13,
            F20,
            IntlBackslash,
            CapsLock,
            NumLock,
            NumpadEnter,
            NumpadDivide,
            NumpadDecimal,
            NumpadEqual,
            Numpad1,
            End,
            Insert,
            ContextMenu,
            PrintScreen,
            ScrollLock,
        ] {
            let name = format!("{key:?}");
            assert_eq!(key_code(&name).map(u32::from), key.to_scancode(), "{name}");
        }
    }

    #[test]
    fn relative_buttons_use_the_system_pointer_without_any_absolute_position() {
        let button = Control::Button(0);
        assert!(Pointer::Unset.target(button, true).is_err());
        assert_eq!(
            Pointer::Absolute(0.1, 0.9).target(button, true).unwrap(),
            Some((0.1, 0.9))
        );
        assert_eq!(Pointer::Relative.target(button, true).unwrap(), None);
        assert_eq!(Pointer::Relative.target(button, false).unwrap(), None);
    }

    #[test]
    fn relative_delta_never_wraps_in_quartz_fields() {
        assert_eq!(relative_delta(32767, -32768).unwrap(), (i16::MAX, i16::MIN));
        assert!(relative_delta(32768, 0).is_err());
        assert!(relative_delta(0, -32769).is_err());
    }

    #[test]
    fn wheel_steps_fit_both_windows_message_axes() {
        assert!(check_wheel_steps(273, -273).is_ok());
        for (x, y) in [(274, 0), (0, -274), (i32::MIN, 0), (0, i32::MAX)] {
            assert!(check_wheel_steps(x, y).is_err());
        }
    }

    #[test]
    fn normalized_frame_aspect_accepts_retina_and_chroma_rounding() {
        let monitor = Display {
            id: 1,
            width: 1470,
            height: 956,
        };
        assert!(monitor.matches_frame(2940, 1912));
        assert!(monitor.matches_frame(1280, 832));
        assert!(!monitor.matches_frame(1280, 720));
        assert!(!monitor.matches_frame(0, 0));
    }

    #[test]
    fn duplicate_events_and_unowned_releases_do_not_reach_host() {
        let mut held = Held::default();
        let key = Control::Key(42);
        let mut events = Vec::new();
        for down in [false, true, true, false, false] {
            held.update(key, down, |control, down, _| {
                events.push((control, down));
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(events, [(key, true), (key, false)]);
    }

    #[test]
    fn extended_keys_carry_their_windows_prefix() {
        for (code, mac, windows) in [
            ("Insert", Some(0x72), 0xe052),
            ("NumpadEnter", Some(0x4c), 0xe01c),
            ("NumpadDivide", Some(0x4b), 0xe035),
            ("ContextMenu", Some(0x6e), 0xe05d),
            ("PrintScreen", None, 0xe037),
            ("Pause", None, 0xe11d),
            ("Enter", Some(0x24), 0x1c),
            ("NumLock", Some(0x47), 0xe045),
            ("F20", Some(0x5a), 0x6b),
        ] {
            let expected = if cfg!(windows) { Some(windows) } else { mac };
            assert_eq!(key_code(code), expected, "{code}");
        }
        assert_eq!(key_code("Lang1"), None);
    }

    #[test]
    fn key_repeats_are_optional_for_existing_clients() {
        let parse = |json| serde_json::from_str::<InputEvent>(json).unwrap();
        assert!(matches!(
            parse(r#"{"type":"key","code":"KeyA","down":true}"#),
            InputEvent::Key { repeat: false, .. }
        ));
        assert!(matches!(
            parse(r#"{"type":"key","code":"KeyA","down":true,"repeat":true}"#),
            InputEvent::Key { repeat: true, .. }
        ));
    }

    #[test]
    fn release_retries_failures_while_releasing_other_controls() {
        let key = Control::Key(42);
        let button = Control::Button(1);
        let mut held = Held(vec![key, button]);
        let mut attempts = Vec::new();
        assert!(
            held.release(|control, down, _| {
                assert!(!down);
                attempts.push(control);
                if control == button {
                    Err("OS did not accept release".into())
                } else {
                    Ok(())
                }
            })
            .is_err()
        );
        assert_eq!(attempts, [button, key]);
        assert_eq!(held.0, [button]);
        held.release(|_, _, _| Ok(())).unwrap();
        assert!(held.0.is_empty());
    }
}
