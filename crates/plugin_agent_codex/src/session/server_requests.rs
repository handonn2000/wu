use super::*;

/// Every request must get a reply or the app server stalls waiting for it.
pub(crate) fn permission_sandbox(permission: PermissionMode) -> agent_harness::SandboxLevel {
    match permission {
        PermissionMode::ReadOnly => agent_harness::SandboxLevel::ReadOnly,
        PermissionMode::FullAccess => agent_harness::SandboxLevel::DangerFullAccess,
        _ => agent_harness::SandboxLevel::WorkspaceWrite,
    }
}

pub(crate) fn handle_server_request(
    client: &RpcClient,
    id: Value,
    method: &str,
    params: &Value,
    skip_prompts: bool,
    request_input: &Arc<RequestInputFn>,
) -> Option<tokio::task::AbortHandle> {
    // A content question, so never auto-approved.
    if method == "item/tool/requestUserInput" {
        let questions = user_input_questions(params);
        if questions.is_empty() {
            client.respond(&id, json!({ "answers": {} }));
            return None;
        }
        let client = client.clone();
        let request_input = Arc::clone(request_input);
        let task = tokio::spawn(async move {
            let asked: Vec<UserInputQuestion> = questions.iter().map(|(_, q)| q.clone()).collect();
            let answers = (request_input)(asked).await.unwrap_or_default();
            let mut by_id = serde_json::Map::new();
            for (wire_id, q) in &questions {
                let labels: Vec<Value> = answers
                    .iter()
                    .find(|a| a.question_id == q.id)
                    .map(|a| a.labels.iter().cloned().map(Value::String).collect())
                    .unwrap_or_default();
                by_id.insert(wire_id.clone(), json!({ "answers": labels }));
            }
            client.respond(&id, json!({ "answers": by_id }));
        });
        return Some(task.abort_handle());
    }
    if method == "mcpServer/elicitation/request" {
        let Some((question, replies)) = elicitation_question(params) else {
            client.respond(&id, json!({ "action": "decline" }));
            return None;
        };
        let client = client.clone();
        let request_input = Arc::clone(request_input);
        let task = tokio::spawn(async move {
            let answers = (request_input)(vec![question.clone()])
                .await
                .unwrap_or_default();
            let reply = answers
                .iter()
                .filter(|answer| answer.question_id == question.id)
                .flat_map(|answer| &answer.labels)
                .find_map(|label| {
                    replies
                        .iter()
                        .find(|(choice, _)| choice.eq_ignore_ascii_case(label))
                        .map(|(_, reply)| reply.clone())
                })
                .unwrap_or_else(|| json!({ "action": "decline" }));
            client.respond(&id, reply);
        });
        return Some(task.abort_handle());
    }
    if method == "item/permissions/requestApproval" {
        let granted = json!({
            "permissions": params.get("permissions").cloned().unwrap_or_else(|| json!({})),
            "scope": "turn",
        });
        if skip_prompts {
            client.respond(&id, granted);
            return None;
        }
        let question = permissions_question(params);
        let client = client.clone();
        let request_input = Arc::clone(request_input);
        let task = tokio::spawn(async move {
            let answers = (request_input)(vec![question.clone()])
                .await
                .unwrap_or_default();
            let allow = answers.iter().any(|a| {
                a.question_id == question.id
                    && a.labels
                        .iter()
                        .any(|l| l.eq_ignore_ascii_case(agent_harness::PERMISSION_ALLOW))
            });
            client.respond(
                &id,
                if allow {
                    granted
                } else {
                    json!({ "permissions": {} })
                },
            );
        });
        return Some(task.abort_handle());
    }
    let is_approval = matches!(
        method,
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
    );
    if !is_approval {
        tracing::debug!(
            target: "agent_harness::codex",
            "unhandled server request: {method}"
        );
        client.respond_error(&id, -32601, &format!("unsupported method: {method}"));
        return None;
    }
    if skip_prompts {
        client.respond(&id, json!({ "decision": "accept" }));
        return None;
    }

    let question = approval_question(method, params);
    let client = client.clone();
    let request_input = Arc::clone(request_input);
    let task = tokio::spawn(async move {
        let answers = (request_input)(vec![question.clone()])
            .await
            .unwrap_or_default();
        let accept = answers.iter().any(|a| {
            a.question_id == question.id
                && a.labels
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(agent_harness::PERMISSION_ALLOW))
        });
        client.respond(
            &id,
            json!({ "decision": if accept { "accept" } else { "decline" } }),
        );
    });
    Some(task.abort_handle())
}

/// Answers must be keyed by the wire id, not the generated question id.
pub(crate) fn user_input_questions(params: &Value) -> Vec<(String, UserInputQuestion)> {
    params
        .get("questions")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .enumerate()
        .map(|(ix, q)| {
            let field = |keys: [&str; 3]| {
                keys.iter()
                    .find_map(|k| q.get(*k).and_then(Value::as_str))
                    .unwrap_or("")
                    .to_owned()
            };
            let wire_id = {
                let id = field(["id", "questionId", "question_id"]);
                if id.is_empty() { format!("q{ix}") } else { id }
            };
            let question = UserInputQuestion {
                id: new_message_id(),
                header: {
                    let h = field(["header", "title", "label"]);
                    if h.is_empty() {
                        t!("Codex question").to_string()
                    } else {
                        h
                    }
                },
                question: field(["question", "prompt", "text"]),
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
                prefill: None,
                multiline: false,
                accepts_typed_answer: true,
                multi_select: ["multiSelect", "multi_select"]
                    .iter()
                    .find_map(|k| q.get(*k).and_then(Value::as_bool))
                    .unwrap_or(false),
            };
            (wire_id, question)
        })
        .collect()
}

/// Forms and links are declined because the chat can't show them.
pub(crate) fn elicitation_question(
    params: &Value,
) -> Option<(UserInputQuestion, Vec<(String, Value)>)> {
    if params.get("mode").and_then(Value::as_str) != Some("form") {
        return None;
    }
    let has_fields = params
        .pointer("/requestedSchema/properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| !properties.is_empty());
    if has_fields {
        return None;
    }
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.trim().is_empty())?;
    let meta = params.get("_meta");
    let header = meta
        .and_then(|meta| meta.get("connector_name"))
        .or_else(|| params.get("serverName"))
        .and_then(Value::as_str)
        .unwrap_or("Codex")
        .to_owned();
    let persist: Vec<&str> = meta
        .and_then(|meta| meta.get("persist"))
        .and_then(Value::as_array)
        .map(|choices| choices.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let accept = |persist: Option<&str>| match persist {
        Some(persist) => {
            json!({ "action": "accept", "content": {}, "_meta": { "persist": persist } })
        }
        None => json!({ "action": "accept", "content": {} }),
    };
    let mut replies = vec![(t!("Allow").to_string(), accept(None))];
    if persist.contains(&"session") {
        replies.push((
            t!("Allow for this chat").to_string(),
            accept(Some("session")),
        ));
    }
    if persist.contains(&"always") {
        replies.push((t!("Always allow").to_string(), accept(Some("always"))));
    }
    replies.push((t!("Deny").to_string(), json!({ "action": "decline" })));
    let question = UserInputQuestion {
        id: new_message_id(),
        header,
        question: message.to_owned(),
        options: replies.iter().map(|(choice, _)| choice.clone()).collect(),
        prefill: None,
        multiline: false,
        accepts_typed_answer: false,
        multi_select: false,
    };
    Some((question, replies))
}

pub(crate) fn permissions_question(params: &Value) -> UserInputQuestion {
    let permissions = params.get("permissions");
    let mut wants = Vec::new();
    if permissions
        .and_then(|permissions| permissions.pointer("/network/enabled"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        wants.push(t!("network access"));
    }
    let wants_network = !wants.is_empty();
    let file_system = permissions.and_then(|permissions| permissions.get("fileSystem"));
    let paths_for = |key: &str| -> String {
        file_system
            .and_then(|file_system| file_system.get(key))
            .and_then(Value::as_array)
            .map(|paths| paths.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default()
            .join(", ")
    };
    let read_paths = paths_for("read");
    if !read_paths.is_empty() {
        wants.push(t!("read access to {paths}", paths = read_paths));
    }
    let write_paths = paths_for("write");
    if !write_paths.is_empty() {
        wants.push(t!("write access to {paths}", paths = write_paths));
    }
    let has_entries = file_system
        .and_then(|file_system| file_system.get("entries"))
        .and_then(Value::as_array)
        .is_some_and(|entries| !entries.is_empty());
    if has_entries && (wants.is_empty() || wants_network && wants.len() == 1) {
        wants.push(t!("more file access"));
    }
    let mut question = match wants
        .into_iter()
        .reduce(|first, second| t!("{first} and {second}", first = first, second = second))
    {
        None => t!("Codex wants more access. Allow it?").to_string(),
        Some(access) => t!("Codex wants {access}. Allow it?", access = access).to_string(),
    };
    if let Some(reason) = params
        .get("reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.trim().is_empty())
    {
        question = format!("{question}\n\n{reason}");
    }
    UserInputQuestion {
        id: new_message_id(),
        header: agent_harness::PERMISSION_HEADER.to_owned(),
        question,
        options: vec![
            agent_harness::PERMISSION_ALLOW.into(),
            agent_harness::PERMISSION_DENY.into(),
        ],
        prefill: None,
        multiline: false,
        accepts_typed_answer: false,
        multi_select: false,
    }
}

pub(crate) fn approval_question(method: &str, params: &Value) -> UserInputQuestion {
    let (header, question) = if method.contains("commandExecution") {
        let command = match params.get("command") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        };
        (
            agent_harness::PERMISSION_HEADER.to_owned(),
            if command.is_empty() {
                t!("Codex wants to run a command. Allow it?").to_string()
            } else {
                t!(
                    "Codex wants to run `{command}`. Allow it?",
                    command = command
                )
                .to_string()
            },
        )
    } else {
        let paths: Vec<&str> = params
            .get("changes")
            .and_then(Value::as_array)
            .map(|a| a.as_slice())
            .unwrap_or_default()
            .iter()
            .filter_map(|c| c.get("path").and_then(Value::as_str))
            .collect();
        (
            agent_harness::PERMISSION_HEADER.to_owned(),
            if paths.is_empty() {
                t!("Codex wants to modify files. Allow it?").to_string()
            } else {
                t!(
                    "Codex wants to modify {paths}. Allow it?",
                    paths = paths.join(", ")
                )
                .to_string()
            },
        )
    };
    UserInputQuestion {
        id: new_message_id(),
        header,
        question,
        options: vec![
            agent_harness::PERMISSION_ALLOW.into(),
            agent_harness::PERMISSION_DENY.into(),
        ],
        prefill: None,
        multiline: false,
        accepts_typed_answer: false,
        multi_select: false,
    }
}
