use super::*;
use serde_json::json;

async fn answer_to(
    raw: Value,
    request_input: &Arc<RequestInputFn>,
    stdin_tx: &mpsc::UnboundedSender<StdinMsg>,
    stdin_rx: &mut mpsc::UnboundedReceiver<StdinMsg>,
) -> Value {
    let request: ControlRequestFrame = serde_json::from_value(raw).unwrap();
    handle_control_request(request, false, request_input, stdin_tx);
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), stdin_rx.recv());
    match reply.await {
        Ok(Some(StdinMsg::Line(line))) => serde_json::from_str(&line).unwrap(),
        _ => panic!("the request was never answered"),
    }
}

#[test]
fn unreadable_control_requests_still_yield_their_id() {
    let broken = r#"{"type":"control_request","request_id":"r9","request":{"subtype":"can_use_tool","tool_name":null}}"#;
    assert!(wire::parse_frame(broken).is_err());
    assert_eq!(
        wire::unreadable_control_request_id(broken).as_deref(),
        Some("r9")
    );
    assert_eq!(
        wire::unreadable_control_request_id(r#"{"type":"assistant","request_id":"x"}"#),
        None
    );
}

#[tokio::test]
async fn every_control_request_gets_an_answer() {
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel();
    let asked = Arc::new(std::sync::Mutex::new(Vec::<UserInputQuestion>::new()));
    let request_input: Arc<RequestInputFn> = Arc::new(Box::new({
        let asked = asked.clone();
        move |questions: Vec<UserInputQuestion>| {
            let (answer_tx, answer_rx) = tokio::sync::oneshot::channel();
            let answers = questions
                .iter()
                .map(|question| UserInputAnswer {
                    question_id: question.id.clone(),
                    labels: vec![PERMISSION_ALLOW.into()],
                })
                .collect();
            asked.lock().unwrap().extend(questions);
            answer_tx.send(answers).ok();
            answer_rx
        }
    }));
    let mut answer =
        async |raw: Value| answer_to(raw, &request_input, &stdin_tx, &mut stdin_rx).await;

    let unknown =
        answer(json!({"request_id": "r1", "request": {"subtype": "hook_callback"}})).await;
    assert_eq!(unknown["response"]["subtype"], "error");
    assert_eq!(unknown["response"]["request_id"], "r1");

    let confirm = answer(json!({"request_id": "r2", "request": {
        "subtype": "elicitation",
        "mcp_server_name": "claude-in-chrome",
        "message": "Allow Claude to use example.com?",
        "mode": "form",
        "requested_schema": {"type": "object", "properties": {}},
    }}))
    .await;
    assert_eq!(confirm["response"]["request_id"], "r2");
    assert_eq!(
        confirm["response"]["response"],
        json!({"action": "accept", "content": {}})
    );

    let link = answer(json!({"request_id": "r3", "request": {
        "subtype": "elicitation",
        "mcp_server_name": "linear",
        "message": "Sign in to continue",
        "mode": "url",
        "url": "https://example.com/auth",
    }}))
    .await;
    assert_eq!(link["response"]["response"], json!({"action": "decline"}));

    let form = answer(json!({"request_id": "r4", "request": {
        "subtype": "elicitation",
        "mcp_server_name": "notes",
        "message": "Pick a folder",
        "requested_schema": {"type": "object", "properties": {"folder": {"type": "string"}}},
    }}))
    .await;
    assert_eq!(form["response"]["response"], json!({"action": "decline"}));

    let odd = answer(json!({"request_id": "r5", "request": {
        "subtype": "elicitation",
        "mcp_server_name": null,
        "message": "Continue?",
        "mode": 7,
    }}))
    .await;
    assert_eq!(odd["response"]["response"], json!({"action": "decline"}));

    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1, "only the plain confirmation is shown");
    assert_eq!(asked[0].header, "claude-in-chrome");
    assert_eq!(asked[0].question, "Allow Claude to use example.com?");
}

#[test]
fn auto_compact_limit_turns_on_claude_auto_compaction_at_that_window() {
    let mut request = RunRequest {
        prompt: "hi".into(),
        model: None,
        reasoning: None,
        model_options: serde_json::Map::new(),
        cwd: String::new(),
        permission: PermissionMode::FullAccess,
        resume: None,
        fork: None,
        attachments: Vec::new(),
        skills: Vec::new(),
        auto_compact_tokens: None,
        agent_options: Default::default(),
        drop_prompt: None,
        ephemeral: false,
    };
    assert!(flag_settings(&request).is_empty());
    request.auto_compact_tokens = Some(150_000);
    assert_eq!(
        Value::Object(flag_settings(&request)),
        json!({ "autoCompactEnabled": true, "autoCompactWindow": 150_000 })
    );
}

#[test]
fn claude_child_does_not_inherit_api_credentials() {
    let command = claude_command(std::path::Path::new("claude"));
    let environment: std::collections::HashMap<_, _> = command.as_std().get_envs().collect();
    for name in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
        assert_eq!(environment.get(std::ffi::OsStr::new(name)), Some(&None));
    }
}

#[test]
fn chrome_is_connected_only_when_asked() {
    let mut request = RunRequest {
        prompt: "hi".into(),
        model: None,
        reasoning: None,
        model_options: serde_json::Map::new(),
        cwd: String::new(),
        permission: PermissionMode::FullAccess,
        resume: None,
        fork: None,
        attachments: Vec::new(),
        skills: Vec::new(),
        auto_compact_tokens: None,
        agent_options: serde_json::Map::from_iter([(
            CLAUDE_IN_CHROME_OPTION.to_string(),
            serde_json::Value::Bool(true),
        )]),
        drop_prompt: None,
        ephemeral: false,
    };
    let harness = ClaudeHarness::new();
    let args = |request: &RunRequest| -> Vec<String> {
        harness
            .build_command(&PathBuf::from("claude"), request, None)
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    };
    let with_chrome = args(&request);
    assert!(with_chrome.contains(&"--chrome".to_string()));
    assert!(!with_chrome.contains(&"--no-chrome".to_string()));
    request.agent_options.remove(CLAUDE_IN_CHROME_OPTION);
    let without_chrome = args(&request);
    assert!(without_chrome.contains(&"--no-chrome".to_string()));
    assert!(!without_chrome.contains(&"--chrome".to_string()));
}

#[test]
fn ephemeral_runs_keep_no_saved_session() {
    let mut request = RunRequest {
        prompt: "hi".into(),
        model: None,
        reasoning: None,
        model_options: serde_json::Map::new(),
        cwd: String::new(),
        permission: PermissionMode::Ask,
        resume: None,
        fork: None,
        attachments: Vec::new(),
        skills: Vec::new(),
        auto_compact_tokens: None,
        agent_options: Default::default(),
        drop_prompt: None,
        ephemeral: false,
    };
    let harness = ClaudeHarness::new();
    let persists = |request: &RunRequest| {
        !harness
            .build_command(&PathBuf::from("claude"), request, None)
            .as_std()
            .get_args()
            .any(|arg| arg == "--no-session-persistence")
    };
    assert!(persists(&request));
    request.ephemeral = true;
    assert!(!persists(&request));
}

#[test]
fn commands_the_user_or_project_define_are_never_treated_as_hidden() {
    let config = tempfile::tempdir().expect("config directory");
    let workspace = tempfile::tempdir().expect("workspace directory");
    let project = workspace.path().join("app");
    let write = |path: std::path::PathBuf| {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, "body").expect("write file");
    };
    write(config.path().join("commands/usage.md"));
    write(workspace.path().join(".claude/commands/team/status.md"));
    write(project.join(".claude/skills/memory/SKILL.md"));
    write(project.join(".claude/skills/context/notes.md"));
    write(project.join(".claude/commands/model.txt"));

    let names = defined_command_names(&project, config.path());
    for name in ["usage", "status", "memory"] {
        assert!(names.contains(name), "{name}");
    }
    for name in ["context", "model", "notes"] {
        assert!(!names.contains(name), "{name}");
    }
}

#[test]
fn picked_skills_become_an_instruction_to_use_them() {
    let skill = |name: &str| SkillRef {
        name: name.into(),
        path: format!("claude-skill:{name}"),
    };
    assert_eq!(with_skills("no skills", &[]), "no skills");
    assert_eq!(
        with_skills(
            "$review and $docs",
            &[skill("review"), skill("docs"), skill("review")]
        ),
        "$review and $docs\n\nBefore you start, use these skills with the `Skill` tool: `review`, `docs`."
    );
}

#[test]
fn skills_from_projects_users_and_plugins_are_recognized() {
    let config = tempfile::tempdir().expect("config directory");
    let project = tempfile::tempdir().expect("project directory");
    let write = |path: std::path::PathBuf| {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
        std::fs::write(path, "body").expect("write file");
    };
    write(project.path().join(".claude/skills/deploy/SKILL.md"));
    write(project.path().join(".claude/commands/status.md"));
    write(config.path().join("skills/notes/SKILL.md"));
    write(
        config
            .path()
            .join("plugins/synced/abc/marketing/skills/seo-audit/SKILL.md"),
    );
    write(
        config
            .path()
            .join("plugins/cache/market/review/1.0.0/skills/check/SKILL.md"),
    );
    write(
        config
            .path()
            .join("plugins/cache/market/review/1.0.0/commands/ship.md"),
    );

    let skills = defined_skill_names(project.path(), config.path());
    for name in ["deploy", "notes", "marketing:seo-audit", "review:check"] {
        assert!(skills.contains(name), "{name}");
    }
    for name in ["status", "review:ship", "seo-audit"] {
        assert!(!skills.contains(name), "{name}");
    }
}

#[test]
fn each_permission_mode_maps_to_its_cli_flags() {
    assert_eq!(
        permission_args(PermissionMode::Auto),
        ["--permission-mode", "auto"]
    );
    assert_eq!(
        permission_args(PermissionMode::Ask),
        ["--permission-mode", "default"]
    );
    assert_eq!(
        permission_args(PermissionMode::AcceptEdits),
        ["--permission-mode", "acceptEdits"]
    );
    assert_eq!(
        permission_args(PermissionMode::DontAsk),
        ["--permission-mode", "dontAsk"]
    );
    assert_eq!(
        permission_args(PermissionMode::FullAccess),
        [
            "--permission-mode",
            "bypassPermissions",
            "--dangerously-skip-permissions"
        ]
    );
    assert_eq!(
        permission_args(PermissionMode::ReadOnly),
        ["--permission-mode", "auto"],
        "Codex-only modes fall back to auto"
    );
}

#[test]
fn live_mode_changes_match_the_launch_flags() {
    for mode in [
        PermissionMode::Auto,
        PermissionMode::Ask,
        PermissionMode::AcceptEdits,
        PermissionMode::DontAsk,
        PermissionMode::FullAccess,
        PermissionMode::ReadOnly,
        PermissionMode::ApproveForMe,
    ] {
        assert_eq!(
            permission_args(mode)[1],
            permission_mode_name(mode),
            "{mode:?}"
        );
    }
    assert_eq!(
        live_permission_mode_name(PermissionMode::FullAccess, true),
        "bypassPermissions"
    );
    assert_eq!(
        live_permission_mode_name(PermissionMode::FullAccess, false),
        "default"
    );
}

#[test]
fn parses_questions_tolerantly() {
    let input = json!({
        "questions": [
            {
                "header": "Choice",
                "question": "Pick one",
                "options": ["A", {"label": "B", "description": "second"}],
                "multiSelect": false
            },
            { "title": "Alt", "prompt": "Pick many", "multi_select": true }
        ]
    });
    let qs = parse_questions(&input);
    assert_eq!(qs.len(), 2);
    assert_eq!(qs[0].header, "Choice");
    assert_eq!(qs[0].options, vec!["A".to_string(), "B".to_string()]);
    assert!(!qs[0].multi_select);
    assert_eq!(qs[1].header, "Alt");
    assert_eq!(qs[1].question, "Pick many");
    assert!(qs[1].multi_select);
}

#[test]
fn answers_key_by_question_text() {
    let input =
        json!({"questions": [{"header": "H", "question": "Pick one", "options": ["A", "B"]}]});
    let qs = parse_questions(&input);
    let answers = vec![UserInputAnswer {
        question_id: qs[0].id.clone(),
        labels: vec!["B".into()],
    }];
    let updated = updated_input_with_answers(&input, &qs, &answers);
    assert_eq!(updated["answers"]["Pick one"], json!("B"));
    assert!(updated["questions"].is_array());
}
