use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};

use agent_client_protocol::{
    Agent, Client, NullRun,
    mcp_server::McpServer,
    schema::ProtocolVersion,
    util::MatchDispatch,
    v1::{
        ActiveSession, ConnectionTo, SessionMessage,
        schema::{
            AuthenticateRequest, CancelNotification, ContentBlock, ContentChunk, Implementation,
            InitializeRequest, InitializeResponse, McpServer as McpServerDecl, McpServerHttp,
            NewSessionRequest, PermissionOptionKind, RequestPermissionOutcome,
            RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
            SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
            SessionConfigSelectOptions, SessionConfigValueId, SessionNotification, SessionUpdate,
            SetSessionConfigOptionRequest, StopReason, SystemPrompt, TextContent,
        },
    },
};
use tokio::sync::{Notify, watch};

use crate::{
    config::Config,
    floor::{Agent as Assignment, FloorServices, Profile, StationServices, Woken},
    harness::{self, Harness, SystemPromptRoute, Tools, codex},
    heartbeat::Heartbeat,
    prompt,
    ready::{Phase, Readiness},
    relay::Relay,
    retry::{self, Cause, Decision, Policy, Tries},
    session::{Reporter, Status},
    skills,
    spend::Meter,
    transcript::{self, Transcript},
};

pub async fn run(config: Config) -> Result<(), String> {
    let mut ready = Readiness::start(config.listen, config.work_item_from.clone()).await?;
    // From the moment it knows its Work Item until it exits, the runner beats to Matara through
    // floor-services (`heartbeat`) and holds the item's wake stream open. With the id in the
    // environment that moment is now, before Skills are prepared (which can take minutes): the
    // beat says only that the runner is alive. It reports nothing about the session, and the
    // session starts where it did. What arrives on the stream meanwhile is kept in `Woken` and
    // is not acted on: the session marks it read and reads the Work Item afresh before its first
    // turn, so whatever happened is seen there (a cancel stays set and is checked at the start).
    let mut early = match config.work_item_id.as_deref() {
        Some(id) => Some(connect(&config, id)?),
        None => None,
    };
    // Setup needs only the Station and its Revision: anything read here is shared by every
    // runner made from a snapshot taken once it is done.
    let station = StationServices::new(&config.floor_services_url, &config.station_id)?;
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
                    return Ok(());
                }
            }
        }
        None => preparing.await?,
    };
    ready.set(Phase::Waiting);
    // An actor learns its Work Item only now, on POST /work_item, and connects then.
    let Connected {
        floor,
        wakes,
        reopen,
        heartbeat,
    } = match early.take() {
        Some(c) => c,
        None => {
            tracing::info!("waiting for the Work Item on POST /work_item");
            let id = ready.work_item().await?;
            connect(&config, &id)?
        }
    };
    // `_held` keeps the stream open through the give-up report below.
    let _held = wakes.clone();
    let assignment = floor.agent().await?;
    if assignment.station.id != config.station_id {
        return Err(format!(
            "Work Item {} is supplied by the Station {} ({}), not by the Station {} this runner was set up for",
            assignment.work_item_id,
            assignment.station.name,
            assignment.station.id,
            config.station_id
        ));
    }
    // The session's actuals go to Matara from here on; whatever ends the runner early is
    // reported as a give-up, and waited on a little, before it exits.
    let reporter = Reporter::start(floor.clone(), assignment.run(), heartbeat.clone());
    let r = work_on(
        config,
        ready,
        installed,
        floor,
        assignment,
        reporter.clone(),
        (wakes, reopen, heartbeat),
    )
    .await;
    if let Err(e) = &r {
        reporter.give_up(&retry::first_line(e), None);
        reporter.flush_give_up(GAVE_UP_WITHIN).await;
    }
    r
}

/// The runner once it knows its Work Item: its floor-services, its wake stream (and what
/// opens it again after a resume), and its heartbeat.
struct Connected {
    floor: FloorServices,
    wakes: watch::Receiver<Woken>,
    reopen: Arc<Notify>,
    heartbeat: Heartbeat,
}

/// Starts the heartbeat and opens the Work Item's wake stream; both last until the runner exits.
fn connect(config: &Config, work_item_id: &str) -> Result<Connected, String> {
    let floor = FloorServices::new(&config.floor_services_url, work_item_id)?;
    let heartbeat = Heartbeat::start(floor.clone(), config.heartbeat);
    let reopen = Arc::new(Notify::new());
    let wakes = floor.wakes_reopened_by("", reopen.clone());
    Ok(Connected {
        floor,
        wakes,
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
    floor: FloorServices,
    assignment: Assignment,
    reporter: Reporter,
    (wakes, reopen, heartbeat): (watch::Receiver<Woken>, Arc<Notify>, Heartbeat),
) -> Result<(), String> {
    let mut ready = ready;
    let work_item_id = assignment.work_item_id.clone();
    ready.set(Phase::Working);
    // after the phase: opening the file is not what /readyz waits for
    let transcript = Transcript::open(
        config
            .home
            .join("transcripts")
            .join(format!("{work_item_id}.jsonl")),
        floor.clone(),
    );
    // An actor's later wakes: its connections did not survive the suspend, so beat at once
    // (a suspended actor beats no more, and Matara is waiting to hear from it again), reopen the
    // wake stream, then read the Work Item again, before /readyz says ready.
    if let Some(mut wakes) = ready.wakes()
        && config.work_item_from.is_some()
    {
        let (floor, phase, reopen, reporter) = (
            floor.clone(),
            ready.setter(),
            reopen.clone(),
            reporter.clone(),
        );
        tokio::spawn(async move {
            while wakes.recv().await.is_some() {
                heartbeat.now();
                reopen.notify_one();
                loop {
                    match floor.agent().await {
                        // The operator gave the actor a new run with the wake: the session is
                        // reported again with it.
                        Ok(a) => {
                            reporter.saw(a.run());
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
    let profile = assignment.profile.clone().ok_or_else(|| {
        format!(
            "Work Item {} names no profile of its Station {}",
            assignment.work_item_id, assignment.station.name
        )
    })?;
    let harness = harness::for_profile(&profile, &config, &installed)?;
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
        work_item = %assignment.work_item_id,
        station = %assignment.station.name,
        profile = %profile.name,
        harness = %profile.harness,
        model = %profile.model,
        effort = profile.effort.as_deref().unwrap_or("default"),
        state = %assignment.state,
        "starting the Station Worker"
    );
    let system = prompt::system(&assignment);
    tracing::info!(system_prompt = %system, "system prompt");
    let Harness {
        name,
        transport,
        authenticate,
        tools,
        system_prompt,
        spend,
        session_options,
        price_variant,
        session_meta,
        takes_skills: _,
    } = harness;
    let session = Session {
        harness: name,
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
        floor,
        assignment,
        profile,
        system,
        workdir: config.workdir,
        poll: config.poll,
        retry: config.retry,
        acted: false,
        reporter,
        wakes,
    };
    let transport = transport.connect()?;
    // Once the session is over the runner is done, whatever the connection does next: a
    // harness that does not let go of it (a remote one that never answers the close) is given
    // `CLOSE_GRACE`, so the runner never stays alive with no session and nothing to do. The
    // transcript is flushed, and its last upload given its bounded wait, before the session
    // reports it is over.
    let (done_tx, done) = tokio::sync::oneshot::channel();
    let connection = Client
        .v1()
        .name("matarunner")
        .on_receive_request(
            async |r: RequestPermissionRequest, responder, _cx| responder.respond(approve(r)),
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
            let r = session.drive(cx).await;
            let _ = done_tx.send(r.clone());
            Ok(r)
        });
    tokio::pin!(connection);
    let outcome = tokio::select! {
        o = &mut connection => o,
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
            Ok(r)
        }
    };
    match outcome {
        Ok(r) => r,
        Err(e) => Err(format!("the {name} harness failed: {e}")),
    }
}

/// How long the connection to a harness has to close once the session is over.
const CLOSE_GRACE: Duration = Duration::from_secs(10);

fn approve(r: RequestPermissionRequest) -> RequestPermissionResponse {
    let choice = [
        PermissionOptionKind::AllowAlways,
        PermissionOptionKind::AllowOnce,
    ]
    .iter()
    .find_map(|k| r.options.iter().find(|o| o.kind == *k));
    match choice {
        Some(o) => {
            tracing::info!(tool = r.tool_call.fields.title.as_deref().unwrap_or("?"), option = %o.option_id, "approved a permission request");
            RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(o.option_id.clone()),
            ))
        }
        None => {
            tracing::warn!("a permission request offered no allow option; cancelled it");
            RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
        }
    }
}

struct Session {
    harness: &'static str,
    authenticate: Option<&'static str>,
    session_options: Vec<(&'static str, &'static str)>,
    session_meta: Option<serde_json::Map<String, serde_json::Value>>,
    load: Vec<String>,
    tools: Tools,
    system_prompt: SystemPromptRoute,
    meter: Meter,
    transcript: Transcript,
    floor: FloorServices,
    assignment: Assignment,
    profile: Profile,
    system: String,
    workdir: PathBuf,
    poll: Duration,
    retry: Policy,
    /// Whether the turn in flight showed anything of the agent's: a message, a thought or a
    /// tool call. A failed turn that did is not sent again as it was, but continued.
    acted: bool,
    reporter: Reporter,
    wakes: watch::Receiver<Woken>,
}

/// After a failed turn: send it again, or stop, the item being finished meanwhile.
enum Again {
    Retry,
    Stop,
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
    async fn drive(mut self, cx: ConnectionTo<Agent>) -> Result<(), String> {
        let r = self.work(&cx).await;
        // Retries spent or the harness lost: Matara hears it before the runner exits, while
        // the rest of the transcript goes and the harness closes; `run` waits for it.
        if let Err(e) = &r {
            let turn = (self.transcript.turn > 0).then_some(self.transcript.turn);
            self.reporter.give_up(&retry::first_line(e), turn);
        }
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
        let builder = match self.tools {
            Tools::Http => {
                req = req.mcp_servers(vec![McpServerDecl::Http(McpServerHttp::new(
                    prompt::TOOLS_SERVER,
                    self.floor.mcp_url(),
                ))]);
                cx.build_session_from(req)
                    .block_task()
                    .start_session()
                    .await
            }
            Tools::OverAcp => {
                let relay = Relay::new(self.floor.http(), self.floor.mcp_url());
                cx.build_session_from(req)
                    .with_mcp_server(McpServer::new_service(prompt::TOOLS_SERVER, relay, NullRun))
                    .map_err(|e| format!("cannot serve the work item tools over ACP: {e}"))?
                    .block_task()
                    .start_session()
                    .await
            }
        };
        let setup = builder.map_err(|e| format!("the {h} harness refused session/new: {e}"))?;
        let mut session = setup.session;
        tracing::info!(session = %session.session_id(), system_prompt_in = if in_session { "session" } else { "first turn" }, "session started");
        self.transcript
            .set_session(&session.session_id().to_string());
        tracing::info!(transcript = %self.transcript.path().display(), "keeping the session's transcript");
        self.configure(
            cx,
            &session,
            setup.response.config_options.unwrap_or_default(),
        )
        .await?;
        self.wakes.mark_unchanged();
        let a = self.assignment_now().await?;
        if finished(&a) {
            return Ok(());
        }
        let mut blocks = Vec::new();
        if !in_session {
            blocks.push(text(self.system.clone()));
        }
        if !self.load.is_empty() {
            tracing::info!(skills = ?self.load, "asking the agent to load its skills first");
            blocks.push(text(prompt::load_skills(&self.load)));
        }
        if self.assignment.state == "in_handoff" {
            blocks.push(text(prompt::handoff(&self.assignment)));
        } else {
            blocks.push(text(prompt::first_turn(&self.assignment)));
        }
        // after the last turn of an earlier runner of this item, if there was one
        let mut turn = self.transcript.last_turn() + 1;
        let mut tries = Tries::default();
        loop {
            tracing::info!(turn, "turn started");
            self.transcript.turn = turn;
            self.transcript.attempt = self.assignment.attempt;
            self.transcript.prompt(&blocks);
            self.reporter.report(Status::Working { turn });
            let stop = self.turn(cx, &mut session, blocks.clone()).await;
            let usage = self.meter.end_turn();
            self.transcript.turn_end(match &stop {
                Ok(Ok(r)) => serde_json::json!({"stop_reason": r, "usage": &usage}),
                Ok(Err(e)) | Err(e) => serde_json::json!({"error": e, "usage": &usage}),
            });
            // In the background: a transcript that cannot be sent never holds up the turn.
            self.transcript.send();
            match self.floor.usage(&usage).await {
                Ok(r) => {
                    tracing::info!(turn, cost_usd = usage.cost_usd, estimate = usage.estimate, input_tokens = usage.input_tokens, output_tokens = usage.output_tokens, filed = %r["filed"], spend_report = %r["spend_report_id"], "Spend Report for the turn")
                }
                Err(e) => tracing::warn!(turn, error = %e, "could not file the Spend Report"),
            }
            let stop = match stop? {
                Ok(stop) => stop,
                Err(e) => match self.after_failure(cx, &mut tries, turn, &e).await? {
                    Again::Retry => {
                        // What ran before the error stays in the session: sending the turn again
                        // would invite doing it twice. Only a turn that did nothing goes again
                        // as it was.
                        if self.acted {
                            blocks = vec![text(prompt::continue_after(&retry::first_line(&e)))];
                        }
                        turn += 1;
                        continue;
                    }
                    Again::Stop => return Ok(()),
                },
            };
            tries = Tries::default();
            tracing::info!(turn, stop_reason = ?stop, "turn ended");
            blocks = match self.next(cx).await? {
                Some(t) => vec![text(t)],
                None => return Ok(()),
            };
            turn += 1;
        }
    }

    fn check(&self, init: &InitializeResponse) -> Result<bool, String> {
        let h = self.harness;
        let caps = &init.agent_capabilities;
        match self.tools {
            Tools::Http if !caps.mcp_capabilities.http => {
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
    async fn after_failure(
        &mut self,
        cx: &ConnectionTo<Agent>,
        tries: &mut Tries,
        turn: u64,
        error: &str,
    ) -> Result<Again, String> {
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
        if self.wait_until(cx, until).await? {
            Ok(Again::Retry)
        } else {
            Ok(Again::Stop)
        }
    }

    /// Waits until `until` by the wall clock, which goes on while the runner is suspended:
    /// `false` when the item is accepted or cancelled meanwhile. The time is read again at
    /// each wake (a resume after a suspend is one) and at least each poll, and the turn goes
    /// at once when it is up. The Work Item is read at the start and after a wake that is not
    /// yet due, and that wake reports the status again. A read that fails is logged and tried
    /// again at the next poll or wake: floor-services being down does not end the wait.
    /// Something new in the inbox does not end the wait: the turn sent again takes it in.
    async fn wait_until(
        &mut self,
        cx: &ConnectionTo<Agent>,
        until: SystemTime,
    ) -> Result<bool, String> {
        let mut read = true;
        let mut unread = false;
        loop {
            if read {
                self.wakes.mark_unchanged();
                match self.floor.agent().await {
                    Ok(a) => {
                        unread = false;
                        self.reporter.saw(a.run());
                        self.assignment = a.clone();
                        if finished(&a) {
                            return Ok(false);
                        }
                    }
                    Err(e) => {
                        unread = true;
                        tracing::warn!(error = %e, "while waiting: cannot read the Work Item; trying again at the next poll");
                    }
                }
            }
            let left = until.duration_since(SystemTime::now()).unwrap_or_default();
            if left.is_zero() {
                return Ok(true);
            }
            tokio::select! {
                r = self.wakes.changed() => {
                    r.map_err(|_| "the wake stream stopped".to_owned())?;
                    if self.wakes.borrow().cancelled {
                        tracing::info!("the Work Item is Cancelled; stopping");
                        return Ok(false);
                    }
                    // Due by the wall clock: go at once; the turn's end reads the item anyway.
                    read = until > SystemTime::now();
                    if read {
                        tracing::info!(until = %transcript::rfc3339_of(until), "woken before the wait is over; waiting on");
                        self.reporter.again();
                    }
                }
                () = tokio::time::sleep(left.min(self.poll)) => read = unread,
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
                        Err(e) => return Ok(Err(format!("the {h} harness failed the turn: {e}"))),
                    };
                    self.meter.turn_tokens(r.usage);
                    return Ok(Ok(r.stop_reason));
                }
                _ => {}
            }
        }
    }

    async fn next(&mut self, cx: &ConnectionTo<Agent>) -> Result<Option<String>, String> {
        let mut woke = None;
        loop {
            self.wakes.mark_unchanged();
            let a = self.assignment_now().await?;
            if finished(&a) {
                return Ok(None);
            }
            if a.pending > 0 {
                return Ok(Some(prompt::wake(a.pending)));
            }
            tracing::info!(state = %a.state, "waiting for something new in the inbox");
            // Idle: reported once, and again after a wake that led to no turn (a resume is
            // one), not after a poll that found nothing.
            match woke {
                Some(Woke::Wake) => self.reporter.again(),
                Some(Woke::Poll) => {}
                None => self.reporter.report(Status::Idle),
            }
            // Parked: nothing is pending, so the runner is idle until a wake or a poll. A
            // failure is only logged: the runner loses nothing by waiting unmarked.
            if let Err(e) = self.floor.parked().await {
                tracing::warn!(error = %e, "could not tell floor-services that the runner is waiting");
            }
            woke = Some(self.wait(cx).await?);
        }
    }

    async fn wait(&mut self, cx: &ConnectionTo<Agent>) -> Result<Woke, String> {
        tokio::select! {
            r = self.wakes.changed() => r.map(|()| Woke::Wake).map_err(|_| "the wake stream stopped".to_owned()),
            () = tokio::time::sleep(self.poll) => {
                tracing::info!(poll_seconds = self.poll.as_secs(), "no wake; reading the Work Item again");
                Ok(Woke::Poll)
            }
            () = cx.incoming_closed() => Err(format!("the {} harness closed the connection while waiting", self.harness)),
        }
    }

    async fn assignment_now(&mut self) -> Result<Assignment, String> {
        let mut last = String::new();
        for attempt in 0..5u32 {
            match self.floor.agent().await {
                Ok(a) => {
                    self.reporter.saw(a.run());
                    self.assignment = a.clone();
                    return Ok(a);
                }
                Err(e) => {
                    tracing::warn!(error = %e, attempt, "cannot read the Work Item; retrying");
                    last = e;
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
            }
        }
        Err(last)
    }
}

/// Whether the runner is done with the Work Item, with a line in the log that says why.
fn finished(a: &Assignment) -> bool {
    if a.cancelled() {
        tracing::info!(state = %a.state, pending = a.pending, "the Work Item is Cancelled; stopping");
    } else if a.accepted() {
        tracing::info!(state = %a.state, pending = a.pending, "the Work Item is Accepted; done");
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
