//! Enumerate MF activation objects without activating a camera or opening its reader.
use super::{Device, Item, Source};
use libloading::os::windows::Library;
use std::{ffi::CString, ptr, slice};
use windows::{
    Win32::{
        Foundation::E_POINTER,
        Media::MediaFoundation::{
            IMFActivate, IMFAttributes, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
            MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_VERSION, MFSTARTUP_LITE,
        },
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
    },
    core::{GUID, HRESULT, Interface},
};
use windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32;

type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;
type Shutdown = unsafe extern "system" fn() -> HRESULT;
type CreateAttributes = unsafe extern "system" fn(*mut Option<IMFAttributes>, u32) -> HRESULT;
type Enumerate = unsafe extern "system" fn(
    *mut std::ffi::c_void,
    *mut *mut Option<IMFActivate>,
    *mut u32,
) -> HRESULT;

pub(super) fn list() -> Result<Vec<Source>, String> {
    // Windows N can still use the native viewer without the optional Media Feature
    // Pack. Load MF only when the user requests a list of capture devices.
    let system_library = |name| {
        unsafe { Library::load_with_flags(name, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map_err(|e| format!("Windows Media Foundation is unavailable ({name}): {e}"))
    };
    let platform = system_library("mfplat.dll")?;
    let media = system_library("mf.dll")?;
    unsafe {
        let startup = platform
            .get::<Startup>(b"MFStartup\0")
            .map_err(|e| e.to_string())?;
        let shutdown = platform
            .get::<Shutdown>(b"MFShutdown\0")
            .map_err(|e| e.to_string())?;
        let attributes = platform
            .get::<CreateAttributes>(b"MFCreateAttributes\0")
            .map_err(|e| e.to_string())?;
        let enumerate = media
            .get::<Enumerate>(b"MFEnumDeviceSources\0")
            .map_err(|e| e.to_string())?;
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .map_err(|e| e.to_string())?;
        let result = startup(MF_VERSION, MFSTARTUP_LITE).ok().and_then(|()| {
            let devices = activation_objects(*attributes, *enumerate);
            let stopped = shutdown().ok();
            devices.and_then(|items| stopped.map(|()| items))
        });
        CoUninitialize();
        result.map_err(|e| format!("Could not list Windows video capture devices: {e}"))
    }
}

unsafe fn activation_objects(
    create: CreateAttributes,
    enumerate: Enumerate,
) -> windows::core::Result<Vec<Source>> {
    let mut attributes = None;
    let mut raw = ptr::null_mut();
    let mut count = 0;
    unsafe {
        create(&mut attributes, 1).ok()?;
        let attributes = attributes.ok_or_else(|| windows::core::Error::from_hresult(E_POINTER))?;
        attributes.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        enumerate(attributes.as_raw(), &mut raw, &mut count).ok()?;
    }
    let mut sources = Vec::new();
    if !raw.is_null() {
        // MF returns owned COM references in CoTaskMem. Take every reference
        // before freeing the array, including devices which lack an identity.
        for slot in unsafe { slice::from_raw_parts_mut(raw, count as usize) } {
            if let Some(device) = slot.take()
                && let Some(path) = attribute(
                    &device,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                )
                && let Ok(path) = CString::new(path)
            {
                let label = attribute(&device, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                    .unwrap_or_else(|| "Video capture device".into());
                sources.push(Source {
                    label,
                    item: Item::Device(std::sync::Arc::new(Device {
                        path,
                        capture: Default::default(),
                    })),
                });
            }
        }
        unsafe { CoTaskMemFree(Some(raw.cast())) };
    }
    Ok(sources)
}

fn attribute(device: &IMFActivate, key: &GUID) -> Option<String> {
    let length = unsafe { device.GetStringLength(key) }.ok()? as usize;
    if length == 0 {
        return None;
    }
    let mut text = vec![0; length + 1];
    unsafe { device.GetString(key, &mut text, None) }.ok()?;
    String::from_utf16(&text[..length]).ok()
}
