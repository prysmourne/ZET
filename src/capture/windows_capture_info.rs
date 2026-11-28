//! Snapshot of the selected Windows desktop paths, taken once when a stream starts.
use super::{Display, DisplayOwner, Item, Source, device_name, display_adapters};
use serde_json::{Value, json};
use std::{ptr, slice};
use windows_sys::Win32::{
    Devices::Display::*,
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_SUCCESS},
    Graphics::Gdi::{
        DEVMODEW, DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE, DM_DISPLAYFREQUENCY,
        ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW,
    },
};

impl Source {
    pub(crate) fn capture_description(&self) -> Value {
        let (kind, api, displays, size): (_, _, &[Display], _) = match &self.item {
            Item::MakeVirtual => ("virtual-display", "dxgi", &[], None),
            Item::Display(display, owner) => (
                if matches!(owner, DisplayOwner::Virtual(_)) {
                    "virtual-display"
                } else {
                    "display"
                },
                "dxgi",
                slice::from_ref(display),
                self.current_size(),
            ),
            Item::Window { .. } => ("window", "wgc", &[], self.current_size()),
            Item::Device(_) => ("device", "media-foundation", &[], None),
        };
        json!({
            "kind": kind,
            "requestedApi": api,
            "width": size.map(|s| s.0),
            "height": size.map(|s| s.1),
            "selectedDisplayCount": displays.len(),
            "composited": displays.len() > 1,
            "displays": describe_displays(displays),
        })
    }
}

fn describe_displays(displays: &[Display]) -> Vec<Value> {
    if displays.is_empty() {
        return Vec::new();
    }
    let targets = active_targets(displays);
    let adapters: Vec<_> = display_adapters().collect();
    displays
        .iter()
        .enumerate()
        .map(|(i, display)| {
            let adapter = adapters
                .iter()
                .find(|a| device_name(a.DeviceName) == display.device);
            json!({
                "width": display.size.0,
                "height": display.size.1,
                "gdiRefreshHz": gdi_refresh(display),
                "desktopAdapter": adapter.and_then(|a| wide_text(&a.DeviceString)),
                "targets": targets.as_ref().map(|paths| &paths[i]),
            })
        })
        .collect()
}

fn gdi_refresh(display: &Display) -> Option<u32> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let ok =
        unsafe { EnumDisplaySettingsW(display.device.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode) }
            != 0;
    (ok && mode.dmFields & DM_DISPLAYFREQUENCY != 0 && mode.dmDisplayFrequency > 1)
        .then_some(mode.dmDisplayFrequency)
}

fn wide_text(units: &[u16]) -> Option<String> {
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    (end > 0).then(|| String::from_utf16_lossy(&units[..end]))
}

fn hz(rate: DISPLAYCONFIG_RATIONAL) -> Option<f64> {
    (rate.Numerator != 0 && rate.Denominator != 0)
        .then(|| f64::from(rate.Numerator) / f64::from(rate.Denominator))
}

fn active_targets(displays: &[Display]) -> Option<Vec<Vec<Value>>> {
    let (paths, modes) = active_paths().ok()?;
    let mut targets = vec![Vec::new(); displays.len()];
    for path in &paths {
        if let Some(name) = source_gdi_name(&path.sourceInfo)
            && let Some(i) = displays.iter().position(|d| d.device == name)
        {
            let parsec_name = target_device_name(&path.targetInfo)
                .and_then(|name| wide_text(&name.monitorFriendlyDeviceName))
                .map(|name| name.to_ascii_lowercase().contains("parsec"));
            targets[i].push(describe_target(path, &modes, parsec_name));
        }
    }
    Some(targets)
}

type DisplayPaths = (Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>);

pub(super) fn active_paths() -> Result<DisplayPaths, u32> {
    let mut flags = QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE | QDC_VIRTUAL_REFRESH_RATE_AWARE;
    // The topology can change between sizing and reading the arrays.
    for _ in 0..3 {
        match read_paths(flags) {
            Err(ERROR_INSUFFICIENT_BUFFER) => continue,
            Err(ERROR_INVALID_PARAMETER) if flags & QDC_VIRTUAL_REFRESH_RATE_AWARE != 0 => {
                flags &= !QDC_VIRTUAL_REFRESH_RATE_AWARE;
            }
            result => return result,
        }
    }
    Err(ERROR_INSUFFICIENT_BUFFER)
}

fn read_paths(flags: u32) -> Result<DisplayPaths, u32> {
    let (mut paths_len, mut modes_len) = (0, 0);
    let status = unsafe { GetDisplayConfigBufferSizes(flags, &mut paths_len, &mut modes_len) };
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    // A headless desktop can have no active paths while the indirect monitor
    // is arriving. QueryDisplayConfig expects a nonempty path buffer.
    if paths_len == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); paths_len as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); modes_len as usize];
    let status = unsafe {
        QueryDisplayConfig(
            flags,
            &mut paths_len,
            paths.as_mut_ptr(),
            &mut modes_len,
            modes.as_mut_ptr(),
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    paths.truncate(paths_len as usize);
    modes.truncate(modes_len as usize);
    Ok((paths, modes))
}

pub(super) fn source_gdi_name(source: &DISPLAYCONFIG_PATH_SOURCE_INFO) -> Option<[u16; 32]> {
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: source.adapterId,
            id: source.id,
        },
        ..Default::default()
    };
    (unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } == 0)
        .then(|| device_name(name.viewGdiDeviceName))
}

fn signal_refresh(
    path: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Option<f64> {
    // Virtual-mode-aware paths pack desktopModeInfoIdx and targetModeInfoIdx
    // into the low/high halves respectively. Use the selected path's own index.
    let index = unsafe { path.targetInfo.Anonymous.modeInfoIdx };
    let index = if path.flags & DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE != 0 {
        index >> 16
    } else {
        index
    };
    let mode = modes.get(index as usize)?;
    if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_TARGET {
        return None;
    }
    hz(unsafe { mode.Anonymous.targetMode }
        .targetVideoSignalInfo
        .vSyncFreq)
}

pub(super) fn target_device_name(
    target: &DISPLAYCONFIG_PATH_TARGET_INFO,
) -> Option<DISPLAYCONFIG_TARGET_DEVICE_NAME> {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: target.adapterId,
            id: target.id,
        },
        ..Default::default()
    };
    // Device paths are used only on the host and are never exported in logs.
    (unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } == 0).then_some(name)
}

fn describe_target(
    path: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
    parsec_name: Option<bool>,
) -> Value {
    let target = &path.targetInfo;
    let technology = match target.outputTechnology {
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL => "indirect-virtual",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED => "indirect-wired",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST => "miracast",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL => "internal",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI => "hdmi",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI => "dvi",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15 => "vga",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS => "lvds",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL => "displayport",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED => "embedded-displayport",
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL => "usb-displayport",
        _ => "other",
    };
    json!({
        "outputTechnology": technology,
        "outputTechnologyCode": target.outputTechnology,
        "pathRefreshHz": hz(target.refreshRate),
        "signalRefreshHz": signal_refresh(path, modes),
        "monitorNameMentionsParsec": parsec_name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_signal_refresh_from_the_selected_path_including_virtual_modes() {
        let mut mode = DISPLAYCONFIG_TARGET_MODE::default();
        mode.targetVideoSignalInfo.vSyncFreq = DISPLAYCONFIG_RATIONAL {
            Numerator: 120_000,
            Denominator: 1001,
        };
        let modes = [
            DISPLAYCONFIG_MODE_INFO::default(),
            DISPLAYCONFIG_MODE_INFO {
                infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
                Anonymous: DISPLAYCONFIG_MODE_INFO_0 { targetMode: mode },
                ..Default::default()
            },
        ];
        let mut path = DISPLAYCONFIG_PATH_INFO::default();
        path.targetInfo.Anonymous.modeInfoIdx = 1;
        let expected = 120_000.0 / 1001.0;
        assert_eq!(signal_refresh(&path, &modes), Some(expected));
        path.flags = DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE;
        path.targetInfo.Anonymous.modeInfoIdx = (1 << 16) | 0xffff;
        assert_eq!(signal_refresh(&path, &modes), Some(expected));
        path.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL;
        path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: 60_000,
            Denominator: 1001,
        };
        let description = describe_target(&path, &modes, Some(true));
        assert_eq!(description["outputTechnology"], "indirect-virtual");
        assert_eq!(description["pathRefreshHz"], 60_000.0 / 1001.0);
        assert_eq!(description["signalRefreshHz"], expected);
        assert_eq!(description["monitorNameMentionsParsec"], true);
        path.targetInfo.Anonymous.modeInfoIdx = 0xffff0000;
        assert_eq!(signal_refresh(&path, &modes), None);
        assert_eq!(hz(DISPLAYCONFIG_RATIONAL::default()), None);
    }
}
