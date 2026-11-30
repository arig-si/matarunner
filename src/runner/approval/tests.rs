use std::sync::atomic::{AtomicBool, Ordering};

use agent_client_protocol::{
    Client,
    schema::ProtocolVersion,
    v1::schema::{
        InitializeRequest, InitializeResponse, PermissionOption, PermissionOptionKind,
        ToolCallUpdate, ToolCallUpdateFields,
    },
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Sse, sse::Event},
    routing::{get, post, put},
};
use futures::StreamExt;
use serde_json::Value;
use tokio::sync::{Notify, oneshot};
use tokio_stream::wrappers::WatchStream;

use super::*;
use crate::session::Status;

const LOST: Uuid = Uuid::from_u128(1);
const HELD: Uuid = Uuid::from_u128(2);

#[derive(Default)]
struct Floor {
    working: Notify,
    waiting: Notify,
    read_held: Notify,
    diagnostic_retry: Notify,
    commit_diagnostic: Notify,
    raised_lost: Notify,
    closed_lost: Notify,
    claim: Mutex<Option<Value>>,
    diagnostic: Mutex<Option<(Uuid, Value)>>,
    lost_body: Mutex<Option<Value>>,
    answered: AtomicBool,
    released: AtomicBool,
}

fn record(id: Uuid, answered: bool) -> Json<Value> {
    Json(json!({"data": {
        "id": id, "run": 4,
        "state": if answered { "answered" } else { "waiting" },
        "action": answered.then_some("allow_once"),
    }}))
}

async fn raise(State(floor): State<Arc<Floor>>, Json(body): Json<Value>) -> impl IntoResponse {
    if body["tool_name"] == "held" {
        assert_eq!(body["offered_actions"], json!(["allow_once", "reject"]));
        return (StatusCode::CREATED, record(HELD, false)).into_response();
    }
    assert_eq!(
        body["tool_name"], "lost",
        "unsupported requests must never raise"
    );
    assert_eq!(body["offered_actions"], json!(["allow_once", "reject"]));
    let mut first = floor.lost_body.lock().unwrap();
    if let Some(first) = first.as_ref() {
        assert_eq!(&body, first, "retry must reuse the full POST body");
        return record(LOST, false).into_response();
    }
    *first = Some(body);
    floor.raised_lost.notify_one();
    // The row was saved, but the runner could not confirm its creation.
    StatusCode::BAD_GATEWAY.into_response()
}

async fn diagnose(
    State(floor): State<Arc<Floor>>,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> StatusCode {
    {
        let claim = floor.claim.lock().unwrap();
        assert_eq!(
            body,
            json!({
                "run": 4,
                "runner_session_id": claim.as_ref().unwrap()["runner_session_id"],
                "tool_name": "unsupported",
            })
        );
        let mut original = floor.diagnostic.lock().unwrap();
        let Some(original) = original.as_ref() else {
            *original = Some((id, body));
            return StatusCode::BAD_GATEWAY;
        };
        assert_eq!((&id, &body), (&original.0, &original.1));
    }
    floor.diagnostic_retry.notify_one();
    floor.commit_diagnostic.notified().await;
    StatusCode::NO_CONTENT
}

fn permission(name: &'static str) -> RequestPermissionRequest {
    let options = if name == "unsupported" {
        Vec::new()
    } else {
        vec![PermissionOption::new(
            "allow-once",
            "Allow once",
            PermissionOptionKind::AllowOnce,
        )]
    };
    RequestPermissionRequest::new(
        "fixture",
        ToolCallUpdate::new(name, ToolCallUpdateFields::new().name(name)),
        options,
    )
}

#[tokio::test]
async fn holds_concurrent_requests_and_withdraws_a_lost_callback_after_retry() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let floor = Arc::new(Floor::default());
        let (wake_tx, wake) = watch::channel(0_u64);
        let routes = Router::new()
            .route(
                "/approval-session",
                get(async |State(floor): State<Arc<Floor>>| {
                    floor.working.notified().await;
                    Json(json!({"data": {"epoch": 3}}))
                })
                .put(
                    async |State(floor): State<Arc<Floor>>, Json(body): Json<Value>| {
                        let mut claim = floor.claim.lock().unwrap();
                        if let Some(saved) = claim.as_ref() {
                            assert_eq!(&body, saved);
                            return Json(json!({"data": body})).into_response();
                        }
                        assert_eq!(body["expected_epoch"], 3);
                        *claim = Some(body);
                        StatusCode::BAD_GATEWAY.into_response()
                    },
                )
                .delete(async |State(floor): State<Arc<Floor>>| {
                    floor.released.store(true, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }),
            )
            .route(
                "/wake",
                get(move || async move {
                    Sse::new(WatchStream::new(wake).map(|revision| {
                        Event::default()
                            .event("approval_changed")
                            .json_data(json!({"revision": revision}))
                    }))
                }),
            )
            .route("/approval-requests", post(raise))
            .route("/approval-diagnostics/{id}", put(diagnose))
            .route(
                "/approval-requests/{id}",
                get(
                    async |State(floor): State<Arc<Floor>>, Path(id): Path<Uuid>| {
                        assert_eq!(id, HELD, "cancelled callback must never read a decision");
                        floor.read_held.notify_one();
                        record(id, floor.answered.load(Ordering::SeqCst))
                    },
                ),
            )
            .route(
                "/approval-requests/{id}/close",
                put(
                    async |State(floor): State<Arc<Floor>>, Path(id): Path<Uuid>| {
                        assert_eq!(id, LOST);
                        floor.closed_lost.notify_one();
                        record(id, false)
                    },
                ),
            )
            .route(
                "/session",
                put(
                    async |State(floor): State<Arc<Floor>>, Json(body): Json<Value>| {
                        if body["status"] == "working" {
                            assert!(body.get("runner_session_id").is_none());
                            floor.working.notify_one();
                        } else {
                            let owner = floor.claim.lock().unwrap();
                            assert_eq!(body, json!({
                                "status": "waiting", "waiting_for": "approval", "turn": 2, "run": 4,
                                "runner_session_id": owner.as_ref().unwrap()["runner_session_id"],
                            }));
                            floor.waiting.notify_one();
                        }
                        Json(json!({"data": body}))
                    },
                ),
            )
            .with_state(floor.clone());
        let server = Router::new().nest("/rest/v1/items/item", routes);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let matara = Matara::new(reqwest::Client::new(), &url, "item", 4).unwrap();
        let reporter = Reporter::start(matara.clone());
        let (ordinary_wake, wake) = matara.wakes_reopened_by(Arc::new(Notify::new()));
        let approvals = Approvals::new(matara, reporter.clone(), wake, Duration::from_secs(60));

        let (start_tx, start_rx) = oneshot::channel();
        let (selected_tx, selected_rx) = oneshot::channel();
        let (refused_tx, mut refused_rx) = oneshot::channel();
        let agent_floor = floor.clone();
        let agent = Agent
            .v1()
            .on_receive_request(
                async |_: InitializeRequest, reply, _| {
                    reply.respond(InitializeResponse::new(ProtocolVersion::V1))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .with_spawned(async move |cx| {
                start_rx.await.unwrap();
                let unsupported = cx.send_request(permission("unsupported"));
                let lost = cx.send_request(permission("lost"));
                let held = cx.send_request(permission("held"));
                agent_floor.raised_lost.notified().await;
                drop(lost);
                let refused = unsupported.block_task().await?.outcome;
                refused_tx.send(refused).unwrap();
                let outcome = held.block_task().await?.outcome;
                selected_tx.send(outcome).unwrap();
                Ok(())
            });
        let callbacks = approvals.clone();
        Client
            .v1()
            .on_receive_request(
                async move |request: RequestPermissionRequest, reply, cx: ConnectionTo<Agent>| {
                    callbacks.receive("claude-code", request, reply, cx)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(agent, async |cx| {
                approvals.start();
                reporter.report(Status::Working { turn: 2 });
                let refusals = approvals.begin_turn();
                cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                start_tx.send(()).unwrap();
                floor.read_held.notified().await;
                floor.closed_lost.notified().await;
                floor.diagnostic_retry.notified().await;
                assert_eq!(
                    refused_rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                );
                assert!(
                    !refusals.occurred(),
                    "decline must wait for the diagnostic receipt"
                );
                floor.commit_diagnostic.notify_one();
                assert_eq!(
                    refused_rx.await.unwrap(),
                    RequestPermissionOutcome::Cancelled
                );
                assert!(refusals.occurred());
                floor.waiting.notified().await;
                floor.answered.store(true, Ordering::SeqCst);
                wake_tx.send_replace(7);
                let selected = selected_rx.await.unwrap();
                assert_eq!(
                    selected,
                    RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                        "allow-once"
                    ),)
                );
                assert_eq!(ordinary_wake.borrow().count, 0);
                floor.working.notified().await;
                approvals.stop();
                Ok(())
            })
            .await
            .unwrap();
        approvals.finish().await;
        assert!(floor.released.load(Ordering::SeqCst));
        server.abort();
    })
    .await
    .expect("approval transport did not finish");
}
