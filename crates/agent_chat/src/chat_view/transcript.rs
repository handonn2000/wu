use super::*;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Turn {
    pub(super) user: Option<usize>,
    pub(super) items: Range<usize>,
    pub(super) first_reply: Option<usize>,
    pub(super) last_reply: Option<usize>,
}

impl Turn {
    pub(super) fn first_entry(&self) -> usize {
        self.user.unwrap_or(self.items.start)
    }
}

pub(super) fn extend_turns(turns: &mut Vec<Turn>, entries: &[Entry], from: usize) {
    for (index, entry) in entries.iter().enumerate().skip(from) {
        if matches!(entry, Entry::User { .. }) {
            turns.push(Turn {
                user: Some(index),
                items: index + 1..index + 1,
                first_reply: None,
                last_reply: None,
            });
            continue;
        }
        if turns.is_empty() {
            turns.push(Turn {
                user: None,
                items: index..index,
                first_reply: None,
                last_reply: None,
            });
        }
        if let Some(turn) = turns.last_mut() {
            turn.items.end = index + 1;
            if matches!(entry, Entry::Assistant { .. }) {
                turn.first_reply.get_or_insert(index);
                turn.last_reply = Some(index);
            }
        }
    }
}

pub(super) fn group_turns(entries: &[Entry]) -> Vec<Turn> {
    let mut turns = Vec::new();
    extend_turns(&mut turns, entries, 0);
    turns
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum RowKind {
    User(usize),
    Worked,
    ToolGroup { start: usize, end: usize },
    Message(usize),
    Notice(usize),
    Image(usize),
    Actions,
    Working,
    Retry(usize),
}

impl RowKind {
    pub(super) fn spacing(self) -> Option<TranscriptRow> {
        match self {
            RowKind::Worked | RowKind::ToolGroup { .. } => Some(TranscriptRow::ToolGroup),
            RowKind::Message(_) | RowKind::Notice(_) | RowKind::Image(_) => {
                Some(TranscriptRow::Other)
            }
            RowKind::User(_) | RowKind::Actions | RowKind::Working | RowKind::Retry(_) => None,
        }
    }

    pub(super) fn hover_id(self, turn: usize) -> Option<ElementId> {
        match self {
            RowKind::Worked => Some(("agent-row-worked", turn).into()),
            RowKind::ToolGroup { start, .. } => Some(("agent-row-tools", start).into()),
            RowKind::Message(entry) => Some(("agent-row-message", entry).into()),
            RowKind::Notice(entry) => Some(("agent-row-notice", entry).into()),
            RowKind::Image(entry) => Some(("agent-row-image", entry).into()),
            RowKind::Actions => Some(("agent-row-actions", turn).into()),
            RowKind::Working => Some(("agent-row-working", turn).into()),
            RowKind::User(_) | RowKind::Retry(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Row {
    pub(super) turn: usize,
    pub(super) kind: RowKind,
}

impl Row {
    pub(super) fn identity(self) -> Row {
        match self.kind {
            RowKind::ToolGroup { start, .. } => Row {
                turn: self.turn,
                kind: RowKind::ToolGroup { start, end: start },
            },
            _ => self,
        }
    }

    pub(super) fn first_entry(self, turn: &Turn) -> usize {
        match self.kind {
            RowKind::User(entry)
            | RowKind::Message(entry)
            | RowKind::Notice(entry)
            | RowKind::Image(entry) => entry,
            RowKind::ToolGroup { start, .. } => start,
            RowKind::Worked => turn.items.start,
            RowKind::Actions | RowKind::Working | RowKind::Retry(_) => turn.items.end,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct RowFlags {
    pub(super) working: bool,
    pub(super) compact: bool,
    pub(super) standalone: bool,
}

pub(super) fn push_turn_rows(
    rows: &mut Vec<Row>,
    turn_index: usize,
    turn: &Turn,
    entries: &[Entry],
    live: bool,
    expanded: bool,
    flags: RowFlags,
) {
    let mut push = |kind| {
        rows.push(Row {
            turn: turn_index,
            kind,
        })
    };
    if let Some(user) = turn.user {
        push(RowKind::User(user));
    }
    let hidden_until = turn
        .last_reply
        .filter(|reply| flags.compact && !live && *reply > turn.items.start);
    if hidden_until.is_some() {
        push(RowKind::Worked);
    }
    let shown = match hidden_until {
        Some(reply) if !expanded => reply..turn.items.end,
        _ => turn.items.clone(),
    };
    let mut group: Option<(usize, bool)> = None;
    for index in shown.start..shown.end.min(entries.len()) {
        let Some(entry) = entries.get(index) else {
            break;
        };
        let spawns_subagent = match entry {
            Entry::Tool(tool) => Some(tool.call.is_subagent_spawn()),
            Entry::Thinking(_) => Some(false),
            _ => None,
        };
        if let Some((start, group_spawns_subagent)) = group
            && spawns_subagent != Some(group_spawns_subagent)
        {
            push(RowKind::ToolGroup { start, end: index });
            group = None;
        }
        match entry {
            Entry::Tool(_) | Entry::Thinking(_) => {
                if group.is_none() {
                    group = spawns_subagent.map(|spawns_subagent| (index, spawns_subagent));
                }
            }
            Entry::Assistant { .. } => push(RowKind::Message(index)),
            Entry::Notice { .. } => push(RowKind::Notice(index)),
            Entry::Image { .. } => push(RowKind::Image(index)),
            Entry::User { .. } => {}
        }
    }
    if let Some((start, _)) = group {
        push(RowKind::ToolGroup {
            start,
            end: shown.end.min(entries.len()),
        });
    }
    if live {
        push(RowKind::Working);
    } else if turn.last_reply.is_some() {
        push(RowKind::Actions);
    }
    if let Some(user) = turn.user
        && flags.standalone
        && matches!(
            entries.get(user),
            Some(Entry::User {
                undelivered: true,
                ..
            })
        )
    {
        push(RowKind::Retry(user));
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum EntryStamp {
    User { at: i64, length: usize },
    Assistant(gpui::EntityId),
    Thinking(gpui::EntityId),
    Tool { id: u64, spawns_subagent: bool },
    Notice { length: usize, is_error: bool },
    Image(u64),
}

impl EntryStamp {
    pub(super) fn of(entry: &Entry) -> Self {
        match entry {
            Entry::User { text, at, .. } => EntryStamp::User {
                at: *at,
                length: text.len(),
            },
            Entry::Assistant { markdown, .. } => EntryStamp::Assistant(markdown.entity_id()),
            Entry::Thinking(markdown) => EntryStamp::Thinking(markdown.entity_id()),
            Entry::Tool(tool) => EntryStamp::Tool {
                id: gpui::hash(&tool.id),
                spawns_subagent: tool.call.is_subagent_spawn(),
            },
            Entry::Notice { text, is_error } => EntryStamp::Notice {
                length: text.len(),
                is_error: *is_error,
            },
            Entry::Image { path } => EntryStamp::Image(gpui::hash(path)),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct RowEdits {
    pub(super) splice: Option<(Range<usize>, usize)>,
    pub(super) remeasure: Vec<usize>,
}

#[derive(Default)]
pub(super) struct Transcript {
    pub(super) turns: Vec<Turn>,
    pub(super) rows: Vec<Row>,
    pub(super) turn_rows: Vec<usize>,
    pub(super) regroups: usize,
    pub(super) entry_count: usize,
    pub(super) last_entry: Option<EntryStamp>,
    pub(super) last_turn_start: Option<EntryStamp>,
    pub(super) flags: Option<RowFlags>,
    pub(super) last_user_undelivered: bool,
}

impl Transcript {
    pub(super) fn sync(
        &mut self,
        entries: &[Entry],
        flags: RowFlags,
        expanded_work: &HashSet<usize>,
    ) -> RowEdits {
        let previous_last_turn = self.turns.len().saturating_sub(1);
        let mut stale_from = self.sync_turns(entries);
        let last_user_undelivered = self.turns.last().is_some_and(|turn| {
            turn.user.is_some_and(|user| {
                matches!(
                    entries.get(user),
                    Some(Entry::User {
                        undelivered: true,
                        ..
                    })
                )
            })
        });
        let stale_flags = match self.flags {
            Some(known) if known.compact != flags.compact => Some(0),
            Some(known) if known.standalone != flags.standalone => Some(0),
            Some(known)
                if known.working != flags.working
                    || last_user_undelivered != self.last_user_undelivered =>
            {
                Some(previous_last_turn)
            }
            Some(_) => None,
            None => Some(0),
        };
        self.flags = Some(flags);
        self.last_user_undelivered = last_user_undelivered;
        if let Some(turn) = stale_flags {
            stale_from = Some(stale_from.map_or(turn, |stale| stale.min(turn)));
        }
        match stale_from {
            Some(turn) => self.rebuild_rows(turn, entries, expanded_work),
            None => RowEdits::default(),
        }
    }

    pub(super) fn sync_turns(&mut self, entries: &[Entry]) -> Option<usize> {
        let stamp = |index: Option<usize>| {
            index
                .and_then(|index| entries.get(index))
                .map(EntryStamp::of)
        };
        let last_turn_start = self.turns.last().map(Turn::first_entry);
        let only_appended = self.entry_count <= entries.len()
            && stamp(self.entry_count.checked_sub(1)) == self.last_entry
            && stamp(last_turn_start) == self.last_turn_start;
        let stale_from = if !only_appended {
            self.turns = group_turns(entries);
            self.regroups += 1;
            Some(0)
        } else if self.entry_count < entries.len() {
            let last_turn = self.turns.len().saturating_sub(1);
            extend_turns(&mut self.turns, entries, self.entry_count);
            Some(last_turn)
        } else {
            None
        };
        self.entry_count = entries.len();
        self.last_entry = stamp(entries.len().checked_sub(1));
        self.last_turn_start = stamp(self.turns.last().map(Turn::first_entry));
        stale_from
    }

    pub(super) fn rebuild_rows(
        &mut self,
        from_turn: usize,
        entries: &[Entry],
        expanded_work: &HashSet<usize>,
    ) -> RowEdits {
        let Some(flags) = self.flags else {
            return RowEdits::default();
        };
        let from_turn = from_turn.min(self.turn_rows.len()).min(self.turns.len());
        let start = self
            .turn_rows
            .get(from_turn)
            .copied()
            .unwrap_or(self.rows.len());
        let old = self.rows.split_off(start);
        self.turn_rows.truncate(from_turn);
        let last_turn = self.turns.len().saturating_sub(1);
        for (turn_index, turn) in self.turns.iter().enumerate().skip(from_turn) {
            self.turn_rows.push(self.rows.len());
            push_turn_rows(
                &mut self.rows,
                turn_index,
                turn,
                entries,
                flags.working && turn_index == last_turn,
                expanded_work.contains(&turn_index),
                flags,
            );
        }
        let new = self.rows.get(start..).unwrap_or_default();
        let same_row = |(old, new): &(&Row, &Row)| old.identity() == new.identity();
        let prefix = old.iter().zip(new).take_while(same_row).count();
        let suffix = old
            .iter()
            .skip(prefix)
            .rev()
            .zip(new.iter().skip(prefix).rev())
            .take_while(same_row)
            .count();
        let removed = old.len() - prefix - suffix;
        let inserted = new.len() - prefix - suffix;
        let mut edits = RowEdits::default();
        let kept_before = old.iter().zip(new).take(prefix);
        let kept_after = old.iter().rev().zip(new.iter().rev()).take(suffix);
        for (offset, (before, after)) in kept_before.enumerate() {
            if before != after {
                edits.remeasure.push(start + offset);
            }
        }
        for (offset, (before, after)) in kept_after.enumerate() {
            if before != after {
                edits.remeasure.push(start + new.len() - 1 - offset);
            }
        }
        if removed > 0 || inserted > 0 {
            let first_changed = start + prefix;
            edits.splice = Some((first_changed..first_changed + removed, inserted));
            edits.remeasure.extend(first_changed.checked_sub(1));
            if suffix > 0 {
                edits.remeasure.push(first_changed + inserted);
            }
        }
        edits
    }

    pub(super) fn turn_for_entry(&self, entry: usize) -> Option<usize> {
        let turn = self
            .turns
            .partition_point(|turn| turn.first_entry() <= entry)
            .checked_sub(1)?;
        (entry < self.turns.get(turn)?.items.end).then_some(turn)
    }

    pub(super) fn turn_rows(&self, turn: usize) -> Range<usize> {
        let start = self.turn_rows.get(turn).copied().unwrap_or(self.rows.len());
        let end = self
            .turn_rows
            .get(turn + 1)
            .copied()
            .unwrap_or(self.rows.len());
        start..end
    }

    pub(super) fn row_for_entry(&self, entry: usize) -> Option<usize> {
        let turn_index = self.turn_for_entry(entry)?;
        let turn = self.turns.get(turn_index)?;
        let rows = self.turn_rows(turn_index);
        let before = self
            .rows
            .get(rows.clone())?
            .partition_point(|row| row.first_entry(turn) <= entry);
        Some(rows.start + before.saturating_sub(1))
    }

    pub(super) fn entry_for_row(&self, row: usize) -> Option<usize> {
        let row = self.rows.get(row)?;
        Some(row.first_entry(self.turns.get(row.turn)?))
    }
}

pub(super) fn entry_markdown(entry: &Entry) -> Option<&Entity<Markdown>> {
    match entry {
        Entry::Assistant { markdown, .. } | Entry::Thinking(markdown) => Some(markdown),
        _ => None,
    }
}

pub(super) fn column(content: impl IntoElement, gutter: f32) -> impl IntoElement {
    h_flex().w_full().justify_center().px(px(gutter)).child(
        div()
            .w_full()
            .max_w(px(CONTENT_WIDTH))
            .min_w_0()
            .child(content),
    )
}

pub(super) enum CopySource {
    Text(SharedString),
    Messages(Range<usize>),
}

pub(super) enum StripReveal {
    OnGroupHover(SharedString),
    When(bool),
}

impl StripReveal {
    pub(super) fn apply<E: gpui::InteractiveElement + Styled>(&self, element: E) -> E {
        match self {
            StripReveal::OnGroupHover(group) => element.visible_on_hover(group.clone()),
            StripReveal::When(true) => element,
            StripReveal::When(false) => element.invisible(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct TabState {
    pub(super) title: SharedString,
    pub(super) working: bool,
    pub(super) needs_input: bool,
}

pub(super) struct SaveTarget {
    pub(super) entry: usize,
    pub(super) source: CopySource,
    pub(super) from_agent: bool,
}

impl CopySource {
    pub(super) fn text(&self, chat: &ChatView, cx: &App) -> String {
        match self {
            CopySource::Text(text) => text.to_string(),
            CopySource::Messages(entries) => chat
                .entries(cx)
                .get(entries.clone())
                .unwrap_or_default()
                .iter()
                .filter_map(|entry| match entry {
                    Entry::Assistant { markdown, .. } => {
                        let source: &str = markdown.read(cx).source();
                        Some(source)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum TranscriptRow {
    ToolGroup,
    Other,
}

pub(super) fn top_gap(previous: TranscriptRow, current: TranscriptRow) -> f32 {
    if previous == TranscriptRow::ToolGroup || current == TranscriptRow::ToolGroup {
        SPACE_MD
    } else {
        SPACE_SM
    }
}
