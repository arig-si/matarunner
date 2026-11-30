//! Direct heartbeat for the assigned run, from startup until exit.
//!
//! Beats go in the background and never hold up anything else. Each waits a few seconds at
//! most; one that fails is logged and the next goes at its time: no queue, no catch-up.

use std::{sync::Arc, time::Duration};

use tokio::sync::Notify;

use crate::engine::{Engine, ReportError};

/// The longest a beat waits for its answer.
const BEAT_WITHIN: Duration = Duration::from_secs(5);

/// The heartbeat in the background; cheap to clone.
#[derive(Clone)]
pub struct Heartbeat {
    now: Arc<Notify>,
}

impl Heartbeat {
    pub fn start(floor: Engine, every: Duration) -> Self {
        let now = Arc::new(Notify::new());
        tokio::spawn(beat(floor, every, now.clone()));
        Heartbeat { now }
    }

    /// A beat now, not at its time: after a wake, say.
    pub fn now(&self) {
        self.now.notify_one();
    }
}

async fn beat(floor: Engine, every: Duration, now: Arc<Notify>) {
    let mut failing = false;
    loop {
        let run = floor.run();
        match floor.heartbeat(run, BEAT_WITHIN).await {
            Ok(()) => {
                if failing {
                    tracing::info!(run, "the heartbeat is taken again");
                }
                failing = false;
            }
            Err(ReportError::Unauthorized(e)) => {
                tracing::warn!(run, error = %e, "the engine refused the runner credential for heartbeats");
                return;
            }
            Err(ReportError::Retry(e) | ReportError::Refused(e)) => {
                if !failing {
                    tracing::warn!(run, error = %e, "the heartbeat was not taken; the next goes at its time");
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
