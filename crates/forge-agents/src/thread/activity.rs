//! What the agent did in the session, step by step, with when each step started and ended:
//! its commands, reads, edits, searches, MCP calls, skills and subagents, and what it asked
//! the user. The transcript (`entries`) says what happened but not when, and the saved
//! conversation keeps little of it; this log keeps both, and is saved with the session.
//!
//! It is worked out from the entries as they change (`sync`): each step has a key (its tool
//! call's id, or for Forge's own cards the card's place among cards of its kind), so working
//! it out again updates the step instead of adding one.

use super::*;
use serde::{Deserialize, Serialize};

/// What kind of step it is, as the panel groups them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Command,
    Read,
    Edit,
    Search,
    Web,
    Mcp,
    Skill,
    Subagent,
    /// A question to the user: a permission, a write to review, a question or a form.
    Asked,
    /// One of Forge's other tools (diagnostics, the debugger, settings…).
    Forge,
    Compaction,
    Other,
}

impl ActivityKind {
    pub const ALL: [ActivityKind; 12] = [
        ActivityKind::Command,
        ActivityKind::Read,
        ActivityKind::Edit,
        ActivityKind::Search,
        ActivityKind::Web,
        ActivityKind::Mcp,
        ActivityKind::Skill,
        ActivityKind::Subagent,
        ActivityKind::Asked,
        ActivityKind::Forge,
        ActivityKind::Compaction,
        ActivityKind::Other,
    ];

    /// Its name in the panel, plural (filter chips, counts).
    pub fn label(self) -> &'static str {
        match self {
            ActivityKind::Command => "Commands",
            ActivityKind::Read => "Reads",
            ActivityKind::Edit => "Edits",
            ActivityKind::Search => "Searches",
            ActivityKind::Web => "Web",
            ActivityKind::Mcp => "MCP",
            ActivityKind::Skill => "Skills",
            ActivityKind::Subagent => "Subagents",
            ActivityKind::Asked => "Asked you",
            ActivityKind::Forge => "Forge tools",
            ActivityKind::Compaction => "Compactions",
            ActivityKind::Other => "Other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityState {
    Running,
    /// Waiting for the user.
    Waiting,
    Done,
    Failed,
    /// Never said it ended: the turn ended (or was cancelled) with it running.
    Stopped,
}

impl ActivityState {
    pub fn is_open(self) -> bool {
        matches!(self, ActivityState::Running | ActivityState::Waiting)
    }
}

/// A step of the session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivityItem {
    /// What finds it again in the entries (see the module's doc).
    pub key: String,
    pub kind: ActivityKind,
    /// What it did, as the transcript says it: the command line, "Read src/a.rs"…
    pub label: String,
    /// More on it: the MCP server, the skill or kind of subagent, the user's answer, the
    /// command's exit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub state: ActivityState,
    /// The user message it answers (1 for the first).
    pub turn: u32,
    /// Milliseconds since the Unix epoch.
    pub started: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<u64>,
    /// The subagent that made it (its key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

impl ActivityItem {
    /// How long it took, or has taken so far.
    pub fn duration_ms(&self, now: u64) -> u64 {
        self.finished.unwrap_or(now).saturating_sub(self.started)
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or_default()
}

/// What a tool call is, learned when it starts (its update says less): kept by tool call id.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ToolMeta {
    pub kind: ActivityKind,
    pub detail: Option<String>,
    /// Forge's own tool, whose card is its step (`run_command`): not a step of its own.
    pub hidden: bool,
}

/// The log, and where working it out again can start.
#[derive(Default)]
pub(crate) struct ActivityLog {
    pub items: Vec<ActivityItem>,
    index: HashMap<String, usize>,
    /// Tool calls' kinds, by id (see [`ToolMeta`]).
    pub meta: HashMap<String, ToolMeta>,
    /// Entries before this one have nothing left to change: (entry, turn there, cards of
    /// each kind before it).
    from: (usize, u32, [usize; CARD_KINDS]),
    /// How many entries there were last time (fewer: one was taken out; start over).
    seen: usize,
}

const CARD_KINDS: usize = 4;

impl ActivityLog {
    pub fn clear(&mut self) {
        *self = ActivityLog::default();
    }

    /// Takes a saved session's log: its keys can't meet the new entries' (those start
    /// counting again), so they are made its own.
    pub fn restore(&mut self, items: Vec<ActivityItem>) {
        self.clear();
        let keys: HashMap<String, String> = items.iter().enumerate().map(|(ix, item)| (item.key.clone(), format!("saved:{ix}"))).collect();
        self.items = items
            .into_iter()
            .enumerate()
            .map(|(ix, mut item)| {
                item.key = format!("saved:{ix}");
                item.parent = item.parent.and_then(|p| keys.get(&p).cloned());
                // Whatever was running when it was saved isn't any more.
                if item.state.is_open() {
                    item.state = ActivityState::Stopped;
                }
                item
            })
            .collect();
        self.index = self.items.iter().enumerate().map(|(ix, item)| (item.key.clone(), ix)).collect();
    }

    /// A saved step's key in the saved session, for the entries (none: they have no ids).
    pub fn is_saved(key: &str) -> bool {
        key.starts_with("saved:")
    }

    /// Works the log out again from `entries`: new steps join it, steps that changed are
    /// updated, and steps that end get their time. `busy`: the agent is in a turn (when it
    /// isn't, nothing is still running).
    pub fn sync(&mut self, entries: &[Entry], busy: bool, cx: &gpui::App) {
        let now = now_ms();
        if entries.len() < self.seen {
            self.from = (0, 0, [0; CARD_KINDS]);
        }
        self.seen = entries.len();
        let (start, mut turn, mut cards) = self.from;
        let start = start.min(entries.len());
        // The current turn is always looked at again (its entries can still change or go).
        let last_user = entries.iter().rposition(|e| matches!(e, Entry::User(..)));
        let mut settled: Option<(usize, u32, [usize; CARD_KINDS])> = None;
        for (ix, entry) in entries.iter().enumerate().skip(start) {
            if matches!(entry, Entry::User(..)) {
                if Some(ix) == last_user && settled.is_none() {
                    settled = Some((ix, turn, cards));
                }
                turn += 1;
                continue;
            }
            let Some(step) = describe(entry, &mut cards, &self.meta, cx) else { continue };
            let open = self.upsert(step, turn.max(1), busy, now);
            if open && settled.is_none() {
                // (The cards of this one's kind before it: it is counted again from here.)
                let mut before = cards;
                if let Some(card) = card_kind(entry) {
                    before[card] -= 1;
                }
                settled = Some((ix, turn, before));
            }
        }
        self.from = settled.unwrap_or((entries.len(), turn, cards));
    }

    /// Adds or updates a step; whether it is still open.
    fn upsert(&mut self, step: Step, turn: u32, busy: bool, now: u64) -> bool {
        let mut state = step.state;
        // (Forge's own cards say themselves when they end.)
        if !busy && step.agents && state == ActivityState::Running {
            state = ActivityState::Stopped;
        }
        let ix = match self.index.get(&step.key) {
            Some(&ix) => ix,
            None => {
                self.index.insert(step.key.clone(), self.items.len());
                self.items.push(ActivityItem { key: step.key, kind: step.kind, label: step.label, detail: step.detail, state, turn, started: now, finished: (!state.is_open()).then_some(now), parent: step.parent });
                return state.is_open();
            }
        };
        let item = &mut self.items[ix];
        if item.label != step.label && !step.label.is_empty() {
            item.label = step.label;
        }
        if step.detail.is_some() && item.detail != step.detail {
            item.detail = step.detail;
        }
        item.kind = step.kind;
        if item.state != state {
            // Stopped when the turn ended, then it said it ended after all: it ended then.
            if !(item.state == ActivityState::Stopped && state.is_open()) {
                if state.is_open() {
                    item.finished = None;
                } else if item.finished.is_none() {
                    item.finished = Some(now);
                }
                item.state = state;
            }
        }
        item.state.is_open()
    }

    pub fn get(&self, key: &str) -> Option<&ActivityItem> {
        self.index.get(key).map(|&ix| &self.items[ix])
    }
}

/// A step as the entries say it, before it has times.
struct Step {
    key: String,
    kind: ActivityKind,
    label: String,
    detail: Option<String>,
    state: ActivityState,
    parent: Option<String>,
    /// A tool call the agent reports: it may never say it ended.
    agents: bool,
}

/// Forge's cards that are steps, counted to give each a key.
fn card_kind(entry: &Entry) -> Option<usize> {
    match entry {
        Entry::Command { .. } => Some(0),
        Entry::Review { .. } => Some(1),
        Entry::Question { .. } => Some(2),
        Entry::Form { .. } => Some(3),
        _ => None,
    }
}

fn tool_state(status: &str) -> ActivityState {
    match status {
        "completed" => ActivityState::Done,
        "failed" => ActivityState::Failed,
        _ => ActivityState::Running,
    }
}

fn edit_state(state: &crate::forge_tools::EditState) -> ActivityState {
    use crate::forge_tools::EditState;
    match state {
        EditState::Waiting => ActivityState::Waiting,
        EditState::Applying => ActivityState::Running,
        EditState::Applied => ActivityState::Done,
        _ => ActivityState::Failed,
    }
}

/// The kind of a tool call from its ACP `kind` alone (saved ones, and agents that say no more).
pub(crate) fn kind_of(acp_kind: &str) -> Option<ActivityKind> {
    Some(match acp_kind {
        "execute" => ActivityKind::Command,
        "read" => ActivityKind::Read,
        "edit" | "delete" | "move" => ActivityKind::Edit,
        "search" => ActivityKind::Search,
        "fetch" => ActivityKind::Web,
        // The agent's own checklist and mode changes: the plan shows them.
        "think" | "switch_mode" => return None,
        _ => ActivityKind::Other,
    })
}

fn describe(entry: &Entry, cards: &mut [usize; CARD_KINDS], meta: &HashMap<String, ToolMeta>, cx: &gpui::App) -> Option<Step> {
    let mut card = |entry: &Entry, name: &str| {
        let kind = card_kind(entry).expect("a card");
        let n = cards[kind];
        cards[kind] += 1;
        format!("{name}:{n}")
    };
    Some(match entry {
        Entry::Tool { id, title, kind, status, command, parent, .. } => {
            if id.is_empty() {
                return None;
            }
            let (kind, detail) = match meta.get(id) {
                Some(m) if m.hidden => return None,
                Some(m) => (m.kind, m.detail.clone()),
                None => (kind_of(kind)?, None),
            };
            let label = match (kind, command) {
                (ActivityKind::Command, Some(command)) => command.lines().next().unwrap_or_default().trim().to_string(),
                _ => title.clone(),
            };
            Step { key: format!("tool:{id}"), kind, label, detail, state: tool_state(status), parent: parent.as_ref().map(|p| format!("tool:{p}")), agents: true }
        }
        Entry::Command { command, state, exit, .. } => Step {
            key: card(entry, "command"),
            kind: ActivityKind::Command,
            label: command.lines().next().unwrap_or_default().trim().to_string(),
            detail: exit.clone(),
            state: edit_state(state),
            parent: None,
            agents: false,
        },
        Entry::Permission { request_id, title, resolved, .. } => {
            let state = match resolved.as_deref() {
                None => ActivityState::Waiting,
                Some(answer) if is_no(answer) => ActivityState::Failed,
                Some(_) => ActivityState::Done,
            };
            Step { key: format!("permission:{request_id}"), kind: ActivityKind::Asked, label: format!("Permission: {title}"), detail: resolved.clone(), state, parent: None, agents: false }
        }
        Entry::Review { diff, outcome, reply, .. } => {
            let state = match (outcome, reply) {
                (Some(o), _) if is_no(o) => ActivityState::Failed,
                (Some(_), _) | (None, None) => ActivityState::Done,
                (None, Some(_)) => ActivityState::Waiting,
            };
            Step { key: card(entry, "review"), kind: ActivityKind::Asked, label: format!("Review the edit of {}", diff.edit.path), detail: outcome.map(str::to_string), state, parent: None, agents: false }
        }
        Entry::Question { question, answer, .. } => Step {
            key: card(entry, "question"),
            kind: ActivityKind::Asked,
            label: question.lines().next().unwrap_or_default().to_string(),
            detail: answer.as_ref().map(|a| if a.is_empty() { "Skipped".to_string() } else { a.clone() }),
            state: if answer.is_some() { ActivityState::Done } else { ActivityState::Waiting },
            parent: None,
            agents: false,
        },
        Entry::Form { message, resolved, .. } => Step {
            key: card(entry, "form"),
            kind: ActivityKind::Asked,
            label: message.lines().next().unwrap_or_default().to_string(),
            detail: resolved.clone(),
            state: if resolved.is_some() { ActivityState::Done } else { ActivityState::Waiting },
            parent: None,
            agents: false,
        },
        _ => {
            let _ = cx;
            return None;
        }
    })
}

/// Whether the user's answer was no.
fn is_no(answer: &str) -> bool {
    let a = answer.to_lowercase();
    ["reject", "deny", "denied", "don't", "no", "cancel", "declin", "skip", "undo", "discard"].iter().any(|w| a.starts_with(w))
}

/// What a new tool call (ACP `tool_call`) is: an MCP server's tool, a skill, a subagent,
/// one of Forge's tools, or what its ACP kind says. `servers`: the MCP servers by name,
/// Forge's first.
pub(crate) fn tool_meta(u: &Value, servers: &[String]) -> Option<ToolMeta> {
    let tool_name = u.pointer("/_meta/claudeCode/toolName").or_else(|| u.get("name")).and_then(Value::as_str).unwrap_or_default();
    let input = u.get("rawInput");
    let input_str = |k: &str| input.and_then(|i| i.get(k)).and_then(Value::as_str).map(str::to_string);
    let meta = |kind, detail| Some(ToolMeta { kind, detail, hidden: false });
    match tool_name {
        "Skill" => return meta(ActivityKind::Skill, input_str("skill").or_else(|| input_str("command"))),
        "Task" | "Agent" => return meta(ActivityKind::Subagent, input_str("subagent_type")),
        _ => {}
    }
    // Forge's own tools: what each does.
    let forge = crate::forge_mcp::SERVER_NAME;
    let names = [Some(tool_name), u.get("title").and_then(Value::as_str)];
    if let Some(tool) = names.into_iter().flatten().find_map(|n| n.strip_prefix(&format!("mcp__{forge}__")).or_else(|| n.strip_prefix(&format!("{forge}_"))).or_else(|| n.strip_prefix(&format!("{forge}-")))) {
        let kind = match tool {
            // Its card is the step.
            "run_command" => return Some(ToolMeta { kind: ActivityKind::Command, detail: None, hidden: true }),
            "run_tests" => ActivityKind::Command,
            "read_file" => ActivityKind::Read,
            "search" | "workspace_symbols" | "find_references" | "go_to_definition" | "git_history" | "document_symbols" => ActivityKind::Search,
            _ => ActivityKind::Forge,
        };
        return meta(kind, Some(tool.to_string()));
    }
    if let Some(server) = super::tool_display::tool_server(u, servers.get(1..).unwrap_or_default()) {
        return meta(ActivityKind::Mcp, Some(server));
    }
    if let Some(server) = tool_name.strip_prefix("mcp__").and_then(|rest| rest.split_once("__")).map(|(s, _)| s.to_string()) {
        return meta(ActivityKind::Mcp, Some(server));
    }
    let kind = u.get("kind").and_then(Value::as_str).unwrap_or_default();
    meta(kind_of(kind)?, None)
}

/// Sums over a session's steps, for the panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActivityStats {
    /// Steps of each kind, and how many failed.
    pub by_kind: Vec<(ActivityKind, usize, usize)>,
    /// Commands run more than once, most first: (command, times, failed).
    pub repeated_commands: Vec<(String, usize, usize)>,
    /// Files read more than once, most first.
    pub reread: Vec<(String, usize)>,
    /// MCP calls per server, most first.
    pub mcp: Vec<(String, usize)>,
    /// Subagents: what each was asked, how many steps it took and how long.
    pub subagents: Vec<(String, usize, u64)>,
    /// Time spent waiting for the user's answers.
    pub waiting_ms: u64,
}

pub fn stats(items: &[ActivityItem], now: u64) -> ActivityStats {
    let mut stats = ActivityStats::default();
    for kind in ActivityKind::ALL {
        let of_kind = items.iter().filter(|i| i.kind == kind);
        let (n, failed) = of_kind.fold((0, 0), |(n, f), i| (n + 1, f + usize::from(i.state == ActivityState::Failed)));
        if n > 0 {
            stats.by_kind.push((kind, n, failed));
        }
    }
    let mut commands: Vec<(String, usize, usize)> = Vec::new();
    let mut reads: Vec<(String, usize)> = Vec::new();
    let mut mcp: Vec<(String, usize)> = Vec::new();
    for item in items {
        match item.kind {
            ActivityKind::Command => match commands.iter_mut().find(|(c, ..)| *c == item.label) {
                Some((_, n, f)) => {
                    *n += 1;
                    *f += usize::from(item.state == ActivityState::Failed);
                }
                None => commands.push((item.label.clone(), 1, usize::from(item.state == ActivityState::Failed))),
            },
            ActivityKind::Read => match reads.iter_mut().find(|(r, _)| *r == item.label) {
                Some((_, n)) => *n += 1,
                None => reads.push((item.label.clone(), 1)),
            },
            ActivityKind::Mcp => {
                let server = item.detail.clone().unwrap_or_default();
                match mcp.iter_mut().find(|(s, _)| *s == server) {
                    Some((_, n)) => *n += 1,
                    None => mcp.push((server, 1)),
                }
            }
            ActivityKind::Subagent => {
                let steps = items.iter().filter(|i| i.parent.as_deref() == Some(item.key.as_str())).count();
                stats.subagents.push((item.label.clone(), steps, item.duration_ms(now)));
            }
            ActivityKind::Asked => stats.waiting_ms += item.duration_ms(now),
            _ => {}
        }
    }
    commands.retain(|(_, n, _)| *n > 1);
    commands.sort_by_key(|c| std::cmp::Reverse(c.1));
    reads.retain(|(_, n)| *n > 1);
    reads.sort_by_key(|r| std::cmp::Reverse(r.1));
    mcp.sort_by_key(|m| std::cmp::Reverse(m.1));
    (stats.repeated_commands, stats.reread, stats.mcp) = (commands, reads, mcp);
    stats
}

/// A duration as people say it: "850 ms", "12 s", "3 min 5 s", "1 h 20 min".
pub fn duration_text(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0 => format!("{ms} ms"),
        1..=59 => format!("{s} s"),
        60..=3599 if s.is_multiple_of(60) => format!("{} min", s / 60),
        60..=3599 => format!("{} min {} s", s / 60, s % 60),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

impl Thread {
    /// The session's steps, oldest first (see `activity`).
    pub fn steps(&self) -> &[ActivityItem] {
        &self.activity.items
    }

    /// The entry a step is in, to show it in the conversation (a subagent's step: the
    /// subagent's call). `None` for steps of a saved session, which have no entries.
    pub(crate) fn activity_entry(&self, key: &str) -> Option<usize> {
        if ActivityLog::is_saved(key) {
            return None;
        }
        let key = self.activity.get(key).and_then(|i| i.parent.clone()).unwrap_or_else(|| key.to_string());
        if let Some(id) = key.strip_prefix("tool:") {
            return self.entries.iter().position(|e| matches!(e, Entry::Tool { id: i, .. } if i == id));
        }
        if let Some(id) = key.strip_prefix("permission:") {
            return self.entries.iter().position(|e| matches!(e, Entry::Permission { request_id, .. } if request_id == id));
        }
        let (name, n) = key.split_once(':')?;
        let n: usize = n.parse().ok()?;
        let card = match name {
            "command" => 0,
            "review" => 1,
            "question" => 2,
            "form" => 3,
            _ => return None,
        };
        self.entries.iter().enumerate().filter(|(_, e)| card_kind(e) == Some(card)).nth(n).map(|(ix, _)| ix)
    }

    /// Works the activity log out again (on every change of the thread).
    pub(super) fn sync_activity(&mut self, cx: &gpui::App) {
        let busy = self.status == Status::Busy;
        self.activity.sync(&self.entries, busy, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_what_a_tool_call_is() {
        let servers = vec!["forge".to_string(), "github".to_string()];
        let kind = |u: Value| tool_meta(&u, &servers).map(|m| (m.kind, m.detail, m.hidden));
        assert_eq!(kind(json!({ "kind": "execute", "title": "ls" })), Some((ActivityKind::Command, None, false)));
        assert_eq!(kind(json!({ "kind": "think", "title": "TodoWrite" })), None);
        assert_eq!(kind(json!({ "kind": "other", "_meta": { "claudeCode": { "toolName": "Skill" } }, "rawInput": { "skill": "release" } })), Some((ActivityKind::Skill, Some("release".into()), false)));
        assert_eq!(kind(json!({ "kind": "other", "_meta": { "claudeCode": { "toolName": "Task" } }, "rawInput": { "subagent_type": "Explore" } })), Some((ActivityKind::Subagent, Some("Explore".into()), false)));
        assert_eq!(kind(json!({ "kind": "other", "title": "mcp__github__list_prs" })), Some((ActivityKind::Mcp, Some("github".into()), false)));
        assert_eq!(kind(json!({ "kind": "other", "title": "mcp__forge__read_file" })), Some((ActivityKind::Read, Some("read_file".into()), false)));
        assert_eq!(kind(json!({ "kind": "other", "title": "mcp__forge__run_command" })).map(|k| k.2), Some(true));
    }

    #[test]
    fn sums_up_the_steps() {
        let item = |key: &str, kind, label: &str, state, started, finished: Option<u64>, parent: Option<&str>| ActivityItem { key: key.into(), kind, label: label.into(), detail: None, state, turn: 1, started, finished, parent: parent.map(str::to_string) };
        let items = vec![
            item("1", ActivityKind::Command, "cargo build", ActivityState::Failed, 0, Some(10), None),
            item("2", ActivityKind::Command, "cargo build", ActivityState::Done, 10, Some(20), None),
            item("3", ActivityKind::Read, "Read a.rs", ActivityState::Done, 0, Some(1), None),
            item("4", ActivityKind::Read, "Read a.rs", ActivityState::Done, 0, Some(1), None),
            item("5", ActivityKind::Subagent, "Look around", ActivityState::Done, 0, Some(5_000), None),
            item("6", ActivityKind::Read, "Read b.rs", ActivityState::Done, 0, Some(1), Some("5")),
            item("7", ActivityKind::Asked, "Permission: rm", ActivityState::Done, 100, Some(2_100), None),
        ];
        let s = stats(&items, 10_000);
        assert_eq!(s.by_kind[0], (ActivityKind::Command, 2, 1));
        assert_eq!(s.repeated_commands, vec![("cargo build".to_string(), 2, 1)]);
        assert_eq!(s.reread, vec![("Read a.rs".to_string(), 2)]);
        assert_eq!(s.subagents, vec![("Look around".to_string(), 1, 5_000)]);
        assert_eq!(s.waiting_ms, 2_000);
    }

    #[test]
    fn says_durations_as_people_do() {
        assert_eq!(duration_text(850), "850 ms");
        assert_eq!(duration_text(12_400), "12 s");
        assert_eq!(duration_text(185_000), "3 min 5 s");
        assert_eq!(duration_text(4_800_000), "1 h 20 min");
    }
}
