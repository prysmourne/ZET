use crate::resolution::Dimensions;
use eframe::{EframeWinitApplication, UserEvent, egui::Context};
use std::{cell::RefCell, rc::Rc, sync::mpsc};
use winit::{
    application::ApplicationHandler,
    event::{DeviceEvent, DeviceId, StartCause, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoop},
    monitor::MonitorHandle,
    window::WindowId,
};

/// Keep the last usable list while the settings page refreshes it in the background.
#[derive(Default)]
pub struct DisplayModes {
    requested: Option<Context>,
    pending: Option<mpsc::Receiver<Vec<Dimensions>>>,
    monitors: Option<Vec<(MonitorHandle, Dimensions)>>,
    primary: Option<Dimensions>,
    pub sizes: Vec<Dimensions>,
}

pub type SharedModes = Rc<RefCell<DisplayModes>>;

impl DisplayModes {
    pub fn request(&mut self, ctx: &Context, refresh_modes: bool) {
        if refresh_modes {
            self.monitors = None;
        }
        self.requested = Some(ctx.clone());
        ctx.request_repaint();
    }

    fn refresh(&mut self, event_loop: &ActiveEventLoop) {
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            self.primary = event_loop.primary_monitor().map(|monitor| {
                let size = monitor.size();
                Dimensions {
                    width: size.width,
                    height: size.height,
                }
            });
        }
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok(sizes) => self.sizes = sizes,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => self.monitors = None,
            }
            self.pending = None;
        }
        let Some(ctx) = self.requested.take() else {
            return;
        };
        // Only the monitor snapshot needs the event loop. Opening the picker
        // again reuses its list unless a monitor or its current mode changed.
        let monitors: Vec<_> = event_loop
            .available_monitors()
            .map(|monitor| {
                let size = monitor.size();
                (
                    monitor,
                    Dimensions {
                        width: size.width,
                        height: size.height,
                    },
                )
            })
            .collect();
        if self.monitors.as_ref() == Some(&monitors) {
            return;
        }
        self.monitors = Some(monitors.clone());
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        tokio::task::spawn_blocking(move || {
            let mut sizes = vec![Dimensions::HD, Dimensions::FULL_HD];
            for (monitor, current) in monitors {
                sizes.push(current);
                #[cfg(target_os = "macos")]
                {
                    use winit::platform::macos::MonitorHandleExtMacOS;
                    mac_display_modes(monitor.native_id(), &mut sizes);
                }
                #[cfg(not(target_os = "macos"))]
                sizes.extend(monitor.video_modes().map(|mode| {
                    let size = mode.size();
                    Dimensions {
                        width: size.width,
                        height: size.height,
                    }
                }));
            }
            sizes.retain(|s| s.validate().is_ok());
            sizes.sort_unstable_by_key(|s| (u64::from(s.width) * u64::from(s.height), *s));
            sizes.dedup();
            if tx.send(sizes).is_ok() {
                ctx.request_repaint();
            }
        });
    }
}

#[cfg(target_os = "macos")]
fn mac_display_modes(display: u32, sizes: &mut Vec<Dimensions>) {
    use core_foundation::{
        array::CFArray, base::TCFType, boolean::CFBoolean, dictionary::CFDictionary,
        string::CFString,
    };
    use core_graphics::display::{
        CGDisplayCopyAllDisplayModes, CGDisplayModeGetPixelHeight, CGDisplayModeGetPixelWidth,
        kCGDisplayShowDuplicateLowResolutionModes,
    };
    // CoreGraphics omits scaled Retina modes (sometimes even the active one)
    // unless this option is set. Read pixels while the returned array owns the modes.
    unsafe {
        let key = CFString::wrap_under_get_rule(kCGDisplayShowDuplicateLowResolutionModes);
        let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
        let raw = CGDisplayCopyAllDisplayModes(display, options.as_concrete_TypeRef());
        if raw.is_null() {
            return;
        }
        let modes: CFArray = CFArray::wrap_under_create_rule(raw);
        for item in &modes {
            let mode = (*item).cast_mut().cast();
            sizes.push(Dimensions {
                width: CGDisplayModeGetPixelWidth(mode) as u32,
                height: CGDisplayModeGetPixelHeight(mode) as u32,
            });
        }
    }
}

/// The display where the game window opens. macOS and Windows place it on the
/// primary display. Other window managers choose, so assume the launcher's display.
pub fn game_display(modes: &SharedModes, ctx: &Context) -> Option<Dimensions> {
    let primary = modes.borrow().primary;
    primary
        .filter(|size| size.validate().is_ok())
        .or_else(|| current(ctx))
}

pub fn current(ctx: &Context) -> Option<Dimensions> {
    let points = ctx.input(|i| i.viewport().monitor_size)?;
    // egui reports the monitor in UI points, including the user's UI zoom.
    let pixels = points * ctx.pixels_per_point();
    let size = Dimensions {
        width: pixels.x.round() as u32,
        height: pixels.y.round() as u32,
    };
    size.validate().ok().map(|()| size)
}

pub fn run(
    options: eframe::NativeOptions,
    modes: SharedModes,
    create: eframe::AppCreator<'_>,
) -> eframe::Result {
    let event_loop = EventLoop::with_user_event().build()?;
    let inner = eframe::create_native("Zet", options, create, &event_loop);
    event_loop.run_app(&mut LauncherWindow { modes, inner })?;
    Ok(())
}

struct LauncherWindow<'a> {
    modes: SharedModes,
    inner: EframeWinitApplication<'a>,
}

impl ApplicationHandler<UserEvent> for LauncherWindow<'_> {
    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if event == WindowEvent::RedrawRequested {
            self.modes.borrow_mut().refresh(el);
        }
        self.inner.window_event(el, id, event);
    }
    fn resumed(&mut self, el: &ActiveEventLoop) {
        self.inner.resumed(el);
    }
    fn suspended(&mut self, el: &ActiveEventLoop) {
        self.inner.suspended(el);
    }
    fn new_events(&mut self, el: &ActiveEventLoop, cause: StartCause) {
        self.inner.new_events(el, cause);
    }
    fn user_event(&mut self, el: &ActiveEventLoop, event: UserEvent) {
        self.inner.user_event(el, event);
    }
    fn device_event(&mut self, el: &ActiveEventLoop, id: DeviceId, event: DeviceEvent) {
        self.inner.device_event(el, id, event);
    }
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        self.inner.about_to_wait(el);
    }
    fn exiting(&mut self, el: &ActiveEventLoop) {
        self.inner.exiting(el);
    }
    fn memory_warning(&mut self, el: &ActiveEventLoop) {
        self.inner.memory_warning(el);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{RawInput, ViewportId, vec2};

    #[test]
    fn client_uses_monitor_pixels_including_retina_and_ui_zoom() {
        let ctx = Context::default();
        ctx.set_zoom_factor(1.25);
        let mut input = RawInput::default();
        let view = input.viewports.get_mut(&ViewportId::ROOT).unwrap();
        view.native_pixels_per_point = Some(2.);
        view.monitor_size = Some(vec2(1024., 665.6));
        let _ = ctx.run(input, |ctx| {
            let pixels = current(ctx).unwrap();
            assert_eq!(
                pixels,
                Dimensions {
                    width: 2560,
                    height: 1664
                }
            );
            use crate::resolution::{Resolution, StreamSize};
            assert_eq!(
                Resolution::Client.request(Some(pixels)),
                Ok(StreamSize::Fit(pixels))
            );
            assert_eq!(game_display(&SharedModes::default(), ctx), Some(pixels));
            assert!(Resolution::Client.request(None).is_err());
            assert_eq!(Resolution::Host.request(None), Ok(StreamSize::Host));
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires an active macOS display"]
    fn coregraphics_lists_the_active_pixel_mode() {
        let display = core_graphics::display::CGDisplay::main();
        let active = display.display_mode().unwrap();
        let mut sizes = Vec::new();
        mac_display_modes(display.id, &mut sizes);
        assert!(sizes.contains(&Dimensions {
            width: active.pixel_width() as u32,
            height: active.pixel_height() as u32,
        }));
    }
}
