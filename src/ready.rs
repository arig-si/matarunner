//! The readiness endpoint accepts one Work Item assignment. As a Substrate actor it
//! also reads the assignment file on readiness probes. A quiet spell between probes
//! marks a resume, during which readiness waits for the runner to refresh the item.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime},
};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{mpsc, oneshot, watch};

use crate::matara::segment;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Preparing,
    Waiting,
    /// Preparing the assigned Work Item after launch or a wake.
    Handshaking,
    Working,
}

/// A quiet spell on `/readyz` longer than this ends a wake.
const NEW_WAKE_AFTER: Duration = Duration::from_secs(2);

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Preparing => "preparing",
            Phase::Waiting => "waiting_for_work_item",
            Phase::Handshaking => "handshaking",
            Phase::Working => "working",
        }
    }
}

#[derive(Clone)]
struct Shared {
    phase: Arc<watch::Sender<Phase>>,
    item: Arc<Mutex<Option<oneshot::Sender<Assignment>>>>,
    assigned_id: Arc<OnceLock<String>>,
    assignment_file: Option<PathBuf>,
    last_call: Arc<Mutex<Option<SystemTime>>>,
    wakes: mpsc::UnboundedSender<i64>,
}

pub struct Readiness {
    phase: Arc<watch::Sender<Phase>>,
    item: Option<oneshot::Receiver<Assignment>>,
    wakes: Option<mpsc::UnboundedReceiver<i64>>,
}

/// Sets the runner's phase from another task.
#[derive(Clone)]
pub struct PhaseSetter(Arc<watch::Sender<Phase>>);

impl PhaseSetter {
    pub fn set(&self, phase: Phase) {
        tracing::info!(phase = phase.name(), "runner phase");
        self.0.send_replace(phase);
    }
}

impl Readiness {
    /// Serves the endpoint on `listen` when given; without it the runner only keeps its phase.
    pub async fn start(
        listen: Option<SocketAddr>,
        work_item_from: Option<PathBuf>,
        work_item_id: Option<&str>,
    ) -> Result<Self, String> {
        let (phase, _) = watch::channel(Phase::Preparing);
        let phase = Arc::new(phase);
        let (tx, item) = oneshot::channel();
        let (wake_tx, wakes) = mpsc::unbounded_channel();
        if let Some(addr) = listen {
            let assigned_id = OnceLock::new();
            let pending = if let Some(id) = work_item_id {
                let _ = assigned_id.set(id.to_owned());
                None
            } else {
                Some(tx)
            };
            let shared = Shared {
                phase: phase.clone(),
                item: Arc::new(Mutex::new(pending)),
                assigned_id: Arc::new(assigned_id),
                assignment_file: work_item_from,
                last_call: Arc::new(Mutex::new(None)),
                wakes: wake_tx,
            };
            let app = Router::new()
                .route("/readyz", get(readyz))
                .route("/work_item", post(work_item))
                .with_state(shared);
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .map_err(|e| format!("cannot listen on {addr}: {e}"))?;
            tracing::info!(listen = %addr, "serving /readyz and /work_item");
            tokio::spawn(async move {
                if let Err(e) = axum::serve(listener, app).await {
                    tracing::error!(error = %e, "the readiness endpoint stopped");
                }
            });
        }
        Ok(Readiness {
            phase,
            item: Some(item),
            wakes: Some(wakes),
        })
    }

    pub fn setter(&self) -> PhaseSetter {
        PhaseSetter(self.phase.clone())
    }

    /// Later wakes of an actor: each one needs its Work Item read again.
    pub fn wakes(&mut self) -> Option<mpsc::UnboundedReceiver<i64>> {
        self.wakes.take()
    }

    pub fn set(&self, phase: Phase) {
        tracing::info!(phase = phase.name(), "runner phase");
        self.phase.send_replace(phase);
    }

    /// Waits for an assignment from the listener or the actor file.
    pub async fn work_item(&mut self) -> Result<Assignment, String> {
        let rx = self.item.take().ok_or("the Work Item was already taken")?;
        rx.await
            .map_err(|_| "the readiness endpoint stopped before a Work Item came".to_owned())
    }
}

async fn readyz(State(s): State<Shared>) -> Response {
    let ok = status(&s, SystemTime::now());
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let phase = *s.phase.borrow();
    (status, Json(json!({"phase": phase.name()}))).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub id: String,
    pub run: i64,
}

impl Assignment {
    fn read(body: &[u8]) -> Option<Self> {
        let assignment: Self = serde_json::from_slice(body).ok()?;
        segment(&assignment.id).ok()?;
        (assignment.run >= 0).then_some(assignment)
    }
}

fn actor_item(s: &Shared) -> Option<Assignment> {
    let bytes = std::fs::read(s.assignment_file.as_ref()?).ok()?;
    Assignment::read(&bytes)
}

impl Shared {
    fn assign(&self, assignment: Assignment) -> bool {
        let Some(tx) = self.item.lock().unwrap().take() else {
            return false;
        };
        tracing::info!(work_item = %assignment.id, "given its Work Item");
        let _ = self.assigned_id.set(assignment.id.clone());
        self.phase.send_replace(Phase::Handshaking);
        tx.send(assignment).is_ok()
    }
}

fn status(s: &Shared, now: SystemTime) -> bool {
    let quiet = {
        let mut last = s.last_call.lock().unwrap();
        let quiet = last.is_none_or(|t| now.duration_since(t).unwrap_or_default() > NEW_WAKE_AFTER);
        *last = Some(now);
        quiet
    };
    let phase = *s.phase.borrow();
    let Some(assignment) = actor_item(s) else {
        return phase == Phase::Waiting;
    };
    if s.assigned_id.get().is_some_and(|id| *id != assignment.id) {
        return false;
    }
    match phase {
        Phase::Preparing | Phase::Handshaking => false,
        Phase::Waiting => {
            s.assign(assignment);
            false
        }
        Phase::Working if quiet => {
            tracing::info!(work_item = %assignment.id, "woken again");
            s.phase.send_replace(Phase::Handshaking);
            let _ = s.wakes.send(assignment.run);
            false
        }
        Phase::Working => true,
    }
}

async fn work_item(State(s): State<Shared>, body: axum::body::Bytes) -> Response {
    let refuse =
        |status: StatusCode, m: String| (status, Json(json!({"error": m}))).into_response();
    let Some(assignment) = Assignment::read(&body) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "expected an item id and nonnegative run as JSON".into(),
        );
    };
    let phase = *s.phase.borrow();
    if phase != Phase::Waiting {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "the runner is {}, not waiting for a Work Item",
                phase.name()
            ),
        );
    }
    if !s.assign(assignment) {
        return refuse(
            StatusCode::CONFLICT,
            "the runner already has its Work Item".into(),
        );
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({"phase": Phase::Handshaking.name()})),
    )
        .into_response()
}

#[cfg(test)]
mod actor_tests {
    use super::*;

    fn shared(
        name: &str,
        content: &str,
    ) -> (
        Shared,
        oneshot::Receiver<Assignment>,
        mpsc::UnboundedReceiver<i64>,
        PathBuf,
    ) {
        let dir =
            std::env::temp_dir().join(format!("matarunner-ready-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("assignment.json");
        std::fs::write(&file, content).unwrap();
        let (tx, rx) = oneshot::channel();
        let (wtx, wrx) = mpsc::unbounded_channel();
        let s = Shared {
            phase: Arc::new(watch::channel(Phase::Preparing).0),
            item: Arc::new(Mutex::new(Some(tx))),
            assigned_id: Arc::new(OnceLock::new()),
            assignment_file: Some(file),
            last_call: Arc::new(Mutex::new(None)),
            wakes: wtx,
        };
        (s, rx, wrx, dir)
    }

    #[test]
    fn the_golden_actor_is_ready_once_set_up() {
        let (s, mut rx, _w, dir) = shared("template", "0f3c-template-uid");
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        assert!(!status(&s, t));
        s.phase.send_replace(Phase::Waiting);
        assert!(status(&s, t));
        assert!(
            rx.try_recv().is_err(),
            "the golden actor takes no Work Item"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_wake_gives_the_work_item_and_a_later_wake_reads_it_again() {
        let (s, mut rx, mut wakes, dir) = shared("assigned", r#"{"id":"item-1","run":1}"#);
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let ms = |n| t0 + Duration::from_millis(n);
        s.phase.send_replace(Phase::Waiting);
        assert!(!status(&s, ms(0)));
        let assignment = rx.try_recv().unwrap();
        assert_eq!(assignment.id, "item-1");
        assert_eq!(assignment.run, 1);
        assert!(!status(&s, ms(1)), "503 while the item is read");
        s.phase.send_replace(Phase::Working);
        assert!(status(&s, ms(2)));
        assert!(status(&s, ms(3)), "still the same wake");
        assert!(wakes.try_recv().is_err());
        std::fs::write(
            s.assignment_file.as_ref().unwrap(),
            r#"{"id":"item-1","run":2}"#,
        )
        .unwrap();
        assert!(
            !status(&s, ms(60_000)),
            "a probe after a suspend is a new wake"
        );
        assert_eq!(wakes.try_recv().unwrap(), 2);
        assert!(!status(&s, ms(60_001)));
        s.phase.send_replace(Phase::Working);
        assert!(status(&s, ms(60_002)));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
