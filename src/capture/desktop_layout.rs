//! Map an extended desktop, including gaps and negative origins, into a video frame.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Canvas {
    left: i64,
    top: i64,
    width: u32,
    height: u32,
}

impl Canvas {
    pub fn new(rects: impl IntoIterator<Item = Rect>) -> Option<Self> {
        let mut rects = rects.into_iter();
        let first = rects.next()?;
        let (mut left, mut top) = (i64::from(first.x), i64::from(first.y));
        let (mut right, mut bottom) = (left, top);
        for r in std::iter::once(first).chain(rects) {
            if r.width == 0 || r.height == 0 {
                return None;
            }
            left = left.min(i64::from(r.x));
            top = top.min(i64::from(r.y));
            right = right.max(i64::from(r.x) + i64::from(r.width));
            bottom = bottom.max(i64::from(r.y) + i64::from(r.height));
        }
        Some(Self {
            left,
            top,
            width: (right - left).try_into().ok()?,
            height: (bottom - top).try_into().ok()?,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Round each edge in the same coordinate space so adjacent tiles meet.
    /// A subpixel tile can disappear at thumbnail size.
    pub fn place(&self, r: Rect, (w, h): (u32, u32)) -> (u32, u32, u32, u32) {
        let edge = |offset: i64, extent: u32, output: u32| {
            debug_assert!((0..=i64::from(extent)).contains(&offset));
            ((offset as u64 * u64::from(output) + u64::from(extent / 2)) / u64::from(extent)) as u32
        };
        let x = i64::from(r.x) - self.left;
        let y = i64::from(r.y) - self.top;
        let x0 = edge(x, self.width, w);
        let y0 = edge(y, self.height, h);
        let x1 = edge(x + i64::from(r.width), self.width, w);
        let y1 = edge(y + i64::from(r.height), self.height, h);
        (x0, y0, x1 - x0, y1 - y0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_origins_gaps_and_shared_edges_survive_fractional_scaling() {
        let left = Rect {
            x: -1080,
            y: -355,
            width: 1080,
            height: 1920,
        };
        let main = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let top = Rect {
            x: 240,
            y: -1150,
            width: 1280,
            height: 720,
        };
        let canvas = Canvas::new([main, top, left]).unwrap();
        assert_eq!(canvas.size(), (3000, 2715));
        let out = (255, 231);
        assert_eq!(canvas.place(left, out), (0, 68, 92, 163));
        assert_eq!(canvas.place(main, out), (92, 98, 163, 92));
        assert_eq!(canvas.place(top, out), (112, 0, 109, 61));
    }

    #[test]
    fn extreme_and_subpixel_layouts_have_valid_edges() {
        let wide = Rect {
            x: i32::MIN,
            y: 0,
            width: u32::MAX,
            height: 1,
        };
        let sliver = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let canvas = Canvas::new([wide, sliver]).unwrap();
        assert_eq!(canvas.place(wide, (u32::MAX, 1)), (0, 0, u32::MAX, 1));
        assert_eq!(canvas.place(sliver, (256, 1)), (128, 0, 0, 1));
        assert!(
            Canvas::new([
                wide,
                Rect {
                    x: i32::MAX,
                    ..sliver
                }
            ])
            .is_none()
        );
        assert!(
            Canvas::new([Rect {
                height: 0,
                ..sliver
            }])
            .is_none()
        );
        assert!(Canvas::new([]).is_none());
    }
}
