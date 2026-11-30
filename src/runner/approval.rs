//! Holds connection-local ACP responders while Matara records and delivers decisions.

mod metadata;

use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    Agent, Responder, V1,
    v1::{
        ConnectionTo,
        schema::{
            PermissionOptionId, RequestPermissionOutcome, RequestPermissionRequest,
            RequestPermissionResponse, SelectedPermissionOutcome, SessionNotification,
        },
    },
};
use serde_json::json;
use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    harness::{self, Approval},
    matara::{ApprovalError, ApprovalOwner, ApprovalWake, Matara},
    session::Reporter,
};

const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const BACKOFF_CAP: Duration = Duration::from_secs(30);
const MCP_UPDATE_GRACE: Duration = Duration::from_millis(250);
const RELEASE_GRACE: Duration = Duration::from_secs(15);

type Reply = Responder<RequestPermissionResponse, V1>;

#[derive(Clone)]
pub(super) struct Approvals {
    floor: Matara,
    reporter: Reporter,
    wake: watch::Receiver<ApprovalWake>,
    poll: Duration,
    connection: Arc<Mutex<Connection>>,
    tool_updated: Arc<Notify>,
}

#[derive(Default)]
struct Connection {
    ended: bool,
    owner: Option<Arc<Owner>>,
    jobs: Vec<JoinHandle<()>>,
    tool_calls: metadata::ToolCalls,
    refusals: TurnRefusals,
}

#[derive(Clone, Default)]
pub(super) struct TurnRefusals(Arc<AtomicBool>);

impl TurnRefusals {
    fn record(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(super) fn occurred(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl Approvals {
    pub(super) fn new(
        floor: Matara,
        reporter: Reporter,
        wake: watch::Receiver<ApprovalWake>,
        poll: Duration,
    ) -> Self {
        Self {
            floor,
            reporter,
            wake,
            poll,
            connection: Arc::default(),
            tool_updated: Arc::default(),
        }
    }

    pub(super) fn start(&self) {
        let mut connection = self.connection.lock().unwrap();
        if !connection.ended && connection.owner.is_none() {
            self.start_owner(&mut connection);
        }
    }

    pub(super) fn resume_run(&self, run: i64) {
        let mut connection = self.connection.lock().unwrap();
        if run <= self.floor.run() {
            return;
        }
        let previous = connection.owner.take();
        if let Some(owner) = &previous {
            owner.stop();
        }
        connection.tool_calls.clear();
        self.floor.resume_run(run);
        if previous.is_some() && !connection.ended {
            self.start_owner(&mut connection);
        }
    }

    fn start_owner(&self, connection: &mut Connection) {
        let (claimed_tx, claimed) = watch::channel(false);
        let owner = Arc::new(Owner {
            key: ApprovalOwner {
                run: self.floor.run(),
                runner_session_id: Uuid::new_v4(),
            },
            floor: self.floor.clone(),
            reporter: self.reporter.clone(),
            stopped: CancellationToken::new(),
            fenced: CancellationToken::new(),
            delivery: Mutex::new(()),
            claimed,
        });
        self.reporter.set_approval_owner(owner.key);
        let job = owner.clone();
        let mut wake = self.wake.clone();
        connection.jobs.retain(|job| !job.is_finished());
        connection.jobs.push(tokio::spawn(async move {
            let terminal = async {
                let ended = async { wake.wait_for(|w| w.ended).await.map(|_| ()) };
                tokio::select! {
                    biased;
                    Ok(()) = ended => job.fence(),
                    () = job.stopped.cancelled() => {}
                }
            };
            tokio::join!(job.claim_and_release(claimed_tx), terminal);
        }));
        connection.owner = Some(owner);
    }

    pub(super) fn stop(&self) {
        let mut connection = self.connection.lock().unwrap();
        connection.ended = true;
        connection.tool_calls.clear();
        if let Some(owner) = connection.owner.take() {
            owner.stop();
        }
    }

    pub(super) async fn finish(&self) {
        self.stop();
        let jobs = std::mem::take(&mut self.connection.lock().unwrap().jobs);
        if tokio::time::timeout(RELEASE_GRACE, futures::future::join_all(jobs))
            .await
            .is_err()
        {
            tracing::warn!("approval session release did not finish before runner exit");
        }
    }

    pub(super) fn observe(&self, notification: &SessionNotification) {
        let updated = {
            let mut connection = self.connection.lock().unwrap();
            !connection.ended && connection.tool_calls.observe(notification)
        };
        if updated {
            self.tool_updated.notify_waiters();
        }
    }

    pub(super) fn begin_turn(&self) -> TurnRefusals {
        let mut connection = self.connection.lock().unwrap();
        connection.tool_calls.clear();
        connection.refusals = TurnRefusals::default();
        connection.refusals.clone()
    }

    pub(super) fn receive(
        &self,
        harness_name: &'static str,
        mut request: RequestPermissionRequest,
        reply: Reply,
        cx: ConnectionTo<Agent>,
    ) -> Result<(), agent_client_protocol::Error> {
        let codex_mcp = harness::is_codex_mcp_approval(harness_name, &request);
        let (owner, refusals) = {
            let mut connection = self.connection.lock().unwrap();
            connection.tool_calls.enrich(&mut request, codex_mcp);
            (connection.owner.clone(), connection.refusals.clone())
        };
        let approval = harness::approval(harness_name, &request);
        let Some(owner) = owner else {
            log_permission_callback(harness_name, &request, &approval.tool_name, &[]);
            return reply.respond(cancelled());
        };
        // Mark the current wake before raising so a signal during the POST is retained.
        let mut wake = self.wake.clone();
        wake.mark_unchanged();
        let poll = self.poll;
        let connection = cx.clone();
        let callbacks = self.clone();
        // The ordered dispatch handler must return before an ACP update or cancel can arrive.
        cx.spawn(async move {
            let approval = if codex_mcp
                && approval.arguments.is_null()
                && !request.tool_call.tool_call_id.0.starts_with("elicitation:")
            {
                let cancellation = reply.cancellation();
                let ready = tokio::select! {
                    () = cancellation.cancelled() => false,
                    () = owner.stopped.cancelled() => false,
                    () = callbacks.await_mcp_update(&mut request) => true,
                };
                if !ready {
                    log_permission_callback(harness_name, &request, &approval.tool_name, &[]);
                    return reply.respond(cancelled());
                }
                harness::approval(harness::codex::NAME, &request)
            } else {
                approval
            };
            let supported = approval.actions.iter().any(|(wire, option)| {
                matches!(*wire, "allow_once" | "allow_for_work_item") && option.is_some()
            });
            log_permission_callback(
                harness_name,
                &request,
                &approval.tool_name,
                if supported { &approval.actions } else { &[] },
            );
            if supported {
                owner
                    .hold(approval, reply, connection, wake, poll, refusals)
                    .await;
            } else {
                let native = approval
                    .actions
                    .into_iter()
                    .find(|(wire, _)| *wire == "reject")
                    .and_then(|(_, option)| option);
                owner
                    .decline_unsupported(
                        &approval.tool_name,
                        native,
                        reply,
                        &connection,
                        &wake,
                        &refusals,
                    )
                    .await;
            }
            Ok(())
        })
    }

    async fn await_mcp_update(&self, request: &mut RequestPermissionRequest) {
        // codex-acp correlates at the app-server boundary. Its ACP notification
        // and permission callback can reach the runner on separate tasks.
        let _ = tokio::time::timeout(MCP_UPDATE_GRACE, async {
            loop {
                let notified = self.tool_updated.notified();
                self.connection
                    .lock()
                    .unwrap()
                    .tool_calls
                    .enrich(request, true);
                if request
                    .tool_call
                    .fields
                    .raw_input
                    .as_ref()
                    .and_then(harness::codex_mcp_arguments)
                    .is_some()
                {
                    break;
                }
                notified.await;
            }
        })
        .await;
    }
}

fn log_permission_callback(
    harness: &str,
    request: &RequestPermissionRequest,
    tool_name: &str,
    actions: &[(&str, Option<PermissionOptionId>)],
) {
    tracing::info!(
        harness,
        session_id = %request.session_id.0,
        tool_call_id = %request.tool_call.tool_call_id.0,
        tool_name,
        native_options = %serde_json::Value::Array(request.options.iter().map(|option| json!({
            "option_id": option.option_id,
            "kind": option.kind,
            "label": option.name,
        })).collect()),
        offered_actions = %json!(offered_actions(actions)),
        "permission callback"
    );
}

fn offered_actions<'a>(actions: &[(&'a str, Option<PermissionOptionId>)]) -> Vec<&'a str> {
    actions.iter().map(|(wire, _)| *wire).collect()
}

struct Owner {
    key: ApprovalOwner,
    floor: Matara,
    reporter: Reporter,
    stopped: CancellationToken,
    fenced: CancellationToken,
    // Serializes local retirement with consuming a ready ACP responder.
    delivery: Mutex<()>,
    claimed: watch::Receiver<bool>,
}

impl Owner {
    fn stop(&self) {
        let _delivery = self.delivery.lock().unwrap();
        self.stopped.cancel();
        self.reporter.clear_approval_owner(self.key);
    }

    fn fence(&self) {
        let _delivery = self.delivery.lock().unwrap();
        self.fenced.cancel();
        self.stopped.cancel();
        self.reporter.clear_approval_owner(self.key);
    }

    async fn claim_and_release(&self, claimed: watch::Sender<bool>) {
        let epoch = self
            .stopped
            .run_until_cancelled(retry(|| self.floor.approval_epoch(self.key.run)))
            .await;
        match epoch {
            Some(Ok(epoch)) => self.claim(epoch.epoch, claimed).await,
            Some(Err(error)) => self.lost_owner(error),
            None => {}
        }
    }

    async fn claim(&self, epoch: u64, claimed: watch::Sender<bool>) {
        let mut backoff = FIRST_BACKOFF;
        let mut uncertain = false;
        loop {
            if self.fenced.is_cancelled() || (self.stopped.is_cancelled() && !uncertain) {
                return;
            }
            // A lost response may hide the current owner. Resolve using the original epoch
            // and owner even on disconnect; an idempotent receipt lets us release it.
            match self.floor.claim_approvals(self.key, epoch).await {
                Ok(receipt) if receipt == self.key => {
                    claimed.send_replace(true);
                    self.stopped.cancelled().await;
                    break;
                }
                Ok(_) => {
                    tracing::warn!("Matara returned a different approval owner");
                    uncertain = true;
                }
                Err(ApprovalError::Retry(error)) => {
                    tracing::warn!(%error, "could not confirm the approval claim");
                    uncertain = true;
                }
                Err(ApprovalError::NotRunning) if self.stopped.is_cancelled() && uncertain => {
                    break;
                }
                Err(ApprovalError::NotRunning) => {}
                Err(error) => {
                    self.lost_owner(error);
                    return;
                }
            }
            let delay = tokio::time::sleep(backoff);
            if self.stopped.is_cancelled() {
                delay.await;
            } else {
                tokio::select! {
                    () = self.stopped.cancelled() => {}
                    () = delay => {}
                }
            }
            backoff = (backoff * 2).min(BACKOFF_CAP);
        }
        if let Some(Err(error)) = self
            .fenced
            .run_until_cancelled(retry(|| self.floor.release_approvals(self.key)))
            .await
        {
            self.lost_owner(error);
        }
    }

    fn lost_owner(&self, error: ApprovalError) {
        match error {
            ApprovalError::Fenced(detail) | ApprovalError::Refused(detail) => {
                tracing::debug!(%detail, run = self.key.run, "approval session ended");
            }
            _ => tracing::debug!(?error, run = self.key.run, "approval session ended"),
        }
        self.fence();
    }

    async fn decline_unsupported(
        &self,
        tool_name: &str,
        native: Option<PermissionOptionId>,
        reply: Reply,
        cx: &ConnectionTo<Agent>,
        wake: &watch::Receiver<ApprovalWake>,
        refusals: &TurnRefusals,
    ) {
        let cancellation = reply.cancellation();
        let ready = tokio::select! {
            biased;
            () = self.stopped.cancelled() => false,
            () = cancellation.cancelled() => false,
            ready = self.diagnose(tool_name) => ready,
        };
        let decision = if ready {
            Decision::Answer {
                option: native,
                rejected: true,
            }
        } else {
            Decision::Cancel
        };
        self.deliver(reply, cx, wake, decision, refusals);
    }

    async fn diagnose(&self, tool_name: &str) -> bool {
        if !self.wait_for_claim().await {
            return false;
        }
        let request_id = Uuid::new_v4();
        // A prompt can end immediately after a refusal. Save its diagnostic first
        // while the same approval owner is still live.
        if let Err(error) = retry(|| {
            self.floor
                .approval_diagnostic(self.key, request_id, tool_name)
        })
        .await
        {
            self.operation_failed(error);
        }
        !self.stopped.is_cancelled()
    }

    async fn wait_for_claim(&self) -> bool {
        self.claimed.clone().wait_for(|ready| *ready).await.is_ok()
    }

    async fn hold(
        &self,
        approval: Approval,
        reply: Reply,
        cx: ConnectionTo<Agent>,
        mut wake: watch::Receiver<ApprovalWake>,
        poll: Duration,
        refusals: TurnRefusals,
    ) {
        let cancellation = reply.cancellation();
        let claimed = tokio::select! {
            biased;
            () = self.stopped.cancelled() => false,
            () = cancellation.cancelled() => false,
            ready = self.wait_for_claim() => ready,
        };
        if !claimed || cancellation.is_cancelled() {
            let _ = reply.respond(cancelled());
            return;
        }

        let (id, actions) = {
            let Approval {
                tool_name,
                title,
                arguments,
                reason,
                actions,
            } = approval;
            let body = json!({
                "run": self.key.run,
                "runner_session_id": self.key.runner_session_id,
                "request_id": Uuid::new_v4(),
                "tool_name": tool_name,
                "title": title,
                "arguments": arguments,
                "reason": reason,
                "offered_actions": offered_actions(&actions),
            });
            let raising = self.raise(&body);
            tokio::pin!(raising);
            let id = tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    // The POST may already have committed. Retry it before withdrawing.
                    let _ = reply.respond(cancelled());
                    if let Some(id) = raising.await {
                        self.withdraw(id).await;
                    }
                    return;
                }
                id = &mut raising => id,
            };
            let Some(id) = id else {
                let _ = reply.respond(cancelled());
                return;
            };
            (id, actions)
        };

        let held = self.reporter.approval_held(self.key);
        let decision = tokio::select! {
            biased;
            () = self.stopped.cancelled() => Decision::Cancel,
            () = cancellation.cancelled() => Decision::Withdraw,
            decision = self.read_decision(id, &actions, &mut wake, poll) => decision,
        };
        let withdraw = matches!(decision, Decision::Withdraw);
        let lost = self.deliver(reply, &cx, &wake, decision, &refusals);
        drop(held);
        if withdraw || lost {
            self.withdraw(id).await;
        }
    }

    /// Returns whether the responder was lost before delivery.
    fn deliver(
        &self,
        reply: Reply,
        cx: &ConnectionTo<Agent>,
        wake: &watch::Receiver<ApprovalWake>,
        decision: Decision,
        refusals: &TurnRefusals,
    ) -> bool {
        let _delivery = self.delivery.lock().unwrap();
        let wake = wake.borrow();
        let lost = reply.cancellation().is_cancelled() || cx.is_incoming_closed();
        let outcome = match decision {
            Decision::Answer { option, rejected }
                if !lost && !wake.ended && !self.stopped.is_cancelled() =>
            {
                if rejected {
                    refusals.record();
                }
                permission_response(option)
            }
            _ => cancelled(),
        };
        reply.respond(outcome).is_err() || lost
    }

    async fn raise(&self, body: &serde_json::Value) -> Option<Uuid> {
        match self
            .stopped
            .run_until_cancelled(retry(|| self.floor.raise_approval(body)))
            .await?
        {
            Ok(receipt) if receipt.run == self.key.run => Some(receipt.id),
            Ok(_) => {
                tracing::warn!("Matara returned an approval receipt for a different run");
                None
            }
            Err(error) => {
                self.operation_failed(error);
                None
            }
        }
    }

    async fn withdraw(&self, id: Uuid) {
        if let Some(Err(error)) = self
            .stopped
            .run_until_cancelled(retry(|| self.floor.close_approval(self.key, id)))
            .await
        {
            self.operation_failed(error);
        }
    }

    async fn read_decision(
        &self,
        id: Uuid,
        actions: &[(&str, Option<PermissionOptionId>)],
        wake: &mut watch::Receiver<ApprovalWake>,
        poll: Duration,
    ) -> Decision {
        let mut backoff = FIRST_BACKOFF;
        let mut watching = true;
        loop {
            let after = match self.floor.read_approval(self.key, id).await {
                Ok(record) if record.id == id && record.run == self.key.run => {
                    match record.state.as_str() {
                        "waiting" => {
                            backoff = FIRST_BACKOFF;
                            poll
                        }
                        "closed" => return Decision::Cancel,
                        "answered" => {
                            return actions
                                .iter()
                                .find(|(wire, _)| Some(*wire) == record.action.as_deref())
                                .map_or(Decision::Withdraw, |(wire, option)| Decision::Answer {
                                    option: option.clone(),
                                    rejected: *wire == "reject",
                                });
                        }
                        _ => return Decision::Withdraw,
                    }
                }
                Ok(_) => return Decision::Withdraw,
                Err(ApprovalError::Retry(error)) => {
                    tracing::warn!(%error, "could not read the approval request");
                    let delay = backoff.min(poll);
                    backoff = (backoff * 2).min(BACKOFF_CAP);
                    delay
                }
                Err(ApprovalError::NotRunning) => {
                    let delay = backoff.min(poll);
                    backoff = (backoff * 2).min(BACKOFF_CAP);
                    delay
                }
                Err(error) => {
                    self.operation_failed(error);
                    return Decision::Cancel;
                }
            };
            tokio::select! {
                changed = wake.changed(), if watching => {
                    watching = changed.is_ok();
                    if wake.borrow().ended {
                        return Decision::Cancel;
                    }
                }
                () = tokio::time::sleep(after) => {}
            }
        }
    }

    fn operation_failed(&self, error: ApprovalError) {
        if matches!(error, ApprovalError::Fenced(_)) {
            self.lost_owner(error);
        } else {
            tracing::warn!(?error, "approval operation refused");
        }
    }
}

enum Decision {
    Answer {
        option: Option<PermissionOptionId>,
        rejected: bool,
    },
    Withdraw,
    Cancel,
}

fn cancelled() -> RequestPermissionResponse {
    RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
}

fn permission_response(option: Option<PermissionOptionId>) -> RequestPermissionResponse {
    option.map_or_else(cancelled, |option| {
        RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new(option),
        ))
    })
}

async fn retry<T, F>(mut operation: impl FnMut() -> F) -> Result<T, ApprovalError>
where
    F: Future<Output = Result<T, ApprovalError>>,
{
    let mut backoff = FIRST_BACKOFF;
    loop {
        match operation().await {
            Err(ApprovalError::Retry(error)) => {
                tracing::warn!(%error, retry_in_seconds = backoff.as_secs(), "retrying approval operation");
            }
            Err(ApprovalError::NotRunning) => {}
            result => return result,
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF_CAP);
    }
}

#[cfg(test)]
mod tests;
