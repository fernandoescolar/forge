//! Saving the conversation, and opening or deleting saved ones (see `history`).

use super::*;

impl Thread {
    /// Saves the conversation (in the background) if there is one worth keeping.
    pub(crate) fn persist(&self, cx: &mut Context<Self>) {
        let Some((agent_id, session_id)) = self.connected.clone() else { return };
        let entries = self.record_entries(self.entries.len(), cx);
        if !entries.iter().any(|e| matches!(e, RecordEntry::User { .. })) {
            return;
        }
        let record = self.record(agent_id, session_id, entries);
        let dir = self.history_dir.clone();
        cx.background_spawn(async move {
            if let Err(e) = history::save(&dir, &record) {
                log::error!("failed to save agent session: {e:#}");
            }
        })
        .detach();
    }

    /// The conversation as a saved record, with `entries`.
    pub(super) fn record(&self, agent_id: String, session_id: String, entries: Vec<RecordEntry>) -> SessionRecord {
        SessionRecord {
            session_id,
            agent_id,
            agent_name: self.agent_name.clone(),
            project_root: self.root.clone(),
            title: self.user_title.clone().or_else(|| self.agent_title.clone()).unwrap_or_else(|| history::title_for(&entries)),
            user_title: self.user_title.clone(),
            agent_title: self.agent_title.clone(),
            started_at: self.started_at,
            updated_at: history::now(),
            entries,
            files: self.files.clone(),
            mcp_off: self.mcp_off.iter().cloned().collect(),
            activity: self.activity.items.clone(),
        }
    }

    /// The first `count` entries as they are saved (what can't be saved left out).
    pub(super) fn record_entries(&self, count: usize, cx: &gpui::App) -> Vec<RecordEntry> {
        self.entries[..count.min(self.entries.len())]
            .iter()
            .enumerate()
            .filter_map(|(ix, e)| {
                Some(match e {
                    Entry::User(text, context) => RecordEntry::User { text: text.clone(), context: context.clone(), cursor: self.cursors.get(&ix).cloned() },
                    Entry::Agent(md) => RecordEntry::Agent { text: md.read(cx).source().to_string() },
                    Entry::Thought(md) => RecordEntry::Thought { text: md.read(cx).source().to_string() },
                    // A subagent's steps: its own call says what it did.
                    Entry::Tool { parent: Some(_), .. } => return None,
                    Entry::Tool { title, kind, status, .. } => RecordEntry::Tool { title: title.clone(), kind: kind.clone(), status: status.clone() },
                    Entry::Plan(id, items) => RecordEntry::Plan { items: items.clone(), id: id.clone() },
                    Entry::Permission { title, resolved, .. } => RecordEntry::System { text: format!("Permission: {title} → {}", resolved.clone().unwrap_or_else(|| "pending".into())) },
                    Entry::Review { diff, outcome, .. } => RecordEntry::System { text: format!("Edit {}: {}", diff.edit.path, outcome.unwrap_or("pending")) },
                    Entry::Commit { message, state, .. } => RecordEntry::System { text: format!("Commit \"{}\": {}", message.lines().next().unwrap_or_default(), crate::commit_proposal::outcome(state)) },
                    Entry::Push { plan, state, .. } => RecordEntry::System { text: format!("Push of {} to {}: {}", plan.branch, plan.target(), crate::push_proposal::outcome(plan, state)) },
                    Entry::Question { question, answer, .. } => RecordEntry::System { text: format!("Asked: {question} → {}", answer.as_deref().map(|a| if a.is_empty() { "skipped" } else { a }).unwrap_or("not answered")) },
                    Entry::Form { message, resolved, .. } => RecordEntry::System { text: format!("Asked: {message} → {}", resolved.as_deref().unwrap_or("not answered")) },
                    Entry::Remember { note, state, .. } => RecordEntry::System { text: format!("Note \"{}\": {}", note.read(cx).text(cx).trim(), state.outcome()) },
                    Entry::ExtensionTool { tool, state, .. } => RecordEntry::System { text: format!("{} ({}): {}", tool.title, tool.extension, state.outcome()) },
                    Entry::ForgeTool { name, state, .. } => RecordEntry::System { text: format!("{}: {}", forge_tool_title(name), state.outcome()) },
                    Entry::LspEdit { plan, state, .. } => RecordEntry::System { text: format!("Asked to {}: {}", plan.summary(), state.outcome()) },
                    Entry::Config { changes, state, .. } => RecordEntry::System { text: format!("Asked to change {}: {}", crate::configure::summary(changes), state.outcome()) },
                    Entry::Command { command, exit, .. } => RecordEntry::System { text: format!("Ran `{command}`: {}", exit.as_deref().unwrap_or("not run")) },
                    Entry::System(..) | Entry::Auth { .. } | Entry::Check(_) | Entry::Sessions(_) => return None,
                })
            })
            .collect()
    }

    /// Saved conversations of this project, newest first.
    pub fn history(&self) -> Vec<SessionSummary> {
        history::list(&self.history_dir, &self.root)
    }

    /// Shows a saved conversation; connecting resumes it.
    pub fn open_session(&mut self, summary: &SessionSummary, cx: &mut Context<Self>) {
        match history::load(&summary.file) {
            Ok(record) => {
                self.open_record(record, cx);
                self.system(format!("Saved conversation from {}. Resume it to carry on, or just send a message.", history::relative_time(summary.updated_at, history::now())), Color::Muted);
            }
            Err(e) => self.system(format!("{e:#}"), Color::Error),
        }
        self.changed(cx);
    }

    /// Shows the conversation `record` holds; connecting resumes its session.
    pub(crate) fn open_record(&mut self, record: SessionRecord, cx: &mut Context<Self>) {
        if self.status != Status::Disconnected {
            self.disconnect(cx);
        }
        if let Some(i) = self.agents.iter().position(|a| a.id == record.agent_id) {
            self.selected = i;
        }
        self.entries = record
            .entries
            .iter()
            .map(|e| match e {
                RecordEntry::User { text, context, .. } => Entry::User(text.clone(), context.clone()),
                RecordEntry::Agent { text } => Entry::Agent(cx.new(|cx| Markdown::new(text.clone().into(), Some(self.languages.clone()), None, cx))),
                RecordEntry::Thought { text } => Entry::Thought(cx.new(|cx| Markdown::new(text.clone().into(), Some(self.languages.clone()), None, cx))),
                RecordEntry::Tool { title, kind, status } => {
                    Entry::Tool { id: String::new(), title: title.clone(), kind: kind.clone(), status: status.clone(), detail: None, terminal: None, diffs: vec![], command: None, parent: None }
                }
                RecordEntry::Plan { items, id } => Entry::Plan(id.clone(), items.clone()),
                RecordEntry::System { text } => Entry::System(text.clone(), Color::Muted),
            })
            .collect();
        // One entry per saved one: the same indices.
        self.cursors = record.entries.iter().enumerate().filter_map(|(ix, e)| match e {
            RecordEntry::User { cursor: Some(cursor), .. } => Some((ix, cursor.clone())),
            _ => None,
        }).collect();
        self.files = record.files.clone();
        self.activity.restore(record.activity.clone());
        self.mcp_off = record.mcp_off.iter().cloned().collect();
        self.started_at = record.started_at;
        self.user_title = record.user_title.clone();
        self.agent_title = record.agent_title.clone();
        self.resume = Some(record);
        self.changed(cx);
    }

    /// Whether the thread can be forked before the message at `entry`: the agent forks
    /// sessions and said where its session stood then.
    pub fn can_fork_at(&self, entry: usize) -> bool {
        self.connected.is_some() && self.status == Status::Ready && self.session_can("fork") && self.cursors.contains_key(&entry)
    }

    /// Forks the thread before the message at `entry` (see `ThreadEvent::Fork`).
    pub(crate) fn fork_at(&mut self, entry: usize, cx: &mut Context<Self>) {
        let Some(Entry::User(text, _)) = self.entries.get(entry) else { return };
        if !self.can_fork_at(entry) {
            return;
        }
        let input = text.clone();
        let cursor = self.cursors.get(&entry).cloned();
        self.fork(entry, cursor, input, cx);
    }

    /// Whether the whole thread can be forked as it stands: the agent forks sessions (even
    /// one that doesn't say where each message starts).
    pub fn can_fork_thread(&self) -> bool {
        self.connected.is_some() && self.status == Status::Ready && self.session_can("fork") && self.entries.iter().any(|e| matches!(e, Entry::User(..)))
    }

    /// Forks the whole thread: a new one that goes on from here apart from this one.
    pub fn fork_thread(&mut self, cx: &mut Context<Self>) {
        if self.can_fork_thread() {
            self.fork(self.entries.len(), None, String::new(), cx);
        }
    }

    /// A new thread with the first `count` entries, whose session is forked at `cursor`
    /// (the whole session without one).
    fn fork(&mut self, count: usize, cursor: Option<String>, input: String, cx: &mut Context<Self>) {
        let Some((agent_id, session_id)) = self.connected.clone() else { return };
        let mut record = self.record(agent_id, session_id, self.record_entries(count, cx));
        let title = self.title().unwrap_or_else(|| "Thread".into());
        record.user_title = Some(format!("{title} (fork)"));
        cx.emit(ThreadEvent::Fork { record: Box::new(record), cursor, input });
    }

    /// Shows the conversation of `record` and, when connecting, forks its session at
    /// `cursor` instead of resuming it; `input` goes back in the input then.
    pub(crate) fn start_fork(&mut self, record: SessionRecord, cursor: Option<String>, input: String, cx: &mut Context<Self>) {
        let source = record.session_id.clone();
        self.open_record(record, cx);
        // The forked session's messages are not where the source's cursors point.
        self.cursors.clear();
        self.fork_from = Some((source, cursor));
        self.fork_input = (!input.is_empty()).then_some(input);
        self.changed(cx);
    }

    /// Opens the agent's session `session_id`, which Forge didn't save: connecting loads it
    /// and its history fills the thread.
    pub(crate) fn import_session(&mut self, agent_id: String, session_id: String, title: Option<String>, cx: &mut Context<Self>) {
        let record = SessionRecord {
            session_id,
            agent_id,
            agent_name: None,
            project_root: self.root.clone(),
            title: title.clone().unwrap_or_default(),
            user_title: None,
            agent_title: title,
            started_at: history::now(),
            updated_at: history::now(),
            entries: vec![],
            files: vec![],
            mcp_off: vec![],
            activity: vec![],
        };
        self.open_record(record, cx);
        self.importing = true;
        self.changed(cx);
    }

    /// Whether the agent lists its sessions (`session/list`) for this thread to open one.
    pub fn can_list_sessions(&self) -> bool {
        self.connected.is_some() && self.session_can("list")
    }

    /// Lists the agent's sessions in this folder in the thread, to open one.
    pub fn list_agent_sessions(&mut self, cx: &mut Context<Self>) {
        let Some((agent, current)) = self.connected.clone() else { return };
        let (rt, root) = (self.runtime.clone(), self.root.clone());
        let task = Tokio::spawn_result(cx, async move {
            let mut sessions = Vec::new();
            let mut cursor: Option<String> = None;
            // A few pages: the latest ones are what people look for.
            for _ in 0..3 {
                let mut params = json!({ "cwd": root.to_string_lossy() });
                if let Some(c) = &cursor {
                    params["cursor"] = json!(c);
                }
                let page = rt.rpc(&agent, "session/list", params).await?;
                sessions.extend(page.get("sessions").and_then(Value::as_array).cloned().unwrap_or_default());
                cursor = page.get("nextCursor").and_then(Value::as_str).map(str::to_string);
                if cursor.is_none() {
                    break;
                }
            }
            anyhow::Ok(sessions)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(list) => {
                        let sessions: Vec<AgentSession> = list
                            .iter()
                            .filter_map(|s| {
                                let id = s.get("sessionId")?.as_str()?.to_string();
                                (id != current).then(|| AgentSession {
                                    id,
                                    title: s.get("title").and_then(Value::as_str).map(str::to_string),
                                    updated: s.get("updatedAt").and_then(Value::as_str).map(str::to_string),
                                })
                            })
                            .collect();
                        if sessions.is_empty() {
                            this.system(format!("{} has no other sessions in this folder.", this.agent_label()), Color::Muted);
                        } else {
                            this.entries.push(Entry::Sessions(sessions));
                        }
                    }
                    Err(e) => this.system(format!("Couldn't list {}'s sessions: {e:#}", this.agent_label()), Color::Error),
                }
                this.changed(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Opens the agent's session `session_id` from a list (see `ThreadEvent::OpenAgentSession`).
    pub(crate) fn open_agent_session(&mut self, session_id: String, title: Option<String>, cx: &mut Context<Self>) {
        let Some((agent_id, _)) = self.connected.clone() else { return };
        cx.emit(ThreadEvent::OpenAgentSession { agent_id, session_id, title });
    }

    /// Stops the agent and deletes the saved conversation for good, unlike `disconnect`
    /// (which saves it).
    pub fn delete_conversation(&mut self, cx: &mut Context<Self>) {
        let file = self.session_id().map(|id| history::session_file(&self.history_dir, &self.root, id));
        self.stop_agent(true, cx);
        self.resume = None;
        self.status = Status::Disconnected;
        if let Some(file) = file.filter(|f| f.exists()) {
            if let Err(e) = history::delete(&file) {
                log::error!("{e:#}");
            }
        }
        self.changed(cx);
    }

    pub fn delete_session(&mut self, summary: &SessionSummary, cx: &mut Context<Self>) {
        if let Err(e) = history::delete(&summary.file) {
            log::error!("{e:#}");
        }
        self.changed(cx);
    }
}
