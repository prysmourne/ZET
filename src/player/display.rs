use super::debug_bar::DebugBar;
use glow::HasContext;
use glutin::{
    config::ConfigTemplateBuilder,
    context::{ContextApi, ContextAttributesBuilder, PossiblyCurrentContext, Version},
    display::GetGlDisplay,
    prelude::*,
    surface::{Surface, SurfaceAttributesBuilder, SwapInterval, WindowSurface},
};
use glutin_winit::{DisplayBuilder, GlWindow};
use h264_reader::nal::{Nal, RefNal, sps::SeqParameterSet};

use raw_window_handle::HasWindowHandle;
use std::{ffi::CString, num::NonZeroU32, time::Instant};
use winit::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event_loop::ActiveEventLoop,
    window::{Icon, Theme, Window},
};

#[derive(Default, Copy, Clone)]
pub(super) struct Colors {
    full: bool,
    matrix: Option<u8>,
}
impl Colors {
    pub(super) fn read_sps(nal: &[u8]) -> Result<Self, String> {
        let sps = SeqParameterSet::from_bits(RefNal::new(nal, &[], true).rbsp_bits())
            .map_err(|_| "Invalid H.264 parameters.".to_owned())?;
        let Some(signal) = sps.vui_parameters.and_then(|v| v.video_signal_type) else {
            return Ok(Self::default());
        };
        let matrix = signal.colour_description.map(|c| c.matrix_coefficients);
        // This shader accepts conventional Y'CbCr matrices. Identity (GBR),
        // constant-luminance BT.2020 and other transforms need different math.
        if let Some(id) = matrix
            && !matches!(id, 1 | 2 | 4..=7 | 9)
        {
            return Err(format!("Unsupported H.264 color matrix ({id})."));
        }
        Ok(Self {
            full: signal.video_full_range_flag,
            matrix,
        })
    }
    pub(super) fn new(full: bool, matrix: Option<u8>) -> Self {
        Self { full, matrix }
    }

    fn primaries(self, height: usize) -> (f32, f32) {
        match self.matrix {
            Some(1) => (0.2126, 0.0722),   // BT.709
            Some(4) => (0.30, 0.11),       // FCC
            Some(5 | 6) => (0.299, 0.114), // BT.601
            Some(7) => (0.212, 0.087),     // SMPTE 240M
            Some(9) => (0.2627, 0.0593),   // BT.2020 non-constant luminance
            _ if height < 720 => (0.299, 0.114),
            _ => (0.2126, 0.0722),
        }
    }
}

/// I420 has separate Cb and Cr planes; NV12 interleaves them in its second plane.
#[derive(Default, Copy, Clone, PartialEq, Eq)]
pub(super) enum Layout {
    #[default]
    I420,
    Nv12,
}

pub(super) struct Picture {
    pub size: (usize, usize),
    layout: Layout,
    stride: [usize; 3],
    planes: [Vec<u8>; 3],
    colors: Colors,
    pub started: Instant,
}
impl Picture {
    pub fn new() -> Self {
        Self {
            size: (0, 0),
            layout: Layout::I420,
            stride: [0; 3],
            planes: Default::default(),
            colors: Default::default(),
            started: Instant::now(),
        }
    }
    pub fn set(
        &mut self,
        size: (usize, usize),
        layout: Layout,
        planes: &[(&[u8], usize)],
        colors: Colors,
        started: Instant,
    ) {
        self.size = size;
        self.layout = layout;
        self.colors = colors;
        self.started = started;
        for (i, (dest, stride)) in self.planes.iter_mut().zip(&mut self.stride).enumerate() {
            let (source, source_stride) = planes.get(i).copied().unwrap_or_default();
            *stride = source_stride;
            dest.clear();
            dest.extend_from_slice(source);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ViewRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}
impl ViewRect {
    pub fn fit(window: PhysicalSize<u32>, (w, h): (usize, usize)) -> Option<Self> {
        if window.width == 0 || window.height == 0 || w == 0 || h == 0 {
            return None;
        }
        let s = (f64::from(window.width) / w as f64).min(f64::from(window.height) / h as f64);
        let width = (w as f64 * s).round() as u32;
        let height = (h as f64 * s).round() as u32;
        Some(Self {
            x: (window.width - width) / 2,
            y: (window.height - height) / 2,
            w: width.max(1),
            h: height.max(1),
        })
    }
    pub fn position(self, p: PhysicalPosition<f64>, clamp: bool) -> Option<(f64, f64)> {
        let x = (p.x - f64::from(self.x)) / f64::from(self.w);
        let y = (p.y - f64::from(self.y)) / f64::from(self.h);
        if !clamp && (!(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y)) {
            return None;
        }
        Some((x.clamp(0., 1.), y.clamp(0., 1.)))
    }
}

const VERTEX: &str = r#"
out vec2 uv;
void main() {
    vec2 p = vec2((gl_VertexID == 1) ? 3.0 : -1.0, (gl_VertexID == 2) ? 3.0 : -1.0);
    uv = p * vec2(0.5,-0.5) + 0.5;
    gl_Position = vec4(p,0.0,1.0);
}"#;
const FRAGMENT: &str = r#"
uniform sampler2D luma;
uniform sampler2D cb;
uniform sampler2D cr;
uniform vec3 levels;
uniform vec2 primaries;
uniform bool interleaved;
in vec2 uv;
out vec4 color;
void main() {
    float y = (texture(luma,uv).r - levels.x) * levels.y;
    vec2 c = interleaved ? texture(cb,uv).rg : vec2(texture(cb,uv).r, texture(cr,uv).r);
    vec2 chroma = (c - vec2(128.0/255.0)) * levels.z;
    float r = y + 2.0 * (1.0 - primaries.x) * chroma.y;
    float b = y + 2.0 * (1.0 - primaries.y) * chroma.x;
    float g = (y - primaries.x * r - primaries.y * b) / (1.0 - primaries.x - primaries.y);
    color = vec4(r, g, b, 1.0);
}"#;

pub(super) fn program(gl: &glow::Context, fragment: &str) -> Result<glow::NativeProgram, String> {
    let prefix = if gl.version().is_embedded {
        "#version 300 es\nprecision highp float;\n"
    } else {
        "#version 330 core\n"
    };
    unsafe {
        let program = gl.create_program()?;
        for (kind, src) in [
            (glow::VERTEX_SHADER, VERTEX),
            (glow::FRAGMENT_SHADER, fragment),
        ] {
            let shader = gl.create_shader(kind)?;
            gl.shader_source(shader, &format!("{prefix}{src}"));
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                return Err(gl.get_shader_info_log(shader));
            }
            gl.attach_shader(program, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            return Err(gl.get_program_info_log(program));
        }
        Ok(program)
    }
}

pub(super) struct Screen {
    // Keep the platform surface and its native window alive for the GL context.
    gl: glow::Context,
    surface: Surface<WindowSurface>,
    context: PossiblyCurrentContext,
    pub window: Window,
    program: glow::NativeProgram,
    textures: [glow::NativeTexture; 3],
    levels: Option<glow::NativeUniformLocation>,
    primaries: Option<glow::NativeUniformLocation>,
    interleaved: Option<glow::NativeUniformLocation>,
    pub video_size: (usize, usize),
    layout: Layout,
    debug_info: String,
    debug_bar: Option<DebugBar>,
}

impl Screen {
    pub fn new(event_loop: &ActiveEventLoop, host_name: &str, vsync: bool) -> Result<Self, String> {
        let icon = crate::app_icon();
        let attrs = Window::default_attributes()
            .with_title(host_name)
            .with_window_icon(Some(
                Icon::from_rgba(icon.rgba, icon.width, icon.height).expect("bundled Zet icon"),
            ))
            .with_theme(Some(Theme::Dark))
            .with_inner_size(LogicalSize::new(960., 540.));
        #[cfg(target_os = "linux")]
        let attrs = winit::platform::wayland::WindowAttributesExtWayland::with_name(
            attrs,
            "io.nuvion.play",
            "zet",
        );
        let (window, config) = DisplayBuilder::new()
            .with_window_attributes(Some(attrs))
            .build(
                event_loop,
                ConfigTemplateBuilder::new()
                    .with_alpha_size(0)
                    .with_depth_size(0),
                |mut configs| {
                    configs
                        .next()
                        .expect("GL display provided no configuration")
                },
            )
            .map_err(|e| format!("Could not open the OpenGL window: {e}"))?;
        let window = window.ok_or("Could not create the game window.")?;
        let handle = window.window_handle().map_err(|e| e.to_string())?.as_raw();
        let display = config.display();
        let attributes = |api| {
            ContextAttributesBuilder::new()
                .with_context_api(api)
                .build(Some(handle))
        };
        // The window owns the raw handle throughout setup and rendering. All GL
        // operations are on this one thread with this context current.
        let context = unsafe {
            display
                .create_context(
                    &config,
                    &attributes(ContextApi::OpenGl(Some(Version::new(3, 3)))),
                )
                .or_else(|_| {
                    display.create_context(
                        &config,
                        &attributes(ContextApi::Gles(Some(Version::new(3, 0)))),
                    )
                })
        }
        .map_err(|e| format!("Rendering requires OpenGL 3.3 or GLES 3.0: {e}"))?;
        let attrs = window
            .build_surface_attributes(SurfaceAttributesBuilder::new())
            .map_err(|e| e.to_string())?;
        let surface =
            unsafe { display.create_window_surface(&config, &attrs) }.map_err(|e| e.to_string())?;
        let context = context.make_current(&surface).map_err(|e| e.to_string())?;
        let _ = surface.set_swap_interval(&context, swap_interval(vsync));
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                display
                    .get_proc_address(&CString::new(name).unwrap())
                    .cast()
            })
        };
        let program = program(&gl, FRAGMENT)?;
        let (textures, levels, primaries, interleaved) = unsafe {
            gl.use_program(Some(program));
            gl.bind_vertex_array(Some(gl.create_vertex_array()?));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            let textures = [
                gl.create_texture()?,
                gl.create_texture()?,
                gl.create_texture()?,
            ];
            for (unit, (&tex, name)) in textures.iter().zip(["luma", "cb", "cr"]).enumerate() {
                gl.active_texture(glow::TEXTURE0 + unit as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                for parameter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, glow::LINEAR as i32);
                }
                for parameter in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, glow::CLAMP_TO_EDGE as i32);
                }
                gl.uniform_1_i32(gl.get_uniform_location(program, name).as_ref(), unit as i32);
            }
            gl.clear_color(0., 0., 0., 1.);
            (
                textures,
                gl.get_uniform_location(program, "levels"),
                gl.get_uniform_location(program, "primaries"),
                gl.get_uniform_location(program, "interleaved"),
            )
        };
        Ok(Self {
            gl,
            window,
            surface,
            context,
            program,
            textures,
            levels,
            primaries,
            interleaved,
            video_size: (0, 0),
            layout: Layout::I420,
            debug_info: String::new(),
            debug_bar: None,
        })
    }

    pub fn resize(&self) {
        self.window.resize_surface(&self.surface, &self.context);
    }
    pub fn set_vsync(&self, enabled: bool) {
        let _ = self
            .surface
            .set_swap_interval(&self.context, swap_interval(enabled));
    }
    pub fn set_debug_info(&mut self, text: String) {
        if self.debug_info != text {
            self.debug_info = text;
            if self.debug_info.is_empty() {
                if let Some(bar) = self.debug_bar.take() {
                    bar.release(&self.gl);
                }
            } else if let Some(bar) = &mut self.debug_bar {
                bar.invalidate();
            }
            self.window.request_redraw();
        }
    }
    pub fn rect(&self) -> Option<ViewRect> {
        ViewRect::fit(self.window.inner_size(), self.video_size)
    }
    pub fn draw(&mut self, picture: Option<&Picture>) -> Result<bool, String> {
        let win_size = self.window.inner_size();
        if win_size.width == 0 || win_size.height == 0 {
            return Ok(false);
        }
        let gl = &self.gl;
        // The decoder copied complete stripe-aligned planes into Picture.
        // The GL unpack row length lets the driver skip row padding directly.
        unsafe {
            if let Some(frame) = picture {
                let resize = self.video_size != frame.size || self.layout != frame.layout;
                self.video_size = frame.size;
                self.layout = frame.layout;
                let nv12 = frame.layout == Layout::Nv12;
                for plane in 0..if nv12 { 2 } else { 3 } {
                    let div = if plane == 0 { 1 } else { 2 };
                    let w = frame.size.0.div_ceil(div) as i32;
                    let h = frame.size.1.div_ceil(div) as i32;
                    let (internal, format, texel) = if nv12 && plane == 1 {
                        (glow::RG8, glow::RG, 2)
                    } else {
                        (glow::R8, glow::RED, 1)
                    };
                    gl.active_texture(glow::TEXTURE0 + plane as u32);
                    gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[plane]));
                    gl.pixel_store_i32(
                        glow::UNPACK_ROW_LENGTH,
                        (frame.stride[plane] / texel) as i32,
                    );
                    let data = glow::PixelUnpackData::Slice(Some(&frame.planes[plane]));
                    if resize {
                        gl.tex_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            internal as i32,
                            w,
                            h,
                            0,
                            format,
                            glow::UNSIGNED_BYTE,
                            data,
                        );
                    } else {
                        gl.tex_sub_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            0,
                            0,
                            w,
                            h,
                            format,
                            glow::UNSIGNED_BYTE,
                            data,
                        );
                    }
                }
                gl.uniform_1_i32(self.interleaved.as_ref(), i32::from(nv12));
                let (kr, kb) = frame.colors.primaries(frame.size.1);
                gl.uniform_2_f32(self.primaries.as_ref(), kr, kb);
                let (offset, y_scale, c_scale) = if frame.colors.full {
                    (0., 1., 1.)
                } else {
                    (16. / 255., 255. / 219., 255. / 224.)
                };
                gl.uniform_3_f32(self.levels.as_ref(), offset, y_scale, c_scale);
            }
            gl.clear(glow::COLOR_BUFFER_BIT);
            if let Some(rect) = self.rect() {
                gl.viewport(
                    rect.x as i32,
                    (win_size.height - rect.y - rect.h) as i32,
                    rect.w as i32,
                    rect.h as i32,
                );
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
            }
        }
        if !self.debug_info.is_empty() {
            let bar = match &mut self.debug_bar {
                Some(bar) => bar,
                None => self.debug_bar.insert(DebugBar::new(gl)?),
            };
            bar.draw(
                gl,
                &self.debug_info,
                win_size,
                self.window.scale_factor() as f32,
            );
            unsafe {
                gl.use_program(Some(self.program));
            }
        }
        self.window.pre_present_notify();
        self.surface
            .swap_buffers(&self.context)
            .map_err(|e| format!("Could not present the frame: {e}"))?;
        Ok(picture.is_some())
    }
}

fn swap_interval(vsync: bool) -> SwapInterval {
    if vsync {
        SwapInterval::Wait(NonZeroU32::MIN)
    } else {
        SwapInterval::DontWait
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_pointer_uses_only_letterboxed_video_and_clamps_dragged_edges() {
        let rect = ViewRect::fit(PhysicalSize::new(400, 400), (1920, 1080)).unwrap();
        assert!(
            rect.position(PhysicalPosition::new(200., 25.), false)
                .is_none()
        );
        assert_eq!(
            rect.position(PhysicalPosition::new(200., 25.), true),
            Some((0.5, 0.))
        );
        assert_eq!(
            rect.position(PhysicalPosition::new(400., 312.), true),
            Some((1., 1.))
        );
    }
}
