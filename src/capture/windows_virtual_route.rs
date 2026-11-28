//! Resolve the active CCD target through its PnP device ancestry. Display
//! numbers and friendly names are neither ownership nor stable identifiers.
use super::super::diagnostics::{active_paths, source_gdi_name, target_device_name};
use std::io;
use uuid::Uuid;
use windows_sys::{
    Win32::{
        Devices::{
            DeviceAndDriverInstallation::{
                CM_Get_DevNode_PropertyW, CM_Get_Device_Interface_PropertyW, CM_Get_Parent,
                CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS, MAX_DEVICE_ID_LEN,
            },
            Display::{
                DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
                DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
                DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
                DisplayConfigGetDeviceInfo,
            },
            Properties::{
                DEVPKEY_Device_ContainerId, DEVPKEY_Device_InstanceId, DEVPROP_TYPE_GUID,
                DEVPROP_TYPE_STRING,
            },
        },
        Foundation::{ERROR_INSUFFICIENT_BUFFER, LUID},
        Graphics::Gdi::{
            DISPLAYCONFIG_PATH_CLONE_GROUP_INVALID, DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE,
        },
    },
    core::GUID,
};

fn in_owned_container(node: u32, token: Uuid) -> bool {
    let mut kind = 0;
    let mut bytes = [0u8; size_of::<GUID>()];
    let mut size = bytes.len() as u32;
    if unsafe {
        CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_ContainerId,
            &mut kind,
            bytes.as_mut_ptr(),
            &mut size,
            0,
        )
    } != CR_SUCCESS
        || kind != DEVPROP_TYPE_GUID
        || size as usize != bytes.len()
    {
        return false;
    }
    // A COM GUID stores Data1/2/3 in little-endian order.
    Uuid::from_bytes_le(bytes) == token
}

fn belongs_to(path: &[u16], token: Uuid) -> bool {
    if path[0] == 0 {
        return false;
    }
    let mut id = [0u16; MAX_DEVICE_ID_LEN as usize + 1];
    let mut kind = 0;
    let mut size = MAX_DEVICE_ID_LEN * 2;
    let mut node = 0;
    if unsafe {
        CM_Get_Device_Interface_PropertyW(
            path.as_ptr(),
            &DEVPKEY_Device_InstanceId,
            &mut kind,
            id.as_mut_ptr().cast(),
            &mut size,
            0,
        )
    } != CR_SUCCESS
        || kind != DEVPROP_TYPE_STRING
        || unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) }
            != CR_SUCCESS
    {
        return false;
    }
    loop {
        if in_owned_container(node, token) {
            return true;
        }
        let mut parent = 0;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
            return false;
        }
        node = parent;
    }
}

fn adapter_path(id: LUID) -> Option<[u16; 128]> {
    let mut name = DISPLAYCONFIG_ADAPTER_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
            adapterId: id,
            id: 0,
        },
        ..Default::default()
    };
    (unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } == 0).then_some(name.adapterDevicePath)
}

fn source_position(
    path: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Option<(i32, i32)> {
    let mut index = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
    if path.flags & DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE != 0 {
        index >>= 16;
    }
    let mode = modes.get(index as usize)?;
    if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
        return None;
    }
    let point = unsafe { mode.Anonymous.sourceMode }.position;
    Some((point.x, point.y))
}

fn clone_group(path: &DISPLAYCONFIG_PATH_INFO) -> Option<u32> {
    // Only the packed low half is a clone-group ID with virtual-mode awareness.
    let packed = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
    let group = packed & 0xffff;
    (path.flags & DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE != 0
        && packed >> 16 == 0xffff
        && group != DISPLAYCONFIG_PATH_CLONE_GROUP_INVALID)
        .then_some(group)
}

fn shares_desktop(
    a: &DISPLAYCONFIG_PATH_INFO,
    b: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> bool {
    let (sa, sb) = (&a.sourceInfo, &b.sourceInfo);
    (sa.id == sb.id
        && sa.adapterId.LowPart == sb.adapterId.LowPart
        && sa.adapterId.HighPart == sb.adapterId.HighPart)
        || clone_group(a).is_some_and(|id| clone_group(b) == Some(id))
        || source_position(a, modes).is_some_and(|pos| source_position(b, modes) == Some(pos))
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Route {
    Pending,
    Duplicated,
    Independent([u16; 32]),
}

pub(super) fn find_owned(token: Uuid) -> Result<Route, String> {
    let (paths, modes) = match active_paths() {
        Ok(layout) => layout,
        Err(ERROR_INSUFFICIENT_BUFFER) => return Ok(Route::Pending),
        Err(e) => {
            return Err(format!(
                "Could not query the Windows display layout: {}",
                io::Error::from_raw_os_error(e as i32)
            ));
        }
    };
    let mut selected = None;
    for (index, p) in paths.iter().enumerate() {
        // Some indirect paths expose the render adapter's LUID. The monitor
        // interface still leads to the owning software device in that case.
        let ours = target_device_name(&p.targetInfo)
            .is_some_and(|n| belongs_to(&n.monitorDevicePath, token))
            || adapter_path(p.targetInfo.adapterId).is_some_and(|n| belongs_to(&n, token));
        if ours && selected.replace(index).is_some() {
            return Err("The virtual display driver created several outputs. Configure it for one monitor and try Make Virtual again.".into());
        }
    }
    let Some(index) = selected else {
        return Ok(Route::Pending);
    };
    if paths
        .iter()
        .enumerate()
        .any(|(other, p)| other != index && shares_desktop(&paths[index], p, &modes))
    {
        return Ok(Route::Duplicated);
    }
    Ok(source_gdi_name(&paths[index].sourceInfo).map_or(Route::Pending, Route::Independent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_clone_sources_groups_and_overlapping_desktops_on_distinct_adapters() {
        let mut a = DISPLAYCONFIG_PATH_INFO::default();
        let mut b = DISPLAYCONFIG_PATH_INFO::default();
        assert!(shares_desktop(&a, &b, &[]));
        b.sourceInfo.adapterId.LowPart = 2;
        assert!(!shares_desktop(&a, &b, &[]));
        a.flags = DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE;
        b.flags = a.flags;
        a.sourceInfo.Anonymous.modeInfoIdx = 0xffff_0001;
        b.sourceInfo.Anonymous.modeInfoIdx = 0xffff_0001;
        assert!(shares_desktop(&a, &b, &[]));
        b.sourceInfo.Anonymous.modeInfoIdx = 0xffff_0002;
        assert!(!shares_desktop(&a, &b, &[]));
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); 2];
        for mode in &mut modes {
            mode.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
        }
        a.sourceInfo.Anonymous.modeInfoIdx = 0x0000_ffff;
        b.sourceInfo.Anonymous.modeInfoIdx = 0x0001_ffff;
        assert!(shares_desktop(&a, &b, &modes));
        modes[1].Anonymous.sourceMode.position.x = 1920;
        assert!(!shares_desktop(&a, &b, &modes));
    }
}
