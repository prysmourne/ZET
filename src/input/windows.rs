use super::{Control, Display};
use windows_sys::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint},
    UI::{
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::{
            GetSystemMetrics, SM_CMONITORS, SM_CXSCREEN, SM_CYSCREEN, XBUTTON1, XBUTTON2,
        },
    },
};

pub(super) fn check_permission() -> Result<(), String> {
    // Windows checks the target's integrity level on each SendInput call.
    Ok(())
}

pub(super) fn display() -> Result<Display, String> {
    // These queries inspect the interactive desktop and retain no handles.
    let (count, monitor, width, height) = unsafe {
        (
            GetSystemMetrics(SM_CMONITORS),
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
        )
    };
    if count != 1 {
        return Err("Remote control requires exactly one active display on the host.".into());
    }
    if monitor.is_null() || width <= 0 || height <= 0 {
        return Err("Could not determine the host display size.".into());
    }
    Ok(Display {
        id: monitor as usize,
        width: width as u32,
        height: height as u32,
    })
}

fn send(input: INPUT) -> Result<(), String> {
    // One initialized INPUT is live for the entire synchronous call.
    if unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) } == 1 {
        Ok(())
    } else {
        Err("Windows rejected the input. Check whether the target application is running with elevated privileges.".into())
    }
}

fn mouse_at(point: Option<(f64, f64)>, flags: MOUSE_EVENT_FLAGS, data: i32) -> Result<(), String> {
    if let Some((x, y)) = point {
        send_mouse(
            (x * 65535.0).round() as i32,
            (y * 65535.0).round() as i32,
            data,
            flags | MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
        )
    } else {
        send_mouse(0, 0, data, flags)
    }
}

pub(super) fn move_pointer(point: (f64, f64), _: Display, _: &[Control]) -> Result<(), String> {
    // SendInput takes normalized coordinates even on a display with DPI scaling.
    mouse_at(Some(point), 0, 0)
}

fn send_mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> Result<(), String> {
    let mouse = MOUSEINPUT {
        dx,
        dy,
        mouseData: data as u32,
        dwFlags: flags,
        ..Default::default()
    };
    send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: mouse },
    })
}

pub(super) fn move_relative(dx: i16, dy: i16, _: Display, _: &[Control]) -> Result<(), String> {
    // Preserve successive camera movements for games that read WM_MOUSEMOVE.
    send_mouse(
        i32::from(dx),
        i32::from(dy),
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_MOVE_NOCOALESCE,
    )
}

pub(super) fn wheel(x: i32, y: i32, _: &[Control]) -> Result<(), String> {
    // Unlike the browser's downward-positive Y, Win32 vertical wheel is
    // upward-positive. Horizontal wheel is rightward-positive on both.
    if y != 0 {
        send_mouse(0, 0, -y * 120, MOUSEEVENTF_WHEEL)?;
    }
    if x != 0 {
        send_mouse(0, 0, x * 120, MOUSEEVENTF_HWHEEL)?;
    }
    Ok(())
}

pub(super) fn control(
    control: Control,
    down: bool,
    cursor: Option<(f64, f64)>,
    _: Display,
    _: &[Control],
) -> Result<(), String> {
    match control {
        Control::Button(button) => {
            let (flag, data) = match (button, down) {
                (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (0, false) => (MOUSEEVENTF_LEFTUP, 0),
                (1, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (1, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (2, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (2, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (3, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
                (3, false) => (MOUSEEVENTF_XUP, XBUTTON1),
                (4, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
                (4, false) => (MOUSEEVENTF_XUP, XBUTTON2),
                _ => unreachable!(),
            };
            mouse_at(cursor, flag, i32::from(data))
        }
        Control::Key(code) => key(code, down),
    }
}

pub(super) fn repeat_key(code: u16, _: &[Control]) -> Result<(), String> {
    // Windows marks a keydown for a held key as autorepeat by itself.
    key(code, true)
}

fn key(code: u16, down: bool) -> Result<(), String> {
    let up = if down { 0 } else { KEYEVENTF_KEYUP };
    let key = match code >> 8 {
        // SendInput cannot express the E1 prefix of Pause.
        0xe1 => KEYBDINPUT {
            wVk: VK_PAUSE,
            dwFlags: up,
            ..Default::default()
        },
        prefix => KEYBDINPUT {
            wScan: code & 0xff,
            dwFlags: KEYEVENTF_SCANCODE
                | up
                | if prefix == 0xe0 {
                    KEYEVENTF_EXTENDEDKEY
                } else {
                    0
                },
            ..Default::default()
        },
    };
    send(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: key },
    })
}
