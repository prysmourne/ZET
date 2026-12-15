use std::time::Instant;

/// Keep the same RTP clock for every part of a picture, even when the
/// GStreamer and Rust clocks advance between calls to try_pull_sample.
#[derive(Default)]
pub(super) struct Slices {
    pending: Option<(u64, Instant)>,
    bytes: usize,
}

impl Slices {
    pub fn accept(
        &mut self,
        pts: u64,
        captured: Instant,
        bytes: usize,
        end: bool,
    ) -> Result<Instant, String> {
        let (first_pts, first) = *self.pending.get_or_insert((pts, captured));
        if pts == u64::MAX || first_pts != pts {
            return Err("Missing or inconsistent NVENC slice timestamp.".into());
        }
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > 16 * 1024 * 1024 {
            return Err("Unsupported video frame size.".into());
        }
        if end {
            self.pending = None;
            self.bytes = 0;
        }
        Ok(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn slices_share_one_timestamp_until_the_end_marker() {
        let mut group = Slices::default();
        let start = Instant::now();
        let later = start + Duration::from_millis(1);
        assert_eq!(group.accept(1, start, 1024, false).unwrap(), start);
        assert_eq!(group.accept(1, later, 512, true).unwrap(), start);
        assert_eq!(group.accept(2, later, 512, true).unwrap(), later);
    }

    #[test]
    fn incomplete_or_oversized_access_units_are_rejected() {
        let mut group = Slices::default();
        let now = Instant::now();
        group.accept(1, now, 10_000_000, false).unwrap();
        assert!(group.accept(2, now, 32, true).is_err());
        assert!(group.accept(1, now, 10_000_000, true).is_err());
    }
}
