use std::{ops::RangeInclusive, path::PathBuf, sync::Arc, time::Instant};

use agent_harness::{DoneStatus, SkillRef, ToolCall, ToolDiff, UserInputAnswer, UserInputQuestion};
use agent_spi::{SavedPrompt, SerializedEntry, ToolStatus};
use anyhow::Result;
use gpui::{App, AppContext as _, Entity, EntityId, SharedString};
use language::LanguageRegistry;
use markdown::Markdown;
use serde::Serialize;
use serde_json::value::RawValue;

use super::{diff_for_call, now, truncate_output};

pub struct ToolEntry {
    pub id: String,
    pub call: ToolCall,
    pub status: ToolStatus,
    pub output: Option<SharedString>,
    pub diff: Option<ToolDiff>,
}

pub enum Entry {
    User {
        text: SharedString,
        at: i64,
        attachments: Vec<PathBuf>,
        skills: Vec<SkillRef>,
        undelivered: bool,
    },
    Assistant {
        markdown: Entity<Markdown>,
        at: i64,
    },
    Thinking(Entity<Markdown>),
    Tool(ToolEntry),
    Notice {
        text: SharedString,
        is_error: bool,
    },
    Image {
        path: PathBuf,
    },
}

type TextIdentity = (usize, usize);

fn text_identity(text: &str) -> TextIdentity {
    (text.as_ptr() as usize, text.len())
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum EntryFingerprint {
    User {
        text: TextIdentity,
        at: i64,
        attachments: usize,
        skills: usize,
        undelivered: bool,
    },
    Assistant {
        markdown: EntityId,
        source: TextIdentity,
        at: i64,
    },
    Thinking {
        markdown: EntityId,
        source: TextIdentity,
    },
    Tool {
        status: ToolStatus,
        output: Option<TextIdentity>,
        diff: Option<(TextIdentity, Option<TextIdentity>, TextIdentity)>,
    },
    Notice {
        text: TextIdentity,
        is_error: bool,
    },
    Image {
        path: TextIdentity,
    },
}

impl EntryFingerprint {
    fn of(entry: &Entry, cx: &App) -> Self {
        match entry {
            Entry::User {
                text,
                at,
                attachments,
                skills,
                undelivered,
            } => Self::User {
                text: text_identity(text),
                at: *at,
                attachments: attachments.len(),
                skills: skills.len(),
                undelivered: *undelivered,
            },
            Entry::Assistant { markdown, at } => Self::Assistant {
                markdown: markdown.entity_id(),
                source: text_identity(markdown.read(cx).source()),
                at: *at,
            },
            Entry::Thinking(markdown) => Self::Thinking {
                markdown: markdown.entity_id(),
                source: text_identity(markdown.read(cx).source()),
            },
            Entry::Tool(tool) => Self::Tool {
                status: tool.status,
                output: tool.output.as_ref().map(|output| text_identity(output)),
                diff: tool.diff.as_ref().map(|diff| {
                    (
                        text_identity(&diff.path),
                        diff.old_text.as_deref().map(text_identity),
                        text_identity(&diff.new_text),
                    )
                }),
            },
            Entry::Notice { text, is_error } => Self::Notice {
                text: text_identity(text),
                is_error: *is_error,
            },
            Entry::Image { path } => {
                let bytes = path.as_os_str().as_encoded_bytes();
                Self::Image {
                    path: (bytes.as_ptr() as usize, bytes.len()),
                }
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct EncodedEntry {
    /// `None` after a change the fingerprint cannot see, so the entry is encoded again.
    pub(super) fingerprint: Option<EntryFingerprint>,
    pub(super) json: Arc<RawValue>,
}

pub(super) struct EncodedEntries(pub(super) Arc<Vec<EncodedEntry>>);

impl Serialize for EncodedEntries {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|entry| &*entry.json))
    }
}

/// Writes the same document as `SavedTranscript::Current`.
#[derive(Serialize)]
pub(super) struct EncodedTranscript {
    pub(super) entries: EncodedEntries,
    pub(super) subagents: Vec<EncodedSubagent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) queue: Vec<SavedPrompt>,
}

#[derive(Serialize)]
pub(super) struct EncodedSubagent {
    pub(super) id: String,
    pub(super) entries: EncodedEntries,
    pub(super) status: Option<DoneStatus>,
}

#[derive(Default)]
pub(crate) struct Transcript {
    pub(super) entries: Vec<Entry>,
    pub(super) text_block_open: bool,
    encoded: Arc<Vec<EncodedEntry>>,
    unchanged_prefix: usize,
}

impl Transcript {
    pub(super) fn load(
        entries: Vec<SerializedEntry>,
        languages: &Arc<LanguageRegistry>,
        cx: &mut App,
    ) -> Self {
        Self {
            entries: entries
                .into_iter()
                .filter(|entry| {
                    !matches!(entry, SerializedEntry::Thinking { text } if text.trim().is_empty())
                })
                .map(|entry| deserialize_entry(entry, languages, cx))
                .collect(),
            ..Self::default()
        }
    }

    fn changed(&mut self, index: usize) {
        self.unchanged_prefix = self.unchanged_prefix.min(index);
    }

    fn encode_again(&mut self, index: usize) {
        self.changed(index);
        if index < self.encoded.len()
            && let Some(encoded) = Arc::make_mut(&mut self.encoded).get_mut(index)
        {
            encoded.fingerprint = None;
        }
    }

    fn forget_encoded_from(&mut self, index: usize) {
        self.changed(index);
        if index < self.encoded.len() {
            Arc::make_mut(&mut self.encoded).truncate(index);
        }
    }

    pub(super) fn truncate(&mut self, index: usize) {
        self.entries.truncate(index);
        self.forget_encoded_from(index);
        self.text_block_open = false;
    }

    pub(super) fn remove(&mut self, range: RangeInclusive<usize>) {
        self.forget_encoded_from(*range.start());
        self.entries.drain(range);
    }

    pub(super) fn mark_last_message_undelivered(&mut self) {
        if let Some(Entry::User { undelivered, .. }) = self.entries.last_mut() {
            *undelivered = true;
            self.changed(self.entries.len().saturating_sub(1));
        }
    }

    pub(super) fn encode(&mut self, cx: &App) -> Result<Arc<Vec<EncodedEntry>>> {
        let start = self.unchanged_prefix.min(self.encoded.len());
        if start < self.entries.len() || self.entries.len() < self.encoded.len() {
            let encoded = Arc::make_mut(&mut self.encoded);
            encoded.truncate(self.entries.len());
            for (index, entry) in self.entries.iter().enumerate().skip(start) {
                let fingerprint = Some(EntryFingerprint::of(entry, cx));
                if encoded
                    .get(index)
                    .is_some_and(|known| known.fingerprint == fingerprint)
                {
                    continue;
                }
                let fresh = EncodedEntry {
                    fingerprint,
                    json: serde_json::value::to_raw_value(&serialized_entry(entry, cx))?.into(),
                };
                match encoded.get_mut(index) {
                    Some(known) => *known = fresh,
                    None => encoded.push(fresh),
                }
            }
        }
        self.unchanged_prefix = self.entries.len();
        Ok(self.encoded.clone())
    }

    pub(super) fn append_text(
        &mut self,
        text: &str,
        thinking: bool,
        languages: &Arc<LanguageRegistry>,
        cx: &mut App,
    ) {
        if text.is_empty() {
            return;
        }
        let extends_last = self.text_block_open
            && matches!(
                (self.entries.last(), thinking),
                (Some(Entry::Assistant { .. }), false) | (Some(Entry::Thinking(_)), true)
            );
        if extends_last {
            self.changed(self.entries.len().saturating_sub(1));
            match self.entries.last_mut() {
                Some(Entry::Assistant { markdown, at }) => {
                    *at = now();
                    markdown.update(cx, |markdown, cx| markdown.append(text, cx));
                }
                Some(Entry::Thinking(markdown)) => {
                    markdown.update(cx, |markdown, cx| markdown.append(text, cx));
                }
                _ => {}
            }
        } else {
            let markdown = new_markdown(text.to_string(), languages, cx);
            self.entries.push(if thinking {
                Entry::Thinking(markdown)
            } else {
                Entry::Assistant {
                    markdown,
                    at: now(),
                }
            });
            self.text_block_open = true;
        }
    }

    pub(super) fn push_user(
        &mut self,
        text: String,
        attachments: Vec<PathBuf>,
        skills: Vec<SkillRef>,
    ) {
        self.text_block_open = false;
        self.entries.push(Entry::User {
            text: text.into(),
            at: now(),
            attachments,
            skills,
            undelivered: false,
        });
    }

    pub(super) fn push_notice(&mut self, text: String, is_error: bool) {
        self.text_block_open = false;
        self.entries.push(Entry::Notice {
            text: text.into(),
            is_error,
        });
    }

    fn tool_mut(&mut self, id: &str) -> Option<&mut ToolEntry> {
        let index = self
            .entries
            .iter()
            .rposition(|entry| matches!(entry, Entry::Tool(tool) if tool.id == id))?;
        self.encode_again(index);
        match self.entries.get_mut(index) {
            Some(Entry::Tool(tool)) => Some(tool),
            _ => None,
        }
    }

    pub(super) fn tool(&self, id: &str) -> Option<&ToolEntry> {
        self.entries.iter().rev().find_map(|entry| match entry {
            Entry::Tool(tool) if tool.id == id => Some(tool),
            _ => None,
        })
    }

    pub(super) fn start_tool(&mut self, id: String, call: ToolCall) {
        self.text_block_open = false;
        let diff = diff_for_call(&call);
        if let Some(tool) = self.tool_mut(&id) {
            tool.call = call;
            if diff.is_some() {
                tool.diff = diff;
            }
        } else {
            self.entries.push(Entry::Tool(ToolEntry {
                id,
                call,
                status: ToolStatus::Running,
                output: None,
                diff,
            }));
        }
    }

    pub(super) fn finish_tool(
        &mut self,
        id: &str,
        is_error: bool,
        output: Option<String>,
        diff: Option<ToolDiff>,
    ) {
        if let Some(tool) = self.tool_mut(id) {
            tool.status = if is_error {
                ToolStatus::Failed
            } else {
                ToolStatus::Completed
            };
            tool.output = output.map(|output| truncate_output(output).into());
            if diff.is_some() {
                tool.diff = diff;
            }
        }
    }

    pub(super) fn cancel_running_tools(&mut self) {
        let mut first_canceled = None;
        for (index, entry) in self.entries.iter_mut().enumerate() {
            if let Entry::Tool(tool) = entry
                && tool.status == ToolStatus::Running
            {
                tool.status = ToolStatus::Canceled;
                first_canceled.get_or_insert(index);
            }
        }
        if let Some(index) = first_canceled {
            self.changed(index);
        }
    }

    pub(super) fn serialize(&self, cx: &App) -> Vec<SerializedEntry> {
        self.entries
            .iter()
            .map(|entry| serialized_entry(entry, cx))
            .collect()
    }
}

fn serialized_entry(entry: &Entry, cx: &App) -> SerializedEntry {
    match entry {
        Entry::User {
            text,
            at,
            attachments,
            skills,
            undelivered,
        } => SerializedEntry::User {
            text: text.to_string(),
            at: *at,
            attachments: attachments.clone(),
            skills: skills.clone(),
            undelivered: *undelivered,
        },
        Entry::Assistant { markdown, at } => SerializedEntry::Assistant {
            text: markdown.read(cx).source().to_string(),
            at: *at,
        },
        Entry::Thinking(markdown) => SerializedEntry::Thinking {
            text: markdown.read(cx).source().to_string(),
        },
        Entry::Tool(tool) => SerializedEntry::Tool {
            id: tool.id.clone(),
            call: tool.call.clone(),
            status: tool.status,
            output: tool.output.as_ref().map(|output| output.to_string()),
            diff: tool
                .diff
                .as_ref()
                .filter(|diff| diff_for_call(&tool.call).as_ref() != Some(*diff))
                .cloned(),
        },
        Entry::Notice { text, is_error } => SerializedEntry::Notice {
            text: text.to_string(),
            is_error: *is_error,
        },
        Entry::Image { path } => SerializedEntry::Image { path: path.clone() },
    }
}

pub(super) fn changes_nothing(call: &ToolCall) -> bool {
    matches!(
        call,
        ToolCall::ReadFile { .. }
            | ToolCall::Search { .. }
            | ToolCall::Glob { .. }
            | ToolCall::WebFetch { .. }
            | ToolCall::WebSearch { .. }
            | ToolCall::Todo { .. }
    )
}

pub(crate) fn new_markdown(
    text: String,
    languages: &Arc<LanguageRegistry>,
    cx: &mut App,
) -> Entity<Markdown> {
    let languages = languages.clone();
    cx.new(|cx| Markdown::new(text.into(), Some(languages), None, cx))
}

fn saved_markdown(
    text: String,
    languages: &Arc<LanguageRegistry>,
    cx: &mut App,
) -> Entity<Markdown> {
    let languages = languages.clone();
    cx.new(|cx| Markdown::new_deferred(text.into(), Some(languages), None, cx))
}

fn deserialize_entry(
    entry: SerializedEntry,
    languages: &Arc<LanguageRegistry>,
    cx: &mut App,
) -> Entry {
    match entry {
        SerializedEntry::User {
            text,
            at,
            attachments,
            skills,
            undelivered,
        } => Entry::User {
            text: text.into(),
            at,
            attachments,
            skills,
            undelivered,
        },
        SerializedEntry::Assistant { text, at } => Entry::Assistant {
            markdown: saved_markdown(text, languages, cx),
            at,
        },
        SerializedEntry::Thinking { text } => Entry::Thinking(saved_markdown(text, languages, cx)),
        SerializedEntry::Tool {
            id,
            call,
            status,
            output,
            diff,
        } => Entry::Tool(ToolEntry {
            diff: diff.or_else(|| diff_for_call(&call)),
            id,
            call,
            status: if status == ToolStatus::Running {
                ToolStatus::Canceled
            } else {
                status
            },
            output: output.map(Into::into),
        }),
        SerializedEntry::Notice { text, is_error } => Entry::Notice {
            text: text.into(),
            is_error,
        },
        SerializedEntry::Image { path } => Entry::Image { path },
    }
}

pub struct Subagent {
    pub(super) transcript: Transcript,
    pub(super) status: Option<DoneStatus>,
    pub(super) started_at: Instant,
}

impl Subagent {
    pub(super) fn new() -> Self {
        Self {
            transcript: Transcript::default(),
            status: None,
            started_at: Instant::now(),
        }
    }

    pub fn entries(&self) -> &[Entry] {
        &self.transcript.entries
    }

    pub fn status(&self) -> Option<DoneStatus> {
        self.status
    }

    pub fn started_at(&self) -> Instant {
        self.started_at
    }
}

#[derive(Clone)]
pub struct BackgroundTask {
    pub task_id: String,
    pub tool_use_id: Option<String>,
    pub kind: agent_harness::BackgroundTaskKind,
    pub description: String,
    pub started_at: Instant,
}

pub struct PendingQuestion {
    pub questions: Vec<UserInputQuestion>,
    pub(super) responder: Option<tokio::sync::oneshot::Sender<Vec<UserInputAnswer>>>,
}

impl PendingQuestion {
    pub fn id(&self) -> &str {
        self.questions
            .first()
            .map(|question| question.id.as_str())
            .unwrap_or_default()
    }

    /// A tool permission request from the harness, not an agent question that happens to look like one.
    pub(super) fn is_tool_permission(&self) -> bool {
        self.is_permission()
            && self.questions.iter().all(|question| {
                question.options
                    == [
                        agent_harness::claude::PERMISSION_ALLOW,
                        agent_harness::claude::PERMISSION_DENY,
                    ]
            })
    }

    pub fn is_permission(&self) -> bool {
        !self.questions.is_empty()
            && self
                .questions
                .iter()
                .all(|question| question.header == agent_harness::claude::PERMISSION_HEADER)
    }
}

pub(crate) async fn agent_stopped_waiting(
    mut agent: tokio::sync::oneshot::Sender<Vec<UserInputAnswer>>,
    chat: tokio::sync::oneshot::Receiver<Vec<UserInputAnswer>>,
) -> bool {
    let answered = {
        let withdrawn = std::pin::pin!(agent.closed());
        match futures::future::select(chat, withdrawn).await {
            futures::future::Either::Left((answer, _)) => Some(answer),
            futures::future::Either::Right(_) => None,
        }
    };
    match answered {
        Some(Ok(answers)) => {
            if agent.send(answers).is_err() {
                log::debug!("agent stopped waiting for an answer");
            }
            false
        }
        Some(Err(_)) => false,
        None => true,
    }
}
