use super::super::{
    Config,
    desktop_layout::{Canvas, Rect},
};
use crate::resolution::Dimensions;
use std::fmt::Write;

pub(super) struct Node {
    pub id: u32,
    pub position: Option<(i32, i32)>,
    pub size: Option<(i32, i32)>,
}

pub(super) enum Layout {
    Single(u32),
    Desktop {
        tiles: Vec<(u32, Rect)>,
        canvas: Canvas,
        side_by_side: bool,
    },
}

impl Layout {
    pub fn new(nodes: Vec<Node>) -> Result<Self, &'static str> {
        match nodes.as_slice() {
            [] => return Err("The portal returned no display."),
            [n] => return Ok(Self::Single(n.id)),
            _ => {}
        }
        let valid_size = |n: &Node| n.size.filter(|&(w, h)| w > 0 && h > 0);
        let side_by_side = nodes
            .iter()
            .any(|n| n.position.is_none() || valid_size(n).is_none());
        // When the compositor omits the layout, arrange the approved nodes in
        // picker order. Unknown sizes use aspect-fitted slots like their neighbors.
        let reference = nodes
            .iter()
            .find_map(valid_size)
            .unwrap_or((Dimensions::HD.width as i32, Dimensions::HD.height as i32));
        let mut tiles = Vec::with_capacity(nodes.len());
        let mut next_x = 0i64;
        for n in nodes {
            let (w, h) = valid_size(&n).unwrap_or(reference);
            let (x, y) = if side_by_side {
                let x = i32::try_from(next_x).map_err(|_| "The desktop is too wide.")?;
                next_x += i64::from(w);
                (x, 0)
            } else {
                n.position.unwrap()
            };
            tiles.push((
                n.id,
                Rect {
                    x,
                    y,
                    width: w as u32,
                    height: h as u32,
                },
            ));
        }
        let canvas = Canvas::new(tiles.iter().map(|&(_, rect)| rect))
            .ok_or("The portal returned an invalid desktop layout.")?;
        Ok(Self::Desktop {
            tiles,
            canvas,
            side_by_side,
        })
    }

    pub fn geometry(&self) -> Option<(u32, u32)> {
        match self {
            Self::Single(_) => None,
            Self::Desktop { canvas, .. } => Some(canvas.size()),
        }
    }

    pub fn pipeline(
        &self,
        fps: u16,
        limit: Option<Dimensions>,
        source: impl Fn(u32) -> String,
    ) -> Result<String, String> {
        // Damage-driven PipeWire buffers can have 0/1 FPS and no duration.
        let rate = format!("capssetter caps=\"video/x-raw,framerate=(fraction){fps}/1\"");
        let (tiles, canvas, side_by_side) = match self {
            // Single displays and windows negotiate actual PipeWire pixel dimensions.
            Self::Single(node) => {
                return Ok(format!(
                    "{} name=source ! video/x-raw ! {rate}",
                    source(*node)
                ));
            }
            Self::Desktop {
                tiles,
                canvas,
                side_by_side,
            } => (tiles, canvas, side_by_side),
        };
        let (width, height) = canvas.size();
        let target = Config::fit_to(limit, fps, (width, height), (1, 1))?;
        let mut branches = String::new();
        let mut pads = String::new();
        // Only thumbnails request 1 FPS. Snapshot each approved node at time
        // zero for the still image: a live mixer may emit an incomplete first
        // frame while a later-timestamped monitor is connecting.
        let snapshot = if fps == 1 {
            "imagefreeze num-buffers=1 ! "
        } else {
            ""
        };
        for (i, &(node, rect)) in tiles.iter().enumerate() {
            let (x, y, w, h) = canvas.place(rect, target);
            if w == 0 || h == 0 {
                continue;
            }
            write!(
                branches,
                "{} ! video/x-raw ! {snapshot}{rate} ! source.sink_{i} ",
                source(node)
            )
            .unwrap();
            write!(
                pads,
                " sink_{i}::xpos={x} sink_{i}::ypos={y} sink_{i}::width={w} sink_{i}::height={h}"
            )
            .unwrap();
            if *side_by_side {
                write!(pads, " sink_{i}::sizing-policy=keep-aspect-ratio").unwrap();
            }
        }
        if branches.is_empty() {
            return Err("The display layout does not fit the selected resolution.".into());
        }
        // Scale inside the mixer, including for previews of very large desktops.
        let (w, h) = target;
        Ok(format!(
            "{branches}compositor name=source background=black start-time-selection=first{pads} ! video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1,framerate={fps}/1"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn node(id: u32, position: Option<(i32, i32)>, size: Option<(i32, i32)>) -> Node {
        Node { id, position, size }
    }

    #[test]
    fn missing_portal_metadata_preserves_every_approved_node() {
        let layout = Layout::new(vec![
            node(3, Some((-200, 100)), None),
            node(9, None, Some((1200, 900))),
        ])
        .unwrap();
        let Layout::Desktop {
            tiles,
            side_by_side,
            ..
        } = &layout
        else {
            panic!("expected composite")
        };
        assert!(*side_by_side);
        assert_eq!(layout.geometry(), Some((2400, 900)));
        assert_eq!((tiles[0].0, tiles[0].1.x), (3, 0));
        assert_eq!((tiles[1].0, tiles[1].1.x), (9, 1200));
        let single = Layout::new(vec![node(9, None, None)]).unwrap();
        assert_eq!(single.geometry(), None);
        assert!(matches!(single, Layout::Single(9)));
    }

    #[test]
    #[ignore = "requires gst-launch-1.0, videotestsrc and compositor"]
    fn portal_compositor_preserves_layout_pixels_and_black_gaps() {
        let layout = Layout::new(vec![
            node(7, Some((-320, 40)), Some((320, 200))),
            node(3, Some((0, 0)), Some((200, 200))),
        ])
        .unwrap();
        for fps in [30, 1] {
            let graph = layout
                .pipeline(
                    fps,
                    Some(Dimensions {
                        width: 260,
                        height: 120,
                    }),
                    |n| {
                        let color = if n == 7 { "red" } else { "blue" };
                        // A second PipeWire node can start later than the first one.
                        let offset = if n == 3 && fps == 1 { 1_500_000_000 } else { 0 };
                        format!(
                            "videotestsrc pattern={color} timestamp-offset={offset} num-buffers=3"
                        )
                    },
                )
                .unwrap();
            // RGB is packed here because the 260-pixel row is divisible by four.
            let output = Command::new("sh").args(["-c", &format!(
                "gst-launch-1.0 -q {graph} ! videoconvert ! video/x-raw,format=RGB ! fdsink fd=1"
            )]).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let frame = &output.stdout[..260 * 120 * 3];
            let pixel = |x: usize, y: usize| &frame[(y * 260 + x) * 3..][..3];
            assert_eq!(pixel(10, 5), [0, 0, 0]);
            assert_eq!(pixel(10, 35), [255, 0, 0]);
            assert_eq!(pixel(245, 5), [0, 0, 255]);
            assert_eq!(pixel(245, 112), [0, 0, 0]);
        }
    }
}
