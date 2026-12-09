use super::*;
use agent_harness::{new_message_id, rotate_message_id, send_event, send_final_event};

mod server_requests;
pub(super) use server_requests::*;

pub(super) struct Session {
    pub(super) child: Child,
    pub(super) client: RpcClient,
    pub(super) incoming: mpsc::Receiver<Incoming>,
    pub(super) event_tx: mpsc::Sender<Result<AgentEvent, HarnessError>>,
    pub(super) controls: RunControls,
    pub(super) request: RunRequest,
    pub(super) interrupt_grace: Duration,
    pub(super) kill_grace: Duration,
    pub(super) stderr_tail: agent_harness::StderrTail,
}

/// The `turn/start` response and turn notifications can arrive in either order.
#[derive(Default)]
pub(super) struct TurnRouter {
    pub(super) active: Option<String>,
    pub(super) completed: VecDeque<String>,
}

impl TurnRouter {
    pub(super) fn is_completed(&self, id: &str) -> bool {
        self.completed.iter().any(|c| c == id)
    }

    pub(super) fn note_started(&mut self, id: String) {
        if id.is_empty() || self.is_completed(&id) {
            return;
        }
        // A new turn means the old one is over even if its completion was lost.
        if let Some(prev) = self.active.take()
            && prev != id
        {
            self.remember_completed(prev);
        }
        self.active = Some(id);
    }

    pub(super) fn note_completed(&mut self, id: &str) {
        if id.is_empty() {
            return;
        }
        self.remember_completed(id.to_owned());
        if self.active.as_deref() == Some(id) {
            self.active = None;
        }
    }

    pub(super) fn adopt_started(&mut self, id: String) {
        self.active = (!id.is_empty() && !self.is_completed(&id)).then_some(id);
    }

    pub(super) fn remember_completed(&mut self, id: String) {
        self.completed.push_back(id);
        while self.completed.len() > 32 {
            self.completed.pop_front();
        }
    }
}

// The text item must stay first: `start_turn` routes commands from `/input/0/text`.
pub(super) fn prompt_input(text: &str, attachments: &[String], skills: &[SkillRef]) -> Value {
    let mut input = vec![json!({"type": "text", "text": text})];
    let mut seen = HashSet::new();
    for skill in skills {
        if seen.insert(skill) {
            input.push(json!({"type": "skill", "name": skill.name, "path": skill.path}));
        }
    }
    for path in attachments {
        input.push(json!({"type": "localImage", "path": path}));
    }
    Value::Array(input)
}

pub(super) fn parse_skills(result: &Value) -> Vec<Skill> {
    let mut seen = HashSet::new();
    result
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|group| {
            group
                .get("skills")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(|skill| {
            let name = skill.get("name")?.as_str()?;
            let path = skill
                .get("path")
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty() && !path.chars().any(char::is_control));
            if name.is_empty()
                || name.chars().any(|c| c.is_control() || c.is_whitespace())
                || !seen.insert((name.to_owned(), path.map(str::to_owned)))
            {
                return None;
            }
            Some(Skill {
                name: name.to_owned(),
                path: path.map(str::to_owned),
                description: skill
                    .pointer("/interface/shortDescription")
                    .and_then(Value::as_str)
                    .or_else(|| skill.get("description").and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_owned(),
                enabled: skill
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            })
        })
        .collect()
}

pub(super) fn command_request(
    text: &str,
    thread_id: &str,
) -> Result<Option<(&'static str, Value)>, HarnessError> {
    let Some((name, args)) = agent_harness::leading_command(text) else {
        return Ok(None);
    };
    match name {
        "compact" if args.is_empty() => Ok(Some((
            "thread/compact/start",
            json!({"threadId": thread_id}),
        ))),
        "compact" => Err(HarnessError::Protocol(
            t!("/compact takes no arguments; send other text separately").to_string(),
        )),
        "review" => Ok(Some((
            "review/start",
            json!({
                "threadId": thread_id, "delivery": "inline",
                "target": if args.is_empty() { json!({"type":"uncommittedChanges"}) }
                    else { json!({"type":"custom", "instructions":args}) },
            }),
        ))),
        "model" | "permissions" | "approvals" | "new" | "clear" | "resume" | "fork" | "status"
        | "diff" | "mention" | "mcp" | "skills" | "plan" | "fast" | "logout" | "quit" | "exit"
        | "init" | "rename" | "feedback" | "ps" | "stop" | "clean" | "archive" | "delete" => {
            Err(HarnessError::Protocol(
                t!(
                    "/{name} is not available here. Available commands: /compact and /review.",
                    name = name
                )
                .to_string(),
            ))
        }
        _ => Ok(None),
    }
}

pub(super) fn command_with_extras_error() -> HarnessError {
    HarnessError::Protocol(
        t!("Codex commands cannot include skills or attachments; send them in a separate prompt")
            .to_string(),
    )
}

pub(super) type Reply = futures::future::BoxFuture<'static, Result<Value, HarnessError>>;

pub(super) enum Request {
    Turn {
        steered: bool,
    },
    Steer {
        message: SteerMessage,
        expected: String,
    },
}

pub(super) async fn reply_to(
    outstanding: &mut Option<(Request, Reply)>,
) -> Result<Value, HarnessError> {
    match outstanding {
        Some((_, reply)) => reply.await,
        None => std::future::pending().await,
    }
}

pub(super) fn turn_request(client: &RpcClient, params: Value) -> Result<Reply, HarnessError> {
    let text = params
        .pointer("/input/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let thread_id = params["threadId"].as_str().unwrap_or_default();
    let native = command_request(text, thread_id)?;
    if native.is_some()
        && params["input"]
            .as_array()
            .is_some_and(|input| input.len() > 1)
    {
        return Err(command_with_extras_error());
    }
    let (method, params) = native.unwrap_or(("turn/start", params));
    Ok(client.request_now(method, params))
}

/// Returns false when the session loop should end.
pub(super) async fn begin_steered_turn(
    client: &RpcClient,
    params: Value,
    outstanding: &mut Option<(Request, Reply)>,
    done_current: &mut bool,
    event_tx: &mpsc::Sender<Result<AgentEvent, HarnessError>>,
) -> bool {
    match turn_request(client, params) {
        Ok(reply) => {
            *outstanding = Some((Request::Turn { steered: true }, reply));
            *done_current = false;
            true
        }
        Err(e) => {
            let message = t!("Steering failed: {error}", error = e).to_string();
            send_final_event(event_tx, AgentEvent::Error { message }).await;
            false
        }
    }
}

pub(super) fn is_native_command(prompt: &str, thread_id: &str) -> bool {
    command_request(prompt, thread_id).ok().flatten().is_some()
}

pub(super) fn interrupt_turn(client: &RpcClient, thread_id: &str, turn: String) {
    let reply = client.request_now(
        "turn/interrupt",
        json!({ "threadId": thread_id, "turnId": turn }),
    );
    tokio::spawn(async move {
        if let Err(e) = reply.await {
            tracing::debug!(
                target: "agent_harness::codex",
                "turn/interrupt failed (escalation will reap): {e}"
            );
        }
    });
}

pub(super) fn notification_turn(params: &Value) -> Option<&str> {
    params
        .get("turnId")
        .or_else(|| params.pointer("/turn/id"))
        .and_then(Value::as_str)
}

pub(super) const SERVICE_TIER_OPTION: &str = "serviceTier";

pub(super) fn service_tier_choice(options: &serde_json::Map<String, Value>) -> Option<String> {
    options
        .get(SERVICE_TIER_OPTION)
        .and_then(Value::as_str)
        .filter(|tier| *tier != "default")
        .map(str::to_owned)
}

pub(super) fn approval_policy(permission: PermissionMode) -> &'static str {
    if permission.skips_prompts() {
        "never"
    } else {
        "on-request"
    }
}

pub(super) struct TurnParams {
    pub(super) thread_id: String,
    pub(super) started_with_reviewer: bool,
    pub(super) model: Option<String>,
    pub(super) effort: Option<&'static str>,
    pub(super) service_tier: Option<String>,
}

impl TurnParams {
    pub(super) fn apply(&mut self, settings: &TurnSettings) {
        self.model = settings.model.clone();
        self.effort = to_effort(settings.reasoning);
        self.service_tier = service_tier_choice(&settings.model_options);
    }

    pub(super) fn build(
        &self,
        permission: PermissionMode,
        text: &str,
        attachments: &[String],
        skills: &[SkillRef],
    ) -> Value {
        let mut p = serde_json::Map::new();
        p.insert("threadId".into(), Value::String(self.thread_id.clone()));
        p.insert("input".into(), prompt_input(text, attachments, skills));
        p.insert("approvalPolicy".into(), approval_policy(permission).into());
        p.insert(
            "sandboxPolicy".into(),
            sandbox_policy_value(permission_sandbox(permission)),
        );
        let approve_for_me = permission == PermissionMode::ApproveForMe;
        if approve_for_me || self.started_with_reviewer {
            let reviewer = if approve_for_me {
                "auto_review"
            } else {
                "user"
            };
            p.insert("approvalsReviewer".into(), reviewer.into());
        }
        // Without this Codex streams no reasoning summaries and looks idle for minutes.
        p.insert("summary".into(), "auto".into());
        if let Some(model) = &self.model {
            p.insert("model".into(), Value::String(model.clone()));
        }
        if let Some(effort) = self.effort {
            p.insert("effort".into(), effort.into());
        }
        if let Some(tier) = &self.service_tier {
            p.insert(SERVICE_TIER_OPTION.into(), Value::String(tier.clone()));
        }
        Value::Object(p)
    }
}

pub(super) fn settle_stopped_turn(
    escalation: &mut Option<tokio::task::JoinHandle<()>>,
    queued_steers: &mut VecDeque<SteerMessage>,
    request_tasks: &mut Vec<tokio::task::AbortHandle>,
) {
    if let Some(handle) = escalation.take() {
        handle.abort();
    }
    queued_steers.clear();
    for task in request_tasks.drain(..) {
        task.abort();
    }
}

pub(super) async fn run_session(session: Session) {
    let Session {
        mut child,
        client,
        mut incoming,
        event_tx,
        controls,
        request,
        interrupt_grace,
        kill_grace,
        stderr_tail,
    } = session;
    let RunControls {
        request_input,
        mut steering,
        interrupt,
        permission: mut permission_changes,
    } = controls;
    let request_input = Arc::new(request_input);

    let mut permission = request.permission.for_choices(PERMISSION_CHOICES);
    let mut permission_open = true;
    let approvals_reviewer = (permission == PermissionMode::ApproveForMe).then_some("auto_review");
    let started_with_reviewer = approvals_reviewer.is_some();
    let service_tier = service_tier_choice(&request.model_options);

    let start_params = {
        let mut p = serde_json::Map::new();
        p.insert("cwd".into(), Value::String(request.cwd.clone()));
        p.insert("approvalPolicy".into(), approval_policy(permission).into());
        if let Some(reviewer) = approvals_reviewer {
            p.insert("approvalsReviewer".into(), reviewer.into());
        }
        p.insert(
            "sandbox".into(),
            sandbox_mode(permission_sandbox(permission)).into(),
        );
        if let Some(model) = &request.model {
            p.insert("model".into(), Value::String(model.clone()));
        }
        if let Some(tier) = &service_tier {
            p.insert("serviceTier".into(), Value::String(tier.clone()));
        }
        if request.ephemeral {
            p.insert("ephemeral".into(), Value::Bool(true));
        }
        p
    };

    let setup = async {
        client
            .request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "wu",
                        "title": "Wu",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "capabilities": { "experimentalApi": true },
                }),
            )
            .await?;
        client.notify("initialized", None);

        let mut drop_problem = None;
        let thread = if let Some(resume) = &request.resume {
            let mut p = start_params.clone();
            p.insert("threadId".into(), Value::String(resume.clone()));
            match client.request("thread/resume", Value::Object(p)).await {
                Ok(thread) => {
                    if let Some(prompt) = &request.drop_prompt
                        && let Err(error) = client
                            .request(
                                "thread/revert",
                                json!({ "threadId": resume, "beforeTurnId": prompt }),
                            )
                            .await
                    {
                        drop_problem = Some(
                            t!(
                                "Codex couldn't forget your earlier message, so it may still see it. {error}",
                                error = error
                            )
                            .to_string(),
                        );
                    }
                    thread
                }
                Err(e) => {
                    if command_request(&request.prompt, resume)?.is_some() {
                        return Err(e);
                    }
                    tracing::debug!(
                        target: "agent_harness::codex",
                        "thread/resume failed (starting fresh): {e}"
                    );
                    client
                        .request("thread/start", Value::Object(start_params.clone()))
                        .await?
                }
            }
        } else if let Some(fork) = &request.fork {
            let mut p = start_params.clone();
            p.insert("threadId".into(), Value::String(fork.clone()));
            client.request("thread/fork", Value::Object(p)).await?
        } else {
            client
                .request("thread/start", Value::Object(start_params.clone()))
                .await?
        };
        let thread_id = thread["thread"]["id"].as_str().unwrap_or("").to_owned();
        let mut children = subagents::Subagents::new(thread_id.clone());
        children.restore(&thread["thread"]);
        // Codex can only forget turns of threads that keep paginated history.
        let revertable = thread["thread"]["historyMode"].as_str() == Some("paginated");
        Ok::<_, HarnessError>((thread_id, children, drop_problem, revertable))
    };
    let (thread_id, mut children, drop_problem, revertable) = tokio::select! {
        res = setup => match res {
            Ok(thread_id) => thread_id,
            Err(e) => {
                send_final_event(
                    &event_tx,
                    AgentEvent::Done {
                        status: DoneStatus::Errored,
                        result: None,
                        error: Some(e.to_string()),
                        session_id: None,
                    },
                )
                .await;
                shutdown_child(&mut child, kill_grace).await;
                return;
            }
        },
        _ = interrupt.cancelled() => {
            send_final_event(
                &event_tx,
                AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: None,
                },
            )
            .await;
            shutdown_child(&mut child, kill_grace).await;
            return;
        }
    };

    let mut turn_params = TurnParams {
        thread_id: thread_id.clone(),
        started_with_reviewer,
        model: request.model.clone(),
        effort: to_effort(request.reasoning),
        service_tier,
    };

    let mut assistant_message_id = new_message_id();
    if !send_event(
        &event_tx,
        AgentEvent::SessionStarted {
            harness: CODEX_PROFILE_ID,
            model: request.model.clone().unwrap_or_default(),
            tools: Vec::new(),
            cwd: request.cwd.clone(),
            session_id: thread_id.clone(),
            assistant_message_id: assistant_message_id.clone(),
        },
    )
    .await
    {
        shutdown_child(&mut child, kill_grace).await;
        return;
    }
    if let Some(message) = drop_problem
        && !send_event(&event_tx, AgentEvent::Error { message }).await
    {
        shutdown_child(&mut child, kill_grace).await;
        return;
    }

    let mut router = TurnRouter::default();
    let mut outstanding = match turn_request(
        &client,
        turn_params.build(
            permission,
            &request.prompt,
            &request.attachments,
            &request.skills,
        ),
    ) {
        Ok(reply) => Some((Request::Turn { steered: false }, reply)),
        Err(e) => {
            send_final_event(
                &event_tx,
                AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(e.to_string()),
                    session_id: Some(thread_id.clone()),
                },
            )
            .await;
            shutdown_child(&mut child, kill_grace).await;
            return;
        }
    };

    let mut streamed_text: HashSet<String> = HashSet::new();
    let mut delivered_review: Option<String> = None;
    let mut reasoning_streams: HashMap<String, ReasoningStream> = HashMap::new();
    let mut pending_usage: Option<AgentEvent> = None;
    let mut queued_steers: VecDeque<SteerMessage> = VecDeque::new();
    let mut compacting = false;
    let mut compacted_tokens: Option<u64> = None;
    let mut steering_open = true;
    let mut interrupted = false;
    let mut interrupt_sent = false;
    let mut done_current = false;
    let mut current_native = is_native_command(&request.prompt, &thread_id);
    let mut done_after_interrupt = false;
    let mut escalation: Option<tokio::task::JoinHandle<()>> = None;
    let mut turn_settled = false;
    let mut stopping_turn = false;
    let mut stop_ack = None;
    let mut stop_kill_starts_at = None;
    let mut stopped_turn: Option<String> = None;
    let mut request_tasks: Vec<tokio::task::AbortHandle> = Vec::new();

    'main: loop {
        if std::mem::take(&mut turn_settled) && outstanding.is_none() && done_current {
            if let Some(message) = queued_steers.pop_front() {
                current_native = is_native_command(&message.prompt, &thread_id);
                if !begin_steered_turn(
                    &client,
                    turn_params.build(
                        permission,
                        &message.prompt,
                        &message.attachments,
                        &message.skills,
                    ),
                    &mut outstanding,
                    &mut done_current,
                    &event_tx,
                )
                .await
                {
                    break 'main;
                }
            } else if !steering_open {
                break 'main;
            }
        }
        tokio::select! {
            // A reply skips the incoming queue, so it is read first to stay ahead of later messages.
            biased;

            _ = event_tx.closed() => break 'main,

            _ = interrupt.cancelled(), if !interrupt_sent => {
                interrupt_sent = true;
                interrupted = true;
                let Some(turn) = router.active.clone() else {
                    break 'main;
                };
                interrupt_turn(&client, &thread_id, turn);
                if escalation.is_none() {
                    escalation = agent_harness::process::escalate_interrupt(&child, interrupt_grace, kill_grace);
                }
            },

            result = reply_to(&mut outstanding), if outstanding.is_some() => {
                let Some((request, _)) = outstanding.take() else {
                    continue 'main;
                };
                match (request, result) {
                    (Request::Turn { steered }, Ok(started)) => {
                        let id = started["turn"]["id"].as_str().unwrap_or("").to_owned();
                        if revertable
                            && !id.is_empty()
                            && !send_event(&event_tx, AgentEvent::PromptRecorded { id: id.clone() }).await
                        {
                            break 'main;
                        }
                        router.adopt_started(id);
                        if steered {
                            let (prev, next) = rotate_message_id(&mut assistant_message_id);
                            if !send_event(
                                &event_tx,
                                AgentEvent::Steered {
                                    assistant_message_id: Some(prev),
                                    next_assistant_message_id: Some(next),
                                },
                            )
                            .await
                            {
                                break 'main;
                            }
                        }
                    }
                    (Request::Turn { steered }, Err(e)) => {
                        done_current = true;
                        let failure = if steered {
                            AgentEvent::Error {
                                message: t!("Steering failed: {error}", error = e).to_string(),
                            }
                        } else {
                            AgentEvent::Done {
                                status: DoneStatus::Errored,
                                result: None,
                                error: Some(e.to_string()),
                                session_id: Some(thread_id.clone()),
                            }
                        };
                        send_final_event(&event_tx, failure).await;
                        break 'main;
                    }
                    (Request::Steer { .. }, Ok(_)) => {
                        let (prev, next) = rotate_message_id(&mut assistant_message_id);
                        if !send_event(
                            &event_tx,
                            AgentEvent::Steered {
                                assistant_message_id: Some(prev),
                                next_assistant_message_id: Some(next),
                            },
                        )
                        .await
                        {
                            break 'main;
                        }
                    }
                    // Usually the turn ended before the steer landed; redeliver as the next turn.
                    (Request::Steer { message, expected }, Err(e)) => {
                        tracing::debug!(
                            target: "agent_harness::codex",
                            "turn/steer rejected (queued as next turn): {e}"
                        );
                        if router.active.as_deref() == Some(expected.as_str())
                            && !router.is_completed(&expected)
                        {
                            queued_steers.push_back(message);
                        } else {
                            current_native = is_native_command(&message.prompt, &thread_id);
                            if !begin_steered_turn(
                                &client,
                                turn_params.build(permission, &message.prompt, &message.attachments, &message.skills),
                                &mut outstanding,
                                &mut done_current,
                                &event_tx,
                            )
                            .await
                            {
                                break 'main;
                            }
                        }
                    }
                }
                turn_settled = true;
            },

            steer = steering.recv(), if steering_open && !interrupted && !stopping_turn && outstanding.is_none() => match steer {
                Some(Steer::StopTurn(_)) if done_current && router.active.is_none() => {}
                Some(Steer::StopTurn(ack)) => {
                    let Some(turn) = router.active.clone() else {
                        interrupted = true;
                        break 'main;
                    };
                    stopping_turn = true;
                    stop_ack = Some(ack);
                    stop_kill_starts_at = Some(tokio::time::Instant::now() + interrupt_grace);
                    interrupt_turn(&client, &thread_id, turn);
                    escalation = agent_harness::process::escalate_interrupt(&child, interrupt_grace, kill_grace);
                }
                Some(Steer::Message(message)) => {
                    if let Some(settings) = &message.settings {
                        turn_params.apply(settings);
                    }
                    // Steered acks must stay FIFO, so nothing may overtake a queued command.
                    if !done_current && (!queued_steers.is_empty() || current_native || !matches!(command_request(&message.prompt, &thread_id), Ok(None))) {
                        queued_steers.push_back(message);
                    } else if let Some(expected) = router.active.clone() {
                        let steer_params = json!({
                            "threadId": thread_id,
                            "expectedTurnId": expected,
                            "input": prompt_input(&message.prompt, &message.attachments, &message.skills),
                        });
                        let reply = client.request_now("turn/steer", steer_params);
                        outstanding = Some((Request::Steer { message, expected }, reply));
                    } else {
                        current_native = is_native_command(&message.prompt, &thread_id);
                        if !begin_steered_turn(
                            &client,
                            turn_params.build(permission, &message.prompt, &message.attachments, &message.skills),
                            &mut outstanding,
                            &mut done_current,
                            &event_tx,
                        )
                        .await
                        {
                            break 'main;
                        }
                    }
                }
                None => {
                    steering_open = false;
                    if done_current && router.active.is_none() && queued_steers.is_empty() {
                        break 'main;
                    }
                }
            },

            changed = permission_changes.changed(), if permission_open => match changed {
                Ok(()) => {
                    permission = permission_changes.borrow_and_update().for_choices(PERMISSION_CHOICES);
                }
                Err(_) => permission_open = false,
            },

            inc = incoming.recv() => match inc {
                Some(Incoming::Notification { method, params }) => {
                // Must run first: a child's turn/completed would otherwise settle the parent turn.
                if let Some(nthread) = notification_thread_id(&method, &params)
                    && !nthread.is_empty()
                    && nthread != thread_id
                {
                    match route_child_notification(&method) {
                        ChildRoute::Parent => {}
                        ChildRoute::Consumed => continue,
                        ChildRoute::Subagent => {
                            for event in children.notification(&nthread, &method, &params) {
                                if !send_event(&event_tx, event).await {
                                    break 'main;
                                }
                            }
                            continue;
                        }
                    }
                }
                if stopped_turn.as_deref().is_some_and(|stopped| notification_turn(&params) == Some(stopped)) {
                    continue;
                }
                match method.as_str() {
                    "turn/started" => router.note_started(turn_id(&params)),

                    "item/agentMessage/delta" => {
                        streamed_text.insert(item_id(&params));
                        if let Some(text) = delta_text(&params)
                            && !send_event(&event_tx, AgentEvent::TextDelta { text }).await
                        {
                            break 'main;
                        }
                    }

                    "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta"
                    | "item/reasoning/summaryPartAdded" => {
                        for event in reasoning_streams.entry(thread_id.clone()).or_default()
                            .map(&method, &params)
                        {
                            if !send_event(&event_tx, event).await {
                                break 'main;
                            }
                        }
                    }

                    "item/started" | "item/completed" => {
                        let phase = if method == "item/started" {
                            Phase::Started
                        } else {
                            Phase::Completed
                        };
                        let item = params.get("item").unwrap_or(&Value::Null);
                        if item_type(item) == "contextCompaction" {
                            let event = if phase == Phase::Started {
                                compacted_tokens = None;
                                AgentEvent::Compacting { active: true }
                            } else {
                                AgentEvent::Compacted { tokens: compacted_tokens.take(), manual: current_native }
                            };
                            compacting = phase == Phase::Started;
                            if !send_event(&event_tx, event).await { break 'main; }
                        }
                        if phase == Phase::Completed
                            && item_type(item) == "exitedReviewMode"
                            && let Some(text) = item.get("review").and_then(Value::as_str)
                        {
                            delivered_review = Some(text.trim().to_owned());
                            if !send_event(&event_tx, AgentEvent::TextDelta { text: text.into() }).await {
                                break 'main;
                            }
                        }
                        if matches!(item_type(item), "agentMessage" | "agent_message") {
                            if phase == Phase::Completed {
                                let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                                let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                                // Newer Codex versions repeat the review as a plain message.
                                let repeats_review =
                                    delivered_review.as_deref() == Some(text.trim());
                                if !streamed_text.contains(id)
                                    && !text.is_empty()
                                    && !repeats_review
                                    && !send_event(&event_tx, AgentEvent::TextDelta { text: text.into() }).await
                                {
                                    break 'main;
                                }
                                // Consecutive assistant messages carry no separator of their own.
                                if !send_event(
                                    &event_tx,
                                    AgentEvent::TextDelta {
                                        text: "\n\n".into(),
                                    },
                                )
                                .await
                                {
                                    break 'main;
                                }
                                let (prev, _next) = rotate_message_id(&mut assistant_message_id);
                                if !send_event(
                                    &event_tx,
                                    AgentEvent::AssistantMessageCompleted {
                                        assistant_message_id: prev,
                                    },
                                )
                                .await
                                {
                                    break 'main;
                                }
                            }
                        } else {
                            for ev in children.parent_item(phase, item) {
                                if !send_event(&event_tx, ev).await {
                                    break 'main;
                                }
                            }
                        }
                    }

                    "thread/tokenUsage/updated" => {
                        let context_usage = normalize::context_usage_event(&params);
                        if compacting
                            && let Some(AgentEvent::ContextUsage { tokens: Some(tokens), .. }) = &context_usage
                        {
                            compacted_tokens = Some(*tokens);
                        }
                        if let Some(usage) = context_usage
                            && !send_event(&event_tx, usage).await { break 'main; }
                        if let Some(usage) = usage_event(&params) {
                            pending_usage = Some(usage);
                        }
                    }

                    "turn/plan/updated" => {
                        for ev in normalize::plan_update_events(&params) {
                            if !send_event(&event_tx, ev).await { break 'main; }
                        }
                    }

                    "turn/completed" => {
                        let id = turn_id(&params);
                        router.note_completed(&id);
                        streamed_text.clear();
                        delivered_review = None;
                        if let Some(usage) = pending_usage.take()
                            && !send_event(&event_tx, usage).await
                        {
                            break 'main;
                        }
                        let error = turn_error_message(&params).or_else(|| {
                            (params
                                .pointer("/turn/status")
                                .and_then(Value::as_str)
                                == Some("failed"))
                            .then(|| t!("Codex turn failed").to_string())
                        });
                        let ended_by_itself = matches!(
                            params.pointer("/turn/status").and_then(Value::as_str),
                            Some("completed" | "failed")
                        );
                        let status = if interrupted || (stopping_turn && !ended_by_itself) {
                            DoneStatus::Interrupted
                        } else if error.is_some() {
                            DoneStatus::Errored
                        } else {
                            DoneStatus::Completed
                        };
                        done_current = true;
                        if stopping_turn
                            && !interrupted
                            && !agent_harness::confirm_stop(&mut stop_ack, stop_kill_starts_at, &mut escalation)
                        {
                            interrupted = true;
                        }
                        if !send_event(
                            &event_tx,
                            AgentEvent::Done {
                                status,
                                result: None,
                                error,
                                session_id: Some(thread_id.clone()),
                            },
                        )
                        .await
                        {
                            break 'main;
                        }
                        if interrupted {
                            done_after_interrupt = true;
                            break 'main;
                        }
                        current_native = false;
                        if std::mem::take(&mut stopping_turn) {
                            settle_stopped_turn(&mut escalation, &mut queued_steers, &mut request_tasks);
                            compacting = false;
                            compacted_tokens = None;
                            stopped_turn = Some(id).filter(|id| !id.is_empty());
                        }
                        turn_settled = true;
                    }

                    "turn/failed" => {
                        router.note_completed(&turn_id(&params));
                        if let Some(usage) = pending_usage.take()
                            && !send_event(&event_tx, usage).await
                        {
                            break 'main;
                        }
                        done_current = true;
                        if interrupted || stopping_turn {
                            done_after_interrupt = true;
                        }
                        send_final_event(
                            &event_tx,
                            AgentEvent::Done {
                                status: if interrupted || stopping_turn {
                                    DoneStatus::Interrupted
                                } else {
                                    DoneStatus::Errored
                                },
                                result: None,
                                error: Some(
                                    turn_error_message(&params)
                                        .unwrap_or_else(|| t!("Codex turn failed").to_string()),
                                ),
                                session_id: Some(thread_id.clone()),
                            },
                        )
                        .await;
                        break 'main;
                    }

                    "turn/aborted" => {
                        let id = turn_id(&params);
                        router.note_completed(&id);
                        done_current = true;
                        if interrupted {
                            done_after_interrupt = true;
                        }
                        let aborted = AgentEvent::Done {
                            status: DoneStatus::Interrupted,
                            result: None,
                            error: None,
                            session_id: Some(thread_id.clone()),
                        };
                        if !interrupted
                            && stopping_turn
                            && !agent_harness::confirm_stop(&mut stop_ack, stop_kill_starts_at, &mut escalation)
                        {
                            interrupted = true;
                        }
                        if interrupted || !stopping_turn {
                            send_final_event(&event_tx, aborted).await;
                            break 'main;
                        }
                        if !send_event(&event_tx, aborted).await {
                            break 'main;
                        }
                        stopping_turn = false;
                        settle_stopped_turn(&mut escalation, &mut queued_steers, &mut request_tasks);
                        streamed_text.clear();
                        delivered_review = None;
                        pending_usage = None;
                        current_native = false;
                        compacting = false;
                        compacted_tokens = None;
                        stopped_turn = Some(id).filter(|id| !id.is_empty());
                        turn_settled = true;
                    }

                    "error" => {
                        let message = params
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .or_else(|| params.get("message").and_then(Value::as_str))
                            .map(str::to_owned)
                            .unwrap_or_else(|| t!("Codex error").to_string());
                        if !send_event(&event_tx, AgentEvent::Error { message }).await {
                            break 'main;
                        }
                    }

                    _ => {}
                }
                }

                Some(Incoming::Request { id, method, params }) => {
                    request_tasks.retain(|task| !task.is_finished());
                    request_tasks.extend(handle_server_request(
                        &client,
                        id,
                        &method,
                        &params,
                        permission.skips_prompts(),
                        &request_input,
                    ));
                }

                Some(Incoming::Eof) | None => break 'main,
            },
        }
    }

    let interrupted = interrupted || stopping_turn;
    if !event_tx.is_closed() {
        if interrupted && !done_after_interrupt {
            send_final_event(
                &event_tx,
                AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: Some(thread_id.clone()),
                },
            )
            .await;
        } else if !interrupted && !done_current {
            let status = child.try_wait().ok().flatten();
            send_final_event(
                &event_tx,
                AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(agent_harness::crash_message(
                        "codex app-server",
                        status,
                        &stderr_tail,
                    )),
                    session_id: Some(thread_id.clone()),
                },
            )
            .await;
        }
    }

    shutdown_child(&mut child, kill_grace).await;
    if let Some(handle) = escalation {
        handle.abort();
    }
}

pub(super) type RequestInputFn = Box<
    dyn Fn(Vec<UserInputQuestion>) -> tokio::sync::oneshot::Receiver<Vec<UserInputAnswer>>
        + Send
        + Sync,
>;
