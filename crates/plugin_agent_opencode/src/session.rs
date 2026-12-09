use super::*;
use agent_harness::{new_message_id, rotate_message_id, send_event, send_final_event};

mod bus;
pub(super) use bus::*;

pub(super) struct Session {
    pub(super) server: ServerBoot,
    pub(super) event_tx: EventSender,
    pub(super) controls: RunControls,
    pub(super) request: RunRequest,
    pub(super) permission: PermissionMode,
    pub(super) interrupt_grace: Duration,
    pub(super) kill_grace: Duration,
    pub(super) known_commands: Option<Value>,
    pub(super) initial_native_command_selected: bool,
}

pub(super) struct QueuedSteer {
    pub(super) prompt: String,
    pub(super) native_command_selected: bool,
    pub(super) attachments: Vec<String>,
}

pub(super) async fn finish(
    server: &mut Server,
    ephemeral_session: Option<&str>,
    dir: Option<&str>,
    kill_grace: Duration,
) {
    if let Some(session_id) = ephemeral_session
        && let Err(error) = server.delete_session(session_id, dir).await
    {
        log::warn!("couldn't delete opencode session {session_id}: {error}");
    }
    server.shutdown(kill_grace).await;
}

pub(super) fn utf8_directory(cwd: &Path) -> Result<Option<&str>, HarnessError> {
    if cwd.as_os_str().is_empty() {
        return Ok(None);
    }
    cwd.to_str()
        .map(Some)
        .ok_or_else(|| HarnessError::Protocol(n!("Project path is not UTF-8").into()))
}

pub(super) fn existing_folder(cwd: &str) -> Result<(), HarnessError> {
    if Path::new(cwd).is_dir() {
        return Ok(());
    }
    Err(HarnessError::Protocol(format!(
        "project folder not found: {cwd}"
    )))
}

pub(super) fn project_directory(cwd: &Path) -> Result<Option<&str>, HarnessError> {
    let directory = utf8_directory(cwd)?;
    if let Some(directory) = directory {
        existing_folder(directory)?;
    }
    Ok(directory)
}

pub(super) struct TurnState {
    pub(super) active: bool,
    /// An idle settles this turn only after its own busy/retry, or after we aborted it.
    pub(super) idle_ready: bool,
    pub(super) idle_confirmations: u8,
    pub(super) status_poll: Option<tokio::time::Instant>,
    pub(super) status_backoff: Duration,
    pub(super) saw_activity: bool,
    pub(super) saw_content: bool,
    pub(super) error: Option<String>,
    pub(super) retry_reported: bool,
    pub(super) aborted_for_retry: bool,
    pub(super) stall_deadline: Option<tokio::time::Instant>,
    pub(super) open_tools: std::collections::HashSet<String>,
    /// Aborted to deliver a steer, so its idle is a steer boundary and not the end of the run.
    pub(super) preempted: bool,
}

impl TurnState {
    pub(super) fn begin(stall: Option<Duration>) -> Self {
        Self {
            active: true,
            idle_ready: false,
            idle_confirmations: 0,
            status_poll: None,
            status_backoff: Duration::from_millis(100),
            saw_activity: false,
            saw_content: false,
            error: None,
            retry_reported: false,
            aborted_for_retry: false,
            stall_deadline: stall.map(|bound| tokio::time::Instant::now() + bound),
            open_tools: Default::default(),
            preempted: false,
        }
    }

    pub(super) fn note_activity(&mut self) {
        self.saw_activity = true;
        self.stall_deadline = None;
    }
}

/// `generation` ties a late HTTP failure to the turn that sent it.
pub(super) struct TurnFailure {
    pub(super) generation: u64,
    pub(super) message: String,
}

#[derive(Default, PartialEq)]
pub(super) struct TurnModel {
    pub(super) model: Option<(String, String)>,
    pub(super) variant: Option<String>,
}

impl TurnModel {
    pub(super) fn pick(
        providers: &ProviderCatalog,
        model: Option<&str>,
        reasoning: Option<ReasoningLevel>,
    ) -> Self {
        let model = model
            .and_then(|model| model.split_once('/'))
            .map(|(provider, model)| (provider.to_owned(), model.to_owned()));
        let variant = model.as_ref().and_then(|(provider, model_id)| {
            pick_variant(providers, provider, model_id, reasoning)
        });
        Self { model, variant }
    }
}

pub(super) async fn providers_or_none(server: &Server, dir: Option<&str>) -> ProviderCatalog {
    match server.provider_catalog(dir).await {
        Ok(providers) => providers,
        Err(error) => {
            tracing::debug!(target: "agent_harness::opencode", "provider catalog unavailable: {error}");
            ProviderCatalog::default()
        }
    }
}

pub(super) async fn switch_model(
    server: &Server,
    session_id: &str,
    dir: Option<&str>,
    settings: &TurnSettings,
    current: &TurnModel,
) -> Result<TurnModel, HarnessError> {
    let providers = providers_or_none(server, dir).await;
    let next = TurnModel::pick(&providers, settings.model.as_deref(), settings.reasoning);
    if server.protocol().await == Protocol::V2
        && next != *current
        && let Some((provider, model_id)) = &next.model
    {
        server
            .set_model(session_id, provider, model_id, next.variant.as_deref(), dir)
            .await?;
    }
    Ok(next)
}

pub(super) struct TurnSpec<'a> {
    pub(super) model: Option<&'a (String, String)>,
    pub(super) variant: Option<&'a str>,
    pub(super) attachments: &'a [String],
}

pub(super) struct PromptTarget<'a> {
    pub(super) server: &'a Server,
    pub(super) session_id: &'a str,
    pub(super) directory: Option<&'a str>,
    pub(super) routable: &'a [String],
    pub(super) failure_tx: &'a mpsc::UnboundedSender<TurnFailure>,
}

pub(super) async fn agent_session_rules(
    server: &Server,
    dir: Option<&str>,
    agent: Option<&str>,
    permission: PermissionMode,
) -> Result<Vec<Value>, HarnessError> {
    let agents = server.get_json("/agent", dir).await?;
    let rules = primary_agent_rules(&agents, agent).ok_or_else(|| {
        HarnessError::Protocol("opencode listed no agent permission rules".into())
    })?;
    Ok(session_rules(rules, forced_asks(permission)))
}

pub(super) async fn find_session(
    server: &Server,
    session_id: &str,
    dir: Option<&str>,
) -> Result<Option<Value>, HarnessError> {
    match server.session_info(session_id, dir).await {
        Ok(info) => Ok(info),
        // 1.18 can fail its first directory-scoped request mid-migration, and the retry then succeeds.
        Err(error) => {
            tracing::debug!(target: "agent_harness::opencode", "session lookup failed, retrying once: {error}");
            tokio::time::sleep(Duration::from_millis(250)).await;
            server.session_info(session_id, dir).await
        }
    }
}

pub(super) fn touches_session_rule_permissions(rules: &Value) -> bool {
    rules.as_array().into_iter().flatten().any(|rule| {
        rule.get("permission")
            .and_then(Value::as_str)
            .is_some_and(|permission| {
                SESSION_RULE_PERMISSIONS
                    .iter()
                    .any(|target| wildcard_matches(permission, target))
            })
    })
}

pub(super) async fn run_session(session: Session) {
    let Session {
        server: boot,
        event_tx,
        controls,
        request,
        mut permission,
        interrupt_grace,
        kill_grace,
        known_commands,
        initial_native_command_selected,
    } = session;
    let RunControls {
        request_input,
        mut steering,
        interrupt,
        permission: mut permission_changes,
    } = controls;
    let mut permission_open = true;
    let request_input = Arc::new(request_input);
    let directory = (!request.cwd.is_empty()).then(|| request.cwd.clone());
    let dir = directory.as_deref();
    let agent = request
        .model_options
        .get("agent")
        .and_then(Value::as_str)
        .filter(|agent| !agent.is_empty());

    let mut server = tokio::select! {
        result = boot => match result {
            Ok(server) => server,
            Err(error) => {
                steering.close();
                send_final_event(&event_tx, AgentEvent::Error { message: error.to_string() }).await;
                send_final_event(&event_tx, AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(error.to_string()),
                    session_id: None,
                }).await;
                return;
            }
        },
        _ = interrupt.cancelled() => {
            steering.close();
            send_final_event(&event_tx, AgentEvent::Done {
                status: DoneStatus::Interrupted,
                result: None,
                error: None,
                session_id: None,
            }).await;
            return;
        }
    };

    let created_session = std::sync::OnceLock::<String>::new();
    let setup = async {
        let protocol = server.protocol().await;
        let forced = forced_asks(permission);
        let mut rules_warning = None;
        let continues = request.resume.is_some() || request.fork.is_some();
        let rules = if protocol == Protocol::V1 && (!forced.is_empty() || continues) {
            match agent_session_rules(&server, dir, agent, permission).await {
                Ok(rules) => Some(rules),
                Err(error) => {
                    rules_warning = Some(
                        t!(
                            "Couldn't read OpenCode's permission rules, so OpenCode's own rules apply: {error}",
                            error = error
                        )
                        .to_string(),
                    );
                    None
                }
            }
        } else {
            if protocol == Protocol::V2 && !forced.is_empty() {
                tracing::warn!(target: "agent_harness::opencode", "opencode 2.x has no session rules; its own config decides what asks");
            }
            None
        };
        let resume = match (&request.resume, &request.fork) {
            (None, Some(fork)) => Some(fork_session(&server, fork, dir).await?),
            (resume, _) => resume.clone(),
        };
        let resumed = match &resume {
            Some(resume) => find_session(&server, resume, dir).await?,
            None => None,
        };
        let mut drop_problem = None;
        let session_id = match resumed {
            Some(info) => {
                let id = info
                    .get("id")
                    .and_then(Value::as_str)
                    .or(resume.as_deref())
                    .unwrap_or_default()
                    .to_owned();
                if protocol == Protocol::V2
                    && let Some(agent) = agent
                {
                    server
                        .post_json(
                            &format!("/api/session/{id}/agent"),
                            dir,
                            &json!({ "agent": agent }),
                        )
                        .await?;
                }
                let existing = info.get("permission").cloned().unwrap_or(Value::Null);
                if let Some(rules) = &rules {
                    let already_last = existing
                        .as_array()
                        .is_some_and(|existing| existing.ends_with(rules));
                    if !already_last
                        && (!forced.is_empty() || touches_session_rule_permissions(&existing))
                    {
                        server
                            .patch_json(
                                &format!("/session/{id}"),
                                dir,
                                &json!({ "permission": rules }),
                            )
                            .await?;
                    }
                }
                if let Some(prompt) = &request.drop_prompt
                    && let Err(error) = server.revert_to(&id, prompt, dir).await
                {
                    drop_problem = Some(
                        t!(
                            "OpenCode couldn't forget your earlier message, so it may still see it. {error}",
                            error = error
                        )
                        .to_string(),
                    );
                }
                id
            }
            None => {
                let create_rules = rules.as_deref().filter(|_| !forced.is_empty());
                let id = create_session(&server, dir, agent, create_rules).await?;
                created_session.get_or_init(|| id.clone());
                id
            }
        };
        let providers = providers_or_none(&server, dir).await;
        if protocol == Protocol::V2
            && let Some((provider, model_id)) = request
                .model
                .as_deref()
                .and_then(|model| model.split_once('/'))
        {
            let variant = pick_variant(&providers, provider, model_id, request.reasoning);
            server
                .set_model(&session_id, provider, model_id, variant.as_deref(), dir)
                .await?;
        }
        Ok::<_, HarnessError>((session_id, providers, rules_warning, drop_problem))
    };
    let (session_id, providers, rules_warning, drop_problem) = tokio::select! {
        result = setup => match result {
            Ok(value) => value,
            Err(error) => {
                steering.close();
                send_final_event(&event_tx, AgentEvent::Error { message: error.to_string() }).await;
                send_final_event(&event_tx, AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(error.to_string()),
                    session_id: None,
                }).await;
                let ephemeral_session = created_session.get().filter(|_| request.ephemeral);
                finish(&mut server, ephemeral_session.map(String::as_str), dir, kill_grace).await;
                return;
            }
        },
        _ = interrupt.cancelled() => {
            steering.close();
            send_final_event(&event_tx, AgentEvent::Done {
                status: DoneStatus::Interrupted,
                result: None,
                error: None,
                session_id: None,
            }).await;
            let ephemeral_session = created_session.get().filter(|_| request.ephemeral);
            finish(&mut server, ephemeral_session.map(String::as_str), dir, kill_grace).await;
            return;
        }
    };

    let mut turn_model = TurnModel::pick(&providers, request.model.as_deref(), request.reasoning);
    let context_windows = context_windows(&providers);
    drop(providers);

    let mut assistant_message_id = new_message_id();
    if !send_event(
        &event_tx,
        AgentEvent::SessionStarted {
            harness: OPENCODE_PROFILE_ID,
            model: request.model.clone().unwrap_or_default(),
            tools: Vec::new(),
            cwd: request.cwd.clone(),
            session_id: session_id.clone(),
            assistant_message_id: assistant_message_id.clone(),
        },
    )
    .await
    {
        finish(
            &mut server,
            request.ephemeral.then_some(session_id.as_str()),
            dir,
            kill_grace,
        )
        .await;
        return;
    }
    for message in rules_warning.into_iter().chain(drop_problem) {
        if !send_event(&event_tx, AgentEvent::Error { message }).await {
            finish(
                &mut server,
                request.ephemeral.then_some(session_id.as_str()),
                dir,
                kill_grace,
            )
            .await;
            return;
        }
    }

    let command_wire = match known_commands {
        Some(wire) => wire,
        None => match server.commands_wire(dir).await {
            Ok(wire) => wire,
            Err(error) => {
                tracing::debug!(target: "agent_harness::opencode", "command catalog unavailable: {error}");
                Value::Null
            }
        },
    };
    let routable = command_names(&command_wire);
    let commands = commands_from_wire(&command_wire);
    if !commands.is_empty()
        && !send_event(&event_tx, AgentEvent::AvailableCommands { commands }).await
    {
        finish(
            &mut server,
            request.ephemeral.then_some(session_id.as_str()),
            dir,
            kill_grace,
        )
        .await;
        return;
    }

    let (bus_tx, mut bus_rx) = mpsc::channel::<BusMessage>(256);
    let bus_handle = tokio::spawn(bus_task(
        server.client(),
        server.base.clone(),
        server.auth.clone(),
        server.protocol().await,
        bus_tx,
    ));

    macro_rules! end_before_turn {
        ($message:expr) => {{
            let message: String = $message;
            steering.close();
            send_final_event(
                &event_tx,
                AgentEvent::Error {
                    message: message.clone(),
                },
            )
            .await;
            send_final_event(
                &event_tx,
                AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(message),
                    session_id: Some(session_id.clone()),
                },
            )
            .await;
            bus_handle.abort();
            finish(
                &mut server,
                request.ephemeral.then_some(session_id.as_str()),
                dir,
                kill_grace,
            )
            .await;
            return;
        }};
    }

    // The bus has no replay: a fast-failing turn can finish before a late subscription exists.
    let connect_wait = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(message) = bus_rx.recv().await {
            match message {
                BusMessage::Connected => return true,
                BusMessage::Disconnected => return false,
                BusMessage::Event(_) => {}
            }
        }
        false
    })
    .await;
    match connect_wait {
        Ok(true) => {}
        Ok(false) => {
            let message = t!(
                "Couldn't connect to opencode's event stream. {reason}",
                reason = agent_harness::crash_message(
                    "opencode serve",
                    server.child_exit_status(),
                    &server.stderr_tail
                )
            )
            .to_string();
            end_before_turn!(message)
        }
        Err(_) => {
            tracing::debug!(target: "agent_harness::opencode", "event bus not connected within 15s; prompting anyway")
        }
    }
    let stall = stall_bound();
    let (failure_tx, mut failure_rx) = mpsc::unbounded_channel();
    macro_rules! target {
        () => {
            PromptTarget {
                server: &server,
                session_id: &session_id,
                directory: dir,
                routable: &routable,
                failure_tx: &failure_tx,
            }
        };
    }
    let mut turn_generation = 0_u64;
    if let Err(error) = post_prompt(
        &target!(),
        &request.prompt,
        initial_native_command_selected,
        turn_generation,
        TurnSpec {
            model: turn_model.model.as_ref(),
            variant: turn_model.variant.as_deref(),
            attachments: &request.attachments,
        },
    )
    .await
    {
        end_before_turn!(error.to_string());
    }
    let mut turn = TurnState::begin(stall);

    let mut main_feed = SessionFeed::default();
    let mut children: HashMap<String, ChildRun> = HashMap::new();
    let mut pending_spawns: VecDeque<PendingSpawn> = VecDeque::new();
    let mut unbound_children: HashMap<String, String> = HashMap::new();
    let mut queued_steers: VecDeque<QueuedSteer> = VecDeque::new();
    let mut steering_open = true;
    let mut interrupt_requested = false;
    let mut stopping = false;
    let mut stop_ack = None;
    let mut pending_settings: Option<TurnSettings> = None;
    let mut pending_usage: Option<AgentEvent> = None;
    let mut asked_questions: HashMap<String, tokio::task::AbortHandle> = HashMap::new();
    let mut done_sent = false;
    // Only idle ends an abort, so unlike the stall bound this is not disarmed by activity.
    let mut abort_deadline: Option<tokio::time::Instant> = None;

    // Closing first makes the chat's next send fail instead of vanishing into an ending run.
    macro_rules! finish {
        ($status:expr, $error:expr) => {{
            steering.close();
            send_final_event(
                &event_tx,
                AgentEvent::Done {
                    status: $status,
                    result: None,
                    error: $error,
                    session_id: Some(session_id.clone()),
                },
            )
            .await;
            done_sent = true;
        }};
    }

    macro_rules! fail_turn {
        ($message:expr) => {{
            let message: String = $message;
            send_final_event(
                &event_tx,
                AgentEvent::Error {
                    message: message.clone(),
                },
            )
            .await;
            settle_children(&mut children, &event_tx, DoneStatus::Interrupted).await;
            finish!(DoneStatus::Errored, Some(message));
        }};
    }

    macro_rules! acknowledge_steers {
        ($count:expr, $label:lifetime) => {{
            for _ in 0..$count {
                let (previous, next) = rotate_message_id(&mut assistant_message_id);
                if !send_event(
                    &event_tx,
                    AgentEvent::Steered {
                        assistant_message_id: Some(previous),
                        next_assistant_message_id: Some(next),
                    },
                )
                .await
                {
                    break $label;
                }
            }
        }};
    }

    macro_rules! post_turn {
        ($prompt:expr, $native_command_selected:expr, $attachments:expr) => {{
            let switched = match pending_settings.take() {
                Some(settings) => switch_model(&server, &session_id, dir, &settings, &turn_model)
                    .await
                    .map(Some),
                None => Ok(None),
            };
            match switched {
                Ok(next) => {
                    if let Some(next) = next {
                        turn_model = next;
                    }
                    post_prompt(
                        &target!(),
                        $prompt,
                        $native_command_selected,
                        turn_generation,
                        TurnSpec {
                            model: turn_model.model.as_ref(),
                            variant: turn_model.variant.as_deref(),
                            attachments: $attachments,
                        },
                    )
                    .await
                }
                Err(error) => Err(error),
            }
        }};
    }

    // A macro so `break`/`continue` act on the caller's loop.
    macro_rules! settle_idle {
        ($label:lifetime) => {{
            if !turn.active {
                continue $label;
            }
            turn.active = false;
            if let Some(usage) = pending_usage.take()
                && !interrupt_requested
                && !stopping
                && !send_event(&event_tx, usage).await
            {
                break $label;
            }
            if interrupt_requested {
                settle_children(&mut children, &event_tx, DoneStatus::Interrupted).await;
                finish!(DoneStatus::Interrupted, None);
                break $label;
            }
            let failed = turn.aborted_for_retry || (turn.error.is_some() && !turn.saw_content);
            if stopping && !failed {
                stopping = false;
                abort_deadline = None;
                main_feed.retire_messages();
                settle_children(&mut children, &event_tx, DoneStatus::Interrupted).await;
                let (previous, _next) = rotate_message_id(&mut assistant_message_id);
                if !send_event(&event_tx, AgentEvent::AssistantMessageCompleted {
                    assistant_message_id: previous,
                }).await {
                    break $label;
                }
                if !steering_open {
                    finish!(DoneStatus::Interrupted, None);
                    break $label;
                }
                agent_harness::acknowledge_stop(&mut stop_ack);
                send_final_event(&event_tx, AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: Some(session_id.clone()),
                }).await;
                done_sent = true;
                continue $label;
            }
            if let Some(first) = queued_steers.pop_front() {
                turn_generation = turn_generation.wrapping_add(1);
                let native_command_selected = first.native_command_selected;
                let mut batch = vec![first];
                if !native_command_selected {
                    while queued_steers
                        .front()
                        .is_some_and(|steer| !steer.native_command_selected)
                    {
                        if let Some(next) = queued_steers.pop_front() {
                            batch.push(next);
                        }
                    }
                }
                let steer = batch
                    .iter()
                    .map(|steer| steer.prompt.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let attachments: Vec<String> = batch
                    .iter()
                    .flat_map(|steer| steer.attachments.iter().cloned())
                    .collect();
                match post_turn!(&steer, native_command_selected, &attachments) {
                    Ok(()) => {
                        acknowledge_steers!(batch.len(), $label);
                        turn = TurnState::begin(stall);
                        continue $label;
                    }
                    Err(error) => {
                        send_final_event(&event_tx, AgentEvent::Error {
                            message: error.to_string(),
                        }).await;
                        turn.error = Some(error.to_string());
                        turn.aborted_for_retry = true;
                    }
                }
            }
            let (previous, _next) = rotate_message_id(&mut assistant_message_id);
            if !send_event(&event_tx, AgentEvent::AssistantMessageCompleted {
                assistant_message_id: previous,
            }).await {
                break $label;
            }
            let errored = turn.aborted_for_retry
                || (turn.error.is_some() && !turn.saw_content);
            if errored || !steering_open {
                finish!(
                    if errored { DoneStatus::Errored } else { DoneStatus::Completed },
                    if errored { turn.error.clone() } else { None }
                );
                break $label;
            }
            send_final_event(&event_tx, AgentEvent::Done {
                status: DoneStatus::Completed,
                result: None,
                error: None,
                session_id: Some(session_id.clone()),
            }).await;
            done_sent = true;
            // Closing here would race the chat's next queued prompt into a dying run.
            continue $label;
        }};
    }

    macro_rules! maybe_preempt {
        () => {{
            if turn.active
                && !turn.preempted
                && !interrupt_requested
                && !queued_steers.is_empty()
                && turn.open_tools.is_empty()
            {
                turn.preempted = true;
                turn.idle_ready = true;
                let abort = tokio::time::timeout(
                    Duration::from_secs(5),
                    server.abort_session(&session_id, dir),
                )
                .await;
                if !matches!(abort, Ok(Ok(_))) {
                    tracing::warn!(
                        target: "agent_harness::opencode",
                        "steer preempt abort failed; delivering at turn end"
                    );
                }
            }
        }};
    }

    'main: loop {
        let deadline = abort_deadline.or_else(|| {
            (turn.active && !turn.saw_activity)
                .then_some(turn.stall_deadline)
                .flatten()
        });
        let stall_sleep = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            biased;

            _ = event_tx.closed() => break 'main,

            changed = permission_changes.changed(), if permission_open => match changed {
                Ok(()) => {
                    permission = permission_changes.borrow_and_update().for_choices(PERMISSION_CHOICES);
                }
                Err(_) => permission_open = false,
            },

            _ = interrupt.cancelled(), if !interrupt_requested => {
                interrupt_requested = true;
                if turn.active {
                    turn.idle_ready = true;
                    let abort = tokio::time::timeout(
                        Duration::from_secs(5),
                        server.abort_session(&session_id, dir),
                    )
                    .await;
                    if !matches!(abort, Ok(Ok(_))) {
                        settle_children(&mut children, &event_tx, DoneStatus::Interrupted).await;
                        finish!(DoneStatus::Interrupted, None);
                        break 'main;
                    }
                    abort_deadline = Some(tokio::time::Instant::now() + interrupt_grace);
                } else {
                    finish!(DoneStatus::Interrupted, None);
                    break 'main;
                }
            }

            failure = failure_rx.recv() => {
                let Some(failure) = failure else { continue 'main; };
                if failure.generation != turn_generation
                    || !turn.active
                    || interrupt_requested
                    || stopping
                {
                    tracing::debug!(
                        target: "agent_harness::opencode",
                        failed_generation = failure.generation,
                        active_generation = turn_generation,
                        "ignoring an HTTP failure from a retired turn"
                    );
                    continue 'main;
                }
                fail_turn!(failure.message);
                break 'main;
            }

            // A message sent after a stop waits here until the stopped turn has ended.
            steer = steering.recv(), if steering_open && !stopping => {
                match steer {
                    Some(Steer::StopTurn(ack)) => {
                        if turn.active {
                            stopping = true;
                            stop_ack = Some(ack);
                            queued_steers.clear();
                            turn.idle_ready = true;
                            let abort = tokio::time::timeout(
                                Duration::from_secs(5),
                                server.abort_session(&session_id, dir),
                            )
                            .await;
                            if !matches!(abort, Ok(Ok(_))) {
                                settle_children(&mut children, &event_tx, DoneStatus::Interrupted).await;
                                finish!(DoneStatus::Interrupted, None);
                                break 'main;
                            }
                            abort_deadline = Some(tokio::time::Instant::now() + interrupt_grace);
                        }
                    }
                    Some(Steer::Message(steer)) => {
                        let (prompt, native_command_selected) =
                            plan_prompt(&steer.prompt, &steer.skills, &steer.attachments);
                        if steer.settings.is_some() {
                            pending_settings = steer.settings;
                        }
                        if turn.active {
                            queued_steers.push_back(QueuedSteer {
                                prompt,
                                native_command_selected,
                                attachments: steer.attachments,
                            });
                            maybe_preempt!();
                        } else {
                            turn_generation = turn_generation.wrapping_add(1);
                            match post_turn!(&prompt, native_command_selected, &steer.attachments) {
                                Ok(()) => {
                                    acknowledge_steers!(1, 'main);
                                    turn = TurnState::begin(stall);
                                }
                                Err(error) => {
                                    fail_turn!(error.to_string());
                                    break 'main;
                                }
                            }
                        }
                    }
                    None => {
                        steering_open = false;
                        if !turn.active {
                            break 'main;
                        }
                    }
                }
            }

            _ = stall_sleep => {
                if abort_deadline.is_some() {
                    settle_children(&mut children, &event_tx, DoneStatus::Interrupted).await;
                    finish!(DoneStatus::Interrupted, None);
                    break 'main;
                }
                if let Err(error) = server.abort_session(&session_id, dir).await {
                    tracing::debug!(target: "agent_harness::opencode", "abort after stall failed: {error}");
                }
                let message = t!(
                    "opencode made no progress for {seconds}s after the prompt. {hint}",
                    seconds = stall.unwrap_or(DEFAULT_STALL_BOUND).as_secs(),
                    hint = stall_hint()
                )
                .to_string();
                fail_turn!(message);
                break 'main;
            }

            _ = tokio::time::sleep_until(turn.status_poll.unwrap_or_else(tokio::time::Instant::now)),
                if turn.status_poll.is_some() && turn.active => {
                match tokio::time::timeout(Duration::from_secs(2), server.session_running(&session_id, dir)).await {
                    Ok(Ok(false)) => settle_idle!('main),
                    _ => {
                        turn.status_backoff = (turn.status_backoff * 2).min(Duration::from_secs(2));
                        turn.status_poll = Some(tokio::time::Instant::now() + turn.status_backoff);
                    }
                }
            }

            message = bus_rx.recv() => {
                let Some(message) = message else { break 'main };
                match message {
                    BusMessage::Connected => {
                        // A reconnect may have swallowed our idle; an unknown status keeps the turn running.
                        if turn.active
                            && !server
                                .session_running(&session_id, dir)
                                .await
                                .unwrap_or(true)
                        {
                            settle_idle!('main);
                        }
                    }
                    BusMessage::Disconnected => {
                        let crashed = server.child_exit_status();
                        let message = agent_harness::crash_message("opencode serve", crashed, &server.stderr_tail);
                        if turn.active {
                            send_final_event(&event_tx, AgentEvent::Error { message: message.clone() }).await;
                        }
                        settle_children(&mut children, &event_tx, DoneStatus::Interrupted).await;
                        if interrupt_requested || stopping {
                            finish!(DoneStatus::Interrupted, None);
                        } else {
                            finish!(DoneStatus::Errored, Some(message));
                        }
                        break 'main;
                    }
                    BusMessage::Event(event) => {
                        if interrupt_requested {
                            // Only the idle acknowledgement matters once aborted; late content and usage drop.
                            if is_own_idle(&event, &session_id) {
                                settle_idle!('main);
                            }
                            continue;
                        }
                        if stopping && !is_own_idle(&event, &session_id) {
                            if let Some(message) = event_message(&event) {
                                main_feed.retire_message(message);
                            }
                            continue;
                        }
                        let outcome = handle_bus_event(BusContext {
                            event: &event,
                            session_id: &session_id,
                            server: &server,
                            dir,
                            event_tx: &event_tx,
                            request_input: &request_input,
                            permission,
                            generation: turn_generation,
                            failure_tx: &failure_tx,
                            main_feed: &mut main_feed,
                            children: &mut children,
                            pending_spawns: &mut pending_spawns,
                            unbound_children: &mut unbound_children,
                            turn: &mut turn,
                            pending_usage: &mut pending_usage,
                            context_windows: &context_windows,
                            asked_questions: &mut asked_questions,
                        }).await;
                        match outcome {
                            BusOutcome::Continue => maybe_preempt!(),
                            BusOutcome::ConsumerGone => break 'main,
                            BusOutcome::TurnIdle => settle_idle!('main),
                            BusOutcome::TurnInterrupted
                                if (turn.preempted || turn.aborted_for_retry || stopping)
                                    && !interrupt_requested =>
                            {
                                settle_idle!('main)
                            }
                            BusOutcome::TurnInterrupted => {
                                interrupt_requested = true;
                                settle_idle!('main);
                            }
                        }
                    }
                }
            }
        }
    }

    if !done_sent {
        tracing::debug!(target: "agent_harness::opencode", "run loop ended without settling");
    }
    bus_handle.abort();
    finish(
        &mut server,
        request.ephemeral.then_some(session_id.as_str()),
        dir,
        kill_grace,
    )
    .await;
}

pub(super) fn event_message(event: &Value) -> Option<&str> {
    let payload = event.get("payload").unwrap_or(event);
    let properties = payload.get("properties")?;
    match payload.get("type")?.as_str()? {
        "message.updated" => properties.pointer("/info/id"),
        "message.part.updated" => properties.pointer("/part/messageID"),
        "message.part.delta" => properties.get("messageID"),
        _ => None,
    }?
    .as_str()
}

pub(super) fn is_own_idle(event: &Value, session_id: &str) -> bool {
    let payload = event.get("payload").unwrap_or(event);
    let kind = payload.get("type").and_then(Value::as_str);
    let ours = payload
        .pointer("/properties/sessionID")
        .and_then(Value::as_str)
        == Some(session_id);
    ours && (kind == Some("session.idle")
        || kind == Some("session.interrupted")
        || (kind == Some("session.status")
            && payload
                .pointer("/properties/status/type")
                .and_then(Value::as_str)
                == Some("idle")))
}

pub(super) async fn fork_session(
    server: &Server,
    session_id: &str,
    dir: Option<&str>,
) -> Result<String, HarnessError> {
    if server.protocol().await == Protocol::V2 {
        return Err(HarnessError::Protocol(
            "OpenCode 2.x can't fork a session".into(),
        ));
    }
    let forked = server
        .post_json(&format!("/session/{session_id}/fork"), dir, &json!({}))
        .await?;
    forked
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| HarnessError::Protocol("opencode session fork returned no id".into()))
}

pub(super) async fn create_session(
    server: &Server,
    dir: Option<&str>,
    agent: Option<&str>,
    rules: Option<&[Value]>,
) -> Result<String, HarnessError> {
    let missing_id = || HarnessError::Protocol("opencode session create returned no id".into());
    if server.protocol().await == Protocol::V2 {
        // 2.x ignores the directory header here and reads it from the body.
        let mut body = match dir {
            Some(dir) => json!({ "location": { "directory": dir } }),
            None => json!({}),
        };
        if let Some(agent) = agent {
            body["agent"] = json!(agent);
        }
        let created = server.post_json("/api/session", dir, &body).await?;
        return created
            .pointer("/data/id")
            .or_else(|| created.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(missing_id);
    }
    let body = match rules {
        Some(rules) => json!({ "permission": rules }),
        None => json!({}),
    };
    let mut retried = false;
    loop {
        let (status, text) = server.post_json_raw("/session", dir, &body).await?;
        if status.is_success() {
            return serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|created| created.get("id").and_then(Value::as_str).map(str::to_owned))
                .ok_or_else(missing_id);
        }
        // 1.18 can fail its first directory-scoped request mid-migration, and the retry then succeeds.
        if !retried && status.is_server_error() {
            retried = true;
            tracing::debug!(target: "agent_harness::opencode", "POST /session answered {status}; retrying once");
            tokio::time::sleep(Duration::from_millis(250)).await;
            continue;
        }
        return Err(HarnessError::Protocol(post_error_message(
            "/session", status, &text,
        )));
    }
}

pub(super) fn prompt_body(
    prompt: &str,
    model: Option<(&str, &str)>,
    variant: Option<&str>,
    attachments: &[String],
) -> Value {
    let mut parts = vec![json!({ "type": "text", "text": prompt })];
    for path in attachments {
        parts.push(json!({
            "type": "file",
            "mime": mime_for(path),
            "filename": file_name(path),
            "url": format!("file://{path}"),
        }));
    }
    let mut body = serde_json::Map::new();
    body.insert("parts".into(), Value::Array(parts));
    if let Some((provider, model)) = model {
        body.insert(
            "model".into(),
            json!({ "providerID": provider, "modelID": model }),
        );
    }
    if let Some(variant) = variant {
        body.insert("variant".into(), Value::String(variant.to_owned()));
    }
    Value::Object(body)
}

/// On 2.x the model and variant ride the session, not the prompt.
pub(super) fn prompt_body_v2(prompt: &str, attachments: &[String]) -> Value {
    let files: Vec<Value> = attachments
        .iter()
        .map(|path| json!({ "uri": format!("file://{path}"), "name": file_name(path) }))
        .collect();
    json!({ "text": prompt, "files": files })
}

pub(super) fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(super) fn mime_for(path: &str) -> &'static str {
    match Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

pub(super) fn command_body_v2(
    version: Option<&ServerVersion>,
    name: &str,
    text: &str,
    attachments: &[String],
) -> Value {
    if ServerVersion::at_least(version, (2, 0, 4)) {
        let mut body = json!({ "name": name, "text": text });
        if !attachments.is_empty() {
            body["files"] = prompt_body_v2(text, attachments)["files"].clone();
        }
        body
    } else {
        json!({ "command": name, "text": text })
    }
}

/// The server never parses slash text out of a prompt, so a known leading command goes to the command endpoint.
pub(super) async fn post_prompt(
    target: &PromptTarget<'_>,
    prompt: &str,
    native_command_selected: bool,
    generation: u64,
    spec: TurnSpec<'_>,
) -> Result<(), HarnessError> {
    let server = target.server;
    let session_id = target.session_id;
    let protocol = server.protocol().await;
    if let Some((name, arguments)) =
        native_command_request(prompt, target.routable, native_command_selected)?
    {
        if !spec.attachments.is_empty() {
            return Err(HarnessError::Protocol(
                t!("OpenCode commands cannot include attachments; send them in a separate prompt")
                    .to_string(),
            ));
        }
        let (path, body) = match protocol {
            Protocol::V1 => (
                format!("/session/{session_id}/command"),
                command_body_v1(name, arguments, spec.model, spec.variant),
            ),
            Protocol::V2 => (
                format!("/api/session/{session_id}/command"),
                command_body_v2(server.version.get(), name, arguments, spec.attachments),
            ),
        };
        let server = server.handle();
        let directory = target.directory.map(str::to_owned);
        let failure_tx = target.failure_tx.clone();
        // The command endpoint blocks for the whole turn, so it gets no call timeout.
        tokio::spawn(async move {
            let failure = match server
                .post_request(&path, directory.as_deref(), &body)
                .await
            {
                Err(error) => Some(error.to_string()),
                Ok(request) => match request.send().await {
                    Ok(response) if response.status().is_success() => None,
                    Ok(response) => {
                        let status = response.status();
                        let body = response.text().await.unwrap_or_default();
                        Some(post_error_message(&path, status, &body))
                    }
                    Err(error) => Some(format!("opencode POST {path}: {error}")),
                },
            };
            if let Some(message) = failure {
                report_turn_failure(&failure_tx, generation, message);
            }
        });
        return Ok(());
    }
    let (path, body) = match protocol {
        Protocol::V1 => (
            format!("/session/{session_id}/prompt_async"),
            prompt_body(
                prompt,
                spec.model
                    .map(|(provider, model)| (provider.as_str(), model.as_str())),
                spec.variant,
                spec.attachments,
            ),
        ),
        Protocol::V2 => (
            format!("/api/session/{session_id}/prompt"),
            prompt_body_v2(prompt, spec.attachments),
        ),
    };
    let server = server.handle();
    let failure_tx = target.failure_tx.clone();
    let directory = target.directory.map(str::to_owned);
    // The bus owns turn completion, so a slow acknowledgement must not block the loop.
    tokio::spawn(async move {
        if let Err(error) = server.post_json(&path, directory.as_deref(), &body).await {
            report_turn_failure(&failure_tx, generation, error.to_string());
        }
    });
    Ok(())
}

pub(super) fn report_turn_failure(
    failure_tx: &mpsc::UnboundedSender<TurnFailure>,
    generation: u64,
    message: String,
) {
    if failure_tx
        .send(TurnFailure {
            generation,
            message,
        })
        .is_err()
    {
        tracing::debug!(target: "agent_harness::opencode", "turn failed after the run ended");
    }
}

pub(super) fn command_body_v1(
    name: &str,
    arguments: &str,
    model: Option<&(String, String)>,
    variant: Option<&str>,
) -> Value {
    let mut body = json!({ "command": name, "arguments": arguments });
    if let Some((provider, model)) = model {
        body["model"] = json!(format!("{provider}/{model}"));
    }
    if let Some(variant) = variant {
        body["variant"] = json!(variant);
    }
    body
}

/// A selected skill whose command vanished fails loudly; raw slash text falls back to a plain prompt.
pub(super) fn native_command_request<'a>(
    prompt: &'a str,
    routable: &[String],
    selected: bool,
) -> Result<Option<(&'a str, &'a str)>, HarnessError> {
    let Some((name, arguments)) = agent_harness::leading_command(prompt) else {
        return if selected {
            Err(HarnessError::Protocol(
                t!("The selected OpenCode command is no longer available in this project")
                    .to_string(),
            ))
        } else {
            Ok(None)
        };
    };
    if routable.iter().any(|command| command == name) {
        Ok(Some((name, arguments)))
    } else if selected {
        Err(HarnessError::Protocol(
            t!(
                "The selected OpenCode command /{name} is no longer available in this project",
                name = name
            )
            .to_string(),
        ))
    } else {
        Ok(None)
    }
}
