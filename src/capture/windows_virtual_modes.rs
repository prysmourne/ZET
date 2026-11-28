//! Negotiate a progressive mode the new monitor actually advertised. A mode
//! change is temporary and targets only the selected display in extended mode.
use crate::resolution::Dimensions;
use std::ptr;
use windows_sys::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_INTERLACED,
    DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Mode {
    size: Dimensions,
    hz: u32,
}

fn read(display: &[u16; 32], index: u32) -> Option<DEVMODEW> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    (unsafe { EnumDisplaySettingsW(display.as_ptr(), index, &mut mode) } != 0).then_some(mode)
}

impl From<DEVMODEW> for Mode {
    fn from(m: DEVMODEW) -> Self {
        Self {
            size: Dimensions {
                width: m.dmPelsWidth,
                height: m.dmPelsHeight,
            },
            hz: m.dmDisplayFrequency,
        }
    }
}

pub(super) fn current(display: &[u16; 32]) -> Option<Mode> {
    read(display, ENUM_CURRENT_SETTINGS).map(Mode::from)
}

fn choose(modes: impl Iterator<Item = Mode>, current: Mode, size: Dimensions, fps: u16) -> Mode {
    modes
        .filter(|m| {
            (m.size == size || m.size == Dimensions::FULL_HD || m.size == current.size) && m.hz > 1
        })
        .min_by_key(|m| {
            (
                m.size != size,
                m.size != Dimensions::FULL_HD,
                m.hz.abs_diff(u32::from(fps)),
                std::cmp::Reverse(m.hz),
            )
        })
        .unwrap_or(current)
}

pub(super) fn preferred(display: &[u16; 32], current: Mode, size: Dimensions, fps: u16) -> Mode {
    let modes = (0..)
        .map_while(|i| read(display, i))
        .filter(|m| {
            m.dmBitsPerPel >= 24 && unsafe { m.Anonymous2.dmDisplayFlags } & DM_INTERLACED == 0
        })
        .map(Mode::from);
    choose(modes, current, size, fps)
}

pub(super) fn apply(display: &[u16; 32], mode: Mode) -> Result<(), String> {
    let set = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
        dmPelsWidth: mode.size.width,
        dmPelsHeight: mode.size.height,
        dmDisplayFrequency: mode.hz,
        ..Default::default()
    };
    let result = unsafe {
        ChangeDisplaySettingsExW(display.as_ptr(), &set, ptr::null_mut(), 0, ptr::null())
    };
    if result == DISP_CHANGE_SUCCESSFUL {
        Ok(())
    } else {
        Err(format!(
            "Windows could not apply {} at {} Hz to Zet's virtual display (display status {result}).",
            mode.size, mode.hz
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_mode_prefers_requested_pixels_then_1080p_with_the_nearest_real_refresh() {
        let mode = |size, hz| Mode { size, hz };
        let hd = Dimensions::HD;
        let full = Dimensions::FULL_HD;
        let custom = Dimensions {
            width: 3420,
            height: 2148,
        };
        let list = [mode(hd, 60), mode(full, 60), mode(full, 120), mode(hd, 144)];
        assert_eq!(
            choose(list.into_iter(), list[0], custom, 120),
            mode(full, 120)
        );
        assert_eq!(choose(list.into_iter(), list[0], hd, 120), mode(hd, 144));
        assert_eq!(choose(list.into_iter(), list[0], full, 90), mode(full, 120));
        assert_eq!(choose([].into_iter(), list[0], custom, 144), list[0]);
    }
}
