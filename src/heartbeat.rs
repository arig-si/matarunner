//! The runner's "I'm alive": from the moment it knows its Work Item until it exits, a beat
//! every `MATARUNNER_HEARTBEAT_SECONDS` to `POST /work_items/{id}/heartbeat` on floor-services,
//! which gathers its runners' beats and passes them on to Matara in its own. Matara alone judges
//! a runner that went silent; the runner only beats.
//!
//! Beats go in the background and never hold up anything else. Each waits a few seconds at
//! most; one that fails is logged and the next goes at its time: no queue, no catch-up.

use std::{sync::Arc, time::Duration};

use tokio::sync::{Notify, watch};

use crate::floor::FloorServices;

/// The longest a beat waits for its answer.
const BEAT_WITHIN: Duration = Duration::from_secs(5);

/// The heartbeat in the background; cheap to clone.
#[derive(Clone)]
pub struct Heartbeat {
    run: Arc<watch::Sender<Option<i64>>>,
    now: Arc<Notify>,
}

impl Heartbeat {
    pub fn start(floor: FloorServices, every: Duration) -> Self {
        let run = Arc::new(watch::channel(None).0);
        let now = Arc::new(Notify::new());
        tokio::spawn(beat(floor, every, run.subscribe(), now.clone()));
        Heartbeat { run, now }
    }

    /// The `run` of `/agent`, as just read: the beats carry the newest one known, and a new one
    /// goes at once.
    pub fn saw(&self, run: Option<i64>) {
        let Some(r) = run else {
            return;
        };
        let newer = self.run.send_if_modified(|known| {
            if known.is_some_and(|k| k >= r) {
                return false;
            }
            *known = Some(r);
            true
        });
        if newer {
            self.now();
        }
    }

    /// A beat now, not at its time: after a wake, say.
    pub fn now(&self) {
        self.now.notify_one();
    }
}

async fn beat(
    floor: FloorServices,
    every: Duration,
    run: watch::Receiver<Option<i64>>,
    now: Arc<Notify>,
) {
    let within = BEAT_WITHIN.min(every.max(Duration::from_secs(1)));
    let mut failing = false;
    loop {
        let r = *run.borrow();
        match floor.heartbeat(r, within).await {
            Ok(()) => {
                if failing {
                    tracing::info!(run = ?r, "the heartbeat is taken again");
                }
                failing = false;
            }
            Err(e) => {
                if !failing {
                    tracing::warn!(run = ?r, error = %e, "the heartbeat was not taken; the next goes at its time");
                }
                failing = true;
            }
        }
        tokio::select! {
            () = tokio::time::sleep(every) => {}
            () = now.notified() => {}
        }
    }
}
