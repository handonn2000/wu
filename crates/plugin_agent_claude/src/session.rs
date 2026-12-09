use super::*;

pub(super) enum StdinMsg {
    Line(String),
    Close,
}

// The API rejects larger inline images.
pub(super) const MAX_INLINE_IMAGE_BYTES: usize = 5 * 1024 * 1024;

pub(super) async fn load_image_blocks(paths: &[String]) -> (Vec<wire::ImageBlock>, Vec<String>) {
    use base64::Engine as _;
    let mut blocks = Vec::new();
    let mut problems = Vec::new();
    for path in paths {
        let name = std::path::Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        let bytes = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                problems.push(
                    t!("{name} wasn't sent: {error}", name = name, error = error).to_string(),
                );
                continue;
            }
        };
        if bytes.len().div_ceil(3) * 4 > MAX_INLINE_IMAGE_BYTES {
            problems.push(
                t!(
                    "{name} wasn't sent: Claude only accepts images up to 5 MB.",
                    name = name
                )
                .to_string(),
            );
            continue;
        }
        let Some(media_type) = image_media_type(std::path::Path::new(path), &bytes) else {
            problems.push(
                t!(
                    "{name} wasn't sent: only PNG, JPEG, GIF and WebP images are supported.",
                    name = name
                )
                .to_string(),
            );
            continue;
        };
        blocks.push(wire::ImageBlock {
            media_type,
            base64_data: base64::engine::general_purpose::STANDARD.encode(&bytes),
        });
    }
    (blocks, problems)
}

pub(super) async fn stdin_writer(mut stdin: ChildStdin, mut rx: mpsc::UnboundedReceiver<StdinMsg>) {
    while let Some(msg) = rx.recv().await {
        match msg {
            StdinMsg::Line(line) => {
                let write = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.write_all(b"\n").await?;
                    stdin.flush().await
                };
                if let Err(e) = write.await {
                    log::debug!("stdin write failed (tolerated): {e}");
                    return;
                }
            }
            StdinMsg::Close => {
                if let Err(error) = stdin.shutdown().await {
                    log::debug!("claude stdin shutdown failed: {error}");
                }
                return;
            }
        }
    }
}

pub(super) struct Session {
    pub(super) normalizer: Normalizer,
    pub(super) first_prompt_id: String,
    pub(super) skip_prompts: bool,
    pub(super) child: Child,
    pub(super) stdout_lines: tokio::io::Lines<BufReader<agent_harness::process::ChildStdout>>,
    pub(super) stdin_tx: mpsc::UnboundedSender<StdinMsg>,
    pub(super) event_tx: mpsc::Sender<Result<AgentEvent, HarnessError>>,
    pub(super) controls: RunControls,
    pub(super) reasoning: Option<ReasoningLevel>,
    pub(super) model_argument: Option<String>,
    pub(super) discovered: Option<Vec<Model>>,
    pub(super) commands_scan: Option<(PathBuf, PathBuf)>,
    pub(super) interrupt_grace: Duration,
    pub(super) kill_grace: Duration,
    pub(super) stderr_tail: agent_harness::StderrTail,
}

pub(super) fn model_argument_for(
    model: &str,
    options: &serde_json::Map<String, Value>,
    discovered: Option<&[Model]>,
) -> String {
    let choice = options
        .get(catalog::CONTEXT_WINDOW_OPTION)
        .and_then(Value::as_str);
    catalog::model_argument(model, choice, discovered)
}

pub(super) fn starts_parent_turn(frame: &Frame) -> bool {
    match frame {
        Frame::System(system) => system.subtype == "init",
        Frame::StreamEvent(event) => event.parent_tool_use_id.is_none(),
        Frame::Assistant(message) => message.parent_tool_use_id.is_none(),
        _ => false,
    }
}

pub(super) fn report_commands(
    initialize_response: Value,
    project: PathBuf,
    config_dir: PathBuf,
    event_tx: mpsc::Sender<Result<AgentEvent, HarnessError>>,
) {
    if initialize_response.get("subtype").and_then(Value::as_str) == Some("error") {
        log::debug!("claude did not list its commands: {initialize_response}");
        return;
    }
    tokio::spawn(async move {
        match listed_commands(&initialize_response, project, config_dir).await {
            Ok(commands) => {
                if event_tx
                    .send(Ok(AgentEvent::AvailableCommands { commands }))
                    .await
                    .is_err()
                {
                    log::debug!("claude run consumer gone before its commands were reported");
                }
            }
            Err(error) => log::debug!("couldn't list claude commands: {error}"),
        }
    });
}

/// Returns false when the consumer is gone.
pub(super) async fn release_held_done(
    held_done: &mut Option<(AgentEvent, tokio::time::Instant)>,
    pending_steers: &mut std::collections::VecDeque<String>,
    norm: &mut Normalizer,
    event_tx: &mpsc::Sender<Result<AgentEvent, HarnessError>>,
) -> bool {
    while pending_steers.pop_front().is_some() {
        let (prev, next) = norm.rotate_for_steer();
        let steered = AgentEvent::Steered {
            assistant_message_id: Some(prev),
            next_assistant_message_id: Some(next),
        };
        if event_tx.send(Ok(steered)).await.is_err() {
            return false;
        }
    }
    match held_done.take() {
        Some((done, _)) => event_tx.send(Ok(done)).await.is_ok(),
        None => true,
    }
}

pub(super) async fn run_session(session: Session) {
    let Session {
        normalizer: mut norm,
        first_prompt_id,
        skip_prompts,
        mut child,
        mut stdout_lines,
        stdin_tx,
        event_tx,
        controls,
        mut reasoning,
        mut model_argument,
        discovered,
        mut commands_scan,
        interrupt_grace,
        kill_grace,
        stderr_tail,
    } = session;
    let RunControls {
        request_input,
        mut steering,
        interrupt,
        mut permission,
    } = controls;
    let request_input = Arc::new(request_input);
    let launched_bypass = skip_prompts;
    let mut skip_prompts = skip_prompts;
    let mut permission_open = true;

    let mut pending_steers = std::collections::VecDeque::new();
    let mut unrecorded_prompts = HashSet::from([first_prompt_id]);
    let mut open_tools = HashSet::new();
    let mut steering_open = true;
    let mut interrupted = false;
    let mut interrupt_sent = false;
    let mut any_done = false;
    // Steers can be absorbed without a replay, so a held turn end must time out.
    const HELD_DONE_SETTLE: Duration = Duration::from_secs(5);
    let mut held_done: Option<(AgentEvent, tokio::time::Instant)> = None;
    let mut turn_resumed_after_held_done = false;
    let mut done_after_interrupt = false;
    let mut escalation: Option<tokio::task::JoinHandle<()>> = None;
    let mut turn_running = true;
    let mut stopping_turn = false;
    let mut stop_ack = None;
    let mut stop_kill_starts_at = None;
    let mut model_switched = false;
    let mut request_tasks: Vec<tokio::task::AbortHandle> = Vec::new();

    'main: loop {
        tokio::select! {
            line = stdout_lines.next_line() => match line {
                Ok(Some(line)) => {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    if let Some((_, deadline)) = held_done.as_mut() {
                        *deadline = tokio::time::Instant::now() + HELD_DONE_SETTLE;
                    }
                    if let Some(error) = wire::control_error(line, SET_MODE_REQUEST_PREFIX) {
                        let message = t!(
                            "Claude Code couldn't switch the permission mode right away, so the new mode applies from your next message. {error}",
                            error = error
                        )
                        .to_string();
                        if event_tx.send(Ok(AgentEvent::Error { message })).await.is_err() { break 'main; }
                        continue;
                    }
                    if model_switched
                        && let Some(error) = wire::control_error(line, SET_MODEL_REQUEST_PREFIX)
                    {
                        let message = t!(
                            "Claude couldn't switch models. {error}",
                            error = error
                        ).to_string();
                        if event_tx.send(Ok(AgentEvent::Error { message })).await.is_err() { break 'main; }
                        continue;
                    }
                    if commands_scan.is_some()
                        && let Some(response) = wire::control_response_to(line, RUN_INITIALIZE_REQUEST)
                    {
                        if let Some((project, config_dir)) = commands_scan.take() {
                            report_commands(response, project, config_dir, event_tx.clone());
                        }
                        continue;
                    }
                    let frame = match wire::parse_frame(line) {
                        Ok(frame) => frame,
                        Err(e) => {
                            if let Some(request_id) = wire::unreadable_control_request_id(line) {
                                log::warn!("couldn't read a claude request ({e}); answering with an error");
                                let line = control_error_line(&request_id, "Wu couldn't read this request.");
                                stdin_tx.send(StdinMsg::Line(line)).ok();
                            } else {
                                log::debug!("unparsable frame (skipped): {e}");
                            }
                            continue;
                        }
                    };
                    if let Frame::ControlRequest(req) = frame {
                        request_tasks.retain(|task| !task.is_finished());
                        request_tasks.extend(handle_control_request(req, skip_prompts, &request_input, &stdin_tx));
                        continue;
                    }
                    if starts_parent_turn(&frame) {
                        turn_running = true;
                        turn_resumed_after_held_done = held_done.is_some();
                    }
                    if let Frame::User(ref user) = frame {
                        if user.parent_tool_use_id.is_none()
                            && let Some(id) = user.uuid.as_ref().filter(|id| unrecorded_prompts.remove(*id))
                            && event_tx.send(Ok(AgentEvent::PromptRecorded { id: id.clone() })).await.is_err()
                        {
                            break 'main;
                        }
                        // Superseded steers are never replayed, so a replay confirms every earlier steer.
                        if user.parent_tool_use_id.is_none()
                            && let Some(at) = user
                                .uuid
                                .as_ref()
                                .and_then(|id| pending_steers.iter().position(|p| p == id))
                        {
                            for _ in 0..=at {
                                pending_steers.pop_front();
                                let (prev, next) = norm.rotate_for_steer();
                                if event_tx.send(Ok(AgentEvent::Steered {
                                    assistant_message_id: Some(prev), next_assistant_message_id: Some(next),
                                })).await.is_err() { break 'main; }
                            }
                        }
                    }
                    for ev in norm.normalize(frame, interrupted || stopping_turn) {
                        match &ev {
                            AgentEvent::ToolCall { id, .. } => {
                                open_tools.insert(id.clone());
                            }
                            AgentEvent::ToolResult { id, .. } => {
                                open_tools.remove(id);
                            }
                            AgentEvent::Done { .. } => open_tools.clear(),
                            _ => {}
                        }
                        let is_done = matches!(ev, AgentEvent::Done { .. });
                        // A `now` steer ends the turn it interrupts with a result frame.
                        if is_done && !interrupted && !stopping_turn && !pending_steers.is_empty() {
                            held_done =
                                Some((ev, tokio::time::Instant::now() + HELD_DONE_SETTLE));
                            turn_resumed_after_held_done = false;
                            continue;
                        }
                        if is_done {
                            held_done = None;
                        }
                        if is_done
                            && stopping_turn
                            && !interrupted
                            && !agent_harness::confirm_stop(&mut stop_ack, stop_kill_starts_at, &mut escalation)
                        {
                            interrupted = true;
                        }
                        if event_tx.send(Ok(ev)).await.is_err() {
                            break 'main;
                        }
                        if is_done {
                            any_done = true;
                            turn_running = false;
                            if interrupted {
                                done_after_interrupt = true;
                                break 'main;
                            }
                            if std::mem::take(&mut stopping_turn) {
                                if let Some(handle) = escalation.take() {
                                    handle.abort();
                                }
                                pending_steers.clear();
                                unrecorded_prompts.clear();
                                for task in request_tasks.drain(..) {
                                    task.abort();
                                }
                            }
                        }
                    }
                }
                Ok(None) => break 'main,
                Err(e) => {
                    if event_tx.send(Err(HarnessError::Io(e))).await.is_err() {
                        log::debug!("claude run consumer gone before a stdout error was delivered");
                    }
                    break 'main;
                }
            },

            steer = steering.recv(), if steering_open && !interrupted && !stopping_turn => match steer {
                Some(Steer::StopTurn(_)) if !turn_running => {}
                Some(Steer::StopTurn(ack)) if held_done.is_some() && !turn_resumed_after_held_done => {
                    agent_harness::acknowledge_stop(&mut Some(ack));
                    if !release_held_done(&mut held_done, &mut pending_steers, &mut norm, &event_tx).await {
                        break 'main;
                    }
                    any_done = true;
                    turn_running = false;
                    unrecorded_prompts.clear();
                    for task in request_tasks.drain(..) {
                        task.abort();
                    }
                }
                Some(Steer::StopTurn(ack)) => {
                    held_done = None;
                    stopping_turn = true;
                    stop_ack = Some(ack);
                    stop_kill_starts_at = Some(tokio::time::Instant::now() + interrupt_grace);
                    if stdin_tx.send(StdinMsg::Line(wire::interrupt_request_line("stop_1"))).is_err() {
                        log::debug!("claude stdin closed before the turn stop was sent");
                    }
                    escalation = agent_harness::process::escalate_interrupt(&child, interrupt_grace, kill_grace);
                }
                Some(Steer::Message(msg)) => {
                    if let Some(settings) = &msg.settings {
                        reasoning = settings.reasoning;
                        let wanted = settings.model.as_deref().map(|model| {
                            model_argument_for(model, &settings.model_options, discovered.as_deref())
                        });
                        if let Some(wanted) = wanted.filter(|wanted| model_argument.as_ref() != Some(wanted)) {
                            let id = format!("{SET_MODEL_REQUEST_PREFIX}{}", uuid::Uuid::new_v4());
                            if stdin_tx.send(StdinMsg::Line(wire::set_model_line(&id, &wanted))).is_err() { break 'main; }
                            model_argument = Some(wanted);
                            model_switched = true;
                        }
                    }
                    turn_running = true;
                    let id = uuid::Uuid::new_v4().to_string();
                    let (images, image_problems) = load_image_blocks(&msg.attachments).await;
                    for message in image_problems {
                        if event_tx.send(Ok(AgentEvent::Error { message })).await.is_err() {
                            break 'main;
                        }
                    }
                    let line = wire::steer_message_line(
                        &apply_ultrathink(reasoning, &with_skills(&msg.prompt, &msg.skills)),
                        &images,
                        &id,
                        open_tools.is_empty(),
                    );
                    unrecorded_prompts.insert(id.clone());
                    pending_steers.push_back(id);
                    if stdin_tx.send(StdinMsg::Line(line)).is_err() { break 'main; }
                }
                None => {
                    steering_open = false;
                    if stdin_tx.send(StdinMsg::Close).is_err() {
                        log::debug!("claude stdin writer gone before stdin was closed");
                    }
                }
            },

            changed = permission.changed(), if permission_open && !interrupted => match changed {
                Ok(()) => {
                    let mode = *permission.borrow_and_update();
                    skip_prompts = mode.skips_prompts();
                    let id = format!("{SET_MODE_REQUEST_PREFIX}{}", uuid::Uuid::new_v4());
                    let line = wire::set_permission_mode_line(&id, live_permission_mode_name(mode, launched_bypass));
                    if stdin_tx.send(StdinMsg::Line(line)).is_err() { break 'main; }
                }
                Err(_) => permission_open = false,
            },

            _ = interrupt.cancelled(), if !interrupt_sent => {
                interrupt_sent = true;
                interrupted = true;
                if stdin_tx.send(StdinMsg::Line(wire::interrupt_request_line("int_1"))).is_err() {
                    log::debug!("claude stdin closed before the interrupt was sent");
                }
                if escalation.is_none() {
                    escalation = agent_harness::process::escalate_interrupt(&child, interrupt_grace, kill_grace);
                }
            },

            _ = tokio::time::sleep_until(
                held_done.as_ref().map_or_else(tokio::time::Instant::now, |(_, d)| *d)
            ), if held_done.is_some() => {
                // The steer started a turn that is still running and ends with its own Done.
                if turn_resumed_after_held_done {
                    held_done = None;
                }
                if !release_held_done(&mut held_done, &mut pending_steers, &mut norm, &event_tx).await {
                    break 'main;
                }
                any_done = true;
                turn_running = turn_resumed_after_held_done;
            },

            _ = event_tx.closed() => break 'main,
        }
    }

    if let Some((done, _)) = held_done.take()
        && !event_tx.is_closed()
        && event_tx.send(Ok(done)).await.is_ok()
    {
        any_done = true;
    }

    let interrupted = interrupted || stopping_turn;
    if !event_tx.is_closed() {
        if interrupted && !done_after_interrupt {
            if event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: norm.session_id.clone(),
                }))
                .await
                .is_err()
            {
                log::debug!("claude run consumer gone before the interrupted Done was delivered");
            }
        } else if !interrupted && !any_done {
            let status = child.try_wait().ok().flatten();
            if event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(agent_harness::crash_message("claude", status, &stderr_tail)),
                    session_id: norm.session_id.clone(),
                }))
                .await
                .is_err()
            {
                log::debug!("claude run consumer gone before the crash Done was delivered");
            }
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

pub(super) const SET_MODE_REQUEST_PREFIX: &str = "wu-set-mode-";
pub(super) const SET_MODEL_REQUEST_PREFIX: &str = "wu-set-model-";
pub(super) const RUN_INITIALIZE_REQUEST: &str = "wu-run-initialize";

/// Claude refuses `bypassPermissions` unless launched in it, so it asks instead and Wu approves.
pub(super) fn live_permission_mode_name(
    permission: PermissionMode,
    launched_bypass: bool,
) -> &'static str {
    match permission_mode_name(permission) {
        "bypassPermissions" if !launched_bypass => "default",
        name => name,
    }
}

pub(super) fn permission_mode_name(permission: PermissionMode) -> &'static str {
    match permission.for_choices(PERMISSION_CHOICES) {
        PermissionMode::Ask => "default",
        PermissionMode::AcceptEdits => "acceptEdits",
        PermissionMode::DontAsk => "dontAsk",
        PermissionMode::FullAccess => "bypassPermissions",
        PermissionMode::Auto | PermissionMode::ReadOnly | PermissionMode::ApproveForMe => "auto",
    }
}

pub(super) fn permission_args(permission: PermissionMode) -> &'static [&'static str] {
    match permission.for_choices(PERMISSION_CHOICES) {
        PermissionMode::Ask => &["--permission-mode", "default"],
        PermissionMode::AcceptEdits => &["--permission-mode", "acceptEdits"],
        PermissionMode::DontAsk => &["--permission-mode", "dontAsk"],
        PermissionMode::FullAccess => &[
            "--permission-mode",
            "bypassPermissions",
            "--dangerously-skip-permissions",
        ],
        PermissionMode::Auto | PermissionMode::ReadOnly | PermissionMode::ApproveForMe => {
            &["--permission-mode", "auto"]
        }
    }
}

/// The CLI blocks until every `can_use_tool` request gets a response.
pub(super) fn handle_control_request(
    req: ControlRequestFrame,
    skip_prompts: bool,
    request_input: &Arc<RequestInputFn>,
    stdin_tx: &mpsc::UnboundedSender<StdinMsg>,
) -> Option<tokio::task::AbortHandle> {
    match req.request.subtype.as_str() {
        "can_use_tool" => {}
        "elicitation" => return answer_elicitation(req, request_input, stdin_tx),
        subtype => {
            log::warn!("claude sent an unsupported {subtype} request; answering with an error");
            let error = format!("Wu can't answer {subtype} requests.");
            let line = control_error_line(&req.request_id, &error);
            stdin_tx.send(StdinMsg::Line(line)).ok();
            return None;
        }
    }
    if req.request.tool_name != "AskUserQuestion" {
        if skip_prompts {
            let line = control_response_line(&req.request_id, allow_response(req.request.input));
            stdin_tx.send(StdinMsg::Line(line)).ok();
            return None;
        }
        let request_input = Arc::clone(request_input);
        let stdin_tx = stdin_tx.clone();
        let task = tokio::spawn(async move {
            let question = permission_question(&req.request.tool_name, &req.request.input);
            // A dropped sender must deny, never allow.
            let answers = (request_input)(vec![question.clone()])
                .await
                .unwrap_or_default();
            let accept = answers.iter().any(|answer| {
                answer.question_id == question.id
                    && answer
                        .labels
                        .iter()
                        .any(|label| label.eq_ignore_ascii_case(PERMISSION_ALLOW))
            });
            let response = if accept {
                allow_response(req.request.input)
            } else {
                deny_response("The user declined this action.")
            };
            let line = control_response_line(&req.request_id, response);
            stdin_tx.send(StdinMsg::Line(line)).ok();
        });
        return Some(task.abort_handle());
    }
    let request_input = Arc::clone(request_input);
    let stdin_tx = stdin_tx.clone();
    let task = tokio::spawn(async move {
        let request_id = req.request_id;
        let input = req.request.input;
        let questions = parse_questions(&input);
        // Don't emit InputRequested here: the engine's input bridge owns that lifecycle.
        let answers = (request_input)(questions.clone()).await.unwrap_or_default();
        let updated = updated_input_with_answers(&input, &questions, &answers);
        let line = control_response_line(&request_id, allow_response(updated));
        if stdin_tx.send(StdinMsg::Line(line)).is_err() {
            log::debug!("claude stdin writer gone before the AskUserQuestion answer was sent");
        }
    });
    Some(task.abort_handle())
}

pub(super) fn elicitation_question(request: &ControlRequestBody) -> Option<UserInputQuestion> {
    let is_form = match request.other.get("mode") {
        None | Some(Value::Null) => true,
        Some(mode) => mode.as_str() == Some("form"),
    };
    let has_fields = request
        .other
        .get("requested_schema")
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
        .is_some_and(|properties| !properties.is_empty());
    let message = request.text("message")?;
    if !is_form || has_fields {
        return None;
    }
    let header = request
        .text("display_name")
        .or_else(|| request.text("mcp_server_name"))
        .unwrap_or("Claude");
    Some(UserInputQuestion {
        id: uuid::Uuid::new_v4().to_string(),
        header: header.into(),
        question: message.into(),
        options: vec![t!("Allow").to_string(), t!("Deny").to_string()],
        multi_select: false,
        prefill: None,
        multiline: false,
        accepts_typed_answer: false,
    })
}

pub(super) fn answer_elicitation(
    req: ControlRequestFrame,
    request_input: &Arc<RequestInputFn>,
    stdin_tx: &mpsc::UnboundedSender<StdinMsg>,
) -> Option<tokio::task::AbortHandle> {
    let request_id = req.request_id;
    let Some(question) = elicitation_question(&req.request) else {
        log::warn!(
            "declining a {} question from {} that Wu can't show",
            req.request.text("mode").unwrap_or("form"),
            req.request
                .text("mcp_server_name")
                .unwrap_or("an unnamed tool")
        );
        let line = control_response_line(&request_id, serde_json::json!({ "action": "decline" }));
        stdin_tx.send(StdinMsg::Line(line)).ok();
        return None;
    };
    let request_input = Arc::clone(request_input);
    let stdin_tx = stdin_tx.clone();
    let task = tokio::spawn(async move {
        let answers = (request_input)(vec![question.clone()])
            .await
            .unwrap_or_default();
        let accept = answers.iter().any(|answer| {
            answer.question_id == question.id
                && answer.labels.iter().any(|label| {
                    question
                        .options
                        .first()
                        .is_some_and(|allow| allow.eq_ignore_ascii_case(label))
                })
        });
        let response = if accept {
            serde_json::json!({ "action": "accept", "content": {} })
        } else {
            serde_json::json!({ "action": "decline" })
        };
        let line = control_response_line(&request_id, response);
        if stdin_tx.send(StdinMsg::Line(line)).is_err() {
            log::debug!("claude stdin writer gone before the elicitation answer was sent");
        }
    });
    Some(task.abort_handle())
}

pub(super) fn parse_questions(input: &Value) -> Vec<UserInputQuestion> {
    let raw = input.get("questions").and_then(Value::as_array);
    raw.map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|q| {
            let field =
                |keys: [&str; 2]| keys.iter().find_map(|k| q.get(*k).and_then(Value::as_str));
            UserInputQuestion {
                id: uuid::Uuid::new_v4().to_string(),
                header: field(["header", "title"]).unwrap_or(QUESTION_HEADER).into(),
                question: field(["question", "prompt"]).unwrap_or("").into(),
                prefill: None,
                multiline: false,
                accepts_typed_answer: true,
                multi_select: ["multiSelect", "multi_select"]
                    .iter()
                    .find_map(|k| q.get(*k).and_then(Value::as_bool))
                    .unwrap_or(false),
                options: q
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|a| a.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|op| match op {
                        Value::String(s) => s.clone(),
                        other => other
                            .get("label")
                            .or_else(|| other.get("value"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                    })
                    .collect(),
            }
        })
        .collect()
}

pub(super) fn updated_input_with_answers(
    input: &Value,
    questions: &[UserInputQuestion],
    answers: &[UserInputAnswer],
) -> Value {
    let mut updated = match input {
        Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    let mut by_question = serde_json::Map::new();
    for q in questions {
        let labels: Vec<String> = answers
            .iter()
            .find(|a| a.question_id == q.id)
            .map(|a| a.labels.clone())
            .unwrap_or_default();
        let value = if q.multi_select {
            Value::Array(labels.into_iter().map(Value::String).collect())
        } else {
            Value::String(labels.into_iter().next().unwrap_or_default())
        };
        by_question.insert(q.question.clone(), value);
    }
    updated.insert("answers".into(), Value::Object(by_question));
    Value::Object(updated)
}

pub(super) fn flag_settings(request: &RunRequest) -> serde_json::Map<String, Value> {
    let mut settings = serde_json::Map::new();
    if option_is_on(&request.model_options, "fastMode") {
        settings.insert("fastMode".into(), Value::Bool(true));
    }
    if option_is_on(&request.model_options, "thinking") {
        settings.insert("alwaysThinkingEnabled".into(), Value::Bool(true));
    }
    if request.reasoning == Some(ReasoningLevel::Ultracode) {
        settings.insert("ultracode".into(), Value::Bool(true));
    }
    if let Some(tokens) = request.auto_compact_tokens {
        settings.insert("autoCompactEnabled".into(), Value::Bool(true));
        settings.insert("autoCompactWindow".into(), tokens.into());
    }
    settings
}
