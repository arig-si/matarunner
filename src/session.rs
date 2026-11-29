//! The session's actuals, reported to Matara through floor-services at every change
//! (ADR-0023): the runner is the source of truth on its session, and Matara must never know
//! less of it than the runner does.
//!
//! Reports go in the background, so a turn never waits on one. The newest status replaces any
//! older one not yet taken; a report that fails in transit, or that floor-services answers
//! with 502 or another failure, is sent again after 1 s, doubling to at most 30 s. A 409 says
//! the run moved on (the operator started or woke the actor since the runner read it): the
//! runner reads `/agent` again and reports again with the new `run`; it never drops the report.
//! A 404 is a floor-services without the route: logged once, and the runner carries on as
//! before.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::{
    floor::{FloorServices, ReportError},
    heartbeat::Heartbeat,
    transcript,
};

/// The longest `reason` Matara takes.
const REASON_MAX: usize = 2000;
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const BACKOFF_CAP: Duration = Duration::from_secs(30);
/// How many 409s in a row, with `/agent` showing the same run each time, before a report is
/// dropped: Matara will not take it, and a newer status still goes out.
const STALE_TRIES: u32 = 5;

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// A turn is in flight, or about to be sent.
    Working { turn: u64 },
    /// Between turns, nothing pending.
    Idle,
    /// No turn until `until`: `waiting_for` names what it waits on.
    Waiting {
        waiting_for: String,
        until: SystemTime,
        reason: String,
        turn: u64,
    },
    /// A turn failed; it is sent again at `until`, try `retry` of `retries`.
    Retrying {
        until: SystemTime,
        reason: String,
        retry: u32,
        retries: u32,
        turn: u64,
    },
    /// The runner stopped trying and is about to exit non-zero.
    GaveUp { reason: String, turn: Option<u64> },
}

impl Status {
    pub fn name(&self) -> &'static str {
        match self {
            Status::Working { .. } => "working",
            Status::Idle => "idle",
            Status::Waiting { .. } => "waiting",
            Status::Retrying { .. } => "retrying",
            Status::GaveUp { .. } => "gave_up",
        }
    }

    /// Matara's `PUT /work_items/{id}/session` body.
    pub fn body(&self, run: Option<i64>) -> Value {
        let mut b = Map::new();
        b.insert("status".into(), json!(self.name()));
        let mut put = |k: &str, v: Value| {
            b.insert(k.into(), v);
        };
        match self {
            Status::Working { turn } => put("turn", json!(turn)),
            Status::Idle => {}
            Status::Waiting {
                waiting_for,
                until,
                reason,
                turn,
            } => {
                put("waiting_for", json!(waiting_for));
                put("until", json!(transcript::rfc3339_of(*until)));
                if !reason.is_empty() {
                    put("reason", json!(clip(reason)));
                }
                put("turn", json!(turn));
            }
            Status::Retrying {
                until,
                reason,
                retry,
                retries,
                turn,
            } => {
                put("until", json!(transcript::rfc3339_of(*until)));
                if !reason.is_empty() {
                    put("reason", json!(clip(reason)));
                }
                put("retry", json!(retry));
                put("retries", json!(retries));
                put("turn", json!(turn));
            }
            Status::GaveUp { reason, turn } => {
                let r = clip(reason);
                put(
                    "reason",
                    json!(if r.is_empty() {
                        "gave up".to_owned()
                    } else {
                        r
                    }),
                );
                if let Some(t) = turn.filter(|t| *t > 0) {
                    put("turn", json!(t));
                }
            }
        }
        if let Some(run) = run {
            b.insert("run".into(), json!(run));
        }
        Value::Object(b)
    }
}

fn clip(s: &str) -> String {
    let s = s.trim();
    match s.char_indices().nth(REASON_MAX - 1) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}

#[derive(Debug, Clone, Default)]
struct Want {
    status: Option<Status>,
    run: Option<i64>,
    /// Goes up with each change that must reach Matara.
    seq: u64,
}

/// Reports the session in the background; cheap to clone.
#[derive(Clone)]
pub struct Reporter {
    want: Arc<watch::Sender<Want>>,
    /// The `seq` last taken or dropped for good.
    done: watch::Receiver<u64>,
    /// When the runner first reported that it gave up.
    gave_up_at: Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
    /// Told each run learned, so the heartbeat carries it too.
    heartbeat: Heartbeat,
}

impl Reporter {
    pub fn start(floor: FloorServices, run: Option<i64>, heartbeat: Heartbeat) -> Self {
        heartbeat.saw(run);
        let (want, _) = watch::channel(Want {
            run,
            ..Want::default()
        });
        let want = Arc::new(want);
        let (done_tx, done) = watch::channel(0);
        tokio::spawn(deliver(floor, want.clone(), done_tx, heartbeat.clone()));
        Reporter {
            want,
            done,
            gave_up_at: Arc::default(),
            heartbeat,
        }
    }

    /// Reports `status`, unless it is the status already reported (with the same run).
    pub fn report(&self, status: Status) {
        self.want.send_if_modified(|w| {
            if w.status.as_ref() == Some(&status) {
                return false;
            }
            w.status = Some(status);
            w.seq += 1;
            true
        });
    }

    /// Reports the current status again, as after a wake.
    pub fn again(&self) {
        self.want.send_if_modified(|w| {
            if w.status.is_none() {
                return false;
            }
            w.seq += 1;
            true
        });
    }

    /// The `run` of `/agent`, as just read: a new one reports the current status again.
    pub fn saw(&self, run: Option<i64>) {
        self.heartbeat.saw(run);
        self.want.send_if_modified(|w| {
            if run.is_none() || w.run == run {
                return false;
            }
            w.run = run;
            if w.status.is_some() {
                w.seq += 1;
            }
            true
        });
    }

    /// Reports that the runner gave up, unless it already did.
    pub fn give_up(&self, reason: &str, turn: Option<u64>) {
        if matches!(self.want.borrow().status, Some(Status::GaveUp { .. })) {
            return;
        }
        self.gave_up_at
            .lock()
            .unwrap()
            .get_or_insert_with(tokio::time::Instant::now);
        self.report(Status::GaveUp {
            reason: reason.to_owned(),
            turn,
        });
    }

    /// Waits for the give-up report to be taken, until `within` after it was first made: the
    /// runner is about to exit, and what it did since (the transcript, the harness's close)
    /// counts toward that time.
    pub async fn flush_give_up(&self, within: Duration) -> bool {
        let seq = self.want.borrow().seq;
        let since = self
            .gave_up_at
            .lock()
            .unwrap()
            .unwrap_or_else(tokio::time::Instant::now);
        let mut done = self.done.clone();
        let ok = tokio::time::timeout_at(since + within, done.wait_for(|d| *d >= seq))
            .await
            .is_ok_and(|r| r.is_ok());
        if !ok {
            tracing::warn!(
                within_seconds = within.as_secs(),
                "the give-up report was not taken in time; exiting all the same"
            );
        }
        ok
    }
}

async fn deliver(
    floor: FloorServices,
    tx: Arc<watch::Sender<Want>>,
    done: watch::Sender<u64>,
    heartbeat: Heartbeat,
) {
    let mut want = tx.subscribe();
    let absent_logged = AtomicBool::new(false);
    let mut backoff = FIRST_BACKOFF;
    // 409s for the `seq` they were for, with the run unchanged.
    let mut stale = (0, 0);
    loop {
        let w = want.borrow_and_update().clone();
        let Some(status) = w.status.filter(|_| w.seq > *done.borrow()) else {
            if want.changed().await.is_err() {
                return;
            }
            continue;
        };
        let failed = match floor.session(&status.body(w.run)).await {
            Ok(()) => {
                tracing::info!(status = status.name(), run = ?w.run, "reported the session");
                done.send_replace(w.seq);
                backoff = FIRST_BACKOFF;
                continue;
            }
            Err(ReportError::Absent(e)) => {
                if !absent_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!(error = %e, "floor-services takes no session reports; carrying on without them");
                }
                done.send_replace(w.seq);
                continue;
            }
            Err(ReportError::Refused(e)) => {
                tracing::error!(status = status.name(), error = %e, "the session report was refused");
                done.send_replace(w.seq);
                continue;
            }
            Err(ReportError::Moved(e)) => {
                tracing::info!(status = status.name(), run = ?w.run, error = %e, "the run moved on; reading the Work Item again");
                match floor.agent().await {
                    Ok(a) if a.run().is_some() && a.run() != w.run => {
                        heartbeat.saw(a.run());
                        tx.send_modify(|w| {
                            w.run = a.run();
                            w.seq += 1;
                        });
                        backoff = FIRST_BACKOFF;
                        continue;
                    }
                    Ok(_) => {
                        stale = if stale.0 == w.seq {
                            (w.seq, stale.1 + 1)
                        } else {
                            (w.seq, 1)
                        };
                        if stale.1 >= STALE_TRIES {
                            tracing::error!(status = status.name(), run = ?w.run, tries = STALE_TRIES, "Matara refuses the report for its run, and /agent shows no other; dropping it");
                            done.send_replace(w.seq);
                            backoff = FIRST_BACKOFF;
                            continue;
                        }
                        "the run is unchanged".to_owned()
                    }
                    Err(e) => e,
                }
            }
            Err(ReportError::Retry(e)) => e,
        };
        tracing::warn!(status = status.name(), error = %failed, retry_in_seconds = backoff.as_secs(), "could not report the session; sending it again");
        // A newer status goes at once, with a backoff of its own.
        tokio::select! {
            () = tokio::time::sleep(backoff) => backoff = (backoff * 2).min(BACKOFF_CAP),
            r = want.changed() => {
                if r.is_err() {
                    return;
                }
                backoff = FIRST_BACKOFF;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_status_carries_only_the_fields_matara_allows_for_it() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_000_000);
        let until = transcript::rfc3339_of(at);
        assert_eq!(
            Status::Working { turn: 3 }.body(Some(4)),
            json!({"status": "working", "turn": 3, "run": 4})
        );
        assert_eq!(Status::Idle.body(None), json!({"status": "idle"}));
        assert_eq!(
            Status::Waiting {
                waiting_for: "model_account".into(),
                until: at,
                reason: "429 usage limit".into(),
                turn: 7
            }
            .body(Some(1)),
            json!({"status": "waiting", "waiting_for": "model_account", "until": until, "reason": "429 usage limit", "turn": 7, "run": 1})
        );
        assert_eq!(
            Status::Retrying {
                until: at,
                reason: String::new(),
                retry: 1,
                retries: 2,
                turn: 7
            }
            .body(Some(1)),
            json!({"status": "retrying", "until": until, "retry": 1, "retries": 2, "turn": 7, "run": 1})
        );
        assert_eq!(
            Status::GaveUp {
                reason: String::new(),
                turn: Some(0)
            }
            .body(None),
            json!({"status": "gave_up", "reason": "gave up"}),
            "a reason is required, a turn of 0 is none"
        );
        let long = Status::GaveUp {
            reason: "x".repeat(3000),
            turn: None,
        }
        .body(None);
        assert_eq!(long["reason"].as_str().unwrap().chars().count(), REASON_MAX);
    }
}
