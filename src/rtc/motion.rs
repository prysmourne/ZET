//! Unordered snapshots describe the entire pointer movement since the last
//! ordered input. A click carries that final snapshot, so neither late nor
//! future motion can change where the click lands.
use crate::input::InputEvent;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const CHANNEL: &str = "zet-motion-v3";
pub(super) const LEGACY_CHANNEL: &str = "nuvion-motion-v2";

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub(crate) enum Position {
    Absolute { x: f64, y: f64 },
    Relative { dx: i16, dy: i16 },
}

impl Position {
    pub(super) fn read(event: &Value) -> Option<Self> {
        match event["type"].as_str()? {
            "move" => Some(Self::Absolute {
                x: event["x"].as_f64()?,
                y: event["y"].as_f64()?,
            }),
            "relative" => Some(Self::Relative {
                dx: event["dx"].as_i64()?.try_into().ok()?,
                dy: event["dy"].as_i64()?.try_into().ok()?,
            }),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) struct Snapshot {
    seq: u64,
    #[serde(flatten)]
    position: Position,
}

#[derive(Default)]
pub(super) struct Sender {
    pub(super) grant: Option<Uuid>,
    epoch: u64,
    last: Option<Snapshot>,
    restorable: Option<Position>,
    reset: bool,
    pub(super) confirm_at: Option<std::time::Instant>,
    pub(super) confirm_by: Option<std::time::Instant>,
}

impl Sender {
    pub(super) fn begin(&mut self, grant: Uuid) -> Value {
        *self = Self {
            grant: Some(grant),
            ..Self::default()
        };
        json!({"type":"motion-begin","grant":grant})
    }

    #[cfg(test)]
    pub(super) fn update(&mut self, next: Position) -> Option<Value> {
        self.advance(next)?;
        Some(self.snapshot())
    }

    pub(super) fn advance(&mut self, next: Position) -> Option<()> {
        let (seq, position) = match self.last {
            None => (1, next),
            Some(previous) => {
                let position = match (previous.position, next) {
                    (Position::Absolute { .. }, position @ Position::Absolute { .. }) => position,
                    (Position::Relative { dx, dy }, Position::Relative { dx: x, dy: y }) => {
                        Position::Relative {
                            dx: dx.checked_add(x)?,
                            dy: dy.checked_add(y)?,
                        }
                    }
                    _ => return None,
                };
                (previous.seq.checked_add(1)?, position)
            }
        };
        self.last = Some(Snapshot { seq, position });
        self.restorable = Some(match position {
            Position::Relative { .. } => Position::Relative { dx: 0, dy: 0 },
            absolute => absolute,
        });
        self.reset = false;
        Some(())
    }

    // The complete displacement is authoritative. A later snapshot or the
    // ordered boundary repairs any missed update without replaying a click.
    pub(super) fn send_z1(&self, link: &crate::z1::Link) -> bool {
        let (Some(grant), Some(sample)) = (self.grant, self.last) else {
            return false;
        };
        let mut data = [0; 48];
        data[..16].copy_from_slice(grant.as_bytes());
        data[16..24].copy_from_slice(&self.epoch.to_be_bytes());
        data[24..32].copy_from_slice(&sample.seq.to_be_bytes());
        let bytes = match sample.position {
            Position::Relative { dx, dy } => {
                data[32..34].copy_from_slice(&dx.to_be_bytes());
                data[34..36].copy_from_slice(&dy.to_be_bytes());
                36
            }
            Position::Absolute { x, y } => {
                data[32..40].copy_from_slice(&x.to_be_bytes());
                data[40..48].copy_from_slice(&y.to_be_bytes());
                48
            }
        };
        link.try_send(crate::z1::MOTION, &data[..bytes]).is_ok()
    }

    pub(super) fn snapshot(&self) -> Value {
        json!({"type":"motion","grant":self.grant,"epoch":self.epoch,"sample":self.last})
    }

    pub(super) fn end(&mut self, event: Option<&Value>) -> Value {
        self.confirm_at = None;
        self.confirm_by = None;
        let kind = event.and_then(|value| value["type"].as_str());
        if self.reset && matches!(kind, Some("button" | "wheel")) {
            self.last = self
                .restorable
                .map(|position| Snapshot { seq: 1, position });
            self.reset = false;
        }
        if kind == Some("reset") {
            self.reset = true;
        }
        let message = json!({"type":"motion-end","grant":self.grant,"epoch":self.epoch,
                             "sample":self.last.take(),"event":event});
        self.epoch = self.epoch.wrapping_add(1);
        message
    }
}

pub(crate) fn decode(data: &[u8]) -> Option<(Uuid, u64, Snapshot)> {
    let position = match data.len() {
        36 => Position::Relative {
            dx: i16::from_be_bytes(data[32..34].try_into().unwrap()),
            dy: i16::from_be_bytes(data[34..36].try_into().unwrap()),
        },
        48 => {
            let x = f64::from_be_bytes(data[32..40].try_into().unwrap());
            let y = f64::from_be_bytes(data[40..48].try_into().unwrap());
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            Position::Absolute { x, y }
        }
        _ => return None,
    };
    let grant = Uuid::from_bytes(data[..16].try_into().unwrap());
    let epoch = u64::from_be_bytes(data[16..24].try_into().unwrap());
    let seq = u64::from_be_bytes(data[24..32].try_into().unwrap());
    Some((grant, epoch, Snapshot { seq, position }))
}

#[derive(Default)]
pub(crate) struct Receiver {
    grant: Option<Uuid>,
    active: bool,
    epoch: u64,
    applied: Option<Snapshot>,
    // A single future epoch is enough. Every intervening boundary carries
    // its own final snapshot, including when a pointer packet was dropped.
    future: Option<(Uuid, u64, Snapshot)>,
}

impl Receiver {
    pub(crate) fn grant(&mut self, grant: Option<Uuid>) {
        if self.grant != grant {
            *self = Self {
                grant,
                ..Self::default()
            };
        }
    }

    pub(crate) fn begin(&mut self, grant: Uuid, mut emit: impl FnMut(InputEvent)) {
        if self.grant != Some(grant) || self.active {
            return;
        }
        self.active = true;
        self.apply_future(grant, &mut emit);
    }

    pub(crate) fn motion(
        &mut self,
        grant: Uuid,
        epoch: u64,
        sample: Snapshot,
        mut emit: impl FnMut(InputEvent),
    ) {
        if self.grant != Some(grant) {
            return;
        }
        if self.active && epoch == self.epoch {
            self.apply(sample, &mut emit);
            return;
        }
        if epoch.wrapping_sub(self.epoch) > i64::MAX as u64 {
            return;
        }
        if self.future.is_none_or(|(id, held, old)| {
            id != grant
                || (epoch != held && epoch.wrapping_sub(held) <= i64::MAX as u64)
                || (epoch == held && sample.seq > old.seq)
        }) {
            self.future = Some((grant, epoch, sample));
        }
    }

    pub(crate) fn end(
        &mut self,
        grant: Uuid,
        epoch: u64,
        sample: Option<Snapshot>,
        event: Option<InputEvent>,
        mut emit: impl FnMut(InputEvent),
    ) {
        if self.grant != Some(grant) || !self.active || epoch != self.epoch {
            return;
        }
        if let Some(sample) = sample {
            self.apply(sample, &mut emit);
        }
        if let Some(event) = event {
            emit(event);
        }
        self.epoch = self.epoch.wrapping_add(1);
        self.applied = None;
        self.apply_future(grant, &mut emit);
    }

    fn apply_future(&mut self, grant: Uuid, emit: &mut impl FnMut(InputEvent)) {
        if let Some((id, epoch, sample)) = self.future
            && id == grant
            && epoch == self.epoch
        {
            self.future = None;
            self.apply(sample, emit);
        }
    }

    fn apply(&mut self, sample: Snapshot, emit: &mut impl FnMut(InputEvent)) {
        if self.applied.is_some_and(|last| sample.seq <= last.seq) {
            return;
        }
        match sample.position {
            Position::Absolute { x, y } => emit(InputEvent::Move { x, y }),
            Position::Relative { dx, dy } => {
                let (mut dx, mut dy) = (i32::from(dx), i32::from(dy));
                if let Some(Snapshot {
                    position: Position::Relative { dx: x, dy: y },
                    ..
                }) = self.applied
                {
                    dx -= i32::from(x);
                    dy -= i32::from(y);
                }
                // Snapshots fit an OS input event; their difference may span
                // the full signed 16-bit range twice. Split without truncating.
                loop {
                    let x = dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
                    let y = dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
                    emit(InputEvent::Relative { dx: x, dy: y });
                    dx -= x;
                    dy -= y;
                    if dx == 0 && dy == 0 {
                        break;
                    }
                }
            }
        }
        self.applied = Some(sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Mouse {
        dx: i64,
        dy: i64,
        clicks: Vec<(bool, i64, i64)>,
        resets: usize,
        absolute: Option<(f64, f64)>,
        at_click: Option<(f64, f64)>,
    }

    fn deliver(rx: &mut Receiver, mouse: &mut Mouse, message: &Value) {
        let grant: Uuid = serde_json::from_value(message["grant"].clone()).unwrap();
        let emit = |event| match event {
            InputEvent::Relative { dx, dy } => {
                assert!(i16::try_from(dx).is_ok() && i16::try_from(dy).is_ok());
                mouse.dx += i64::from(dx);
                mouse.dy += i64::from(dy);
            }
            InputEvent::Move { x, y } => mouse.absolute = Some((x, y)),
            InputEvent::Button { down, .. } => {
                mouse.at_click = mouse.absolute;
                mouse.clicks.push((down, mouse.dx, mouse.dy));
            }
            InputEvent::Reset => mouse.resets += 1,
            _ => panic!("unexpected event"),
        };
        let epoch = message["epoch"].as_u64().unwrap_or_default();
        match message["type"].as_str().unwrap() {
            "motion-begin" => rx.begin(grant, emit),
            "motion" => rx.motion(
                grant,
                epoch,
                serde_json::from_value(message["sample"].clone()).unwrap(),
                emit,
            ),
            "motion-end" => rx.end(
                grant,
                epoch,
                serde_json::from_value(message["sample"].clone()).unwrap(),
                serde_json::from_value(message["event"].clone()).unwrap(),
                emit,
            ),
            _ => panic!("unexpected packet"),
        }
    }

    #[test]
    fn ordered_copy_fills_an_overtaken_click_without_replaying_the_fast_copy() {
        let (mut tx, mut rx, mut mouse) =
            (Sender::default(), Receiver::default(), Mouse::default());
        let id = Uuid::new_v4();
        rx.grant(Some(id));
        let begin = tx.begin(id);
        tx.advance(Position::Relative { dx: -40, dy: 17 }).unwrap();
        let down = tx.end(Some(&json!({"type":"button","button":3,"down":true})));
        tx.advance(Position::Relative { dx: 19, dy: -20 }).unwrap();
        let up = tx.end(Some(&json!({"type":"button","button":3,"down":false})));
        // A datagram arriving ahead of activation or a preceding epoch must
        // wait for its ordered copy. The same epoch cannot be applied twice.
        for msg in [&down, &begin, &up] {
            deliver(&mut rx, &mut mouse, msg);
        }
        assert!(mouse.clicks.is_empty());
        for msg in [&down, &down, &up, &up, &down] {
            deliver(&mut rx, &mut mouse, msg);
        }
        assert_eq!(mouse.clicks, [(true, -40, 17), (false, -21, -3)]);
        rx.grant(None);
        deliver(&mut rx, &mut mouse, &tx.end(Some(&json!({"type":"reset"}))));
        assert_eq!(mouse.resets, 0);
    }

    #[test]
    fn idle_confirmation_restores_a_lost_last_sample_exactly_once() {
        let (mut tx, mut rx, mut mouse) =
            (Sender::default(), Receiver::default(), Mouse::default());
        let id = Uuid::new_v4();
        rx.grant(Some(id));
        deliver(&mut rx, &mut mouse, &tx.begin(id));
        let first = tx.update(Position::Relative { dx: 4, dy: -9 }).unwrap();
        deliver(&mut rx, &mut mouse, &first);
        let late = tx.update(Position::Relative { dx: -2, dy: 3 }).unwrap();
        tx.confirm_at = Some(std::time::Instant::now());
        deliver(&mut rx, &mut mouse, &tx.snapshot());
        assert_eq!((mouse.dx, mouse.dy), (2, -6));
        deliver(&mut rx, &mut mouse, &late);
        deliver(&mut rx, &mut mouse, &tx.end(None));
        assert!(tx.confirm_at.is_none());
        assert_eq!((mouse.dx, mouse.dy), (2, -6));
    }

    #[test]
    fn pointer_boundaries_reconcile_motion_before_clicks_reset_and_release() {
        let (mut tx, mut rx, mut mouse) =
            (Sender::default(), Receiver::default(), Mouse::default());
        let id = Uuid::new_v4();
        rx.grant(Some(id));
        let begin = tx.begin(id);
        let first = tx.update(Position::Relative { dx: 5, dy: -2 }).unwrap();
        let last = tx.update(Position::Relative { dx: 6, dy: -1 }).unwrap();
        let down = tx.end(Some(&json!({"type":"button","button":0,"down":true})));
        let next = tx.update(Position::Relative { dx: -7, dy: 8 }).unwrap();
        let up = tx.end(Some(&json!({"type":"button","button":0,"down":false})));
        // A preview beats activation; movement after the click beats its
        // ordered message. Delayed/duplicated previews must never replay it.
        for msg in [&first, &begin, &next, &down, &last, &down, &up, &first] {
            deliver(&mut rx, &mut mouse, msg);
        }
        assert_eq!(mouse.clicks, [(true, 11, -3), (false, 4, 5)]);
        let mut reset = tx.end(Some(&json!({"type":"reset"})));
        deliver(&mut rx, &mut mouse, &reset);
        deliver(&mut rx, &mut mouse, &reset);
        assert_eq!(mouse.resets, 1);
        let post_reset = tx.end(Some(&json!({"type":"button","button":0,"down":true})));
        assert_eq!(
            (
                post_reset["sample"]["dx"].as_i64(),
                post_reset["sample"]["dy"].as_i64()
            ),
            (Some(0), Some(0))
        );
        deliver(&mut rx, &mut mouse, &post_reset);
        rx.grant(None);
        reset["epoch"] = tx.epoch.into();
        deliver(&mut rx, &mut mouse, &reset);
        assert_eq!(mouse.resets, 1);
    }

    #[test]
    fn eight_thousand_reordered_updates_keep_every_signed_input_unit() {
        let (mut tx, mut rx, mut mouse) =
            (Sender::default(), Receiver::default(), Mouse::default());
        let id = Uuid::new_v4();
        rx.grant(Some(id));
        deliver(&mut rx, &mut mouse, &tx.begin(id));
        let mut delayed = None;
        let (mut expected_x, mut expected_y) = (0i64, 0i64);
        for i in 0..8000 {
            let dx: i16 = if i % 9 == 0 { -32500 } else { 29000 };
            let dy = if i % 3 == 0 { i16::MIN } else { i16::MAX };
            expected_x += i64::from(dx);
            expected_y += i64::from(dy);
            let movement = Position::Relative { dx, dy };
            let msg = tx.update(movement).unwrap_or_else(|| {
                deliver(&mut rx, &mut mouse, &tx.end(None));
                tx.update(movement).unwrap()
            });
            if i % 2 == 0 {
                delayed = Some(msg);
            } else {
                deliver(&mut rx, &mut mouse, &msg);
                deliver(&mut rx, &mut mouse, &delayed.take().unwrap());
            }
        }
        deliver(
            &mut rx,
            &mut mouse,
            &tx.end(Some(&json!({"type":"button","button":4,"down":true}))),
        );
        assert_eq!(mouse.clicks, [(true, expected_x, expected_y)]);
    }

    #[test]
    fn a_future_absolute_move_cannot_reposition_an_earlier_click() {
        let (mut tx, mut rx, mut mouse) =
            (Sender::default(), Receiver::default(), Mouse::default());
        let id = Uuid::new_v4();
        rx.grant(Some(id));
        deliver(&mut rx, &mut mouse, &tx.begin(id));
        let first = tx.update(Position::Absolute { x: 0.1, y: 0.2 }).unwrap();
        let click = tx.end(Some(&json!({"type":"button","button":0,"down":true})));
        let future = tx.update(Position::Absolute { x: 0.7, y: 0.8 }).unwrap();
        for message in [&future, &click, &first, &click] {
            deliver(&mut rx, &mut mouse, message);
        }
        assert_eq!(mouse.at_click, Some((0.1, 0.2)));
        assert_eq!(mouse.absolute, Some((0.7, 0.8)));
        assert_eq!(mouse.clicks.len(), 1);
    }
}
