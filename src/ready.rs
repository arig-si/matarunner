//! The runner's own small HTTP endpoint, on `MATARUNNER_LISTEN`: `GET /readyz` is 200 only
//! while the Station's setup is done and the runner waits for its Work Item, and
//! `POST /work_item {"id"}` gives it that Work Item.
//!
//! As an Agent Substrate actor (`MATARUNNER_WORK_ITEM_FROM`), nothing connects in: Substrate
//! probes `/readyz` on every wake, and the actor's name, in that file, is `wi-<id>`. The first
//! probe after setup gives the runner that Work Item, and `/readyz` answers 503 until it has
//! read it, then 200. Substrate probes every millisecond until it gets 200 and then stops, so a
//! probe after a quiet spell, by the wall clock that moves on while suspended, is the next
//! wake: the runner reads its Work Item again and reopens its wake stream. A name without
//! `wi-` is the golden actor, which answers as a plain runner does.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Preparing,
    Waiting,
    /// An actor reading its Work Item after a wake.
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
    item: Arc<Mutex<Option<oneshot::Sender<String>>>>,
    name_file: Option<PathBuf>,
    last_call: Arc<Mutex<Option<SystemTime>>>,
    wakes: mpsc::UnboundedSender<()>,
}

pub struct Readiness {
    phase: Arc<watch::Sender<Phase>>,
    item: Option<oneshot::Receiver<String>>,
    wakes: Option<mpsc::UnboundedReceiver<()>>,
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
    ) -> Result<Self, String> {
        let (phase, _) = watch::channel(Phase::Preparing);
        let phase = Arc::new(phase);
        let (tx, item) = oneshot::channel();
        let (wake_tx, wakes) = mpsc::unbounded_channel();
        if let Some(addr) = listen {
            let shared = Shared {
                phase: phase.clone(),
                item: Arc::new(Mutex::new(Some(tx))),
                name_file: work_item_from,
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
    pub fn wakes(&mut self) -> Option<mpsc::UnboundedReceiver<()>> {
        self.wakes.take()
    }

    pub fn set(&self, phase: Phase) {
        tracing::info!(phase = phase.name(), "runner phase");
        self.phase.send_replace(phase);
    }

    /// Waits for `POST /work_item`.
    pub async fn work_item(&mut self) -> Result<String, String> {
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

/// The actor's Work Item, when this runner is an actor named `wi-<id>`.
fn actor_item(s: &Shared) -> Option<String> {
    let name = std::fs::read_to_string(s.name_file.as_ref()?).ok()?;
    name.trim()
        .strip_prefix("wi-")
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// Whether `/readyz` answers 200 now; for an actor, also starts what a wake needs.
fn status(s: &Shared, now: SystemTime) -> bool {
    let quiet = {
        let mut last = s.last_call.lock().unwrap();
        let quiet = last.is_none_or(|t| now.duration_since(t).unwrap_or_default() > NEW_WAKE_AFTER);
        *last = Some(now);
        quiet
    };
    let phase = *s.phase.borrow();
    let Some(id) = actor_item(s) else {
        return phase == Phase::Waiting;
    };
    match phase {
        Phase::Preparing | Phase::Handshaking => false,
        Phase::Waiting => {
            if let Some(tx) = s.item.lock().unwrap().take() {
                tracing::info!(work_item = %id, "woken as the actor of its Work Item");
                s.phase.send_replace(Phase::Handshaking);
                let _ = tx.send(id);
            }
            false
        }
        Phase::Working if quiet => {
            tracing::info!(work_item = %id, "woken again");
            s.phase.send_replace(Phase::Handshaking);
            let _ = s.wakes.send(());
            false
        }
        Phase::Working => true,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkItem {
    id: String,
}

async fn work_item(State(s): State<Shared>, body: axum::body::Bytes) -> Response {
    let refuse =
        |status: StatusCode, m: String| (status, Json(json!({"error": m}))).into_response();
    let w: WorkItem = match serde_json::from_slice(&body) {
        Ok(w) => w,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, format!("expected {{\"id\"}}: {e}")),
    };
    if w.id.trim().is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "id is empty".into());
    }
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
    let Some(tx) = s.item.lock().unwrap().take() else {
        return refuse(
            StatusCode::CONFLICT,
            "the runner already has its Work Item".into(),
        );
    };
    tracing::info!(work_item = %w.id, "given its Work Item");
    let _ = tx.send(w.id);
    (
        StatusCode::ACCEPTED,
        Json(json!({"phase": Phase::Working.name()})),
    )
        .into_response()
}

#[cfg(test)]
mod actor_tests {
    use super::*;

    fn shared(
        name: &str,
    ) -> (
        Shared,
        oneshot::Receiver<String>,
        mpsc::UnboundedReceiver<()>,
        PathBuf,
    ) {
        let dir =
            std::env::temp_dir().join(format!("matarunner-ready-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("actor-name");
        std::fs::write(&file, format!("{name}\n")).unwrap();
        let (tx, rx) = oneshot::channel();
        let (wtx, wrx) = mpsc::unbounded_channel();
        let s = Shared {
            phase: Arc::new(watch::channel(Phase::Preparing).0),
            item: Arc::new(Mutex::new(Some(tx))),
            name_file: Some(file),
            last_call: Arc::new(Mutex::new(None)),
            wakes: wtx,
        };
        (s, rx, wrx, dir)
    }

    #[test]
    fn the_golden_actor_is_ready_once_set_up() {
        let (s, mut rx, _w, dir) = shared("0f3c-template-uid");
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
        let (s, mut rx, mut wakes, dir) = shared("wi-item-1");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let ms = |n| t0 + Duration::from_millis(n);
        s.phase.send_replace(Phase::Waiting);
        assert!(!status(&s, ms(0)));
        assert_eq!(rx.try_recv().unwrap(), "item-1");
        assert!(!status(&s, ms(1)), "503 while the item is read");
        s.phase.send_replace(Phase::Working);
        assert!(status(&s, ms(2)));
        assert!(status(&s, ms(3)), "still the same wake");
        assert!(wakes.try_recv().is_err());
        assert!(
            !status(&s, ms(60_000)),
            "a probe after a suspend is a new wake"
        );
        assert!(wakes.try_recv().is_ok());
        assert!(!status(&s, ms(60_001)));
        s.phase.send_replace(Phase::Working);
        assert!(status(&s, ms(60_002)));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
