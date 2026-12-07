use std::time::{Duration, Instant};

use agent_harness::{AgentEvent, DoneStatus, PermissionMode, UserInputAnswer, UserInputQuestion};
use agent_spi::{ChatOutcome, SessionDelta, TranscriptPayload};
#[cfg(test)]
use agent_spi::{SavedSubagent, SavedTranscript};
use anyhow::{Context as _, Result};
use gpui::{App, AppContext as _, Context, SharedString, Task};
use i18n::n;
use util::ResultExt as _;

use super::{
    CONTINUED_NOTICE, SAVE_DEBOUNCE, SAVE_INTERVAL_WHILE_WORKING,
    active_session::{ActiveRun, AgentSession, PendingSave, SessionEvent},
    agent_title, fork_context, now, title_from,
    transcript::{
        BackgroundTask, EncodedEntries, EncodedSubagent, EncodedTranscript, Entry, PendingQuestion,
        Subagent,
    },
};

impl AgentSession {
    pub(super) fn push_question(
        &mut self,
        questions: Vec<UserInputQuestion>,
        responder: tokio::sync::oneshot::Sender<Vec<UserInputAnswer>>,
        cx: &mut Context<Self>,
    ) {
        if questions.is_empty() {
            if responder.send(Vec::new()).is_err() {
                log::debug!("agent stopped waiting for an answer");
            }
            return;
        }
        let pending = PendingQuestion {
            questions,
            responder: Some(responder),
        };
        // The harness may have asked just before the switch to a mode that skips prompts.
        let approve = pending.is_tool_permission() && self.skips_prompts();
        let id = pending.id().to_string();
        self.pending_questions.push(pending);
        if approve {
            self.answer_permission(&id, true, cx);
            return;
        }
        cx.emit(SessionEvent::NeedsInput);
        cx.notify();
    }

    pub(super) fn apply_event(&mut self, event: AgentEvent, cx: &mut Context<Self>) {
        self.active_at = Instant::now();
        match event {
            AgentEvent::SessionStarted { session_id, .. } => {
                if !session_id.is_empty() {
                    self.set_native_session_id(session_id, cx);
                }
            }
            AgentEvent::PermissionModeReported { mode } => {
                let asked_for_auto = self.capabilities.reports_unavailable_auto_permission
                    && self.metadata.settings.permission == PermissionMode::Auto;
                if asked_for_auto && mode != "auto" && !self.noticed_auto_unavailable {
                    self.noticed_auto_unavailable = true;
                    self.push_notice(
                        n!(
                            "Auto mode isn't available here, so Claude will ask before acting. It's off with fast mode, and on some plans and models."
                        )
                        .into(),
                        false,
                        cx,
                    );
                }
            }
            AgentEvent::TextDelta { text } => {
                self.resume_working();
                self.append_text(&text, false, cx)
            }
            AgentEvent::ReasoningDelta { text } => {
                self.resume_working();
                self.append_text(&text, true, cx)
            }
            AgentEvent::AssistantMessageCompleted { .. } => self.transcript.text_block_open = false,
            AgentEvent::Steered { .. } => {
                self.transcript.text_block_open = false;
                self.resume_working();
            }
            AgentEvent::ToolCall { id, call } => {
                self.resume_working();
                if call.is_subagent_spawn() {
                    self.subagents
                        .entry(id.clone())
                        .or_insert_with(Subagent::new);
                }
                self.transcript.start_tool(id, call);
                self.save_entries(cx);
            }
            AgentEvent::ToolResult {
                id,
                is_error,
                output,
                diff,
            } => {
                self.transcript.finish_tool(&id, is_error, output, diff);
                self.save_entries(cx);
            }
            AgentEvent::Error { message } if self.native_fork_pending() => {
                self.native_fork_errors.push(message);
            }
            AgentEvent::Error { message } => self.push_notice(message, true, cx),
            AgentEvent::Done {
                status: DoneStatus::Errored,
                error,
                ..
            } if self.native_fork_pending() => {
                log::warn!(
                    "native fork failed, sending the conversation as context instead: {error:?} {:?}",
                    self.native_fork_errors
                );
                self.native_fork_failed = true;
            }
            AgentEvent::Done {
                status,
                error,
                session_id,
                ..
            } => {
                if let Some(session_id) = session_id.filter(|id| !id.is_empty()) {
                    self.set_native_session_id(session_id, cx);
                }
                self.working = self.prompt_after_stop.is_some();
                self.compacting = false;
                self.transcript.text_block_open = false;
                self.cancel_running_tools();
                match status {
                    DoneStatus::Completed => {
                        self.metadata.outcome = Some(ChatOutcome::Completed);
                        self.metadata.unseen = true;
                        cx.emit(SessionEvent::Finished { errored: false });
                    }
                    DoneStatus::Interrupted => {
                        if self.user_stopped && self.turn_prompts == 1 {
                            self.editable_prompt = self.turn_prompt_id.clone();
                        }
                    }
                    DoneStatus::Errored => {
                        self.run_failed = true;
                        self.metadata.outcome = Some(ChatOutcome::Errored);
                        self.metadata.unseen = true;
                        cx.emit(SessionEvent::Finished { errored: true });
                        self.push_notice(
                            error.unwrap_or_else(|| n!("The agent stopped with an error.").into()),
                            true,
                            cx,
                        )
                    }
                }
                self.touch(cx);
                let stopped_in_place = self.run.as_mut().is_some_and(ActiveRun::settle_stop);
                if stopped_in_place {
                    self.turn_stopped_in_place(status, cx);
                } else if status != DoneStatus::Interrupted {
                    self.send_next_queued(cx);
                }
            }
            AgentEvent::PromptRecorded { id } => {
                self.turn_prompt_id.get_or_insert(id);
            }
            AgentEvent::TitleChanged { title } => self.adopt_agent_title(&title, cx),
            AgentEvent::GeneratedImage { path, .. } => {
                self.transcript.text_block_open = false;
                self.transcript
                    .entries
                    .push(Entry::Image { path: path.into() });
                self.save_entries(cx);
            }
            AgentEvent::Compacting { active } => {
                if active {
                    self.resume_working();
                }
                self.compacting = active;
            }
            AgentEvent::TaskStarted {
                task_id,
                tool_use_id,
                kind,
                description,
            } => {
                let started_at = self
                    .known_tasks
                    .get(&task_id)
                    .or_else(|| {
                        self.background_tasks
                            .iter()
                            .find(|task| task.task_id == task_id)
                    })
                    .map_or_else(Instant::now, |task| task.started_at);
                if let Some(live) = self
                    .background_tasks
                    .iter_mut()
                    .find(|task| task.task_id == task_id)
                {
                    if live.tool_use_id.is_none() {
                        live.tool_use_id = tool_use_id.clone();
                    }
                    if live.description.trim().is_empty() {
                        live.description = description.clone();
                    }
                }
                self.known_tasks.insert(
                    task_id.clone(),
                    BackgroundTask {
                        task_id,
                        tool_use_id,
                        kind,
                        description,
                        started_at,
                    },
                );
            }
            AgentEvent::TaskFinished { task_id, .. } => {
                self.known_tasks.remove(&task_id);
                self.background_tasks.retain(|task| task.task_id != task_id);
            }
            AgentEvent::BackgroundTasksChanged { tasks } => {
                let previous = std::mem::take(&mut self.background_tasks);
                self.background_tasks = tasks
                    .into_iter()
                    .map(|info| {
                        let known = self
                            .known_tasks
                            .get(&info.task_id)
                            .or_else(|| previous.iter().find(|task| task.task_id == info.task_id));
                        BackgroundTask {
                            tool_use_id: known.and_then(|task| task.tool_use_id.clone()),
                            started_at: known.map_or_else(Instant::now, |task| task.started_at),
                            description: if info.description.trim().is_empty() {
                                known
                                    .map(|task| task.description.clone())
                                    .unwrap_or_default()
                            } else {
                                info.description
                            },
                            kind: info.kind,
                            task_id: info.task_id,
                        }
                    })
                    .collect();
            }
            AgentEvent::Compacted { tokens, manual } => {
                self.compacting = false;
                if manual && self.capabilities.restarts_after_manual_compact {
                    self.restart_on_next_send = true;
                }
                let mut context = self.metadata.context.unwrap_or_default();
                if context.tokens != tokens {
                    context.tokens = tokens;
                    self.metadata.context = Some(context);
                    self.save_metadata(cx);
                }
                self.push_notice(n!("Context compacted.").into(), false, cx);
            }
            AgentEvent::ContextUsage { tokens, window } => {
                let mut context = self.metadata.context.unwrap_or_default();
                if tokens.is_some() {
                    context.tokens = tokens;
                }
                if let Some(window) = window.filter(|window| *window > 0) {
                    context.window = Some(window);
                }
                if self.metadata.context != Some(context) {
                    self.metadata.context = Some(context);
                    self.save_metadata(cx);
                }
            }
            AgentEvent::AvailableCommands { commands } => {
                cx.emit(SessionEvent::CommandsReported(commands));
            }
            AgentEvent::Usage { .. }
            | AgentEvent::InputRequested { .. }
            | AgentEvent::InputResolved { .. }
            | AgentEvent::UserMessage { .. } => {}
            AgentEvent::Subagent {
                parent_tool_use_id,
                event,
            } => self.apply_subagent_event(parent_tool_use_id, *event, cx),
        }
        cx.notify();
    }

    /// The agent can start a turn on its own after a background command or subagent finishes.
    fn resume_working(&mut self) {
        if !self.working {
            self.editable_prompt = None;
            self.working = true;
            self.working_since = Some(Instant::now());
        }
    }

    fn apply_subagent_event(&mut self, parent: String, event: AgentEvent, cx: &mut Context<Self>) {
        let languages = self.languages.clone();
        let subagent = self.subagents.entry(parent).or_insert_with(Subagent::new);
        let transcript = &mut subagent.transcript;
        match event {
            AgentEvent::UserMessage { text } => transcript.push_user(text, Vec::new(), Vec::new()),
            AgentEvent::TextDelta { text } => transcript.append_text(&text, false, &languages, cx),
            AgentEvent::ReasoningDelta { text } => {
                transcript.append_text(&text, true, &languages, cx)
            }
            AgentEvent::AssistantMessageCompleted { .. } | AgentEvent::Steered { .. } => {
                transcript.text_block_open = false
            }
            AgentEvent::ToolCall { id, call } => transcript.start_tool(id, call),
            AgentEvent::ToolResult {
                id,
                is_error,
                output,
                diff,
            } => transcript.finish_tool(&id, is_error, output, diff),
            AgentEvent::Error { message } => transcript.push_notice(message, true),
            AgentEvent::Done { status, error, .. } => {
                transcript.cancel_running_tools();
                transcript.text_block_open = false;
                if let Some(error) = error.filter(|_| status == DoneStatus::Errored) {
                    transcript.push_notice(error, true);
                }
                subagent.status = Some(status);
            }
            AgentEvent::Subagent {
                parent_tool_use_id,
                event,
            } => return self.apply_subagent_event(parent_tool_use_id, *event, cx),
            _ => return,
        }
        self.save_entries(cx);
    }

    pub(super) fn load_external_history(
        &mut self,
        events: Vec<AgentEvent>,
        source: String,
        cx: &mut Context<Self>,
    ) {
        let languages = self.languages.clone();
        for event in events {
            let transcript = &mut self.transcript;
            match event {
                AgentEvent::UserMessage { text } => {
                    transcript.push_user(text, Vec::new(), Vec::new())
                }
                AgentEvent::TextDelta { text } => {
                    transcript.append_text(&text, false, &languages, cx)
                }
                AgentEvent::ReasoningDelta { text } => {
                    transcript.append_text(&text, true, &languages, cx)
                }
                AgentEvent::AssistantMessageCompleted { .. } => transcript.text_block_open = false,
                AgentEvent::ToolCall { id, call } => transcript.start_tool(id, call),
                AgentEvent::ToolResult {
                    id,
                    is_error,
                    output,
                    diff,
                } => transcript.finish_tool(&id, is_error, output, diff),
                AgentEvent::Error { message } => transcript.push_notice(message, true),
                AgentEvent::Subagent {
                    parent_tool_use_id,
                    event,
                } => self.apply_subagent_event(parent_tool_use_id, *event, cx),
                _ => {}
            }
        }
        self.cancel_running_tools();
        for subagent in self.subagents.values_mut() {
            subagent.transcript.cancel_running_tools();
            subagent.status.get_or_insert(DoneStatus::Completed);
        }
        self.metadata.fork_context = fork_context(&self.transcript.serialize(cx));
        let notice = i18n::format(
            SharedString::new_static(CONTINUED_NOTICE),
            &[("source", &source)],
        );
        self.transcript.push_notice(notice.to_string(), false);
        self.save_metadata(cx);
        self.save_entries(cx);
        cx.notify();
    }

    fn append_text(&mut self, text: &str, thinking: bool, cx: &mut Context<Self>) {
        let languages = self.languages.clone();
        self.transcript.append_text(text, thinking, &languages, cx);
        self.save_entries(cx);
    }

    pub(super) fn push_notice(&mut self, text: String, is_error: bool, cx: &mut Context<Self>) {
        self.transcript.push_notice(text, is_error);
        self.save_entries(cx);
        cx.notify();
    }

    pub(super) fn cancel_running_tools(&mut self) {
        self.transcript.cancel_running_tools();
    }

    /// Replaces the title taken from the first message, but never one the user typed.
    fn adopt_agent_title(&mut self, title: &str, cx: &mut Context<Self>) {
        let first_prompt = self
            .transcript
            .entries
            .iter()
            .find_map(|entry| match entry {
                Entry::User { text, .. } => Some(text),
                _ => None,
            });
        if !first_prompt.is_some_and(|text| self.metadata.title == title_from(text)) {
            return;
        }
        let title = agent_title(title);
        if title.is_empty() || title == self.metadata.title {
            return;
        }
        self.metadata.title = title;
        self.save_metadata(cx);
    }

    fn set_native_session_id(&mut self, session_id: String, cx: &mut Context<Self>) {
        if self.metadata.native_session_id.as_deref() != Some(session_id.as_str()) {
            self.metadata.native_session_id = Some(session_id);
            if self.native_fork_prompt.take().is_some() {
                self.metadata.fork_source = None;
                self.metadata.fork_context = None;
                for message in std::mem::take(&mut self.native_fork_errors) {
                    self.push_notice(message, true, cx);
                }
            }
            self.save_metadata(cx);
        }
    }

    pub(super) fn touch(&mut self, cx: &mut Context<Self>) {
        self.metadata.updated_at = now();
        self.active_at = Instant::now();
        self.save_metadata(cx);
        self.save_entries_soon(cx);
    }

    pub(super) fn encoded_transcript(&mut self, cx: &App) -> Result<EncodedTranscript> {
        let mut subagents = self
            .subagents
            .iter_mut()
            .map(|(id, subagent)| {
                Ok(EncodedSubagent {
                    id: id.clone(),
                    entries: EncodedEntries(subagent.transcript.encode(cx)?),
                    status: subagent.status,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        subagents.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(EncodedTranscript {
            entries: EncodedEntries(self.transcript.encode(cx)?),
            subagents,
            queue: self
                .queue
                .iter()
                .map(|queued| (&queued.prompt).into())
                .collect(),
        })
    }

    #[cfg(test)]
    pub(super) fn saved_transcript(&self, cx: &App) -> SavedTranscript {
        let mut subagents: Vec<SavedSubagent> = self
            .subagents
            .iter()
            .map(|(id, subagent)| SavedSubagent {
                id: id.clone(),
                entries: subagent.transcript.serialize(cx),
                status: subagent.status,
            })
            .collect();
        subagents.sort_by(|left, right| left.id.cmp(&right.id));
        SavedTranscript::Current {
            entries: self.transcript.serialize(cx),
            subagents,
            queue: self
                .queue
                .iter()
                .map(|queued| (&queued.prompt).into())
                .collect(),
        }
    }

    pub(super) fn save_metadata(&mut self, cx: &mut Context<Self>) {
        if self.deleted {
            return;
        }
        cx.emit(SessionEvent::MetadataChanged);
        let metadata = self.metadata.clone();
        let storage = self.storage.clone();
        let previous_save = std::mem::replace(&mut self.save_metadata_task, Task::ready(()));
        let unfinished_write = self.unfinished_writes.clone();
        self.save_metadata_task = cx.background_spawn(async move {
            let _unfinished_write = unfinished_write;
            previous_save.await;
            storage
                .append_or_save(&metadata, SessionDelta::metadata_only())
                .await
                .log_err();
        });
    }

    pub(super) fn save_entries(&mut self, cx: &mut Context<Self>) {
        let delay = if self.working || self.run.is_some() {
            SAVE_INTERVAL_WHILE_WORKING
        } else {
            SAVE_DEBOUNCE
        };
        self.schedule_entries_save(delay, cx);
    }

    pub(super) fn save_entries_soon(&mut self, cx: &mut Context<Self>) {
        self.schedule_entries_save(SAVE_DEBOUNCE, cx);
    }

    fn schedule_entries_save(&mut self, delay: Duration, cx: &mut Context<Self>) {
        if self.deleted {
            return;
        }
        let due = Instant::now() + delay;
        if self
            .pending_entries_save
            .as_ref()
            .is_some_and(|pending| pending.due <= due)
        {
            return;
        }
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| this.write_entries(cx)).log_err();
        });
        self.pending_entries_save = Some(PendingSave { due, _timer: timer });
    }

    pub(super) fn write_entries(&mut self, cx: &mut Context<Self>) {
        if self.pending_entries_save.take().is_none() || self.deleted {
            return;
        }
        let Some(transcript) = self
            .encoded_transcript(cx)
            .context("failed to encode the chat transcript")
            .log_err()
        else {
            return;
        };
        #[cfg(test)]
        assert_eq!(
            serde_json::to_string(&transcript).ok(),
            serde_json::to_string(&self.saved_transcript(cx)).ok(),
            "an incremental save must write what a full one would"
        );
        let metadata = self.metadata.clone();
        let storage = self.storage.clone();
        let previous_write = std::mem::replace(&mut self.save_entries_task, Task::ready(()));
        let unfinished_write = self.unfinished_writes.clone();
        self.save_entries_task = cx.background_spawn(async move {
            let _unfinished_write = unfinished_write;
            previous_write.await;
            if let Some(json) = serde_json::to_vec(&transcript)
                .map_err(anyhow::Error::from)
                .log_err()
            {
                let payload = TranscriptPayload::EncodedJson(json.into());
                storage
                    .append_or_save(&metadata, SessionDelta::transcript_only(payload))
                    .await
                    .log_err();
            }
        });
    }

    pub(super) fn finish_saving(&mut self, cx: &mut Context<Self>) -> Vec<Task<()>> {
        self.write_entries(cx);
        vec![
            std::mem::replace(&mut self.save_metadata_task, Task::ready(())),
            std::mem::replace(&mut self.save_entries_task, Task::ready(())),
        ]
    }
}
