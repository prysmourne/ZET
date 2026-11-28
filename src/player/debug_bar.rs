use super::display::program;
use eframe::egui::{
    Color32, FontId,
    epaint::{AlphaFromCoverage, Fonts},
};
use glow::HasContext;
use winit::dpi::PhysicalSize;

const FRAGMENT: &str = r#"
uniform sampler2D coverage;
in vec2 uv;
out vec4 color;
void main() {
    float ink = texture(coverage, uv).r;
    vec3 background = vec3(16.0, 20.0, 25.0) / 255.0;
    vec3 text = vec3(230.0, 237.0, 243.0) / 255.0;
    color = vec4(mix(background * 0.9, text, ink), mix(0.9, 1.0, ink));
}"#;

// Layout and rasterization run only for a new sample or a new viewport.
// Video redraws reuse the single-channel texture, including when the video is paused.
pub(super) struct DebugBar {
    program: glow::NativeProgram,
    texture: glow::NativeTexture,
    fonts: Fonts,
    pixels: Vec<u8>,
    viewport: Option<(PhysicalSize<u32>, f32)>,
    texture_size: [usize; 2],
    screen_height: i32,
}

impl DebugBar {
    pub fn new(gl: &glow::Context) -> Result<Self, String> {
        let program = program(gl, FRAGMENT)?;
        let (texture, max_size) = unsafe {
            let texture = gl.create_texture()?;
            // Units 0–2 remain bound to the video's YUV planes.
            gl.active_texture(glow::TEXTURE3);
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            for parameter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, glow::LINEAR as i32);
            }
            for parameter in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, parameter, glow::CLAMP_TO_EDGE as i32);
            }
            gl.use_program(Some(program));
            gl.uniform_1_i32(gl.get_uniform_location(program, "coverage").as_ref(), 3);
            (
                texture,
                gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) as usize,
            )
        };
        Ok(Self {
            program,
            texture,
            fonts: Fonts::new(
                max_size,
                AlphaFromCoverage::DARK_MODE_DEFAULT,
                crate::ui::player_fonts(),
            ),
            pixels: Vec::new(),
            viewport: None,
            texture_size: [0, 0],
            screen_height: 0,
        })
    }

    pub fn invalidate(&mut self) {
        self.viewport = None;
    }

    pub fn draw(&mut self, gl: &glow::Context, text: &str, size: PhysicalSize<u32>, scale: f32) {
        if self.viewport != Some((size, scale)) {
            let max = self.fonts.max_texture_side();
            let width = (size.width as usize).min(max);
            let ratio = width as f32 / size.width as f32;
            let height_limit = ((size.height as f32 * ratio).ceil() as usize).min(max);
            let height = rasterize(
                &mut self.fonts,
                text,
                width,
                height_limit,
                scale * ratio,
                &mut self.pixels,
            );
            unsafe {
                gl.active_texture(glow::TEXTURE3);
                // The last uploaded video plane can have a padded stride.
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
                let src = glow::PixelUnpackData::Slice(Some(&self.pixels));
                if self.texture_size == [width, height] {
                    gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        0,
                        0,
                        width as i32,
                        height as i32,
                        glow::RED,
                        glow::UNSIGNED_BYTE,
                        src,
                    );
                } else {
                    gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::R8 as i32,
                        width as i32,
                        height as i32,
                        0,
                        glow::RED,
                        glow::UNSIGNED_BYTE,
                        src,
                    );
                }
            }
            self.viewport = Some((size, scale));
            self.texture_size = [width, height];
            self.screen_height = (height as f32 / ratio).ceil().min(size.height as f32) as i32;
        }
        unsafe {
            gl.viewport(
                0,
                size.height as i32 - self.screen_height,
                size.width as i32,
                self.screen_height,
            );
            gl.use_program(Some(self.program));
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.disable(glow::BLEND);
        }
    }

    pub fn release(self, gl: &glow::Context) {
        unsafe {
            gl.delete_texture(self.texture);
            gl.delete_program(self.program);
        }
    }
}

fn rasterize(
    fonts: &mut Fonts,
    text: &str,
    width: usize,
    max_height: usize,
    scale: f32,
    pixels: &mut Vec<u8>,
) -> usize {
    let pad_x = (10. * scale).round();
    let pad_y = (5. * scale).round();
    let available = ((width as f32 - 2. * pad_x) / scale).max(1.);
    fonts.begin_pass(
        fonts.max_texture_side(),
        AlphaFromCoverage::DARK_MODE_DEFAULT,
    );
    let mut layout = fonts.with_pixels_per_point(scale);
    let mut placed = Vec::new();
    let mut y = 0.;
    for line in text.lines() {
        let mut x = 0.;
        let mut line_height = 0_f32;
        for field in line.split("  ·  ") {
            let galley = layout.layout(
                field.to_owned(),
                FontId::monospace(13.),
                Color32::WHITE,
                available,
            );
            if x > 0. && x + galley.size().x > available {
                y += line_height;
                x = 0.;
                line_height = 0.;
            }
            let origin = eframe::egui::vec2(x, y);
            x += galley.size().x + 18.;
            line_height = line_height.max(galley.size().y);
            placed.push((origin, galley));
        }
        y += line_height;
    }
    let height = ((y * scale + 2. * pad_y).ceil() as usize).clamp(1, max_height);
    pixels.clear();
    pixels.resize(width * height, 0);
    let atlas = fonts.texture_atlas().image();
    for (origin, galley) in placed {
        for row in &galley.rows {
            for glyph in &row.glyphs {
                let uv = glyph.uv_rect;
                let p = (row.pos + origin + glyph.pos.to_vec2() + uv.offset) * scale;
                let left = (pad_x + p.x.round()) as isize;
                let top = (pad_y + p.y.round()) as isize;
                for (dy, sy) in (uv.min[1]..uv.max[1]).enumerate() {
                    let y = top + dy as isize;
                    if !(0..height as isize).contains(&y) {
                        continue;
                    }
                    let src = &atlas.pixels[sy as usize * atlas.width()..]
                        [uv.min[0] as usize..uv.max[0] as usize];
                    let dst = &mut pixels[y as usize * width..][..width];
                    for (sample, dest) in src
                        .iter()
                        .skip((-left).max(0) as usize)
                        .zip(dst.iter_mut().skip(left.max(0) as usize))
                    {
                        *dest = (*dest).max(sample.a());
                    }
                }
            }
        }
    }
    height
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_wraps_whole_fields_and_respects_display_scale() {
        let mut fonts = Fonts::new(
            4096,
            AlphaFromCoverage::DARK_MODE_DEFAULT,
            crate::ui::player_fonts(),
        );
        let mut pixels = Vec::new();
        let text = "Resolution 3420 × 2148  ·  Host capture 46.0 FPS  ·  Encoder target 2.50 Mbit/s\nRTT 8.3 ms";
        let wide = rasterize(&mut fonts, text, 900, 500, 1., &mut pixels);
        assert!(
            pixels
                .as_chunks::<900>()
                .0
                .iter()
                .skip(5)
                .any(|row| row[10..].iter().any(|&alpha| alpha > 200))
        );
        assert!(pixels[..900 * 4].iter().all(|&alpha| alpha == 0));
        let narrow = rasterize(&mut fonts, text, 225, 500, 1., &mut pixels);
        assert!(narrow > wide);
        let hidpi = rasterize(&mut fonts, text, 450, 1000, 2., &mut pixels);
        assert!(hidpi.abs_diff(narrow * 2) <= 5);
        assert_eq!(rasterize(&mut fonts, text, 1, 1, 1., &mut pixels), 1);
        assert_eq!(pixels.len(), 1);
    }
}
