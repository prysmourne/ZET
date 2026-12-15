//! Bounded handoff from native input producers to the network session.
use super::Event;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;

const INPUT_BACKLOG: usize = 256;

#[derive(Default)]
struct Inbox {
    events: VecDeque<Event>,
    reset: Option<String>,
    draining: bool,
}

impl Inbox {
    fn push(&mut self, mut event: Event) {
        match &mut event {
            Event::Input { grant, event: next } => {
                if self.reset.is_none()
                    && let Some(Event::Input {
                        grant: previous,
                        event: last,
                    }) = self.events.back_mut()
                    && previous == grant
                    && merge_motion(last, next)
                {
                    return;
                }
                if self.events.len() >= INPUT_BACKLOG {
                    // Preserve earlier moves and clicks in order. Reserve a release for
                    // the current grant; a new grant already releases its predecessor.
                    if self.reset.as_ref() != Some(grant) {
                        self.reset = Some(grant.clone());
                    }
                    return;
                }
            }
            Event::Keyframe if self.events.iter().any(|e| matches!(e, Event::Keyframe)) => return,
            Event::InputNotice(_) => self.events.retain(|e| !matches!(e, Event::InputNotice(_))),
            _ => {}
        }
        self.events.push_back(event);
    }
    fn pop(&mut self) -> Option<Event> {
        let next = self.events.pop_front();
        if self.events.len() < INPUT_BACKLOG
            && let Some(grant) = self.reset.take()
        {
            self.events.push_back(Event::Input {
                grant,
                event: json!({"type":"reset"}),
            });
        }
        next
    }
}

/// Merge adjacent movements within the host's per-event limits. The caller
/// discards the next event on success, so its storage can be reused.
pub(crate) fn merge_motion(last: &mut Value, next: &mut Value) -> bool {
    if last["type"] != next["type"] {
        return false;
    }
    let (axes, limit) = match next["type"].as_str() {
        Some("move") => {
            *last = next.take();
            return true;
        }
        Some("relative") => (["dx", "dy"], 32767),
        Some("wheel") => (["x", "y"], 273),
        _ => return false,
    };
    let [Some(x), Some(y)] = axes.map(|k| last[k].as_i64()?.checked_add(next[k].as_i64()?)) else {
        return false;
    };
    if !(-limit..=limit).contains(&x) || !(-limit..=limit).contains(&y) {
        return false;
    }
    last[axes[0]] = x.into();
    last[axes[1]] = y.into();
    true
}

/// On a clean path the event reaches the session immediately, including from
/// AppKit and the child's pipe reader. Only a full channel starts a drain task.
pub(super) struct EventSender {
    channel: mpsc::Sender<Event>,
    runtime: tokio::runtime::Handle,
    inbox: Mutex<Inbox>,
}

impl EventSender {
    pub(super) fn new(channel: mpsc::Sender<Event>) -> Arc<Self> {
        Arc::new(Self {
            channel,
            runtime: tokio::runtime::Handle::current(),
            inbox: Mutex::default(),
        })
    }

    pub(super) fn send(self: &Arc<Self>, event: Event) {
        let mut inbox = self.inbox.lock().unwrap();
        if inbox.draining {
            inbox.push(event);
            return;
        }
        if let Err(mpsc::error::TrySendError::Full(event)) = self.channel.try_send(event) {
            inbox.push(event);
            inbox.draining = true;
            drop(inbox);
            self.runtime.spawn(self.clone().drain());
        }
    }

    async fn drain(self: Arc<Self>) {
        loop {
            let permit = self.channel.reserve().await;
            let mut inbox = self.inbox.lock().unwrap();
            if let Ok(permit) = permit {
                // Only this task consumes the nonempty queue while draining.
                permit.send(inbox.pop().unwrap());
            } else {
                inbox.events.clear();
            }
            if inbox.events.is_empty() {
                inbox.draining = false;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_session_merges_pointer_motion_and_keeps_keys() {
        let input = |event: Value| Event::Input {
            grant: "g".into(),
            event,
        };
        let key = json!({"type":"key","code":"KeyW","down":true});
        let mut inbox = Inbox::default();
        for event in [
            json!({"type":"relative","dx":3,"dy":-1}),
            json!({"type":"relative","dx":32764,"dy":2}),
            json!({"type":"relative","dx":1,"dy":0}),
            key.clone(),
            json!({"type":"move","x":0.1,"y":0.2}),
            json!({"type":"move","x":0.3,"y":0.4}),
        ] {
            inbox.push(input(event));
        }
        let queued = |inbox: &Inbox| -> Vec<Value> {
            inbox
                .events
                .iter()
                .filter_map(|e| match e {
                    Event::Input { event, .. } => Some(event.clone()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            queued(&inbox),
            [
                json!({"type":"relative","dx":32767,"dy":1}),
                json!({"type":"relative","dx":1,"dy":0}),
                key.clone(),
                json!({"type":"move","x":0.3,"y":0.4}),
            ]
        );
    }

    #[test]
    fn high_rate_relative_motion_keeps_its_total_on_each_side_of_a_click() {
        let mut inbox = Inbox::default();
        for sign in [1, -1] {
            for _ in 0..8000 {
                inbox.push(Event::Input {
                    grant: "g".into(),
                    event: json!({"type":"relative","dx":12*sign,"dy":-7*sign}),
                });
            }
            inbox.push(Event::Input {
                grant: "g".into(),
                event: json!({"type":"button","button":0,"down":sign == 1}),
            });
        }
        for sign in [1, -1] {
            let (mut x, mut y) = (0, 0);
            loop {
                let Some(Event::Input { event, .. }) = inbox.pop() else {
                    panic!("missing button")
                };
                if event["type"] == "button" {
                    assert_eq!(event["down"], sign == 1);
                    break;
                }
                x += event["dx"].as_i64().unwrap();
                y += event["dy"].as_i64().unwrap();
            }
            assert_eq!((x, y), (96000 * sign, -56000 * sign));
        }
        assert!(inbox.pop().is_none());
    }

    #[tokio::test]
    async fn a_final_release_on_a_full_channel_reaches_the_host_without_new_input() {
        let (tx, mut rx) = mpsc::channel(1);
        let forward = EventSender::new(tx);
        let key = |down| Event::Input {
            grant: "g".into(),
            event: json!({"type":"key","code":"KeyW","down":down}),
        };
        forward.send(key(true));
        for _ in 0..INPUT_BACKLOG {
            forward.send(key(true));
        }
        forward.send(key(false));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            for _ in 0..=INPUT_BACKLOG {
                let Some(Event::Input { event, .. }) = rx.recv().await else {
                    panic!("missing input")
                };
                assert_eq!(event["down"], true);
            }
            let Some(Event::Input { event, grant }) = rx.recv().await else {
                panic!("missing reset")
            };
            assert_eq!(event, json!({"type":"reset"}));
            assert_eq!(grant, "g");
        })
        .await
        .unwrap();
    }
}
