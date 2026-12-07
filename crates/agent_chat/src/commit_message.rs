use std::{path::PathBuf, sync::Arc};

use agent_harness::{
    AgentEvent, AgentProfileId, CancellationToken, CommitMessageConfig, DoneStatus, Harness, Model,
    RunControls, RunRequest, SmallModelHint,
};
use anyhow::{Result, anyhow};
use futures::StreamExt as _;
use gpui::{App, AppContext as _, Entity, SharedString, Task, Window};
use i18n::t;
use language::LanguageRegistry;
use settings::Settings as _;
use ui::{ContextMenu, IconPosition};

use crate::{AgentChatSettings, session::AgentStore};

pub fn generate_commit_message(
    prompt: String,
    cwd: PathBuf,
    languages: Arc<LanguageRegistry>,
    cx: &mut App,
) -> Task<Result<String>> {
    let store = AgentStore::global(languages, cx);
    let settings = AgentChatSettings::get_global(cx);
    let chosen = settings.commit_message.agent.clone();
    let chosen_model = settings.commit_message.model.clone();
    let registry = agent_spi::agent_registry(cx);
    let kinds = match &chosen {
        Some(kind) => vec![kind.clone()],
        None => settings.visible_agents(cx),
    };
    let agent_names = kinds
        .iter()
        .map(|kind| registry.display_name(kind).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let candidates: Vec<Candidate> = kinds
        .into_iter()
        .map(|kind| {
            let config = registry.commit_message_config(&kind);
            let discovered_models = store
                .read(cx)
                .discovered_models(&kind)
                .map(<[Model]>::to_vec);
            let harness = store.update(cx, |store, cx| {
                if matches!(config.small_model, SmallModelHint::CatalogSubstring(_)) {
                    store.ensure_models(kind.clone(), cx);
                }
                store.harness(&kind)
            });
            Candidate {
                config,
                harness,
                discovered_models,
            }
        })
        .collect();
    let env_loaded = crate::session::shell_env_loaded(cx);
    let checks_install = chosen.is_none();
    let work = gpui_tokio::Tokio::spawn(cx, async move {
        env_loaded.await;
        let candidate = candidates
            .into_iter()
            .find(|candidate| !checks_install || candidate.harness.installed());
        let Some(candidate) = candidate else {
            return Err(anyhow!(t!(
                "Install one of these agents to write commit messages: {agents}",
                agents = agent_names
            )));
        };
        let model = match chosen_model {
            Some(model) => Some(model),
            None => small_model(&candidate).await,
        };
        run_once(candidate.config, candidate.harness, model, prompt, cwd).await
    });
    cx.background_spawn(async move { work.await? })
}

struct Candidate {
    config: CommitMessageConfig,
    harness: Arc<dyn Harness>,
    discovered_models: Option<Vec<Model>>,
}

async fn small_model(candidate: &Candidate) -> Option<String> {
    match &candidate.config.small_model {
        SmallModelHint::FixedModelId(model) => Some(model.to_string()),
        SmallModelHint::CatalogSubstring(small) => {
            let models = match &candidate.discovered_models {
                Some(models) => models.clone(),
                None => match candidate.harness.models().await {
                    Ok(models) if !models.is_empty() => models,
                    _ => candidate.harness.fallback_models(),
                },
            };
            models
                .into_iter()
                .find(|model| model.id.contains(small.as_ref()))
                .map(|model| model.id)
        }
        SmallModelHint::DefaultModel => None,
    }
}

async fn run_once(
    config: CommitMessageConfig,
    harness: Arc<dyn Harness>,
    model: Option<String>,
    prompt: String,
    cwd: PathBuf,
) -> Result<String> {
    let permission = config.permission;
    let reasoning = config.reasoning;
    let request = RunRequest {
        prompt,
        model,
        reasoning,
        model_options: serde_json::Map::new(),
        cwd: cwd.to_string_lossy().into_owned(),
        permission,
        resume: None,
        fork: None,
        attachments: Vec::new(),
        skills: Vec::new(),
        auto_compact_tokens: None,
        agent_options: Default::default(),
        drop_prompt: None,
        ephemeral: true,
    };
    let (steering_tx, steering) = tokio::sync::mpsc::channel(1);
    let (permission_tx, permission_changes) = tokio::sync::watch::channel(permission);
    let interrupt = CancellationToken::new();
    let _interrupt_when_dropped = interrupt.clone().drop_guard();
    let controls = RunControls {
        request_input: Box::new(|_| {
            let (_, declined) = tokio::sync::oneshot::channel();
            declined
        }),
        steering,
        interrupt,
        permission: permission_changes,
    };
    let mut events = harness.run(request, controls).await?;
    let mut current = String::new();
    let mut finished = String::new();
    let mut last_error = None;
    while let Some(event) = events.next().await {
        match event? {
            AgentEvent::TextDelta { text } => current.push_str(&text),
            AgentEvent::AssistantMessageCompleted { .. } => {
                if !current.trim().is_empty() {
                    finished = std::mem::take(&mut current);
                }
            }
            AgentEvent::Error { message } => last_error = Some(message),
            AgentEvent::Done {
                status,
                result,
                error,
                ..
            } => {
                if status == DoneStatus::Errored {
                    let message = error
                        .or(last_error)
                        .unwrap_or_else(|| t!("The agent stopped without a reply.").to_string());
                    return Err(anyhow!(message));
                }
                if current.trim().is_empty() && finished.trim().is_empty() {
                    finished = result.unwrap_or_default();
                }
                break;
            }
            _ => {}
        }
    }
    drop((steering_tx, permission_tx));
    let reply = if current.trim().is_empty() {
        finished
    } else {
        current
    };
    let message = clean_reply(&reply);
    if message.is_empty() {
        return Err(anyhow!(t!("The agent didn't write a commit message.")));
    }
    Ok(message)
}

fn clean_reply(reply: &str) -> String {
    let trimmed = reply.trim();
    if trimmed.trim_matches('`').trim().is_empty() {
        return String::new();
    }
    let Some(inner) = trimmed
        .strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
    else {
        return trimmed.to_owned();
    };
    let body = match inner.split_once('\n') {
        Some((info, body))
            if !info.trim().contains(char::is_whitespace) && !body.trim().is_empty() =>
        {
            body
        }
        _ => inner,
    };
    body.trim().to_owned()
}

pub fn commit_message_agent_label(cx: &App) -> Option<SharedString> {
    let settings = &AgentChatSettings::get_global(cx).commit_message;
    let kind = settings.agent.as_ref()?;
    let label = agent_spi::agent_registry(cx).display_name(kind);
    Some(match &settings.model {
        Some(model) => format!("{label} · {model}").into(),
        None => label,
    })
}

pub fn commit_message_menu(
    languages: Arc<LanguageRegistry>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    let store = AgentStore::global(languages, cx);
    let kinds = AgentChatSettings::get_global(cx).visible_agents(cx);
    let registry = agent_spi::agent_registry(cx);
    store.update(cx, |store, cx| {
        for kind in &kinds {
            store.ensure_models(kind.clone(), cx);
        }
    });
    ContextMenu::build(window, cx, move |mut menu, _, cx| {
        let picked = AgentChatSettings::get_global(cx).commit_message.clone();
        menu = menu.toggleable_entry(
            t!("Automatic"),
            picked.agent.is_none(),
            IconPosition::Start,
            None,
            |_, cx| pick(None, None, cx),
        );
        for kind in &kinds {
            let kind = kind.clone();
            let store = store.clone();
            let picked = picked.clone();
            let label = registry.display_name(&kind);
            menu = menu.submenu(label, move |mut menu, _, cx| {
                let this_agent = picked.agent.as_ref() == Some(&kind);
                menu = menu.toggleable_entry(
                    t!("Default Model"),
                    this_agent && picked.model.is_none(),
                    IconPosition::Start,
                    None,
                    {
                        let kind = kind.clone();
                        move |_, cx| pick(Some(kind.clone()), None, cx)
                    },
                );
                let models = store.read(cx).models(&kind).to_vec();
                if models.is_empty() {
                    menu = menu.label(t!("Loading models…"));
                }
                for model in models {
                    let selected = this_agent && picked.model.as_deref() == Some(model.id.as_str());
                    let id = model.id.clone();
                    let kind = kind.clone();
                    menu = menu.toggleable_entry(
                        model.label.clone(),
                        selected,
                        IconPosition::Start,
                        None,
                        move |_, cx| pick(Some(kind.clone()), Some(id.clone()), cx),
                    );
                }
                menu
            });
        }
        menu
    })
}

fn pick(kind: Option<AgentProfileId>, model: Option<String>, cx: &mut App) {
    settings::update_settings_file(<dyn fs::Fs>::global(cx), cx, move |content, _| {
        let commit_message = content
            .namespace_mut::<crate::agent_chat_settings::AgentChatSettingsContent>()
            .commit_message
            .get_or_insert_default();
        commit_message.agent = kind.as_ref().and_then(AgentChatSettings::to_setting_agent);
        commit_message.model = model;
    });
}

#[cfg(test)]
mod tests {
    use super::clean_reply;

    #[test]
    fn replies_lose_code_fences_and_padding() {
        assert_eq!(clean_reply("  Fix crash\n"), "Fix crash");
        assert_eq!(
            clean_reply("```text\nFix crash\n\nBody line\n```"),
            "Fix crash\n\nBody line"
        );
        assert_eq!(clean_reply("```\nFix crash\n```"), "Fix crash");
        assert_eq!(clean_reply("```Fix crash```"), "Fix crash");
        assert_eq!(clean_reply("```Refactor\n```"), "Refactor");
        assert_eq!(clean_reply("```"), "");
    }
}
