//! Input leases follow a local grant or an explicit saved-device approval.
//! Only the authenticated peer may renew on the selected live full display.
use crate::input::{InputEvent, InputSession};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(super) type Geometry = (u32, u32);
const LEASE: Duration = Duration::from_secs(5);
// The client pings every second. Without a ping or input for this long, keys
// and buttons are released while the lease itself survives a short stall.
pub(super) const IDLE_RELEASE: Duration = Duration::from_millis(3500);

struct Lease {
    id: Uuid,
    display: Geometry,
    until: Instant,
    heard: Instant,
    last_seq: u64,
    input: InputSession,
}

#[derive(Default)]
pub(super) struct Control {
    pub revision: u64,
    /// The latest capture geometry, for input applied outside the media loop.
    pub geometry: Option<Geometry>,
    lease: Option<Lease>,
}

impl Control {
    pub fn invalidate(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.lease = None; // Drop releases every held key and button.
        self.revision
    }
    pub fn grant(
        &mut self,
        revision: u64,
        geometry: Option<Geometry>,
    ) -> Result<Option<Uuid>, String> {
        if revision != self.revision {
            return Ok(None);
        }
        let size = geometry.ok_or("Share an entire monitor to enable remote control.")?;
        let input = InputSession::open()?;
        input.validate_display(size.0, size.1)?;
        let id = Uuid::new_v4();
        let now = Instant::now();
        self.geometry = geometry;
        self.lease = Some(Lease {
            id,
            display: size,
            until: now + LEASE,
            heard: now,
            last_seq: 0,
            input,
        });
        Ok(Some(id))
    }
    pub fn validate(&self, geometry: Option<Geometry>, now: Instant) -> Result<(), String> {
        if let Some(lease) = &self.lease {
            if geometry != Some(lease.display) {
                return Err("The video source changed. Remote control has been disabled.".into());
            }
            if now >= lease.until {
                return Err(
                    "The control connection timed out. Remote control has been disabled.".into(),
                );
            }
        }
        Ok(())
    }
    pub fn renew(
        &mut self,
        id: Option<Uuid>,
        seq: u64,
        geometry: Option<Geometry>,
    ) -> Result<(), String> {
        let now = Instant::now();
        self.validate(geometry, now)?;
        if let Some(lease) = &mut self.lease
            && Some(lease.id) == id
            && seq > lease.last_seq
        {
            lease
                .input
                .validate_display(lease.display.0, lease.display.1)?;
            lease.last_seq = seq;
            lease.until = now + LEASE;
            lease.heard = now;
        }
        Ok(())
    }
    pub fn input(
        &mut self,
        id: Uuid,
        event: InputEvent,
        geometry: Option<Geometry>,
    ) -> Result<(), String> {
        let now = Instant::now();
        self.validate(geometry, now)?;
        if let Some(lease) = &mut self.lease
            && lease.id == id
        {
            lease.heard = now;
            lease.input.apply(event)?;
        }
        Ok(())
    }
    pub fn release_idle(&mut self, now: Instant) -> Result<(), String> {
        match &mut self.lease {
            Some(lease) if now - lease.heard >= IDLE_RELEASE => lease.input.release(),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_revoke_invalidates_a_queued_grant_before_opening_any_input() {
        let mut control = Control::default();
        let old = control.invalidate();
        control.invalidate();
        assert_eq!(control.grant(old, None).unwrap(), None);
        assert!(control.grant(control.revision, None).is_err());
        control
            .input(
                Uuid::new_v4(),
                InputEvent::Button {
                    button: 3,
                    down: true,
                },
                Some((1920, 1080)),
            )
            .unwrap();
        assert!(control.lease.is_none());
        control.release_idle(Instant::now() + LEASE).unwrap();
    }
}
