use super::{Control, Display};
use core_graphics::{
    display::CGDisplay,
    event::{
        CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
        ScrollEventUnit,
    },
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
}

pub(super) fn check_permission() -> Result<(), String> {
    // Read the process's real TCC grant without opening a system prompt.
    if unsafe { CGPreflightPostEventAccess() } {
        Ok(())
    } else {
        Err("In macOS System Settings, open Privacy & Security → Accessibility. Allow access for Zet or the terminal that launched it, then enable control again.".into())
    }
}

pub(super) fn display() -> Result<Display, String> {
    if CGDisplay::active_display_count().map_err(|_| "Could not list the host's displays.")? != 1 {
        return Err("Remote control requires exactly one active display on the host.".into());
    }
    let main = CGDisplay::main();
    // Quartz event locations and CGDisplayBounds use the same global point
    // space. Retina backing pixels may differ from both.
    let size = main.bounds().size;
    if size.width < 1.0 || size.height < 1.0 {
        return Err("Could not determine the host display size.".into());
    }
    Ok(Display {
        id: main.id as usize,
        width: size.width as u32,
        height: size.height as u32,
    })
}

fn source() -> Result<CGEventSource, String> {
    // The HTTP server may move work between threads. Keep the non-Send
    // Core Foundation source on its own thread, outside the shared session.
    thread_local! {
        static SOURCE: Result<CGEventSource, ()> = CGEventSource::new(CGEventSourceStateID::Private);
    }
    SOURCE
        .with(|source| source.clone())
        .map_err(|_| "Could not create a Quartz input source.".into())
}

fn modifier(key: u16) -> CGEventFlags {
    match key {
        0x38 | 0x3c => CGEventFlags::CGEventFlagShift,
        0x3b | 0x3e => CGEventFlags::CGEventFlagControl,
        0x3a | 0x3d => CGEventFlags::CGEventFlagAlternate,
        0x37 | 0x36 => CGEventFlags::CGEventFlagCommand,
        _ => CGEventFlags::empty(),
    }
}

fn flags(held: &[Control], change: Option<(Control, bool)>) -> CGEventFlags {
    let mut flags = CGEventFlags::empty();
    for &control in held {
        if let Control::Key(code) = control
            && change != Some((control, false))
        {
            flags |= modifier(code);
        }
    }
    if let Some((Control::Key(code), true)) = change {
        flags |= modifier(code);
    }
    flags
}

fn position((x, y): (f64, f64), display: Display) -> CGPoint {
    CGPoint::new(
        x * f64::from(display.width - 1),
        y * f64::from(display.height - 1),
    )
}

fn mouse_event(kind: CGEventType, point: CGPoint, button: u8) -> Result<CGEvent, String> {
    let quartz = match button {
        0 => CGMouseButton::Left,
        2 => CGMouseButton::Right,
        _ => CGMouseButton::Center,
    };
    let event = CGEvent::new_mouse_event(source()?, kind, point, quartz)
        .map_err(|_| "Could not create a Quartz mouse event.")?;
    // The bindings expose a three-variant CGMouseButton enum. Quartz stores
    // other mouse buttons in this integer field, including on drag events.
    if button >= 3 {
        event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, i64::from(button));
    }
    Ok(event)
}

fn mouse_motion(
    point: CGPoint,
    delta: Option<(i16, i16)>,
    held: &[Control],
) -> Result<CGEvent, String> {
    use CGEventType::*;
    let (event_type, button) = match [0, 2, 1, 3, 4]
        .into_iter()
        .find(|b| held.contains(&Control::Button(*b)))
    {
        Some(0) => (LeftMouseDragged, 0),
        Some(2) => (RightMouseDragged, 2),
        Some(b) => (OtherMouseDragged, b),
        None => (MouseMoved, 0),
    };
    let event = mouse_event(event_type, point, button)?;
    if let Some((dx, dy)) = delta {
        // A game can use Quartz deltas even when the visible cursor is
        // recentered by the game or remains at the edge of the monitor.
        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, i64::from(dx));
        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, i64::from(dy));
    }
    event.set_flags(flags(held, None));
    Ok(event)
}

fn current_location() -> Result<CGPoint, String> {
    CGEvent::new(source()?)
        .map(|event| event.location())
        .map_err(|_| "Could not read the current pointer position.".into())
}

pub(super) fn move_pointer(
    point: (f64, f64),
    display: Display,
    held: &[Control],
) -> Result<(), String> {
    mouse_motion(position(point, display), None, held)?.post(CGEventTapLocation::Session);
    Ok(())
}

fn relative_position(start: CGPoint, dx: i16, dy: i16, display: Display) -> CGPoint {
    CGPoint::new(
        (start.x + f64::from(dx)).clamp(0.0, f64::from(display.width - 1)),
        (start.y + f64::from(dy)).clamp(0.0, f64::from(display.height - 1)),
    )
}

pub(super) fn move_relative(
    dx: i16,
    dy: i16,
    display: Display,
    held: &[Control],
) -> Result<(), String> {
    let point = relative_position(current_location()?, dx, dy, display);
    mouse_motion(point, Some((dx, dy)), held)?.post(CGEventTapLocation::Session);
    Ok(())
}

fn scroll_event(x: i32, y: i32) -> Result<CGEvent, String> {
    // Quartz wheel 1 is positive up and wheel 2 positive left. Native
    // scroll preferences and the receiving app determine the final behavior.
    CGEvent::new_scroll_event(source()?, ScrollEventUnit::LINE, 2, -y, -x, 0)
        .map_err(|_| "Could not create a Quartz scroll event.".into())
}

pub(super) fn wheel(x: i32, y: i32, held: &[Control]) -> Result<(), String> {
    let event = scroll_event(x, y)?;
    event.set_flags(flags(held, None));
    event.post(CGEventTapLocation::Session);
    Ok(())
}

pub(super) fn repeat_key(code: u16, held: &[Control]) -> Result<(), String> {
    // Modifier keys do not autorepeat on macOS.
    if !modifier(code).is_empty() {
        return Ok(());
    }
    let event = CGEvent::new_keyboard_event(source()?, code, true)
        .map_err(|_| "Could not create a Quartz keyboard event.")?;
    event.set_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT, 1);
    event.set_flags(flags(held, None));
    event.post(CGEventTapLocation::Session);
    Ok(())
}

pub(super) fn control(
    control: Control,
    down: bool,
    cursor: Option<(f64, f64)>,
    display: Display,
    held: &[Control],
) -> Result<(), String> {
    let event = match control {
        Control::Key(code) => {
            let event = CGEvent::new_keyboard_event(source()?, code, down)
                .map_err(|_| "Could not create a Quartz keyboard event.")?;
            if !modifier(code).is_empty() {
                event.set_type(CGEventType::FlagsChanged);
            }
            event
        }
        Control::Button(button) => {
            use CGEventType::*;
            let event_type = match (button, down) {
                (0, true) => LeftMouseDown,
                (0, false) => LeftMouseUp,
                (2, true) => RightMouseDown,
                (2, false) => RightMouseUp,
                (_, true) => OtherMouseDown,
                (_, false) => OtherMouseUp,
            };
            let point = match cursor {
                Some(cursor) => position(cursor, display),
                None => current_location()?,
            };
            mouse_event(event_type, point, button)?
        }
    };
    event.set_flags(flags(held, Some((control, down))));
    event.post(CGEventTapLocation::Session);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quartz_side_buttons_keep_their_number_during_press_drag_and_release() {
        let point = CGPoint::new(14.0, 25.0);
        for b in [3, 4] {
            for kind in [CGEventType::OtherMouseDown, CGEventType::OtherMouseUp] {
                let event = mouse_event(kind, point, b).unwrap();
                assert_eq!(event.get_type() as u32, kind as u32);
                assert_eq!(
                    event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER),
                    i64::from(b)
                );
            }
            let drag = mouse_motion(point, Some((4, -1)), &[Control::Button(b)]).unwrap();
            assert_eq!(
                drag.get_type() as u32,
                CGEventType::OtherMouseDragged as u32
            );
            assert_eq!(
                drag.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER),
                i64::from(b)
            );
        }
    }

    #[test]
    fn detached_quartz_event_retains_raw_delta_at_screen_edge_and_drag_state() {
        // Build and inspect the event without posting any input to the system.
        let display = Display {
            id: 1,
            width: 100,
            height: 80,
        };
        let position = relative_position(CGPoint::new(99.0, 0.0), i16::MAX, -10, display);
        let event = mouse_motion(position, Some((i16::MAX, -10)), &[Control::Button(0)]).unwrap();
        assert_eq!(event.location().x, 99.0);
        assert_eq!(event.location().y, 0.0);
        assert_eq!(
            event.get_type() as u32,
            CGEventType::LeftMouseDragged as u32
        );
        assert_eq!(
            event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X),
            i64::from(i16::MAX)
        );
        assert_eq!(
            event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y),
            -10
        );
    }

    #[test]
    fn detached_quartz_scroll_uses_vertical_and_horizontal_wheel_signs() {
        let event = scroll_event(2, -3).unwrap();
        assert_eq!(
            event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
            3
        );
        assert_eq!(
            event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2),
            -2
        );
    }

    #[test]
    fn releasing_one_shift_preserves_the_other() {
        let left = Control::Key(0x38);
        let right = Control::Key(0x3c);
        assert_eq!(
            flags(&[left, right], Some((left, false))),
            CGEventFlags::CGEventFlagShift
        );
        assert!(flags(&[left], Some((left, false))).is_empty());
    }
}
