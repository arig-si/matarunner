mod approval;
mod setup;
#[cfg(test)]
mod tests;

use self::approval::Approvals;

use std::{
    future::Future,
    io::ErrorKind,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime},
};

use agent_client_protocol::{
    Agent, Client, ErrorCode, Handled, NullRun,
    mcp_server::McpServer,
    schema::ProtocolVersion,
    util::MatchDispatch,
    v1::{
        ActiveSession, ConnectionTo, SessionMessage,
        schema::{
            AuthenticateRequest, CancelNotification, ContentBlock, ContentChunk, HttpHeader,
            Implementation, InitializeRequest, InitializeResponse, McpServer as McpServerDecl,
            McpServerHttp, NewSessionRequest, RequestPermissionRequest, ResumeSessionRequest,
            SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
            SessionConfigSelectOptions, SessionConfigValueId, SessionNotification, SessionUpdate,
            SetSessionConfigOptionRequest, StopReason, SystemPrompt, TextContent,
        },
    },
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};

use crate::{
    config::{Config, MATARA_TOKEN, Secret},
    harness::{self, Harness, SystemPromptRoute, Tools, codex},
    heartbeat::Heartbeat,
    matara::{self, ApprovalWake, Assignment, Matara, Profile, StationApi, Woken},
    prompt,
    ready::{Phase, Readiness},
    relay::Relay,
    retry::{self, Cause, Decision, Policy, Tries},
    session::{Reporter, Status},
    skills,
    spend::Meter,
    transcript::{self, Transcript},
};

const STOPPED_BY_SIGNAL: &str = "stopped by a signal";

pub async fn run(config: Config, shutdown: impl Future<Output = ()>) -> Result<(), String> {
    let mut shutdown = std::pin::pin!(shutdown);
    let prepared = tokio::select! {
        biased;
        () = &mut shutdown => return Err(STOPPED_BY_SIGNAL.to_owned()),
        result = prepare(&config) => result?,
    };
    let Some((ready, installed, connected, assignment)) = prepared else {
        return Ok(());
    };
    // Keep the wake stream open through cleanup and any give-up report.
    let _held = connected.wakes.clone();
    let reporter = Reporter::start(connected.matara.clone());
    match work_on(
        config,
        ready,
        installed,
        connected,
        assignment,
        reporter.clone(),
        shutdown,
    )
    .await
    {
        Ok(()) | Err(WorkExit::ItemEnded) => Ok(()),
        Err(WorkExit::SetupFailed { reason, output }) => {
            reporter.setup_failed(&reason, output);
            reporter.flush_give_up(GAVE_UP_WITHIN).await;
            Err(reason)
        }
        Err(WorkExit::Signal) => Err(STOPPED_BY_SIGNAL.to_owned()),
        Err(WorkExit::Failed(e)) => {
            reporter.give_up(&retry::first_line(&e), None);
            reporter.flush_give_up(GAVE_UP_WITHIN).await;
            Err(e)
        }
    }
}

type Prepared = (Readiness, skills::Installed, Connected, Assignment);

async fn prepare(config: &Config) -> Result<Option<Prepared>, String> {
    let mut ready = Readiness::start(
        config.listen,
        config.work_item_from.clone(),
        config.work_item_id.as_deref(),
    )
    .await?;
    // Start the heartbeat and wake stream as soon as the item is known, even during Skill setup.
    let http = matara::client(&config.runner_token)?;
    let early = match config.work_item_id.as_deref().zip(config.run) {
        Some((id, run)) => Some(connect(http.clone(), config, id, run)?),
        None => None,
    };
    let station = StationApi::new(http.clone(), &config.matara_url, &config.station_id)?;
    // A cancel that arrives on the stream meanwhile ends the runner at once: there is nothing
    // to work on, so the Skills are not waited for and no session is started or reported.
    let mut cancelled = early.as_ref().map(|c| c.wakes.clone());
    let skills_home = config.home.join("skills");
    let preparing = skills::prepare(&station, &skills_home);
    let installed = match cancelled.as_mut() {
        Some(wakes) => {
            tokio::select! {
                r = preparing => r?,
                Ok(_) = wakes.wait_for(|w| w.cancelled) => {
                    tracing::info!("the Work Item is Cancelled while the Skills were prepared; stopping");
                    return Ok(None);
                }
            }
        }
        None => preparing.await?,
    };
    // With no fixed item, wait for the listener or the actor file to supply it.
    let connected = match early {
        Some(c) => {
            ready.set(Phase::Handshaking);
            c
        }
        None => {
            ready.set(Phase::Waiting);
            tracing::info!("waiting for the Work Item on POST /work_item");
            let assignment = ready.work_item().await?;
            connect(http, config, &assignment.id, assignment.run)?
        }
    };
    let matara = &connected.matara;
    let mut item = matara.work_item().await?;
    if item.station_id != config.station_id {
        return Err(format!(
            "Work Item {} is supplied by the Station {}, not by the Station {} this runner was set up for",
            item.id, item.station_id, config.station_id
        ));
    }
    if finished(&item) {
        return Ok(None);
    }
    matara
        .localize_files(&mut item, &config.home.join("inputs"))
        .await?;
    let assignment = matara.assignment(item).await?;
    Ok(Some((ready, installed, connected, assignment)))
}

enum WorkExit {
    Signal,
    ItemEnded,
    SetupFailed { reason: String, output: String },
    Failed(String),
}

impl From<String> for WorkExit {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

/// Matara connections for the assigned Work Item.
struct Connected {
    matara: Matara,
    wakes: watch::Receiver<Woken>,
    approval_wake: watch::Receiver<ApprovalWake>,
    reopen: Arc<Notify>,
    heartbeat: Heartbeat,
}

/// Starts the heartbeat and opens the Work Item's wake stream; both last until the runner exits.
fn connect(
    http: reqwest::Client,
    config: &Config,
    work_item_id: &str,
    run: i64,
) -> Result<Connected, String> {
    let matara = Matara::new(http, &config.matara_url, work_item_id, run)?;
    let heartbeat = Heartbeat::start(matara.clone(), config.heartbeat);
    let reopen = Arc::new(Notify::new());
    let (wakes, approval_wake) = matara.wakes_reopened_by(reopen.clone());
    Ok(Connected {
        matara,
        wakes,
        approval_wake,
        reopen,
        heartbeat,
    })
}

/// How long, from the give-up report, the runner waits for it to be taken before it exits all
/// the same: the transcript and the harness's close run in that time too.
const GAVE_UP_WITHIN: Duration = Duration::from_secs(15);

async fn work_on(
    config: Config,
    ready: Readiness,
    installed: skills::Installed,
    connected: Connected,
    mut assignment: Assignment,
    reporter: Reporter,
    mut shutdown: Pin<&mut impl Future<Output = ()>>,
) -> Result<(), WorkExit> {
    let Connected {
        matara,
        wakes,
        mut approval_wake,
        reopen,
        heartbeat,
    } = connected;
    let mut ready = ready;
    let work_item_id = assignment.item.id.clone();
    let profile = assignment.profile().cloned().ok_or_else(|| {
        format!(
            "Work Item {} names no profile of its Station {}",
            assignment.item.id, assignment.station.name
        )
    })?;
    let mcp_servers = matara.mcp_servers(&assignment.station)?;
    let run = matara.run().to_string();
    let revision_number = assignment.revision.number.to_string();
    let env = [
        ("MATARA_URL", config.matara_url.as_str()),
        ("MATARA_FLOOR_NAME", assignment.floor.name.as_str()),
        ("MATARA_FLOOR_ID", assignment.revision.floor_id.as_str()),
        ("MATARA_REVISION_ID", assignment.revision.id.as_str()),
        ("MATARA_REVISION", revision_number.as_str()),
        ("MATARA_STATION_NAME", assignment.station.name.as_str()),
        ("MATARA_STATION_ID", assignment.station.id.as_str()),
        (
            "MATARA_WORK_ORDER_ID",
            assignment.item.work_order_id.as_str(),
        ),
        ("MATARA_WORK_ITEM_ID", work_item_id.as_str()),
        ("MATARA_RUN", run.as_str()),
        (MATARA_TOKEN, config.runner_token.expose()),
    ];
    let exports = if let Some(script) = assignment.station.setup.take() {
        let home = harness::setup_home(&profile)?;
        let stop = async {
            tokio::select! {
                biased;
                () = &mut shutdown => WorkExit::Signal,
                Ok(_) = approval_wake.wait_for(|wake| wake.ended) => WorkExit::ItemEnded,
            }
        };
        setup::run(script.expose(), &config.workdir, &env, home, stop).await?
    } else {
        setup::Exports::new()
    };
    let env: Vec<_> = env
        .into_iter()
        .chain(
            exports
                .iter()
                .map(|(name, value)| (name.as_str(), value.expose())),
        )
        .collect();
    let harness = harness::for_profile(
        &profile,
        &config,
        &installed,
        &work_item_id,
        &mcp_servers,
        &env,
    )?;
    let approvals = Approvals::new(matara.clone(), reporter.clone(), approval_wake, config.poll);

    ready.set(Phase::Working);
    // after the phase: opening the file is not what /readyz waits for
    let transcript = Transcript::open(
        config
            .home
            .join("transcripts")
            .join(format!("{work_item_id}.jsonl")),
        matara.clone(),
    );
    // An actor's later wakes: its connections did not survive the suspend, so beat at once
    // (a suspended actor beats no more, and Matara is waiting to hear from it again), reopen the
    // wake stream, then read the Work Item again, before /readyz says ready.
    if let Some(mut wakes) = ready.wakes()
        && config.work_item_from.is_some()
    {
        let (matara, phase, reopen, reporter, approvals) = (
            matara.clone(),
            ready.setter(),
            reopen.clone(),
            reporter.clone(),
            approvals.clone(),
        );
        tokio::spawn(async move {
            while let Some(run) = wakes.recv().await {
                approvals.resume_run(run);
                heartbeat.now();
                reopen.notify_one();
                loop {
                    match matara.work_item().await {
                        Ok(_) => {
                            reporter.again();
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "after a wake: cannot read the Work Item yet");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
                phase.set(Phase::Working);
            }
        });
    }
    let has = if harness.takes_skills {
        installed.names.clone()
    } else {
        if !installed.names.is_empty() {
            tracing::warn!(harness = harness.name, skills = ?installed.names, "this harness does not read the Station's Skills");
        }
        Vec::new()
    };
    let load = skills::to_load(&installed.load_on_start, &has);
    tracing::info!(
        work_item = %assignment.item.id,
        station = %assignment.station.name,
        profile = %profile.name,
        harness = %profile.harness,
        model = %profile.model,
        effort = profile.effort.as_deref().unwrap_or("default"),
        state = %assignment.item.state,
        "starting the Station Worker"
    );
    let system = prompt::system(&assignment);
    tracing::info!(system_prompt = %system, "system prompt");
    let Harness {
        name,
        transport,
        launch_config: _launch_config,
        authenticate,
        tools,
        system_prompt,
        spend,
        session_options,
        price_variant,
        session_meta,
        takes_skills: _,
    } = harness;
    let mut session = Session {
        harness: name,
        runner_token: config.runner_token.clone(),
        mcp_servers,
        authenticate,
        session_options,
        session_meta,
        load,
        tools,
        system_prompt,
        meter: Meter::new(
            &spend,
            &match price_variant {
                Some(v) => format!("{}:{v}", profile.model),
                None => profile.model.clone(),
            },
        ),
        transcript,
        matara,
        assignment,
        inbox_seen: 0,
        profile,
        system,
        workdir: config.workdir,
        poll: config.poll,
        retry: config.retry,
        acted: false,
        reporter: reporter.clone(),
        approvals: approvals.clone(),
        wakes,
    };
    let transport = transport.connect()?;
    // Once the session is over the runner is done, whatever the connection does next: a
    // harness that does not let go of it (a remote one that never answers the close) is given
    // `CLOSE_GRACE`, so the runner never stays alive with no session and nothing to do. The
    // transcript is flushed, and its last upload given its bounded wait, before the session
    // reports it is over.
    let (done_tx, done) = tokio::sync::oneshot::channel();
    let callbacks = approvals.clone();
    let updates = approvals.clone();
    let connection_approvals = approvals.clone();
    let closing = approvals.clone();
    let mut transcript_finished = false;
    let in_connection = &mut session;
    let finished_transcript = &mut transcript_finished;
    let connection = Client
        .v1()
        .name("matarunner")
        .on_close(async move |_| {
            closing.stop();
            Ok(())
        })
        .on_receive_notification(
            async move |notification: SessionNotification, cx| {
                if name == codex::NAME {
                    updates.observe(&notification);
                }
                Ok(Handled::No {
                    message: (notification, cx),
                    retry: false,
                })
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, cx| {
                callbacks.receive(name, request, responder, cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
            connection_approvals.start();
            let r = in_connection.drive(cx).await;
            *finished_transcript = true;
            let _ = done_tx.send(r.clone());
            Ok(r)
        });
    let mut connection = Box::pin(connection);
    let outcome = tokio::select! {
        biased;
        () = shutdown => None,
        o = &mut connection => Some(o),
        r = async {
            match done.await {
                Ok(r) => {
                    tokio::time::sleep(CLOSE_GRACE).await;
                    r
                }
                Err(_) => std::future::pending().await,
            }
        } => {
            tracing::warn!(grace_seconds = CLOSE_GRACE.as_secs(), "the {name} harness did not close the connection after the session; leaving it");
            Some(Ok(r))
        }
    };
    approvals.stop();
    drop(connection);
    let result = match outcome {
        Some(outcome) => {
            let result = outcome
                .map_err(|e| format!("the {name} harness failed: {e}"))
                .and_then(|r| r);
            if let Err(e) = &result {
                reporter.give_up(&retry::first_line(e), None);
            }
            result.map_err(WorkExit::Failed)
        }
        None => Err(WorkExit::Signal),
    };
    if !transcript_finished {
        // A signal or a connection error can interrupt the session before its cleanup.
        session.transcript.finish().await;
    }
    result
}

/// How long the connection to a harness has to close once the session is over.
const CLOSE_GRACE: Duration = Duration::from_secs(10);

struct Session {
    harness: &'static str,
    runner_token: Secret,
    mcp_servers: matara::McpServers,
    authenticate: Option<&'static str>,
    session_options: Vec<(&'static str, &'static str)>,
    session_meta: Option<serde_json::Map<String, serde_json::Value>>,
    load: Vec<String>,
    tools: Tools,
    system_prompt: SystemPromptRoute,
    meter: Meter,
    transcript: Transcript,
    matara: Matara,
    assignment: Assignment,
    /// The `inbox` events of the wake stream the runner has already acted on.
    inbox_seen: u64,
    profile: Profile,
    system: String,
    workdir: PathBuf,
    poll: Duration,
    retry: Policy,
    /// Whether the turn in flight showed anything of the agent's: a message, a thought or a
    /// tool call. A failed turn that did is not sent again as it was, but continued.
    acted: bool,
    reporter: Reporter,
    approvals: Approvals,
    wakes: watch::Receiver<Woken>,
}

/// The item-local link to the harness's native conversation. Record the turn
/// before dispatch, because a runner killed mid-turn may have no transcript for it.
#[derive(Deserialize, Serialize)]
struct Conversation {
    harness: String,
    id: String,
    turn: u64,
    unfinished: bool,
}

impl Conversation {
    fn read(path: &Path, harness: &str) -> Result<Option<Self>, String> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let saved: Self = serde_json::from_str(&content)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Ok((saved.harness == harness).then_some(saved))
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        let content = serde_json::to_string(self).map_err(|e| e.to_string())?;
        transcript::write_atomic(path, &content)
            .map_err(|e| format!("cannot save conversation at {}: {e}", path.display()))
    }
}

/// The reason to take another turn, retained while the Work Item cannot run.
enum TurnIntent {
    First,
    Interrupted,
    Inbox,
    Declined,
    Retry {
        blocks: Vec<ContentBlock>,
        until: SystemTime,
    },
}

impl TurnIntent {
    fn start(saved: Option<&Conversation>, resumed: bool) -> Self {
        match saved.filter(|_| resumed) {
            Some(saved) if saved.unfinished => Self::Interrupted,
            Some(_) => Self::Inbox,
            None => Self::First,
        }
    }

    fn after_success(stop: StopReason, declined: bool) -> Self {
        if stop == StopReason::Cancelled && declined {
            Self::Declined
        } else {
            Self::Inbox
        }
    }

    fn retry(blocks: Vec<ContentBlock>, continued: bool, error: &str, until: SystemTime) -> Self {
        let blocks = if continued {
            vec![text(prompt::continue_after(&retry::first_line(error)))]
        } else {
            blocks
        };
        Self::Retry { blocks, until }
    }

    fn runnable(&self, out_of_budget: bool, pending: bool) -> bool {
        !out_of_budget && (!matches!(self, Self::Inbox) || pending)
    }
}

/// How a wait ended.
enum Woke {
    Wake,
    Poll,
}

/// How long a harness has to end a turn after it was asked to cancel it. Past it the turn
/// is given up on and the runner goes on as if it had ended: the process is about to exit.
const CANCEL_GRACE: Duration = Duration::from_secs(30);

#[derive(Debug)]
enum Wanted {
    Category(SessionConfigOptionCategory),
    Id(&'static str),
}

fn text(s: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(TextContent::new(s.into()))
}

impl Session {
    /// The session, then the rest of its transcript sent, however the session ended.
    async fn drive(&mut self, cx: ConnectionTo<Agent>) -> Result<(), String> {
        let r = tokio::select! {
            biased;
            () = cx.incoming_closed() => Err(format!("lost the {} harness connection", self.harness)),
            result = self.work(&cx) => result,
        };
        // Retries spent or the harness lost: Matara hears it before the runner exits, while
        // the rest of the transcript goes and the harness closes; `run` waits for it.
        if let Err(e) = &r {
            let turn = self.transcript.turn();
            let turn = (turn > 0).then_some(turn);
            self.reporter.give_up(&retry::first_line(e), turn);
        }
        self.approvals.stop();
        self.transcript.finish().await;
        r
    }

    async fn work(&mut self, cx: &ConnectionTo<Agent>) -> Result<(), String> {
        let h = self.harness;
        let init = cx
            .send_request(
                InitializeRequest::new(ProtocolVersion::V1)
                    .client_info(Implementation::new("matarunner", env!("CARGO_PKG_VERSION"))),
            )
            .block_task()
            .await
            .map_err(|e| format!("the {h} harness refused initialize: {e}"))?;
        let in_session = self.check(&init)?;
        if let Some(method) = self.authenticate {
            cx.send_request(AuthenticateRequest::new(method))
                .block_task()
                .await
                .map_err(|e| {
                    format!("the {h} harness refused to authenticate with {method}: {e}")
                })?;
        }
        let mut req = NewSessionRequest::new(self.workdir.clone());
        req.meta = self.session_meta.clone();
        if in_session {
            req = req.system_prompt(SystemPrompt::new(vec![text(self.system.clone())]));
        }
        if matches!(self.tools, Tools::ClaudeHttp) {
            let bearer = HttpHeader::new(
                "Authorization",
                format!("Bearer {}", self.runner_token.expose()),
            );
            req = req.mcp_servers(
                self.mcp_servers
                    .iter()
                    .map(|(name, url)| {
                        McpServerDecl::Http(
                            McpServerHttp::new(name, url).headers(vec![bearer.clone()]),
                        )
                    })
                    .collect(),
            );
        }
        let local = !matches!(self.tools, Tools::OverAcp);
        let can_resume = local
            && init
                .agent_capabilities
                .session_capabilities
                .resume
                .is_some();
        let path = self.transcript.path().with_extension("session.json");
        let saved = if local {
            Conversation::read(&path, h)?
        } else {
            None
        };
        let mut restored = None;
        if let Some(saved) = &saved {
            if !can_resume {
                return Err(format!(
                    "the {h} harness does not declare sessionCapabilities.resume"
                ));
            }
            let mut resume = ResumeSessionRequest::new(saved.id.clone(), req.cwd.clone())
                .mcp_servers(req.mcp_servers.clone())
                .system_prompt(req.system_prompt.clone());
            resume.meta = req.meta.clone();
            match cx
                .resume_session_from(resume)
                .block_task()
                .start_session()
                .await
            {
                Ok(setup) => restored = Some(setup),
                Err(e) if harness::session_missing(h, &e, &saved.id) => {
                    tracing::warn!(session = %saved.id, "the harness has no saved conversation; starting a new session");
                }
                Err(e) => return Err(format!("the {h} harness refused session/resume: {e}")),
            }
        }
        let resumed = restored.is_some();
        let (mut session, options) = if let Some(setup) = restored {
            tracing::info!(session = %setup.session.session_id(), "session resumed");
            (setup.session, setup.response.config_options)
        } else {
            let builder = cx.build_session_from(req);
            let setup = if matches!(self.tools, Tools::OverAcp) {
                let relay = Relay::new(self.matara.http(), self.matara.mcp_url());
                builder
                    .with_mcp_server(McpServer::new_service(prompt::TOOLS_SERVER, relay, NullRun))
                    .map_err(|e| format!("cannot serve the work item tools over ACP: {e}"))?
                    .block_task()
                    .start_session()
                    .await
            } else {
                builder.block_task().start_session().await
            }
            .map_err(|e| format!("the {h} harness refused session/new: {e}"))?;
            tracing::info!(session = %setup.session.session_id(), system_prompt_in = if in_session { "session" } else { "first turn" }, "session started");
            (setup.session, setup.response.config_options)
        };
        let id = session.session_id().to_string();
        self.transcript.set_session(&id);
        tracing::info!(transcript = %self.transcript.path().display(), "keeping the session's transcript");
        self.configure(cx, &session, options.unwrap_or_default())
            .await?;
        let last_turn = self
            .transcript
            .last_turn()
            .max(saved.as_ref().map_or(0, |s| s.turn));
        let mut turn = last_turn + 1;
        let mut conversation = Conversation {
            harness: h.to_owned(),
            id,
            turn: last_turn,
            unfinished: false,
        };
        let mut intent = TurnIntent::start(saved.as_ref(), resumed);
        let mut tries = Tries::default();
        loop {
            if !self.turn_ready(cx, &intent, turn == last_turn + 1).await? {
                return Ok(());
            }
            let (inbox, events) = {
                let w = self.wakes.borrow();
                (w.inbox, w.inbox_events)
            };
            self.inbox_seen = events;
            let blocks = match intent {
                TurnIntent::First => self.first_prompt(in_session),
                TurnIntent::Interrupted => vec![text(prompt::RESUME_INTERRUPTED)],
                TurnIntent::Inbox => vec![text(prompt::wake(inbox))],
                TurnIntent::Declined => vec![text(
                    "A tool permission was declined. Continue the Work Item from where you stopped and leave that tool call declined.",
                )],
                TurnIntent::Retry { blocks, .. } => blocks,
            };
            if can_resume {
                conversation.turn = turn;
                conversation.unfinished = true;
                conversation.save(&path)?;
            }
            tracing::info!(turn, "turn started");
            self.transcript.set_turn(turn);
            self.transcript.attempt = self.assignment.item.attempt;
            self.transcript.prompt(&blocks);
            self.reporter.report(Status::Working { turn });
            let refusals = self.approvals.begin_turn();
            let stop = self.turn(cx, &mut session, blocks.clone(), &refusals).await;
            let usage = self.meter.end_turn();
            self.transcript.turn_end(match &stop {
                Ok(Ok(r)) => serde_json::json!({"stop_reason": r, "usage": &usage}),
                Ok(Err(e)) | Err(e) => serde_json::json!({"error": e, "usage": &usage}),
            });
            // In the background: a transcript that cannot be sent never holds up the turn.
            self.transcript.send();
            match self.matara.spend(&usage).await {
                Ok(r) => {
                    tracing::info!(turn, cost_usd = usage.cost_usd, estimate = usage.estimate, input_tokens = usage.input_tokens, output_tokens = usage.output_tokens, filed = %r["filed"], spend_report = %r["spend_report_id"], "Spend Report for the turn")
                }
                Err(e) => tracing::warn!(turn, error = %e, "could not file the Spend Report"),
            }
            let stop = match stop? {
                Ok(stop) => stop,
                Err(e) => {
                    if self.cancelled() {
                        return Ok(());
                    }
                    let until = self.schedule_retry(&mut tries, turn, &e)?;
                    // What ran before the error stays in the session. Only a turn that
                    // did nothing goes again as it was.
                    intent =
                        TurnIntent::retry(blocks, self.acted || refusals.occurred(), &e, until);
                    turn += 1;
                    continue;
                }
            };
            if can_resume {
                conversation.unfinished = false;
                conversation.save(&path)?;
            }
            tries = Tries::default();
            tracing::info!(turn, stop_reason = ?stop, "turn ended");
            intent = TurnIntent::after_success(stop, refusals.occurred());
            turn += 1;
        }
    }

    fn first_prompt(&self, in_session: bool) -> Vec<ContentBlock> {
        let mut blocks = Vec::new();
        if !in_session {
            blocks.push(text(self.system.clone()));
        }
        if !self.load.is_empty() {
            tracing::info!(skills = ?self.load, "asking the agent to load its skills first");
            blocks.push(text(prompt::load_skills(&self.load)));
        }
        if self.assignment.item.state == "in_handoff" {
            blocks.push(text(prompt::handoff(&self.assignment)));
        } else {
            blocks.push(text(prompt::first_turn(&self.assignment)));
        }
        blocks
    }

    fn check(&self, init: &InitializeResponse) -> Result<bool, String> {
        let h = self.harness;
        let caps = &init.agent_capabilities;
        match self.tools {
            Tools::ClaudeHttp if !caps.mcp_capabilities.http => {
                return Err(format!(
                    "the {h} harness does not declare mcpCapabilities.http, so it cannot reach the work item tools"
                ));
            }
            Tools::OverAcp if !caps.mcp_capabilities.acp => {
                return Err(format!(
                    "the {h} agent does not declare mcpCapabilities.acp, so it cannot be given the work item tools over the ACP connection"
                ));
            }
            _ => {}
        }
        let has = caps.session_capabilities.system_prompt.is_some();
        match self.system_prompt {
            SystemPromptRoute::Session if !has => Err(format!(
                "the {h} harness does not declare sessionCapabilities.systemPrompt"
            )),
            _ => Ok(has),
        }
    }

    async fn configure(
        &self,
        cx: &ConnectionTo<Agent>,
        session: &ActiveSession<'static, Agent>,
        mut options: Vec<SessionConfigOption>,
    ) -> Result<(), String> {
        let by_category = [
            (
                SessionConfigOptionCategory::Model,
                Some(self.profile.model.as_str()),
            ),
            (
                SessionConfigOptionCategory::ThoughtLevel,
                self.profile.effort.as_deref(),
            ),
        ]
        .into_iter()
        .filter_map(|(c, v)| v.map(|v| (Wanted::Category(c), v)));
        let by_id = self
            .session_options
            .iter()
            .map(|(id, v)| (Wanted::Id(id), *v));
        let wanted: Vec<_> = by_category.chain(by_id).collect();
        for (want, value) in wanted {
            let Some(option) = options.iter().find(|o| match &want {
                Wanted::Category(c) => o.category.as_ref() == Some(c),
                Wanted::Id(id) => o.id.to_string() == *id,
            }) else {
                if matches!(&want, Wanted::Id(id) if *id == codex::FAST_OPTION) {
                    // Its turns would be priced as fast ones without being so.
                    return Err(format!(
                        "the {} harness offers no fast mode for {}; use a model that has one or a profile without fast",
                        self.harness, self.profile.model
                    ));
                }
                tracing::warn!(option = ?want, %value, "the harness offers no option for this; left at its default");
                continue;
            };
            let id = option.id.clone();
            let known = select_values(option);
            let r = cx
                .send_request(SetSessionConfigOptionRequest::new(
                    session.session_id().clone(),
                    id.clone(),
                    SessionConfigValueId::new(value),
                ))
                .block_task()
                .await
                .map_err(|e| {
                    format!(
                        "the {} harness refused {value} for {id}: {e}; it offers: {}",
                        self.harness,
                        known.join(", ")
                    )
                })?;
            tracing::info!(option = %id, %value, "configured the session");
            options = r.config_options;
        }
        Ok(())
    }

    /// A turn the harness failed: wait and send it again, or give up on the item. A model
    /// limit is a wait on the model account, reported `waiting` until the reset; any other
    /// failure is reported `retrying`. Neither is sent before its time, by the wall clock.
    fn schedule_retry(
        &mut self,
        tries: &mut Tries,
        turn: u64,
        error: &str,
    ) -> Result<SystemTime, String> {
        let cause = retry::classify(error);
        let now = SystemTime::now();
        let first = retry::first_line(error);
        let (after, n, of) = match self.retry.decide(tries, cause, now) {
            Decision::GiveUp(why) => {
                tracing::error!(cause = cause.name(), %why, error = %first, "giving up on the turn");
                self.transcript.retry(serde_json::json!({
                    "cause": cause.name(), "gave_up": true, "why": why, "error": first,
                }));
                self.transcript.send();
                return Err(format!("turn {turn}: {why}: {error}"));
            }
            Decision::Retry { after, n, of } => (after, n, of),
        };
        let until = now
            .checked_add(after)
            .ok_or_else(|| format!("a retry wait of {}s is past any time", after.as_secs()))?;
        let at = transcript::rfc3339_of(until);
        tracing::warn!(cause = cause.name(), retry = n, of, wait_seconds = after.as_secs_f64(), retry_at = %at, error = %first, "the harness failed the turn; sending it again later");
        self.transcript.retry(serde_json::json!({
            "cause": cause.name(), "retry": n, "of": of,
            "wait_seconds": after.as_secs_f64(), "retry_at": at, "error": first,
        }));
        self.transcript.send();
        self.reporter.report(match cause {
            Cause::ModelLimit { .. } => Status::Waiting {
                waiting_for: retry::MODEL_ACCOUNT.to_owned(),
                until,
                reason: first,
                turn,
            },
            Cause::Other => Status::Retrying {
                until,
                reason: first,
                retry: n,
                retries: of,
                turn,
            },
        });
        Ok(until)
    }

    /// Waits until `until` by the wall clock, which goes on while the runner is suspended:
    /// `false` when the item is accepted or cancelled meanwhile. The time is read again at
    /// each wake (a resume after a suspend is one) and at least each poll. Reads before the
    /// deadline can end the wait on a terminal item. At the deadline the turn gate reads
    /// again to decide whether to start. Read errors leave the wait in place.
    async fn wait_until(
        &mut self,
        cx: &ConnectionTo<Agent>,
        until: SystemTime,
    ) -> Result<bool, String> {
        loop {
            if self.cancelled() {
                return Ok(false);
            }
            if until <= SystemTime::now() {
                return Ok(true);
            }
            match self.read_work_item(false).await {
                Ok(Some(a)) if !finished(&a) => {}
                Ok(_) => return Ok(false),
                Err(e) => {
                    tracing::warn!(error = %e, "while waiting: cannot read the Work Item; trying again at the next poll or wake");
                }
            }
            let left = until.duration_since(SystemTime::now()).unwrap_or_default();
            if left.is_zero() {
                return Ok(true);
            }
            tokio::select! {
                biased;
                r = self.wakes.changed() => {
                    r.map_err(|_| "the wake stream stopped".to_owned())?;
                    if self.cancelled() {
                        return Ok(false);
                    }
                    if until > SystemTime::now() {
                        tracing::info!(until = %transcript::rfc3339_of(until), "woken before the wait is over; waiting on");
                        self.reporter.again();
                    }
                }
                () = tokio::time::sleep(left.min(self.poll)) => {}
                () = cx.incoming_closed() => return Err(format!("the {} harness closed the connection while waiting", self.harness)),
            }
        }
    }

    /// One turn: `Ok(Err(..))` when the harness failed it, so it may be sent again, and `Err`
    /// when the harness is lost. A wake that says the Work Item is cancelled cancels the turn
    /// at once, so it spends no more Budget on work nobody wants; the turn then ends as the
    /// harness ends a cancelled prompt, and its usage is reported as for any turn.
    async fn turn(
        &mut self,
        cx: &ConnectionTo<Agent>,
        session: &mut ActiveSession<'static, Agent>,
        blocks: Vec<ContentBlock>,
        refusals: &approval::TurnRefusals,
    ) -> Result<Result<StopReason, String>, String> {
        let h = self.harness;
        session
            .send_prompt_blocks(blocks)
            .map_err(|e| format!("cannot send the turn to the {h} harness: {e}"))?;
        let mut said = String::new();
        self.acted = false;
        let mut cancelled_at: Option<tokio::time::Instant> = None;
        let mut watching = true;
        loop {
            let give_up = async move {
                match cancelled_at {
                    Some(at) => tokio::time::sleep_until(at + CANCEL_GRACE).await,
                    None => std::future::pending().await,
                }
            };
            let m = tokio::select! {
                m = session.read_update() => {
                    m.map_err(|e| format!("lost the {h} harness during the turn: {e}"))?
                }
                r = self.wakes.changed(), if watching && cancelled_at.is_none() => {
                    if r.is_err() {
                        watching = false;
                    } else if self.wakes.borrow_and_update().cancelled {
                        tracing::info!("the Work Item is Cancelled during the turn; cancelling the turn");
                        cx.send_notification(CancelNotification::new(session.session_id().clone()))
                            .map_err(|e| format!("cannot cancel the turn of the {h} harness: {e}"))?;
                        cancelled_at = Some(tokio::time::Instant::now());
                    }
                    continue;
                }
                () = give_up => {
                    tracing::warn!(grace_seconds = CANCEL_GRACE.as_secs(), "the {h} harness did not end the cancelled turn; giving up on it");
                    return Ok(Ok(StopReason::Cancelled));
                }
            };
            match m {
                SessionMessage::Message(d) => {
                    let meter = &mut self.meter;
                    let transcript = &mut self.transcript;
                    let said = &mut said;
                    let acted = &mut self.acted;
                    MatchDispatch::new(d.into_raw())
                        .if_notification(async |n: SessionNotification| {
                            transcript.update(&n.update);
                            *acted |= matches!(
                                n.update,
                                SessionUpdate::AgentMessageChunk(_)
                                    | SessionUpdate::AgentThoughtChunk(_)
                                    | SessionUpdate::ToolCall(_)
                                    | SessionUpdate::ToolCallUpdate(_)
                            );
                            observe(n.update, meter, said);
                            Ok(())
                        })
                        .await
                        .otherwise_ignore()
                        .map_err(|e| format!("unreadable update from the {h} harness: {e}"))?;
                }
                SessionMessage::PromptResponse(r) => {
                    if !said.trim().is_empty() {
                        tracing::info!(text = %clip(&said), "agent said");
                    }
                    let r = match r {
                        Ok(r) => r,
                        Err(e) if cancelled_at.is_some() => {
                            tracing::info!(error = %e, "the {h} harness ended the cancelled turn with an error");
                            return Ok(Ok(StopReason::Cancelled));
                        }
                        Err(e) if e.code == ErrorCode::REQUEST_CANCELLED && refusals.occurred() => {
                            return Ok(Ok(StopReason::Cancelled));
                        }
                        Err(e) => return Ok(Err(format!("the {h} harness failed the turn: {e}"))),
                    };
                    self.meter.turn_tokens(r.usage);
                    return Ok(Ok(r.stop_reason));
                }
                _ => {}
            }
        }
    }

    /// The only route to starting a turn. Read before deciding to dispatch or park.
    async fn turn_ready(
        &mut self,
        cx: &ConnectionTo<Agent>,
        intent: &TurnIntent,
        mut startup: bool,
    ) -> Result<bool, String> {
        let retrying = if let TurnIntent::Retry { until, .. } = intent {
            if !self.wait_until(cx, *until).await? {
                return Ok(false);
            }
            true
        } else {
            false
        };
        let mut idle = false;
        let mut woken = false;
        loop {
            // The post-setup read fails fast. Ordinary subsequent reads use bounded
            // backoff, while a due retry waits for a fresh read on each wake or poll.
            let read = self.read_work_item(!startup && !retrying).await;
            startup = false;
            let mut a = match read {
                Ok(Some(a)) => a,
                Ok(None) => return Ok(false),
                Err(e) if retrying => {
                    tracing::warn!(error = %e, "retry is due: cannot read the Work Item; trying again at the next poll or wake");
                    woken = matches!(self.wait(cx).await?, Woke::Wake);
                    if self.cancelled() {
                        return Ok(false);
                    }
                    if woken && !idle {
                        self.reporter.again();
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            if finished(&a) || self.cancelled() {
                return Ok(false);
            }
            if intent.runnable(
                a.out_of_budget(),
                self.wakes.borrow().inbox_events > self.inbox_seen,
            ) {
                // A wake during an otherwise runnable read may invalidate its answer.
                // Leave wakes during blocked reads or parking for wait() to consume.
                if self.wakes.has_changed().unwrap_or(false) {
                    woken = true;
                    continue;
                }
                // The item's inputs are fixed at creation. Keep the local paths from startup.
                a.attachments = std::mem::take(&mut self.assignment.item.attachments);
                self.assignment.item = a;
                return Ok(true);
            }
            if a.out_of_budget() {
                tracing::info!(state = %a.state, "waiting while the Work Item is out of budget");
            } else {
                tracing::info!(state = %a.state, "waiting for something new in the inbox");
            }
            if !idle {
                self.reporter.report(Status::Idle);
                idle = true;
            } else if woken {
                self.reporter.again();
            }
            // Renew the parked signal on each blocked read, including after polling.
            if !self.reporter.is_awaiting_approval()
                && let Err(e) = self.matara.parked().await
            {
                tracing::warn!(error = %e, "could not tell Matara that the runner is waiting");
            }
            woken = matches!(self.wait(cx).await?, Woke::Wake);
        }
    }

    async fn wait(&mut self, cx: &ConnectionTo<Agent>) -> Result<Woke, String> {
        tokio::select! {
            biased;
            r = self.wakes.changed() => r.map(|()| Woke::Wake).map_err(|_| "the wake stream stopped".to_owned()),
            () = tokio::time::sleep(self.poll) => {
                tracing::info!(poll_seconds = self.poll.as_secs(), "no wake; reading the Work Item again");
                Ok(Woke::Poll)
            }
            () = cx.incoming_closed() => Err(format!("the {} harness closed the connection while waiting", self.harness)),
        }
    }

    fn cancelled(&self) -> bool {
        if self.wakes.borrow().cancelled {
            tracing::info!("the Work Item is Cancelled; stopping");
            true
        } else {
            false
        }
    }

    async fn read_work_item(&mut self, backoff: bool) -> Result<Option<matara::WorkItem>, String> {
        // Checking for cancellation must leave other wakes unread on the gate's receiver.
        let mut wakes = self.wakes.clone();
        let read = async {
            let mut attempt = 0;
            loop {
                // Only wakes during this GET can invalidate its answer.
                self.wakes.mark_unchanged();
                match self.matara.work_item().await {
                    Err(e) if backoff => {
                        tracing::warn!(error = %e, attempt, "cannot read the Work Item; retrying");
                        if attempt == 5 {
                            return Err(e);
                        }
                        tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                        attempt += 1;
                    }
                    result => return result,
                }
            }
        };
        let result = tokio::select! {
            biased;
            Ok(_) = wakes.wait_for(|w| w.cancelled) => Ok(None),
            a = read => a.map(Some),
        };
        if self.cancelled() {
            return Ok(None);
        }
        result
    }
}

/// Whether the runner is done with the Work Item, with a line in the log that says why.
fn finished(a: &matara::WorkItem) -> bool {
    if a.cancelled() {
        tracing::info!(state = %a.state, "the Work Item is Cancelled; stopping");
    } else if a.accepted() {
        tracing::info!(state = %a.state, "the Work Item is Accepted; done");
    }
    a.finished()
}

fn observe(update: SessionUpdate, meter: &mut Meter, said: &mut String) {
    match update {
        SessionUpdate::UsageUpdate(u) => {
            if let Some(c) = u.cost
                && c.currency.eq_ignore_ascii_case("USD")
            {
                meter.cost_so_far(c.amount);
            }
        }
        SessionUpdate::AgentMessageChunk(ContentChunk {
            content: ContentBlock::Text(t),
            ..
        }) => said.push_str(&t.text),
        SessionUpdate::ToolCall(t) => tracing::info!(tool = %t.title, "tool call"),
        _ => {}
    }
}

fn select_values(o: &SessionConfigOption) -> Vec<String> {
    match &o.kind {
        SessionConfigKind::Select(s) => match &s.options {
            SessionConfigSelectOptions::Ungrouped(v) => {
                v.iter().map(|x| x.value.to_string()).collect()
            }
            SessionConfigSelectOptions::Grouped(g) => g
                .iter()
                .flat_map(|g| g.options.iter().map(|x| x.value.to_string()))
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn clip(s: &str) -> String {
    let s = s.trim();
    match s.char_indices().nth(2000) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}
