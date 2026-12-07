use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use collections::HashMap;
use futures::StreamExt as _;
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    AgentLoop, AgentMiddleware, AgentProfileId, CancellationToken, ChatListPrefs, ChatSort,
    DoneStatus, HarnessError, MiddlewareDecision, PermissionMode, ReasoningLevel, RunControls,
    RunRequest, RunSettings, SavedMessage, SavedPrompt, SavedSubagent, SavedTranscript,
    SerializedEntry, SessionDelta, SessionEnvironment, SessionFilter, SessionMetadata,
    SessionStorageBackend, TranscriptPayload, TurnEnvelope,
};

struct AbortingMiddleware {
    reason: &'static str,
}

#[async_trait]
impl AgentMiddleware for AbortingMiddleware {
    async fn on_pre_turn(
        &self,
        _turn: &mut TurnEnvelope,
    ) -> std::result::Result<MiddlewareDecision, HarnessError> {
        Ok(MiddlewareDecision::Abort {
            reason: self.reason.to_owned(),
        })
    }
}

fn test_run_controls() -> RunControls {
    let (_steer_tx, steer_rx) = mpsc::channel(8);
    let (_perm_tx, perm_rx) = watch::channel(PermissionMode::Auto);
    RunControls {
        request_input: Box::new(|_| {
            let (_tx, rx) = oneshot::channel();
            rx
        }),
        steering: steer_rx,
        interrupt: CancellationToken::new(),
        permission: perm_rx,
    }
}

fn test_run_request(prompt: &str) -> RunRequest {
    RunRequest {
        prompt: prompt.to_owned(),
        model: None,
        reasoning: None,
        model_options: serde_json::Map::new(),
        cwd: "/tmp".to_owned(),
        permission: PermissionMode::Auto,
        resume: None,
        fork: None,
        attachments: Vec::new(),
        skills: Vec::new(),
        auto_compact_tokens: None,
        agent_options: Default::default(),
        drop_prompt: None,
        ephemeral: false,
    }
}

/// Shared contract suite verifying [`AgentLoop`] invariants across external CLI and native loops.
pub async fn assert_agent_loop_contract(
    agent_loop: &dyn AgentLoop,
    profile_id: AgentProfileId,
    prompt: &str,
) -> Result<()> {
    ensure!(
        !agent_loop.loop_id().trim().is_empty(),
        "loop_id must not be empty"
    );
    let _capabilities = agent_loop.capabilities();

    let abort_env = Arc::new(SessionEnvironment::new(vec![Arc::new(
        AbortingMiddleware {
            reason: "blocked by pre-turn contract check",
        },
    )]));
    let aborted = agent_loop
        .execute_run(
            profile_id.clone(),
            test_run_request(prompt),
            abort_env,
            test_run_controls(),
        )
        .await;
    match aborted {
        Err(HarnessError::Protocol(reason)) => {
            ensure!(
                reason.contains("blocked by pre-turn contract check"),
                "unexpected abort error: {reason}"
            );
        }
        Err(other) => anyhow::bail!("expected Protocol abort, got {other}"),
        Ok(_) => anyhow::bail!("expected pre-turn middleware abort to prevent run start"),
    }

    let mut stream = agent_loop
        .execute_run(
            profile_id,
            test_run_request(prompt),
            Arc::new(SessionEnvironment::default()),
            test_run_controls(),
        )
        .await
        .context("execute_run with default environment failed")?;
    while let Some(item) = stream.next().await {
        item.context("agent loop emitted stream error during contract run")?;
    }
    Ok(())
}

/// Shared contract suite verifying [`SessionStorageBackend`] invariants across file and SQLite backends.
pub async fn assert_session_storage_contract(backend: &dyn SessionStorageBackend) -> Result<()> {
    ensure!(
        !backend.backend_id().trim().is_empty(),
        "backend_id must not be empty"
    );
    ensure!(
        backend
            .list_sessions(SessionFilter::default())
            .await?
            .is_empty(),
        "fresh storage must list zero sessions"
    );
    ensure!(
        backend.load_transcript("missing-session").await? == SavedTranscript::EntriesOnly(vec![]),
        "missing transcript must resolve to empty EntriesOnly"
    );

    let root_alpha = PathBuf::from("/workspace/alpha");
    let root_beta = PathBuf::from("/workspace/beta");

    let mut first = SessionMetadata::new(
        AgentProfileId::new_static("test.agent-alpha"),
        root_alpha.clone(),
        RunSettings {
            model: Some("sonnet".into()),
            reasoning: Some(ReasoningLevel::Medium),
            options: serde_json::Map::new(),
            permission: PermissionMode::Auto,
        },
    );
    first.id = "session-alpha".into();
    first.title = "Alpha chat".into();
    first.created_at = 1_700_000_000;
    first.updated_at = 1_700_000_010;

    let first_transcript = SavedTranscript::Current {
        entries: vec![
            SerializedEntry::User {
                text: "Explain phase 4".into(),
                at: 1_700_000_001,
                attachments: Vec::new(),
                skills: Vec::new(),
                undelivered: false,
            },
            SerializedEntry::Assistant {
                text: "Storage and loop seams.".into(),
                at: 1_700_000_005,
            },
        ],
        subagents: vec![SavedSubagent {
            id: "sub-1".into(),
            entries: vec![SerializedEntry::Thinking {
                text: "checking".into(),
            }],
            status: Some(DoneStatus::Completed),
        }],
        queue: vec![SavedPrompt {
            text: "queued follow-up".into(),
            attachments: Vec::new(),
            skills: Vec::new(),
        }],
    };
    backend
        .append_or_save(
            &first,
            SessionDelta {
                save_metadata: true,
                transcript: Some(TranscriptPayload::Structured(first_transcript.clone())),
            },
        )
        .await?;

    let mut second = SessionMetadata::new(
        AgentProfileId::new_static("test.agent-beta"),
        root_beta.clone(),
        RunSettings {
            model: Some("gpt-5".into()),
            reasoning: Some(ReasoningLevel::High),
            options: serde_json::Map::new(),
            permission: PermissionMode::FullAccess,
        },
    );
    second.id = "session-beta".into();
    second.title = "Beta chat".into();
    second.created_at = 1_700_000_020;
    second.updated_at = 1_700_000_030;

    let second_transcript = SavedTranscript::Current {
        entries: vec![SerializedEntry::Notice {
            text: "Encoded raw".into(),
            is_error: false,
        }],
        subagents: Vec::new(),
        queue: Vec::new(),
    };
    let encoded_bytes: Arc<[u8]> = serde_json::to_vec(&second_transcript)?.into();
    backend
        .append_or_save(
            &second,
            SessionDelta {
                save_metadata: true,
                transcript: Some(TranscriptPayload::EncodedJson(encoded_bytes)),
            },
        )
        .await?;

    let all = backend.list_sessions(SessionFilter::default()).await?;
    let ids: Vec<&str> = all.iter().map(|meta| meta.id.as_str()).collect();
    ensure!(
        ids == ["session-beta", "session-alpha"],
        "sessions must sort newest updated_at first, got {ids:?}"
    );

    let alpha_only = backend
        .list_sessions(SessionFilter {
            project_roots: Some(vec![root_alpha.clone()]),
            profile_id: None,
        })
        .await?;
    ensure!(
        alpha_only.len() == 1 && alpha_only.first().map(|m| m.id.as_str()) == Some("session-alpha"),
        "project_roots filter failed"
    );

    let codex_only = backend
        .list_sessions(SessionFilter {
            project_roots: None,
            profile_id: Some(AgentProfileId::new_static("test.agent-beta")),
        })
        .await?;
    ensure!(
        codex_only.len() == 1 && codex_only.first().map(|m| m.id.as_str()) == Some("session-beta"),
        "profile_id filter failed"
    );

    ensure!(
        backend.load_transcript("session-alpha").await? == first_transcript,
        "structured transcript did not round-trip"
    );
    ensure!(
        backend.load_transcript("session-beta").await? == second_transcript,
        "encoded json transcript did not round-trip"
    );

    first.title = "Alpha renamed".into();
    first.pinned = true;
    first.updated_at = 1_700_000_050;
    backend
        .append_or_save(&first, SessionDelta::metadata_only())
        .await?;
    ensure!(
        backend.load_transcript("session-alpha").await? == first_transcript,
        "metadata-only update must preserve existing transcript"
    );
    let updated_all = backend.list_sessions(SessionFilter::default()).await?;
    ensure!(
        updated_all
            .first()
            .map(|m| (m.id.as_str(), m.title.as_str(), m.pinned))
            == Some(("session-alpha", "Alpha renamed", true)),
        "metadata update did not persist or resort"
    );

    let mut defaults = HashMap::default();
    defaults.insert(
        AgentProfileId::new_static("test.agent-alpha"),
        RunSettings {
            model: Some("opus".into()),
            reasoning: Some(ReasoningLevel::High),
            options: serde_json::Map::new(),
            permission: PermissionMode::AcceptEdits,
        },
    );
    backend.save_defaults(&defaults).await?;
    ensure!(
        backend.load_defaults().await? == Some(defaults),
        "defaults did not round-trip"
    );

    let prefs = ChatListPrefs {
        all_projects: true,
        group_by_project: true,
        sort: ChatSort::Created,
        compact_rows: true,
        collapsed_sections: vec!["pinned".into()],
        favorite_models: vec!["Claude Code:opus".into()],
        dictation_device: None,
        legacy_saved_messages: Vec::new(),
    };
    backend.save_list_prefs(&prefs).await?;
    ensure!(
        backend.load_list_prefs().await? == Some(prefs),
        "list_prefs did not round-trip"
    );

    let saved_messages = vec![SavedMessage {
        chat_id: "session-alpha".into(),
        entry: 1,
        text: "Storage and loop seams.".into(),
        from_agent: true,
        saved_at: 1_700_000_060,
    }];
    backend.save_saved_messages(&saved_messages).await?;
    ensure!(
        backend.load_saved_messages().await? == Some(saved_messages),
        "saved_messages did not round-trip"
    );

    backend.delete_session("session-alpha").await?;
    backend.delete_session("session-alpha").await?;
    let remaining = backend.list_sessions(SessionFilter::default()).await?;
    ensure!(
        remaining.len() == 1 && remaining.first().map(|m| m.id.as_str()) == Some("session-beta"),
        "delete_session must remove target and preserve remaining sessions"
    );
    ensure!(
        backend.load_transcript("session-alpha").await? == SavedTranscript::EntriesOnly(vec![]),
        "delete_session must remove transcript"
    );

    Ok(())
}
