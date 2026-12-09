use super::*;

pub(crate) enum BusOutcome {
    Continue,
    TurnIdle,
    TurnInterrupted,
    ConsumerGone,
}

pub(crate) struct BusContext<'a> {
    pub(crate) event: &'a Value,
    pub(crate) session_id: &'a str,
    pub(crate) server: &'a Server,
    pub(crate) dir: Option<&'a str>,
    pub(crate) event_tx: &'a EventSender,
    pub(crate) request_input: &'a Arc<RequestInput>,
    pub(crate) permission: PermissionMode,
    pub(crate) generation: u64,
    pub(crate) failure_tx: &'a mpsc::UnboundedSender<TurnFailure>,
    pub(crate) main_feed: &'a mut SessionFeed,
    pub(crate) children: &'a mut HashMap<String, ChildRun>,
    pub(crate) pending_spawns: &'a mut VecDeque<PendingSpawn>,
    pub(crate) unbound_children: &'a mut HashMap<String, String>,
    pub(crate) turn: &'a mut TurnState,
    pub(crate) pending_usage: &'a mut Option<AgentEvent>,
    pub(crate) context_windows: &'a HashMap<String, u64>,
    pub(crate) asked_questions: &'a mut HashMap<String, tokio::task::AbortHandle>,
}

pub(crate) async fn settle_children(
    children: &mut HashMap<String, ChildRun>,
    event_tx: &EventSender,
    status: DoneStatus,
) {
    for child in children.values_mut() {
        if child.done {
            continue;
        }
        child.done = true;
        send_final_event(
            event_tx,
            tag(
                &child.parent_tool_use_id,
                AgentEvent::Done {
                    status,
                    result: None,
                    error: None,
                    session_id: None,
                },
            ),
        )
        .await;
    }
}

pub(crate) fn owns_session(
    session: &str,
    session_id: &str,
    children: &HashMap<String, ChildRun>,
    unbound_children: &HashMap<String, String>,
) -> bool {
    session == session_id
        || children.get(session).is_some_and(|child| !child.done)
        || unbound_children.contains_key(session)
}

pub(crate) async fn handle_bus_event(context: BusContext<'_>) -> BusOutcome {
    let BusContext {
        event,
        session_id,
        server,
        dir,
        event_tx,
        request_input,
        permission,
        generation,
        failure_tx,
        main_feed,
        children,
        pending_spawns,
        unbound_children,
        turn,
        pending_usage,
        context_windows,
        asked_questions,
    } = context;
    // `/global/event` wraps the payload; a bare `/event` feed does not.
    let payload = event.get("payload").unwrap_or(event);
    let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "sync" || kind.is_empty() {
        return BusOutcome::Continue;
    }
    let properties = payload.get("properties").unwrap_or(&Value::Null);
    let event_session = properties
        .get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| {
            properties
                .get("info")
                .and_then(|info| info.get("sessionID").or_else(|| info.get("id")))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            properties
                .get("part")
                .and_then(|part| part.get("sessionID"))
                .and_then(Value::as_str)
        });

    if event_message(event).is_some_and(|message| main_feed.is_retired(message)) {
        return BusOutcome::Continue;
    }
    let is_ours = event_session == Some(session_id);
    if is_ours && kind == "session.interrupted" {
        return BusOutcome::TurnInterrupted;
    }
    let status = properties
        .get("status")
        .and_then(|status| status.get("type"))
        .and_then(Value::as_str);
    if is_ours && (kind == "session.idle" || (kind == "session.status" && status == Some("idle"))) {
        // One completion can arrive in both idle encodings; the second must not settle the next prompt.
        if turn.idle_ready || turn.error.is_some() {
            turn.idle_confirmations += 1;
            if turn.idle_confirmations >= 2 {
                return BusOutcome::TurnIdle;
            }
        }
        turn.status_poll = Some(tokio::time::Instant::now() + turn.status_backoff);
        return BusOutcome::Continue;
    }
    if is_ours && turn.active {
        turn.idle_confirmations = 0;
        turn.status_poll = None;
        turn.status_backoff = Duration::from_millis(100);
        turn.note_activity();
    }

    match kind {
        "session.status" if is_ours => {
            let status = properties.get("status").unwrap_or(&Value::Null);
            match status.get("type").and_then(Value::as_str) {
                Some("busy") => turn.idle_ready = true,
                Some("retry") => {
                    turn.idle_ready = true;
                    let attempt = status.get("attempt").and_then(Value::as_u64).unwrap_or(0);
                    let message = status
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| t!("provider error").to_string());
                    if attempt >= RETRY_ABORT_ATTEMPT && !turn.aborted_for_retry {
                        turn.aborted_for_retry = true;
                        turn.error = Some(
                            t!(
                                "the provider kept failing after {attempt} attempts: {message}",
                                attempt = attempt,
                                message = message
                            )
                            .to_string(),
                        );
                        let chip = t!(
                            "Giving up after {attempt} provider retries: {message}. {hint}",
                            attempt = attempt,
                            message = message,
                            hint = stall_hint()
                        )
                        .to_string();
                        if !send_event(event_tx, AgentEvent::Error { message: chip }).await {
                            return BusOutcome::ConsumerGone;
                        }
                        if let Err(error) = server.abort_session(session_id, dir).await {
                            tracing::debug!(target: "agent_harness::opencode", "abort after retries failed: {error}");
                        }
                    } else if attempt >= RETRY_REPORT_ATTEMPT && !turn.retry_reported {
                        turn.retry_reported = true;
                        let chip = t!(
                            "The provider is failing and opencode is retrying (attempt {attempt}): {message}",
                            attempt = attempt,
                            message = message
                        )
                        .to_string();
                        if !send_event(event_tx, AgentEvent::Error { message: chip }).await {
                            return BusOutcome::ConsumerGone;
                        }
                    }
                }
                _ => {}
            }
            BusOutcome::Continue
        }
        "session.error" | "session.warning" => {
            // An error without a session id is a global provider failure that still concerns us.
            if event_session.is_some() && !is_ours {
                return BusOutcome::Continue;
            }
            let error = properties.get("error").unwrap_or(&Value::Null);
            let name = error.get("name").and_then(Value::as_str).unwrap_or("");
            if name == "MessageAbortedError" {
                return BusOutcome::Continue;
            }
            let message = error
                .pointer("/data/message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if name.is_empty() {
                        "opencode reported an error".to_owned()
                    } else {
                        name.to_owned()
                    }
                });
            // opencode reports one failure twice, once bare and once with an exception prefix.
            let first_line = |text: &str| text.lines().next().unwrap_or(text).trim().to_owned();
            let line = first_line(&message);
            let duplicate = turn.error.as_deref().is_some_and(|previous| {
                let previous = first_line(previous);
                !line.is_empty() && (previous.contains(&line) || line.contains(&previous))
            });
            if kind == "session.error" {
                turn.error = Some(message.clone());
            }
            if !duplicate && !send_event(event_tx, AgentEvent::Error { message }).await {
                return BusOutcome::ConsumerGone;
            }
            BusOutcome::Continue
        }
        "session.updated" if is_ours => {
            let info = properties.get("info").unwrap_or(&Value::Null);
            let Some(title) = generated_title(info) else {
                return BusOutcome::Continue;
            };
            if main_feed.title.as_deref() == Some(title) {
                return BusOutcome::Continue;
            }
            main_feed.title = Some(title.to_owned());
            let event = AgentEvent::TitleChanged {
                title: title.to_owned(),
            };
            if !send_event(event_tx, event).await {
                return BusOutcome::ConsumerGone;
            }
            BusOutcome::Continue
        }
        "session.created" => {
            let info = properties.get("info").unwrap_or(&Value::Null);
            // Only direct children bind; a grandchild renders inside its own parent.
            if info.get("parentID").and_then(Value::as_str) != Some(session_id) {
                return BusOutcome::Continue;
            }
            let Some(child_id) = info.get("id").and_then(Value::as_str) else {
                return BusOutcome::Continue;
            };
            if children.contains_key(child_id) {
                return BusOutcome::Continue;
            }
            let title = info
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !bind_child(children, pending_spawns, child_id, title) {
                unbound_children.insert(child_id.to_owned(), title.to_owned());
            }
            BusOutcome::Continue
        }
        "message.updated" => {
            let info = properties.get("info").unwrap_or(&Value::Null);
            let (Some(session), Some(message), Some(role)) = (
                info.get("sessionID").and_then(Value::as_str),
                info.get("id").and_then(Value::as_str),
                info.get("role").and_then(Value::as_str),
            ) else {
                return BusOutcome::Continue;
            };
            if session == session_id {
                let is_new = !main_feed.message_is_assistant.contains_key(message);
                main_feed
                    .message_is_assistant
                    .entry(message.to_owned())
                    .or_insert(role == "assistant");
                if is_new
                    && role == "user"
                    && !send_event(
                        event_tx,
                        AgentEvent::PromptRecorded {
                            id: message.to_owned(),
                        },
                    )
                    .await
                {
                    return BusOutcome::ConsumerGone;
                }
                if role == "assistant"
                    && let Some(tokens) = info.get("tokens")
                {
                    if let Some(usage) = context_usage_event(info, context_windows)
                        && !send_event(event_tx, usage).await
                    {
                        return BusOutcome::ConsumerGone;
                    }
                    let input = tokens.get("input").and_then(Value::as_u64).unwrap_or(0);
                    let output = tokens.get("output").and_then(Value::as_u64).unwrap_or(0);
                    if input > 0 || output > 0 {
                        *pending_usage = Some(AgentEvent::Usage {
                            input_tokens: input,
                            output_tokens: output,
                        });
                    }
                }
                let events = replay_pending(main_feed, message, true, turn);
                return forward(event_tx, events).await;
            }
            if let Some(child) = children.get_mut(session) {
                child
                    .feed
                    .message_is_assistant
                    .entry(message.to_owned())
                    .or_insert(role == "assistant");
                // A new user message on a settled child is a steer resuming it.
                if role == "user" && child.done {
                    child.done = false;
                }
                let events = replay_pending(&mut child.feed, message, false, turn);
                let parent = child.parent_tool_use_id.clone();
                let tagged = events.into_iter().map(|ev| tag(&parent, ev)).collect();
                return forward(event_tx, tagged).await;
            }
            BusOutcome::Continue
        }
        "message.part.updated" => {
            let part = properties.get("part").unwrap_or(&Value::Null);
            let Some(session) = part.get("sessionID").and_then(Value::as_str) else {
                return BusOutcome::Continue;
            };
            if session == session_id {
                let mut events = part_snapshot_events(
                    main_feed,
                    part,
                    true,
                    Some((children, pending_spawns, unbound_children)),
                );
                mark_content(turn, &events);
                if let Some((child_session, failed)) = task_completion(part) {
                    let part_id = part.get("id").and_then(Value::as_str).unwrap_or("");
                    let child = if children.contains_key(&child_session) {
                        children.get_mut(&child_session)
                    } else {
                        children
                            .values_mut()
                            .find(|child| child.parent_tool_use_id == part_id)
                    };
                    if let Some(child) = child
                        && !child.done
                    {
                        child.done = true;
                        events.push(tag(
                            &child.parent_tool_use_id,
                            AgentEvent::Done {
                                status: if failed {
                                    DoneStatus::Errored
                                } else {
                                    DoneStatus::Completed
                                },
                                result: None,
                                error: None,
                                session_id: None,
                            },
                        ));
                    }
                }
                return forward(event_tx, events).await;
            }
            if let Some(child) = children.get_mut(session) {
                if child.done {
                    return BusOutcome::Continue;
                }
                let events = part_snapshot_events(&mut child.feed, part, false, None);
                let parent = child.parent_tool_use_id.clone();
                let tagged = events.into_iter().map(|ev| tag(&parent, ev)).collect();
                return forward(event_tx, tagged).await;
            }
            BusOutcome::Continue
        }
        "message.part.delta" => {
            let (Some(session), Some(part_id), Some(delta)) = (
                properties.get("sessionID").and_then(Value::as_str),
                properties.get("partID").and_then(Value::as_str),
                properties.get("delta").and_then(Value::as_str),
            ) else {
                return BusOutcome::Continue;
            };
            if properties.get("field").and_then(Value::as_str) != Some("text") {
                return BusOutcome::Continue;
            }
            if session == session_id {
                let events = part_delta_events(main_feed, properties, part_id, delta);
                mark_content(turn, &events);
                return forward(event_tx, events).await;
            }
            if let Some(child) = children.get_mut(session) {
                if child.done {
                    return BusOutcome::Continue;
                }
                let events = part_delta_events(&mut child.feed, properties, part_id, delta);
                let parent = child.parent_tool_use_id.clone();
                let tagged = events.into_iter().map(|ev| tag(&parent, ev)).collect();
                return forward(event_tx, tagged).await;
            }
            BusOutcome::Continue
        }
        "permission.asked" => {
            // The bus carries every session; never answer a request we don't own.
            let Some(session) = event_session
                .filter(|session| owns_session(session, session_id, children, unbound_children))
            else {
                return BusOutcome::Continue;
            };
            let Some(request_id) = properties.get("id").and_then(Value::as_str) else {
                return BusOutcome::Continue;
            };
            let server = server.handle();
            let session = session.to_owned();
            let request_id = request_id.to_owned();
            let directory = dir.map(str::to_owned);
            let failure_tx = failure_tx.clone();
            let kind = properties
                .get("permission")
                .or_else(|| properties.get("action"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if auto_approves(permission, kind) {
                tokio::spawn(async move {
                    answer_permission(
                        &server,
                        &session,
                        &request_id,
                        directory.as_deref(),
                        "once",
                        &failure_tx,
                        generation,
                    )
                    .await;
                });
                return BusOutcome::Continue;
            }
            let question = permission_question(properties);
            if !send_event(
                event_tx,
                AgentEvent::InputRequested {
                    request_id: request_id.clone(),
                    questions: vec![question.clone()],
                },
            )
            .await
            {
                return BusOutcome::ConsumerGone;
            }
            let answer = (request_input)(vec![question.clone()]);
            let event_tx = event_tx.clone();
            tokio::spawn(async move {
                // A dropped answer must deny, never allow.
                let answers = answer.await.unwrap_or_default();
                let allowed = answers.iter().any(|answer| {
                    answer.question_id == question.id
                        && answer.labels.iter().any(|label| {
                            label.eq_ignore_ascii_case(agent_harness::PERMISSION_ALLOW)
                        })
                });
                let reply = if allowed { "once" } else { "reject" };
                answer_permission(
                    &server,
                    &session,
                    &request_id,
                    directory.as_deref(),
                    reply,
                    &failure_tx,
                    generation,
                )
                .await;
                send_final_event(&event_tx, AgentEvent::InputResolved { request_id }).await;
            });
            BusOutcome::Continue
        }
        "question.asked" => {
            let Some(session) = event_session
                .filter(|session| owns_session(session, session_id, children, unbound_children))
            else {
                return BusOutcome::Continue;
            };
            let Some(request_id) = properties.get("id").and_then(Value::as_str) else {
                return BusOutcome::Continue;
            };
            let questions = map_questions(properties);
            if questions.is_empty() {
                return BusOutcome::Continue;
            }
            if !send_event(
                event_tx,
                AgentEvent::InputRequested {
                    request_id: request_id.to_owned(),
                    questions: questions.clone(),
                },
            )
            .await
            {
                return BusOutcome::ConsumerGone;
            }
            let answer = (request_input)(questions.clone());
            let server = server.handle();
            let session = session.to_owned();
            let directory = dir.map(str::to_owned);
            let request_id = request_id.to_owned();
            let request_key = request_id.clone();
            let event_tx = event_tx.clone();
            let waiting = tokio::spawn(async move {
                let directory = directory.as_deref();
                let replied = match answer.await {
                    Ok(answers) => {
                        server
                            .reply_question(&session, &request_id, directory, &questions, &answers)
                            .await
                    }
                    Err(_) => Err(HarnessError::Protocol("question dismissed".into())),
                };
                if let Err(error) = replied {
                    tracing::debug!(target: "agent_harness::opencode", "dismissing question {request_id}: {error}");
                    if let Err(error) = server
                        .reject_question(&session, &request_id, directory, None)
                        .await
                    {
                        tracing::debug!(target: "agent_harness::opencode", "question dismissal failed: {error}");
                    }
                }
                send_final_event(&event_tx, AgentEvent::InputResolved { request_id }).await;
            });
            asked_questions.insert(request_key, waiting.abort_handle());
            BusOutcome::Continue
        }
        "question.replied" | "question.rejected" => {
            let Some(waiting) = properties
                .get("requestID")
                .and_then(Value::as_str)
                .and_then(|request_id| asked_questions.remove(request_id))
            else {
                return BusOutcome::Continue;
            };
            waiting.abort();
            BusOutcome::Continue
        }
        "form.unsupported" => {
            let Some(session) = event_session
                .filter(|session| owns_session(session, session_id, children, unbound_children))
            else {
                return BusOutcome::Continue;
            };
            let Some(request_id) = properties.get("id").and_then(Value::as_str) else {
                return BusOutcome::Continue;
            };
            let server = server.handle();
            let session = session.to_owned();
            let directory = dir.map(str::to_owned);
            let request_id = request_id.to_owned();
            tokio::spawn(async move {
                if let Err(error) = server
                    .reject_question(
                        &session,
                        &request_id,
                        directory.as_deref(),
                        Some(UNSUPPORTED_FORM_MESSAGE),
                    )
                    .await
                {
                    tracing::debug!(target: "agent_harness::opencode", "form dismissal failed: {error}");
                }
            });
            BusOutcome::Continue
        }
        _ => BusOutcome::Continue,
    }
}

/// opencode waits on an unanswered request forever, so a failed reply must end the turn.
pub(crate) async fn answer_permission(
    server: &Server,
    session: &str,
    request_id: &str,
    directory: Option<&str>,
    reply: &str,
    failure_tx: &mpsc::UnboundedSender<TurnFailure>,
    generation: u64,
) {
    let mut result = server
        .reply_permission(session, request_id, directory, reply)
        .await;
    if result.is_err() {
        tokio::time::sleep(Duration::from_millis(250)).await;
        result = server
            .reply_permission(session, request_id, directory, reply)
            .await;
    }
    if let Err(error) = result {
        report_turn_failure(
            failure_tx,
            generation,
            t!(
                "Couldn't answer OpenCode's permission request: {error}",
                error = error
            )
            .to_string(),
        );
    }
}

pub(crate) async fn forward(event_tx: &EventSender, events: Vec<AgentEvent>) -> BusOutcome {
    for event in events {
        if event_tx.send(Ok(event)).await.is_err() {
            return BusOutcome::ConsumerGone;
        }
    }
    BusOutcome::Continue
}

pub(crate) fn mark_content(turn: &mut TurnState, events: &[AgentEvent]) {
    for event in events {
        match event {
            AgentEvent::ToolCall { id, .. } => {
                turn.open_tools.insert(id.clone());
            }
            AgentEvent::ToolResult { id, .. } => {
                turn.open_tools.remove(id);
            }
            _ => {}
        }
    }
    if turn.active
        && events.iter().any(|event| {
            matches!(
                event,
                AgentEvent::TextDelta { .. }
                    | AgentEvent::ReasoningDelta { .. }
                    | AgentEvent::ToolCall { .. }
            )
        })
    {
        turn.saw_content = true;
    }
}

pub(crate) fn replay_pending(
    feed: &mut SessionFeed,
    message: &str,
    is_main: bool,
    turn: &mut TurnState,
) -> Vec<AgentEvent> {
    let (held, kept): (Vec<Value>, Vec<Value>) = std::mem::take(&mut feed.parts_awaiting_role)
        .into_iter()
        .partition(|part| part.get("messageID").and_then(Value::as_str) == Some(message));
    feed.parts_awaiting_role = kept;
    let events: Vec<AgentEvent> = held
        .iter()
        .flat_map(|part| part_snapshot_events(feed, part, is_main, None))
        .collect();
    if is_main {
        mark_content(turn, &events);
    }
    events
}
