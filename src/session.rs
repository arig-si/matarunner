//! Reports the latest Session status to Matara for the assigned run.
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::{
    config::Secret,
    matara::{ApprovalOwner, Matara, ReportError},
    transcript,
};

/// The longest `reason` Matara takes.
const REASON_MAX: usize = 2000;
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const BACKOFF_CAP: Duration = Duration::from_secs(30);
#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// A turn is in flight, or about to be sent.
    Working {
        turn: u64,
    },
    /// Between turns, nothing pending.
    Idle,
    /// No turn until `until`: `waiting_for` names what it waits on.
    Waiting {
        waiting_for: String,
        until: SystemTime,
        reason: String,
        turn: u64,
    },
    Approval {
        owner: ApprovalOwner,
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
    GaveUp {
        reason: String,
        turn: Option<u64>,
        setup_output: Option<Secret>,
    },
}

impl Status {
    pub fn name(&self) -> &'static str {
        match self {
            Status::Working { .. } => "working",
            Status::Idle => "idle",
            Status::Waiting { .. } | Status::Approval { .. } => "waiting",
            Status::Retrying { .. } => "retrying",
            Status::GaveUp { .. } => "gave_up",
        }
    }

    fn turn(&self) -> Option<u64> {
        match self {
            Status::Working { turn }
            | Status::Waiting { turn, .. }
            | Status::Retrying { turn, .. }
            | Status::Approval { turn, .. } => Some(*turn),
            Status::GaveUp { turn, .. } => *turn,
            Status::Idle => None,
        }
    }

    /// Matara's `PUT /rest/v1/items/{id}/session` body.
    pub fn body(&self, run: i64) -> Value {
        let mut b = Map::new();
        b.insert("status".into(), json!(self.name()));
        let mut put = |k: &str, v: Value| {
            b.insert(k.into(), v);
        };
        let run = match self {
            Status::Approval { owner, .. } => owner.run,
            _ => run,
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
            Status::Approval { owner, turn } => {
                put("waiting_for", json!("approval"));
                put("turn", json!(turn));
                put("runner_session_id", json!(owner.runner_session_id));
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
            Status::GaveUp {
                reason,
                turn,
                setup_output,
            } => {
                let r = clip(reason);
                put(
                    "reason",
                    json!(if r.is_empty() {
                        "gave up".to_owned()
                    } else {
                        r
                    }),
                );
                if let Some(output) = setup_output {
                    put("setup_output", json!(output.expose()));
                }
                if let Some(t) = turn.filter(|t| *t > 0) {
                    put("turn", json!(t));
                }
            }
        }
        b.insert("run".into(), json!(run));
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
    turn: u64,
    approvals: Option<(ApprovalOwner, usize)>,
    /// Goes up with each change that must reach Matara.
    seq: u64,
}

impl Want {
    fn effective(&self) -> Option<Status> {
        if let Some((owner, held)) = self.approvals
            && held > 0
            && !matches!(self.status, Some(Status::GaveUp { .. }))
        {
            return Some(Status::Approval {
                owner,
                turn: self.turn.max(1),
            });
        }
        self.status.clone()
    }
}

/// Reports the session in the background; cheap to clone.
#[derive(Clone)]
pub struct Reporter {
    want: Arc<watch::Sender<Want>>,
    /// The `seq` last taken or dropped for good.
    done: watch::Receiver<u64>,
    /// When the runner first reported that it gave up.
    gave_up_at: Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
}

impl Reporter {
    pub fn start(floor: Matara) -> Self {
        let (want, pending) = watch::channel(Want::default());
        let (done_tx, done) = watch::channel(0);
        tokio::spawn(deliver(floor, pending, done_tx));
        Reporter {
            want: Arc::new(want),
            done,
            gave_up_at: Arc::default(),
        }
    }

    fn update(&self, change: impl FnOnce(&mut Want)) {
        self.want.send_if_modified(|w| {
            let before = w.effective();
            change(w);
            if before == w.effective() {
                return false;
            }
            w.seq += 1;
            true
        });
    }

    /// Reports the turn's status with any active approval wait applied.
    pub fn report(&self, status: Status) {
        self.update(|w| {
            if let Some(turn) = status.turn() {
                w.turn = turn;
            }
            w.status = Some(status);
        });
    }

    pub fn set_approval_owner(&self, owner: ApprovalOwner) {
        self.update(|w| w.approvals = Some((owner, 0)));
    }

    pub fn clear_approval_owner(&self, owner: ApprovalOwner) {
        self.update(|w| {
            if w.approvals.is_some_and(|(current, _)| current == owner) {
                w.approvals = None;
            }
        });
    }

    pub fn approval_held(&self, owner: ApprovalOwner) -> HeldApproval {
        self.adjust_approvals(owner, |held| *held += 1);
        HeldApproval {
            reporter: self.clone(),
            owner,
        }
    }

    fn adjust_approvals(&self, owner: ApprovalOwner, change: impl FnOnce(&mut usize)) {
        self.update(|w| {
            if let Some((current, held)) = &mut w.approvals
                && *current == owner
            {
                change(held);
            }
        });
    }

    pub fn is_awaiting_approval(&self) -> bool {
        matches!(
            self.want.borrow().effective(),
            Some(Status::Approval { .. })
        )
    }

    /// Reports the current status again, as after a wake.
    pub fn again(&self) {
        self.want.send_if_modified(|w| {
            if w.effective().is_none() {
                return false;
            }
            w.seq += 1;
            true
        });
    }

    /// Reports that the runner gave up, unless it already did.
    pub fn give_up(&self, reason: &str, turn: Option<u64>) {
        self.report_give_up(reason, turn, None);
    }

    pub fn setup_failed(&self, reason: &str, output: String) {
        self.report_give_up(reason, None, Some(Secret(output)));
    }

    fn report_give_up(&self, reason: &str, turn: Option<u64>, setup_output: Option<Secret>) {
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
            setup_output,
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

pub struct HeldApproval {
    reporter: Reporter,
    owner: ApprovalOwner,
}

impl Drop for HeldApproval {
    fn drop(&mut self) {
        self.reporter
            .adjust_approvals(self.owner, |held| *held -= 1);
    }
}

async fn deliver(floor: Matara, mut want: watch::Receiver<Want>, done: watch::Sender<u64>) {
    let mut backoff = FIRST_BACKOFF;
    loop {
        let w = want.borrow_and_update().clone();
        let Some(status) = w.effective().filter(|_| w.seq > *done.borrow()) else {
            if want.changed().await.is_err() {
                return;
            }
            continue;
        };
        let run = floor.run();
        let failed = match floor.session(&status.body(run)).await {
            Ok(()) => {
                tracing::info!(status = status.name(), run, "reported the session");
                done.send_replace(w.seq);
                backoff = FIRST_BACKOFF;
                continue;
            }
            Err(ReportError::Unauthorized(e)) => {
                tracing::error!(error = %e, "Matara refused the runner credential for Session reports");
                done.send_replace(w.seq);
                return;
            }
            Err(ReportError::Refused(e)) => {
                tracing::error!(status = status.name(), error = %e, "the session report was refused");
                done.send_replace(w.seq);
                backoff = FIRST_BACKOFF;
                continue;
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
            Status::Working { turn: 3 }.body(4),
            json!({"status": "working", "turn": 3, "run": 4})
        );
        assert_eq!(Status::Idle.body(0), json!({"status": "idle", "run": 0}));
        assert_eq!(
            Status::Waiting {
                waiting_for: "model_account".into(),
                until: at,
                reason: "429 usage limit".into(),
                turn: 7
            }
            .body(1),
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
            .body(1),
            json!({"status": "retrying", "until": until, "retry": 1, "retries": 2, "turn": 7, "run": 1})
        );
        assert_eq!(
            Status::GaveUp {
                reason: String::new(),
                turn: Some(0),
                setup_output: None,
            }
            .body(0),
            json!({"status": "gave_up", "reason": "gave up", "run": 0}),
            "a reason is required, a turn of 0 is none"
        );
        let long = Status::GaveUp {
            reason: "x".repeat(3000),
            turn: None,
            setup_output: None,
        }
        .body(0);
        assert_eq!(long["reason"].as_str().unwrap().chars().count(), REASON_MAX);
    }
}
