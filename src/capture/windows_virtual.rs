//! One local, host-owned software monitor. Only the display helper needs elevation.
use crate::resolution::Dimensions;
use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_CANCELLED, GetLastError, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        SECURITY_ATTRIBUTES,
    },
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        Threading::{CreateEventW, GetExitCodeProcess, SetEvent, WaitForSingleObject},
    },
    UI::{
        Shell::{
            SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            ShellExecuteExW,
        },
        WindowsAndMessaging::SW_HIDE,
    },
};

#[path = "windows_virtual_modes.rs"]
mod modes;
#[path = "windows_virtual_route.rs"]
mod route;
use route::Route;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

/// The future owns this from before the UAC prompt. A detached blocking worker
/// gets just a handle, so cancelling the future signals even during ShellExecuteEx.
#[derive(Debug)]
struct Stop(Arc<OwnedHandle>);

fn event(label: &str, token: uuid::Uuid) -> Result<OwnedHandle, String> {
    let name = wide(format!(r"Local\Zet.VirtualDisplay.{label}{token}"));
    let mut sd = ptr::null_mut();
    // The interactive owner and an administrator supplying different UAC
    // credentials can rendezvous in this session. Other users cannot signal it.
    let acl = windows_sys::w!("D:P(A;;GA;;;OW)(A;;GA;;;SY)(A;;GA;;;BA)");
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl,
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(format!(
            "Could not prepare the virtual display event: {}",
            io::Error::last_os_error()
        ));
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    let raw = unsafe { CreateEventW(&attributes, 1, 0, name.as_ptr()) };
    let status = unsafe { GetLastError() };
    unsafe { LocalFree(sd) };
    if raw.is_null() {
        return Err(format!(
            "Could not create the virtual display event: {}",
            io::Error::from_raw_os_error(status as i32)
        ));
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    if status == ERROR_ALREADY_EXISTS {
        return Err("Windows already has an event with this virtual display ID.".into());
    }
    Ok(handle)
}

impl Drop for Stop {
    fn drop(&mut self) {
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }
}

#[derive(Debug)]
pub(super) struct VirtualDisplay {
    _stop: Stop,
    helper: OwnedHandle,
    token: uuid::Uuid,
}

impl VirtualDisplay {
    pub(super) async fn create(size: Dimensions, fps: u16) -> Result<Self, String> {
        let token = uuid::Uuid::new_v4();
        let stop = Stop(Arc::new(event("", token)?));
        let ready = event("Ready.", token)?;
        let event = stop.0.clone();
        let helper = tokio::task::spawn_blocking(move || -> Result<OwnedHandle, String> {
            if signaled(&event, 0)? {
                return Err("Virtual display creation was cancelled.".into());
            }
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let helper = exe.with_file_name("virtual-display").join("ZetDisplay.exe");
            if !helper.is_file() {
                return Err("The virtual display helper is missing. Extract the entire Windows ZIP and start Zet.exe again.".into());
            }
            let process = launch(&helper, &token)?;
            wait_for_monitor(&process, &ready, &event, token, size, fps)?;
            Ok(process)
        })
        .await
        .map_err(|e| e.to_string())??;
        Ok(Self {
            _stop: stop,
            helper,
            token,
        })
    }

    pub(super) fn gdi_name(&self) -> Result<[u16; 32], String> {
        ensure_running(&self.helper)?;
        match route::find_owned(self.token)? {
            Route::Independent(name) => Ok(name),
            Route::Duplicated => Err("Windows is duplicating the Zet monitor. Choose Extend for this monitor in Windows Display settings.".into()),
            Route::Pending => Err("The Zet virtual monitor is no longer active.".into()),
        }
    }
}

fn wait_for_monitor(
    process: &OwnedHandle,
    ready: &OwnedHandle,
    stop: &OwnedHandle,
    token: uuid::Uuid,
    size: Dimensions,
    fps: u16,
) -> Result<(), String> {
    // The Windows PnP callback means the adapter exists. Its monitor
    // and the matching CCD path may become active afterwards.
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut requested_mode = None;
    loop {
        ensure_running(process)?;
        let route = if signaled(ready, 0)? {
            route::find_owned(token)?
        } else {
            Route::Pending
        };
        if let Route::Independent(name) = route {
            if let Some(now) = modes::current(&name) {
                let desired = match requested_mode {
                    Some((target, mode)) if target == name => mode,
                    _ => modes::preferred(&name, now, size, fps),
                };
                if desired == now {
                    // CCD can publish the new path a little before GDI attaches its HMONITOR.
                    if super::monitors()
                        .is_ok_and(|displays| super::find_owned_display(&displays, &name).is_ok())
                    {
                        return Ok(());
                    }
                } else if requested_mode != Some((name, desired))
                    && route::find_owned(token)? == route
                {
                    modes::apply(&name, desired)?;
                    requested_mode = Some((name, desired));
                }
            }
        } else {
            // Keep the adapter alive while Windows attaches it or the owner chooses Extend.
            requested_mode = None;
        }
        if Instant::now() >= deadline {
            let reason = if route == Route::Duplicated {
                "Windows is duplicating the Zet display. Retry Make Virtual and choose Extend for this monitor in Windows Display settings while it is being created."
            } else if requested_mode.is_some() {
                "Windows did not confirm the selected mode of Zet's virtual display."
            } else {
                "Windows did not expose an active monitor on Zet's virtual display adapter."
            };
            return Err(reason.into());
        }
        if signaled(stop, 150)? {
            return Err("Virtual display creation was cancelled.".into());
        }
    }
}

fn signaled(handle: &OwnedHandle, timeout_ms: u32) -> Result<bool, String> {
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), timeout_ms) } {
        WAIT_TIMEOUT => Ok(false),
        WAIT_OBJECT_0 => Ok(true),
        _ => Err(format!(
            "Could not check the virtual display lease: {}",
            io::Error::last_os_error()
        )),
    }
}

fn ensure_running(process: &OwnedHandle) -> Result<(), String> {
    if !signaled(process, 0)? {
        return Ok(());
    }
    let mut code = 0;
    if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } == 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    if code == 0 {
        return Err("The virtual display helper stopped.".into());
    }
    let error = if code & 0xffff_0000 == 0x8007_0000 {
        code & 0xffff
    } else {
        code
    };
    Err(format!(
        "Windows could not create Zet's virtual display (0x{code:08X}): {}",
        io::Error::from_raw_os_error(error as i32)
    ))
}

fn launch(path: &Path, token: &uuid::Uuid) -> Result<OwnedHandle, String> {
    let file = wide(path);
    let args = wide(format!("{} {}", std::process::id(), token));
    let mut exec = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        lpVerb: windows_sys::w!("runas"),
        lpFile: file.as_ptr(),
        lpParameters: args.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };
    // Shell extensions can use COM. Preserve an already-initialized apartment.
    let apartment = unsafe { CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let started = unsafe { ShellExecuteExW(&mut exec) };
    let error = (started == 0).then(io::Error::last_os_error);
    if apartment >= 0 {
        unsafe { CoUninitialize() };
    }
    if let Some(e) = error {
        return Err(if e.raw_os_error() == Some(ERROR_CANCELLED as i32) {
            "Windows authorization to create a virtual display was cancelled.".into()
        } else {
            format!("Could not start the virtual display helper: {e}")
        });
    }
    if exec.hProcess.is_null() {
        return Err("Windows did not return the virtual display helper process.".into());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(exec.hProcess) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_the_owner_signals_an_outstanding_helper_and_cannot_adopt_another_event() {
        let token = uuid::Uuid::new_v4();
        let stop = Stop(Arc::new(event("", token).unwrap()));
        let worker = stop.0.clone();
        assert!(event("", token).is_err());
        assert!(!signaled(&worker, 0).unwrap());
        drop(stop);
        assert!(signaled(&worker, 0).unwrap());
    }

    #[test]
    #[ignore = "run the Windows test executable as Zet.exe beside the packaged virtual-display folder"]
    fn packaged_helper_validates_the_parent_events_and_honors_cancellation_before_staging() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(exe.file_name().unwrap(), "Zet.exe");
        let helper = exe.with_file_name("virtual-display").join("ZetDisplay.exe");
        let pid = std::process::id().to_string();
        let run = |args: &[&str]| {
            std::process::Command::new(&helper)
                .args(args)
                .status()
                .unwrap()
                .code()
        };
        let token = uuid::Uuid::new_v4();
        let id = token.to_string();
        assert_eq!(run(&[]), Some(87)); // ERROR_INVALID_PARAMETER
        assert_eq!(run(&[&pid, "invalid"]), Some(87));
        // A pre-signaled stop exercises startup without staging a display driver.
        let stop = Stop(Arc::new(event("", token).unwrap()));
        let hold = stop.0.clone();
        drop(stop);
        assert!(signaled(&hold, 0).unwrap());
        assert_eq!(run(&[&pid, &id]), Some(2)); // missing Ready event
        let ready = event("Ready.", token).unwrap();
        assert_eq!(run(&[&pid, &id]), Some(0));
        assert!(!signaled(&ready, 0).unwrap());
    }
}
