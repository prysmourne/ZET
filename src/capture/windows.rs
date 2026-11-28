use super::gst::{DeviceGate, Input, device_caps};
use crate::resolution::Dimensions;
use std::{
    collections::HashSet,
    ffi::{CString, c_void},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
#[path = "windows_devices.rs"]
mod camera;
#[path = "windows_capture_info.rs"]
mod diagnostics;
#[path = "windows_virtual.rs"]
mod windows_virtual;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, RECT},
    Graphics::{
        Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        Gdi::{
            DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP,
            DISPLAY_DEVICE_MIRRORING_DRIVER, DISPLAY_DEVICEW, EnumDisplayDevicesW,
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
        },
    },
    System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        WindowsAndMessaging::{
            EDD_GET_DEVICE_INTERFACE_NAME, EnumWindows, GetClientRect, GetSystemMetrics,
            GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
            MONITORINFOF_PRIMARY, SM_CMONITORS,
        },
    },
};
use windows_virtual::VirtualDisplay;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Display {
    handle: usize,
    device: [u16; 32],
    size: (u32, u32),
    primary: bool,
}

// The OS may expose multiple monitor interfaces for a cloned display.
#[derive(Clone, Debug)]
enum MonitorIdentity {
    Interfaces(Box<[Box<[u16]>]>),
    Topology(Option<u32>),
}

#[derive(Clone, Debug)]
enum DisplayOwner {
    Existing(MonitorIdentity),
    Virtual(Arc<VirtualDisplay>),
}

#[derive(Debug, Clone)]
enum Item {
    MakeVirtual,
    Display(Display, DisplayOwner),
    Window { handle: usize, process: u32 },
    Device(Arc<Device>),
}

#[derive(Debug)]
struct Device {
    path: CString,
    capture: DeviceGate,
}

#[derive(Debug, Clone)]
pub struct Source {
    label: String,
    item: Item,
}

fn device_name(mut name: [u16; 32]) -> [u16; 32] {
    // Win32 promises a terminated device name, not the contents after its NUL.
    if let Some(end) = name.iter().position(|&unit| unit == 0) {
        name[end..].fill(0);
    }
    name
}

fn monitor(id: HMONITOR) -> Option<Display> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(id, &mut info.monitorInfo) } == 0 {
        return None;
    }
    let rect = info.monitorInfo.rcMonitor;
    Some(Display {
        handle: id as usize,
        device: device_name(info.szDevice),
        size: rect_size(rect)?,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
    })
}

fn rect_size(r: RECT) -> Option<(u32, u32)> {
    let w = u32::try_from(r.right.checked_sub(r.left)?).ok()?;
    let h = u32::try_from(r.bottom.checked_sub(r.top)?).ok()?;
    (w > 1 && h > 1).then_some((w, h))
}

const UNSTABLE_DISPLAYS: &str =
    "The display layout changed while Windows was enumerating monitors.";

pub(super) fn active_display_count() -> Option<usize> {
    let count = unsafe { GetSystemMetrics(SM_CMONITORS) };
    (count > 0).then_some(count as usize)
}

#[derive(Default)]
struct MonitorScan {
    displays: Vec<Display>,
    unreadable: bool,
}

impl MonitorScan {
    fn visible(
        mut self,
        count: usize,
        adapters: impl Iterator<Item = DISPLAY_DEVICEW>,
    ) -> Result<Vec<Display>, String> {
        // EnumDisplayMonitors can also return invisible mirrors, including ones
        // without a usable rectangle. SM_CMONITORS counts visible displays only.
        if count == 1 {
            self.displays.retain(|display| display.primary);
        } else if self.unreadable || self.displays.len() != count {
            let mut attached: HashSet<_> = adapters
                .filter(|a| {
                    a.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP != 0
                        && a.StateFlags & DISPLAY_DEVICE_MIRRORING_DRIVER == 0
                })
                .map(|a| device_name(a.DeviceName))
                .collect();
            self.displays
                .retain(|display| attached.remove(&display.device));
            if !attached.is_empty() {
                return Err(UNSTABLE_DISPLAYS.into());
            }
        }
        if self.displays.len() != count {
            return Err(UNSTABLE_DISPLAYS.into());
        }
        self.displays.sort_unstable_by_key(|d| d.handle);
        Ok(self.displays)
    }
}

fn monitors() -> Result<Vec<Display>, String> {
    unsafe extern "system" fn visit(id: HMONITOR, _: HDC, _: *mut RECT, ctx: LPARAM) -> i32 {
        let scan = unsafe { &mut *(ctx as *mut MonitorScan) };
        if let Some(display) = monitor(id) {
            scan.displays.push(display);
        } else {
            scan.unreadable = true;
        }
        1
    }
    let mut scan = MonitorScan::default();
    // Capture textures use physical pixels. Obtain every rectangle in that same
    // coordinate space even on a worker with a different inherited DPI context.
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if previous.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let ok = unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(visit),
            &mut scan as *mut MonitorScan as LPARAM,
        )
    };
    unsafe { SetThreadDpiAwarenessContext(previous) };
    if ok == 0 {
        return Err(UNSTABLE_DISPLAYS.into());
    }
    scan.visible(active_display_count().unwrap_or(0), display_adapters())
}

fn display_adapters() -> impl Iterator<Item = DISPLAY_DEVICEW> {
    (0..).map_while(|index| {
        let mut adapter = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        (unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut adapter, 0) } != 0)
            .then_some(adapter)
    })
}

fn topology_id() -> Option<u32> {
    // Microsoft exposes this Windows 11 API by name only. user32.dll is a
    // static import of the process, so the resolved function stays loaded.
    type GetTopology = unsafe extern "system" fn() -> u32;
    static GET: OnceLock<Option<GetTopology>> = OnceLock::new();
    let get = GET.get_or_init(|| unsafe {
        let module = GetModuleHandleW(windows_sys::w!("user32.dll"));
        GetProcAddress(module, c"GetCurrentMonitorTopologyId".as_ptr().cast())
            .map(|f| std::mem::transmute::<unsafe extern "system" fn() -> isize, GetTopology>(f))
    });
    get.map(|get| unsafe { get() })
}

fn interface_key(path: &[u16]) -> Option<Box<[u16]>> {
    let end = path
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(path.len());
    // Both Windows APIs return the same case-insensitive device interface path.
    (end != 0).then(|| {
        path[..end]
            .iter()
            .map(|&unit| {
                if (u16::from(b'a')..=u16::from(b'z')).contains(&unit) {
                    unit - u16::from(b'a' - b'A')
                } else {
                    unit
                }
            })
            .collect()
    })
}

fn monitor_interfaces(display: &Display) -> Vec<Box<[u16]>> {
    let mut paths = Vec::new();
    for index in 0.. {
        let mut entry = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if unsafe {
            EnumDisplayDevicesW(
                display.device.as_ptr(),
                index,
                &mut entry,
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
        } == 0
        {
            break;
        }
        if entry.StateFlags & DISPLAY_DEVICE_ACTIVE != 0
            && let Some(key) = interface_key(&entry.DeviceID)
        {
            paths.push(key);
        }
    }
    if paths.is_empty()
        && let Ok((routes, _)) = diagnostics::active_paths()
    {
        // An indirect monitor can have a CCD path before GDI exposes a child.
        // Only use a complete set of target paths for this particular source.
        for route in routes {
            if diagnostics::source_gdi_name(&route.sourceInfo) == Some(display.device) {
                let key = diagnostics::target_device_name(&route.targetInfo)
                    .and_then(|name| interface_key(&name.monitorDevicePath));
                let Some(key) = key else { return Vec::new() };
                paths.push(key);
            }
        }
    }
    paths.sort_unstable();
    paths.dedup();
    paths
}

impl MonitorIdentity {
    fn read(display: &Display) -> Self {
        let paths = monitor_interfaces(display);
        if paths.is_empty() {
            Self::Topology(topology_id())
        } else {
            Self::Interfaces(paths.into())
        }
    }

    fn verify(&self, display: &Display) -> Result<(), String> {
        let matches = match self {
            Self::Interfaces(paths) => paths.as_ref() == monitor_interfaces(display),
            // If Windows has since published an interface, the unchanged epoch
            // still identifies the anonymous target originally approved.
            Self::Topology(Some(epoch)) => topology_id() == Some(*epoch),
            Self::Topology(None) => {
                return Err("Windows could not identify the selected monitor.".into());
            }
        };
        if matches {
            Ok(())
        } else {
            Err("The selected display was replaced. Choose the source again.".into())
        }
    }
}

fn find_owned_display(displays: &[Display], name: &[u16; 32]) -> Result<Display, String> {
    let mut matching = displays.iter().filter(|d| d.device == *name);
    match (matching.next(), matching.next()) {
        (Some(display), None) => Ok(*display),
        _ => Err("Windows has not attached a distinct Zet virtual display to the desktop.".into()),
    }
}

fn window(id: HWND) -> Option<(u32, (u32, u32))> {
    let mut pid = 0;
    let mut rect = RECT::default();
    let mut cloaked = 0u32;
    unsafe {
        if IsWindowVisible(id) == 0
            || GetClientRect(id, &mut rect) == 0
            || GetWindowThreadProcessId(id, &mut pid) == 0
            || pid == std::process::id()
        {
            return None;
        }
        DwmGetWindowAttribute(
            id,
            DWMWA_CLOAKED as _,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        );
    }
    if cloaked != 0 {
        return None;
    }
    Some((pid, rect_size(rect)?))
}

impl Source {
    // Called before opening the selected source and after its first frame,
    // including for previews. Active DXGI sessions retain their IDXGIOutput.
    pub(super) fn check_capture_selection(&self) -> Result<(), String> {
        match &self.item {
            Item::MakeVirtual => Err("Start hosting to create the virtual display.".into()),
            Item::Display(display, owner) => {
                self.current_size()
                    .ok_or("The selected display is no longer available.")?;
                match owner {
                    DisplayOwner::Existing(identity) => identity.verify(display),
                    DisplayOwner::Virtual(lease) if lease.gdi_name()? == display.device => Ok(()),
                    DisplayOwner::Virtual(_) => Err(
                        "Windows reassigned the Zet display. Reconnect to resume the stream."
                            .into(),
                    ),
                }
            }
            Item::Window { .. } => self
                .current_size()
                .map(|_| ())
                .ok_or_else(|| "The selected window is no longer available.".into()),
            Item::Device(_) => Ok(()),
        }
    }

    pub(super) fn check_desktop_if_due(&self, watch: &mut LayoutWatch) -> Result<(), String> {
        if !matches!(self.item, Item::Display(..)) {
            return Ok(());
        }
        let now = Instant::now();
        if now >= watch.next {
            let topology = topology_id();
            // Windows changes this ID even when an unplug/replug restores the
            // old layout. Without it, revalidate the selected endpoints at 1 Hz.
            if topology.is_none() || topology != watch.topology {
                self.check_capture_selection()?;
                watch.topology = topology;
            }
            watch.next = now + Duration::from_secs(1);
        }
        Ok(())
    }

    pub(crate) fn kind(&self) -> super::SourceKind {
        match self.item {
            Item::MakeVirtual | Item::Display(..) => super::SourceKind::Display,
            Item::Window { .. } => super::SourceKind::Window,
            Item::Device(_) => super::SourceKind::Device,
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub(crate) fn make_virtual() -> Self {
        Self {
            label: "Make Virtual".into(),
            item: Item::MakeVirtual,
        }
    }

    pub(crate) fn is_make_virtual(&self) -> bool {
        matches!(self.item, Item::MakeVirtual)
    }

    pub async fn select_for_host(self, size: Dimensions, fps: u16) -> Result<Self, String> {
        if self.is_make_virtual() {
            let lease = Arc::new(VirtualDisplay::create(size, fps).await?);
            return tokio::task::spawn_blocking(move || Self::from_virtual(lease))
                .await
                .map_err(|e| e.to_string())?;
        }
        if let Item::Device(device) = &self.item {
            let present = devices().await?.into_iter().any(
                |s| matches!(s.item, Item::Device(candidate) if candidate.path == device.path),
            );
            if !present {
                return Err("The selected capture device was disconnected.".into());
            }
        } else {
            self.check_capture_selection()?;
        }
        Ok(self)
    }

    fn from_virtual(lease: Arc<VirtualDisplay>) -> Result<Self, String> {
        let name = lease.gdi_name()?;
        let display = find_owned_display(&monitors()?, &name)?;
        Ok(Self {
            label: "Zet Virtual Display".into(),
            item: Item::Display(display, DisplayOwner::Virtual(lease)),
        })
    }

    // Windows can reassign the GDI name and HMONITOR when another display
    // disconnects. Each new capture binds the same leased PnP device afresh.
    // The running DXGI graph remains pinned to the output it actually opened.
    pub(super) fn bind_for_capture(self) -> Result<Self, String> {
        match self.item {
            Item::Display(_, DisplayOwner::Virtual(lease)) => Self::from_virtual(lease),
            _ => Ok(self),
        }
    }

    fn current_size(&self) -> Option<(u32, u32)> {
        match &self.item {
            Item::Display(display, _) => monitor(display.handle as HMONITOR)
                .filter(|current| current.device == display.device)
                .map(|current| current.size),
            Item::Window { handle, process } => window(*handle as HWND)
                .filter(|(current, _)| current == process)
                .map(|(_, size)| size),
            Item::Device(_) | Item::MakeVirtual => None,
        }
    }

    pub(super) fn control_geometry(&self) -> Option<(u32, u32)> {
        let Item::Display(display, _) = &self.item else {
            return None;
        };
        if active_display_count() != Some(1) {
            return None;
        }
        monitor(display.handle as HMONITOR)
            .filter(|current| current.primary && current.device == display.device)
            .map(|current| current.size)
    }

    pub(super) fn device_gate(&self) -> Option<&DeviceGate> {
        match &self.item {
            Item::Device(device) => Some(&device.capture),
            _ => None,
        }
    }

    pub(super) fn input(&self, fps: u16, limit: Option<Dimensions>) -> Result<Input, String> {
        let target = match &self.item {
            Item::MakeVirtual => return Err("Start hosting to create the virtual display.".into()),
            Item::Display(display, _) => ScreenTarget::Monitor(display.handle),
            Item::Window { handle, .. } => ScreenTarget::Window(*handle),
            Item::Device(device) => {
                let caps = device_caps(fps, limit);
                return Ok(Input {
                    description: format!(
                        "mfvideosrc name=source ! capsfilter caps=\"{caps}\" ! decodebin"
                    ),
                    geometry: None,
                    device: Some(device.path.clone()),
                });
            }
        };
        self.check_capture_selection()?;
        let geometry = self
            .current_size()
            .ok_or("The selected Windows source is no longer available.")?;
        // Never give a window source a fallback monitor handle. If that
        // window closes WGC ends capture; the selection cannot widen.
        Ok(screen_input(target, fps, geometry))
    }
}

pub(super) struct LayoutWatch {
    next: Instant,
    topology: Option<u32>,
}

impl Default for LayoutWatch {
    fn default() -> Self {
        Self {
            next: Instant::now(),
            topology: None,
        }
    }
}

const GPU_RAW: &str = "video/x-raw(memory:D3D11Memory)";
const DXGI: &str =
    "d3d11screencapturesrc capture-api=dxgi strict-capture-api=true show-cursor=true";
const WGC: &str = "d3d11screencapturesrc capture-api=wgc strict-capture-api=true show-border=false show-cursor=true";

enum ScreenTarget {
    Monitor(usize),
    Window(usize),
}

fn screen_input(target: ScreenTarget, fps: u16, geometry: (u32, u32)) -> Input {
    let source = match target {
        ScreenTarget::Monitor(handle) => format!("{DXGI} name=source monitor-handle={handle}"),
        ScreenTarget::Window(handle) => {
            format!("{WGC} name=source window-handle={handle} window-capture-mode=client")
        }
    };
    Input {
        description: format!("{source} ! {GPU_RAW},framerate={fps}/1"),
        geometry: Some(geometry),
        device: None,
    }
}

pub async fn devices() -> Result<Vec<Source>, String> {
    tokio::task::spawn_blocking(camera::list)
        .await
        .map_err(|e| e.to_string())?
}

pub async fn sources() -> Result<Vec<Source>, String> {
    // Enumeration is synchronous and scoped to the local interactive desktop.
    unsafe extern "system" fn visit(id: HWND, ctx: LPARAM) -> i32 {
        if let Some((process, _)) = window(id) {
            let len = unsafe { GetWindowTextLengthW(id) };
            if len > 0 {
                let mut title = vec![0u16; len as usize + 1];
                let n = unsafe { GetWindowTextW(id, title.as_mut_ptr(), len + 1) };
                if n > 0 {
                    let entries = unsafe { &mut *(ctx as *mut Vec<Source>) };
                    entries.push(Source {
                        label: format!(
                            "Window · {}",
                            String::from_utf16_lossy(&title[..n as usize])
                        ),
                        item: Item::Window {
                            handle: id as usize,
                            process,
                        },
                    });
                }
            }
        }
        1
    }
    tokio::task::spawn_blocking(|| {
        let displays = monitors()?;
        let mut list = Vec::with_capacity(displays.len() + 1);
        list.push(Source::make_virtual());
        for d in displays {
            let len = d
                .device
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(d.device.len());
            let name = String::from_utf16_lossy(&d.device[..len]);
            list.push(Source {
                label: format!(
                    "Display {} · {} × {}",
                    name.trim_start_matches(r"\\.\"),
                    d.size.0,
                    d.size.1
                ),
                item: Item::Display(d, DisplayOwner::Existing(MonitorIdentity::read(&d))),
            });
        }
        let ctx = &mut list as *mut Vec<Source> as LPARAM;
        if unsafe { EnumWindows(Some(visit), ctx) } == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(list)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staggered_displays() -> [Display; 2] {
        let tile = |handle, primary| Display {
            handle,
            device: {
                let mut name = [0; 32];
                name[0] = handle as u16;
                name
            },
            size: (96, 64),
            primary,
        };
        [tile(11, false), tile(22, true)]
    }

    #[test]
    fn mirror_handles_are_excluded_without_collapsing_a_real_multi_monitor_desktop() {
        let [second, primary] = staggered_displays();
        let mut mirror = second;
        mirror.handle = 33;
        mirror.device[0] = 33;
        let scan = |displays| MonitorScan {
            displays,
            unreadable: true, // A second, zero-extent mirror was also enumerated.
        };
        let screens = scan(vec![mirror, primary])
            .visible(1, std::iter::empty())
            .unwrap();
        assert_eq!(screens, [primary]);
        assert!(scan(vec![mirror]).visible(1, std::iter::empty()).is_err());
        let adapter = |display: Display, flags| DISPLAY_DEVICEW {
            DeviceName: display.device,
            StateFlags: flags,
            ..Default::default()
        };
        let mut adapters = [
            adapter(primary, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP),
            adapter(second, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP),
            adapter(
                mirror,
                DISPLAY_DEVICE_ATTACHED_TO_DESKTOP | DISPLAY_DEVICE_MIRRORING_DRIVER,
            ),
        ];
        adapters[0].DeviceName[8] = 1; // Storage after the NUL is not part of the name.
        let screens = scan(vec![mirror, primary, second])
            .visible(2, adapters.iter().copied())
            .unwrap();
        assert_eq!(screens, [second, primary]);
        // The unreadable entry may really be the second active display.
        // Counting the two remaining handles alone would accept the mirror.
        assert!(
            scan(vec![mirror, primary])
                .visible(2, adapters.into_iter())
                .is_err()
        );
    }

    #[test]
    fn virtual_choice_is_available_before_any_device_exists_and_cannot_capture_by_itself() {
        let source = Source::make_virtual();
        assert_eq!(source.label(), "Make Virtual");
        assert_eq!(source.kind(), super::super::SourceKind::Display);
        assert!(source.is_make_virtual());
        assert!(source.input(60, None).is_err());
        assert!(source.input(1, None).is_err());
        assert!(source.control_geometry().is_none());
    }

    #[test]
    fn gdi_and_ccd_monitor_interfaces_compare_without_case_or_padding() {
        let wide = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        assert_eq!(
            interface_key(&wide("Display#VDD\0padding")),
            interface_key(&wide("DISPLAY#vdd"))
        );
        assert_eq!(interface_key(&[0, 42]), None);
        assert_ne!(
            interface_key(&wide("DISPLAY#A")),
            interface_key(&wide("DISPLAY#B"))
        );
    }

    #[test]
    fn reconnect_uses_the_current_owned_gdi_route_when_display_handles_are_recycled() {
        let [previous, other] = staggered_displays();
        let moved = Display {
            handle: 33,
            device: other.device,
            ..previous
        };
        let recycled = Display {
            handle: previous.handle,
            device: previous.device,
            ..other
        };
        let now = [recycled, moved];
        // The driver lease now resolves to the second GDI name; the former
        // output still exists and belongs to a different adapter.
        assert_eq!(find_owned_display(&now, &moved.device), Ok(moved));
        assert!(find_owned_display(&[recycled], &moved.device).is_err());
        assert!(find_owned_display(&[moved, moved], &moved.device).is_err());
        assert!(find_owned_display(&[], &moved.device).is_err());
    }

    #[test]
    fn windows_and_their_previews_are_strictly_scoped_to_the_chosen_hwnd() {
        for fps in [1, 60] {
            let window = screen_input(ScreenTarget::Window(222), fps, (800, 600));
            assert_eq!(
                window.description,
                format!(
                    "{WGC} name=source window-handle=222 window-capture-mode=client ! {GPU_RAW},framerate={fps}/1"
                )
            );
            assert!(
                window
                    .description
                    .contains("capture-api=wgc strict-capture-api=true show-border=false")
            );
            assert!(!window.description.contains("monitor-"));
            let display = screen_input(ScreenTarget::Monitor(333), fps, (800, 600));
            assert!(
                display
                    .description
                    .contains("capture-api=dxgi strict-capture-api=true")
            );
            assert!(display.description.contains("monitor-handle=333"));
            assert!(!display.description.contains("window-"));
        }
    }

    #[tokio::test]
    #[ignore = "requires a Windows interactive desktop"]
    async fn chooser_snapshot_is_valid_and_fails_closed_after_a_layout_change() {
        let list = sources().await.unwrap();
        let visible = active_display_count().unwrap();
        let individuals: Vec<_> = list
            .iter()
            .filter(|s| matches!(s.item, Item::Display(..)))
            .collect();
        assert_eq!(individuals.len(), visible);
        let eligibility = individuals[0].control_geometry();
        assert_eq!(eligibility.is_some(), visible == 1);
        let single = individuals[0].clone();
        assert_eq!(single.capture_description()["requestedApi"], "dxgi");
        assert!(
            single
                .select_for_host(Dimensions::FULL_HD, 60)
                .await
                .is_ok()
        );
        let mut reused = individuals[0].clone();
        let Item::Display(_, DisplayOwner::Existing(identity)) = &mut reused.item else {
            unreachable!()
        };
        // Same live HMONITOR, GDI name and resolution, different device instance.
        *identity = MonitorIdentity::Interfaces(vec![vec![0xffff].into()].into());
        assert!(reused.check_capture_selection().is_err());
        assert!(reused.input(1, None).is_err());
        let mut changed = LayoutWatch {
            topology: topology_id().map(|id| id.wrapping_add(1)),
            ..Default::default()
        };
        assert!(reused.check_desktop_if_due(&mut changed).is_err());
        assert!(
            reused
                .select_for_host(Dimensions::FULL_HD, 60)
                .await
                .is_err()
        );
        let mut disconnected = individuals[0].clone();
        let Item::Display(display, _) = &mut disconnected.item else {
            unreachable!()
        };
        display.device[0] ^= 1;
        assert!(
            disconnected
                .check_desktop_if_due(&mut LayoutWatch::default())
                .is_err()
        );
        if let Some((width, height)) = eligibility {
            crate::input::InputSession::open()
                .unwrap()
                .validate_display(width, height)
                .unwrap();
        }
        assert_eq!(list.iter().filter(|s| s.is_make_virtual()).count(), 1);
        assert!(list[0].is_make_virtual());
    }

    #[test]
    fn capture_device_keeps_its_opaque_path_and_cannot_control_the_desktop() {
        let path = CString::new(r#"\\?\usb#vid_1234&mi_00#camera "one"\global"#).unwrap();
        let with_path = |path| Source {
            label: "USB capture".into(),
            item: Item::Device(Arc::new(Device {
                path,
                capture: Default::default(),
            })),
        };
        let camera = with_path(path.clone());
        let other = with_path(CString::new(r"\\?\usb#another").unwrap());
        assert_eq!(camera.label(), other.label());
        assert_ne!(
            camera.input(60, Some(Dimensions::FULL_HD)).unwrap().device,
            other.input(60, Some(Dimensions::FULL_HD)).unwrap().device
        );
        let copy = camera.clone();
        assert!(std::ptr::eq(
            camera.device_gate().unwrap(),
            copy.device_gate().unwrap()
        ));
        assert_eq!(camera.kind(), super::super::SourceKind::Device);
        assert!(camera.control_geometry().is_none());
        let input = camera.input(60, Some(Dimensions::FULL_HD)).unwrap();
        assert_eq!(input.device, Some(path));
        assert!(input.geometry.is_none());
        assert!(input.description.starts_with("mfvideosrc name=source !"));
        assert!(!input.description.contains("device-index"));
        assert!(!input.description.contains("usb#"));
        assert!(
            input
                .description
                .contains("image/jpeg,width=1920,height=1080,framerate=60/1")
        );
    }
}
