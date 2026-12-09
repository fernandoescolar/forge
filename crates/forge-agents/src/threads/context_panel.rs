//! The thread's context panel, beside the conversation: the agent's plan as it stands and
//! the files it touched in the session (changed, created, deleted, or only read). Changes
//! waiting for review are kept or undone from their row; any file opens with a click.
//! Following the agent in the file it works in starts from here too.

use gpui::prelude::FluentBuilder as _;
use gpui::TaskExt as _;
use editor::Editor;
use gpui::{AnyElement, App, AppContext as _, Context, Entity, Focusable as _, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, StatefulInteractiveElement as _, Styled as _, div, px};
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonCommon as _, ButtonSize, ButtonStyle, Clickable as _, Color, Disableable as _, Icon, IconButton, IconName, IconSize, Label, LabelCommon as _, LabelSize, Tooltip, VisibleOnHover as _, h_flex, v_flex,
};

use super::ThreadView;
use crate::guidance::{Guidance, InstructionFile, Source};
use crate::thread::{McpServerInfo, McpState, SessionFile, Status};

/// The form that adds an MCP server: its name, and its command line or address.
pub(super) struct McpForm {
    name: Entity<Editor>,
    target: Entity<Editor>,
    error: Option<String>,
}

const CONTEXT_KEY: &str = "forge-agents-context";

#[cfg(test)]
thread_local! {
    static CONTEXT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Whether a thread shows its context panel: as the user left it last, shown until then.
pub(super) fn context_by_default(cx: &App) -> bool {
    #[cfg(test)]
    {
        let _ = cx;
        CONTEXT.with(|c| c.get()).unwrap_or(true)
    }
    #[cfg(not(test))]
    {
        db::kvp::KeyValueStore::global(cx).read_kvp(CONTEXT_KEY).ok().flatten().as_deref() != Some("false")
    }
}

fn remember_context(on: bool, cx: &App) {
    #[cfg(test)]
    {
        let _ = cx;
        CONTEXT.with(|c| c.set(Some(on)));
        return;
    }
    #[allow(unreachable_code)]
    let kvp = db::kvp::KeyValueStore::global(cx);
    cx.background_spawn(async move {
        if let Err(e) = kvp.write_kvp(CONTEXT_KEY.to_string(), on.to_string()).await {
            log::warn!("remembering whether to show the thread's context: {e:#}")
        }
    })
    .detach();
}

/// A command the agent ran in the conversation, for the panel: its own (an `execute` tool
/// call) or through Forge (`run_command`).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RanCommand {
    pub entry: usize,
    pub text: String,
    pub state: RunState,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum RunState {
    Running,
    Waiting,
    Done,
    Failed,
}

/// The commands the agent ran in `thread`'s conversation, in order.
pub(super) fn ran_commands(thread: &crate::thread::Thread) -> Vec<RanCommand> {
    use crate::forge_tools::EditState;
    use crate::thread::Entry;
    thread
        .entries
        .iter()
        .enumerate()
        .filter_map(|(entry, e)| {
            let (text, state) = match e {
                Entry::Tool { kind, parent: None, title, command, status, .. } if kind == "execute" => {
                    let state = match status.as_str() {
                        "completed" => RunState::Done,
                        "failed" => RunState::Failed,
                        _ => RunState::Running,
                    };
                    (command.clone().unwrap_or_else(|| title.clone()), state)
                }
                Entry::Command { command, state, .. } => {
                    let state = match state {
                        EditState::Waiting => RunState::Waiting,
                        EditState::Applying => RunState::Running,
                        EditState::Applied => RunState::Done,
                        _ => RunState::Failed,
                    };
                    (command.clone(), state)
                }
                _ => return None,
            };
            let text = text.lines().next().unwrap_or_default().trim().to_string();
            (!text.is_empty() && text != "Run a command").then_some(RanCommand { entry, text, state })
        })
        .collect()
}

/// Commands shown at most; the earlier ones are counted.
const COMMANDS_SHOWN: usize = 12;

/// How a file of the session shows: what the agent did to it.
fn file_note(file: &SessionFile) -> Option<(&'static str, Color)> {
    if file.deleted {
        Some(("deleted", Color::Deleted))
    } else if file.created {
        Some(("new", Color::Created))
    } else if file.written {
        Some(("edited", Color::Modified))
    } else {
        None
    }
}

impl ThreadView {
    /// Whether the thread has something of its own for the panel: files, a plan, or MCP
    /// servers besides Forge's.
    pub(super) fn has_context(&self, cx: &App) -> bool {
        let thread = self.thread.read(cx);
        !thread.files().is_empty() || thread.current_plan().is_some() || thread.mcp_overview().iter().any(|s| !s.builtin) || !ran_commands(thread).is_empty()
    }

    /// The panel shows: open, with something in it (or asked for), and the follow pane
    /// not in its place.
    pub(super) fn context_visible(&self, cx: &App) -> bool {
        self.context_open && (self.context_asked || self.has_context(cx)) && !(self.follow.is_some() && !self.follow_hidden)
    }

    pub(super) fn toggle_context(&mut self, cx: &mut Context<Self>) {
        // Asked for while the follow pane is in its place: the panel takes it back.
        if self.context_open && self.follow.is_some() && !self.follow_hidden {
            self.follow_hidden = true;
        } else if self.context_visible(cx) {
            (self.context_open, self.context_asked) = (false, false);
            remember_context(false, cx);
        } else {
            // Even with nothing in it yet: to add an MCP server.
            (self.context_open, self.context_asked) = (true, true);
            remember_context(true, cx);
            self.refresh_guidance(cx);
        }
        cx.notify();
    }

    /// Reads again what guides the agent (instructions, memory, skills and prompts): they
    /// are files, read off the main thread and kept for the panel to paint.
    pub(super) fn refresh_guidance(&mut self, cx: &mut Context<Self>) {
        let thread = self.thread.read(cx);
        let (root, files, kind) = (thread.root().clone(), thread.instructions_files(), thread.agent_kind());
        let (user_file, home) = (crate::rules::user_file(), crate::agent_setup::dirs_home());
        let task = cx.background_spawn(async move { crate::guidance::gather(&root, &user_file, &files, &kind, home.as_deref()) });
        self._guidance_task = Some(cx.spawn(async move |this, cx| {
            let guidance = task.await;
            this.update(cx, |this, cx| {
                if this.guidance != guidance {
                    this.guidance = guidance;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    #[cfg(test)]
    pub(super) fn set_guidance(&mut self, guidance: Guidance) {
        self.guidance = guidance;
    }

    /// Puts the prompt `/name` in the input, to say what it is about and send it.
    pub(super) fn insert_prompt(&mut self, name: &str, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let text = format!("/{name} ");
        self.input.update(cx, |e, cx| {
            e.set_text(text, window, cx);
            e.move_to_end(&editor::actions::MoveToEnd, window, cx);
        });
        window.focus(&self.input.focus_handle(cx), cx);
    }

    /// The panel's sections on what guides the agent: the instructions it gets (Forge's
    /// and the ones it reads itself, with its memory), and the user's skills and prompts.
    fn render_guidance(&self, sent: &[String], cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.theme().colors().clone();
        let mut rows: Vec<AnyElement> = Vec::new();
        let row = |id: (&'static str, usize), icon: IconName, color: Color, name: String, detail: Option<String>, note: Option<(String, Color)>, tooltip: String| {
            h_flex()
                .id(id)
                .gap_1p5()
                .px_3()
                .h(ui::rems_from_px(24_f32))
                .cursor_pointer()
                .hover(|el| el.bg(colors.element_hover))
                .tooltip(Tooltip::text(tooltip))
                .child(Icon::new(icon).size(IconSize::Small).color(color))
                .child(div().flex_none().max_w(px(180.)).child(Label::new(name).size(LabelSize::Small).truncate()))
                .child(div().flex_1().min_w_0().children(detail.map(|d| Label::new(d).size(LabelSize::XSmall).color(Color::Muted).truncate())))
                .children(note.map(|(text, color)| Label::new(text).size(LabelSize::XSmall).color(color)))
        };
        let title = |text: &str, count: usize| {
            h_flex()
                .gap_1p5()
                .px_3()
                .pt_2()
                .pb_1()
                .child(Label::new(text.to_string()).size(LabelSize::XSmall).weight(FontWeight::SEMIBOLD).color(Color::Muted))
                .child(Label::new(count.to_string()).size(LabelSize::XSmall).color(Color::Muted))
                .into_any_element()
        };

        let Guidance { instructions, skills, prompts } = &self.guidance;
        rows.push(title("INSTRUCTIONS AND MEMORY", instructions.iter().filter(|i| i.exists).count()));
        for (ix, file) in instructions.iter().enumerate() {
            let InstructionFile { label, path, exists, source, sent_as, notes } = file.clone();
            let was_sent = sent_as.as_ref().is_some_and(|name| sent.contains(name));
            let (icon, color) = match (&source, exists) {
                (_, false) => (IconName::Plus, Color::Muted),
                (Source::Memory, _) => (IconName::Sparkle, Color::Accent),
                (Source::Agent, _) => (IconName::File, Color::Muted),
                _ => (IconName::File, if was_sent { Color::Success } else { Color::Muted }),
            };
            let note = match (&source, exists) {
                (_, false) => Some(("create".to_string(), Color::Muted)),
                (Source::Project, _) if notes > 0 => Some((format!("{notes} note{}", if notes == 1 { "" } else { "s" }), Color::Accent)),
                (Source::Yours | Source::Project, _) if was_sent => Some(("sent".to_string(), Color::Success)),
                (Source::Agent | Source::Memory, _) => Some(("its own".to_string(), Color::Muted)),
                _ => None,
            };
            let what = match source {
                Source::Yours => "Your instructions for every project: Forge sends them with the first message of a session",
                Source::Project => "This project's instructions: Forge sends them with the first message of a session, and agents' notes go here",
                Source::Agent => "The agent reads this file by itself",
                Source::Memory => "What the agent wrote down about this project, for its next sessions",
            };
            let tooltip = if exists { format!("{what}. Click to open {}", path.display()) } else { format!("{what}. Click to write it") };
            let detail = (source == Source::Yours).then(|| "every project".to_string());
            rows.push(row(("context-instructions", ix), icon, color, label, detail, note, tooltip).on_click(cx.listener(move |this, _, window, cx| this.open_file(path.clone(), window, cx))).into_any_element());
        }

        rows.push(title("SKILLS AND PROMPTS", skills.len() + prompts.len()));
        for (ix, prompt) in prompts.iter().enumerate() {
            let (name, path) = (prompt.name.clone(), prompt.path.clone());
            let group = format!("context-prompt-{ix}");
            rows.push(
                row(("context-prompt", ix), IconName::Slash, Color::Muted, format!("/{name}"), Some(prompt.description.clone()).filter(|d| !d.is_empty()), None, "Your prompt: click to put it in the message".into())
                    .group(group.clone())
                    .child(
                        div().flex_none().visible_on_hover(group).child(
                            IconButton::new(("context-prompt-open", ix), IconName::Pencil)
                                .icon_size(IconSize::XSmall)
                                .tooltip(Tooltip::text("Edit the prompt"))
                                .on_click(cx.listener(move |this, _, window, cx| this.open_file(path.clone(), window, cx))),
                        ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.insert_prompt(&name, window, cx)))
                    .into_any_element(),
            );
        }
        for (ix, skill) in skills.iter().enumerate() {
            let path = skill.path.clone();
            rows.push(
                row(("context-skill", ix), IconName::Sparkle, Color::Muted, skill.name.clone(), Some(skill.description.clone()).filter(|d| !d.is_empty()), Some(("skill".into(), Color::Muted)), "A skill: the agent reads it when the task matches. Click to open it".into())
                    .on_click(cx.listener(move |this, _, window, cx| this.open_file(path.clone(), window, cx)))
                    .into_any_element(),
            );
        }
        if skills.is_empty() && prompts.is_empty() {
            rows.push(
                div()
                    .px_3()
                    .child(Label::new("Markdown files in .forge/prompts are your / commands; in .forge/skills, instructions the agent picks up when the task matches.").size(LabelSize::XSmall).color(Color::Muted))
                    .into_any_element(),
            );
        }
        rows
    }

    fn start_mcp_form(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let field = |placeholder: &str, window: &mut gpui::Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(placeholder, window, cx);
                editor
            })
        };
        let form = McpForm { name: field("Name (optional)", window, cx), target: field("Command, or https://… address", window, cx), error: None };
        form.target.focus_handle(cx).focus(window, cx);
        self.mcp_form = Some(form);
        cx.notify();
    }

    /// Adds the server the form describes to agents.json (`add`), or drops the form.
    pub(super) fn finish_mcp_form(&mut self, add: bool, cx: &mut Context<Self>) {
        let Some(form) = self.mcp_form.as_mut() else { return };
        if add {
            match crate::thread::server_from_input(&form.name.read(cx).text(cx), &form.target.read(cx).text(cx)) {
                Ok(server) => {
                    // Listed for every thread; this one's agent gets it when it starts again.
                    match crate::settings::try_global(cx) {
                        Some(settings) => settings.update(cx, |s, cx| s.upsert_mcp_server(server, cx)),
                        None => form.error = Some("Forge's agent settings aren't loaded.".into()),
                    }
                }
                Err(e) => form.error = Some(e),
            }
            if self.mcp_form.as_ref().is_some_and(|f| f.error.is_some()) {
                return cx.notify();
            }
        }
        self.mcp_form = None;
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn fill_mcp_form(&mut self, name: &str, target: &str, window: &mut gpui::Window, cx: &mut Context<Self>) {
        self.start_mcp_form(window, cx);
        let form = self.mcp_form.as_ref().unwrap();
        form.name.update(cx, |e, cx| e.set_text(name, window, cx));
        form.target.update(cx, |e, cx| e.set_text(target, window, cx));
    }

    fn remove_mcp_server(&mut self, name: String, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let detail = format!("“{name}” goes from agents.json, for every thread and project. This thread's agent keeps it until it starts again.");
        let answer = window.prompt(gpui::PromptLevel::Warning, "Remove this MCP server?", Some(&detail), &["Remove", "Cancel"], cx);
        cx.spawn(async move |_, cx| {
            if answer.await.ok() == Some(0)
                && let Some(settings) = cx.update(|cx| crate::settings::try_global(cx))
            {
                settings.update(cx, |s, cx| s.remove_mcp_server(&name, cx));
            }
        })
        .detach();
    }

    fn open_agents_json(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let path = crate::config::path();
        if !path.exists()
            && let Some(settings) = crate::settings::try_global(cx)
            && let Err(e) = crate::config::save(settings.read(cx).config())
        {
            log::error!("Could not create agents.json: {e:#}");
        }
        self.open_file(path, window, cx);
    }

    /// The panel's MCP section: Forge's server and the configured ones, each turned on or
    /// off for this thread, and adding one.
    fn render_mcp(&self, servers: Vec<McpServerInfo>, stale: bool, can_restart: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.theme().colors().clone();
        let mut rows: Vec<AnyElement> = Vec::new();
        for (ix, server) in servers.into_iter().enumerate() {
            let (note, color): (Option<String>, Color) = match &server.state {
                McpState::Waiting | McpState::Given => (None, Color::Default),
                McpState::Pending => (Some("on restart".into()), Color::Accent),
                McpState::Off => (Some("off".into()), Color::Muted),
                McpState::SignIn => (Some("sign in".into()), Color::Warning),
                McpState::NotSignedIn => (Some("not signed in".into()), Color::Warning),
                McpState::Unsupported(transport) => (Some(format!("no {transport}")), Color::Warning),
                McpState::Invalid(_) => (Some("invalid".into()), Color::Error),
            };
            let tooltip = match &server.state {
                McpState::Waiting => format!("{} · the agent gets it when it starts", server.detail),
                McpState::Given => format!("{} · given to the agent", server.detail),
                McpState::Pending => format!("{} · the agent gets it when it starts again", server.detail),
                McpState::Off => format!("{} · off for this thread", server.detail),
                McpState::SignIn => format!("{} · it asks you to sign in: see the conversation", server.detail),
                McpState::NotSignedIn => format!("{} · you didn't sign in: the agent can't use it. Restart the agent to be asked again", server.detail),
                McpState::Unsupported(transport) => format!("{} · this agent doesn't take {transport} servers", server.detail),
                McpState::Invalid(problem) => problem.clone(),
            };
            let on = !matches!(server.state, McpState::Off);
            // Proof that it works: the agent called it.
            let calls = (server.calls > 0).then(|| format!("{} call{}", server.calls, if server.calls == 1 { "" } else { "s" }));
            let tooltip = match &calls {
                Some(calls) => format!("{tooltip} · {calls} in this conversation"),
                None => tooltip,
            };
            let dot = match &server.state {
                McpState::Given => Color::Success,
                McpState::Pending => Color::Accent,
                McpState::Unsupported(_) | McpState::SignIn | McpState::NotSignedIn => Color::Warning,
                McpState::Invalid(_) => Color::Error,
                McpState::Waiting | McpState::Off => Color::Muted,
            };
            let group = format!("context-mcp-{ix}");
            let (toggle_name, remove_name) = (server.name.clone(), server.name.clone());
            rows.push(
                h_flex()
                    .id(("context-mcp", ix))
                    .group(group.clone())
                    .gap_1p5()
                    .px_3()
                    .h(ui::rems_from_px(24_f32))
                    .tooltip(Tooltip::text(tooltip))
                    .child(Icon::new(if matches!(server.state, McpState::Off) { IconName::Circle } else { IconName::Server }).size(IconSize::Small).color(dot))
                    .child(div().flex_none().max_w(px(150.)).child(Label::new(server.name.clone()).size(LabelSize::Small).color(if on { Color::Default } else { Color::Muted }).truncate()))
                    .child(div().flex_1().min_w_0().child(Label::new(if server.builtin { "built in".to_string() } else { server.detail.clone() }).size(LabelSize::XSmall).color(Color::Muted).truncate()))
                    .when(!server.builtin, |el| {
                        el.child(
                            h_flex()
                                .flex_none()
                                .gap_0p5()
                                .visible_on_hover(group)
                                .child(
                                    IconButton::new(("context-mcp-toggle", ix), if on { IconName::Close } else { IconName::Check })
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(Tooltip::text(if on { "Turn off for this thread" } else { "Turn on for this thread" }))
                                        .on_click(cx.listener(move |this, _, _, cx| this.thread.update(cx, |t, cx| t.set_mcp_enabled(&toggle_name, !on, cx)))),
                                )
                                .child(
                                    IconButton::new(("context-mcp-remove", ix), IconName::Trash)
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(Tooltip::text("Remove from agents.json (every thread)"))
                                        .on_click(cx.listener(move |this, _, window, cx| this.remove_mcp_server(remove_name.clone(), window, cx))),
                                ),
                        )
                    })
                    .children(calls.filter(|_| note.is_none()).map(|calls| Label::new(calls).size(LabelSize::XSmall).color(Color::Muted)))
                    .children(note.map(|note| Label::new(note).size(LabelSize::XSmall).color(color)))
                    .into_any_element(),
            );
        }
        if stale {
            rows.push(
                h_flex()
                    .gap_2()
                    .mx_3()
                    .my_1()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(cx.theme().status().info_background)
                    .child(div().flex_1().min_w_0().child(Label::new("Applies when the agent restarts").size(LabelSize::XSmall).truncate()))
                    .child(
                        Button::new("context-mcp-restart", "Restart agent")
                            .style(ButtonStyle::Filled)
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::XSmall)
                            .disabled(!can_restart)
                            .tooltip(Tooltip::text(if can_restart { "Start the agent again on this session, with these servers" } else { "Once the agent finishes its turn" }))
                            .on_click(cx.listener(|this, _, window, cx| this.thread.update(cx, |t, cx| t.restart_agent(window, cx)))),
                    )
                    .into_any_element(),
            );
        }
        match &self.mcp_form {
            Some(form) => {
                let field = |editor: &Entity<Editor>| div().px_1p5().py_0p5().rounded_sm().border_1().border_color(colors.border).bg(colors.editor_background).child(editor.clone());
                rows.push(
                    v_flex()
                        .id("context-mcp-form")
                        .gap_1()
                        .mx_3()
                        .my_1()
                        .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.finish_mcp_form(true, cx)))
                        .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| this.finish_mcp_form(false, cx)))
                        .child(field(&form.target))
                        .child(field(&form.name))
                        .children(form.error.clone().map(|e| Label::new(e).size(LabelSize::XSmall).color(Color::Error)))
                        .child(
                            h_flex()
                                .gap_1()
                                .child(Button::new("context-mcp-add-confirm", "Add").style(ButtonStyle::Filled).size(ButtonSize::Compact).label_size(LabelSize::XSmall).on_click(cx.listener(|this, _, _, cx| this.finish_mcp_form(true, cx))))
                                .child(Button::new("context-mcp-add-cancel", "Cancel").style(ButtonStyle::Subtle).size(ButtonSize::Compact).label_size(LabelSize::XSmall).on_click(cx.listener(|this, _, _, cx| this.finish_mcp_form(false, cx)))),
                        )
                        .child(Label::new("Saved to agents.json, for every thread. Environment variables and headers go there.").size(LabelSize::XSmall).color(Color::Muted))
                        .into_any_element(),
                );
            }
            None => rows.push(
                h_flex()
                    .gap_1()
                    .px_2()
                    .child(
                        Button::new("context-mcp-add", "Add server")
                            .style(ButtonStyle::Subtle)
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::XSmall)
                            .start_icon(Icon::new(IconName::Plus).size(IconSize::XSmall))
                            .on_click(cx.listener(|this, _, window, cx| this.start_mcp_form(window, cx))),
                    )
                    .child(
                        Button::new("context-mcp-edit", "Edit agents.json")
                            .style(ButtonStyle::Subtle)
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, window, cx| this.open_agents_json(window, cx))),
                    )
                    .into_any_element(),
            ),
        }
        rows
    }

    /// Scrolls the conversation to the entry at `ix` (a tool call, or a card).
    pub(super) fn reveal_entry(&mut self, ix: usize, cx: &mut Context<Self>) {
        use super::turns::Row;
        let row = self.rows.iter().position(|row| matches!(row, Row::Tool { ix: i, .. } | Row::Entry(i) if *i == ix));
        if let Some(row) = row {
            self.list.scroll_to_reveal_item(row);
            cx.notify();
        }
    }

    fn open_file(&mut self, path: std::path::PathBuf, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        workspace.update(cx, |ws, cx| ws.open_abs_path(path, workspace::OpenOptions::default(), window, cx).detach_and_log_err(cx));
    }

    pub(super) fn render_context(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.context_visible(cx) {
            return None;
        }
        let colors = cx.theme().colors().clone();
        let thread = self.thread.read(cx);
        let root = thread.root().clone();
        let busy = thread.status() == Status::Busy;
        let can_follow = thread.location().is_some();
        let plan: Option<Vec<(String, String)>> = thread.current_plan().map(<[_]>::to_vec);
        // Changed first (waiting for review before the rest), then the ones only read.
        let pending: std::collections::HashMap<std::path::PathBuf, (usize, usize)> = thread.changes.iter().map(|c| (c.path.clone(), thread.change_stats(c))).collect();
        let mut changed: Vec<SessionFile> = thread.files().iter().filter(|f| f.changed()).cloned().collect();
        changed.sort_by_key(|f| !pending.contains_key(&f.path));
        let read: Vec<SessionFile> = thread.files().iter().filter(|f| !f.changed()).cloned().collect();
        let commands = ran_commands(thread);
        let mcp = thread.mcp_overview();
        let (mcp_stale, can_restart) = (thread.mcp_stale(), thread.can_restart_agent());
        let sent = thread.rules_sources.clone();

        let section = |title: &str, count: String| {
            h_flex()
                .gap_1p5()
                .px_3()
                .pt_2()
                .pb_1()
                .child(Label::new(title.to_string()).size(LabelSize::XSmall).weight(FontWeight::SEMIBOLD).color(Color::Muted))
                .child(Label::new(count).size(LabelSize::XSmall).color(Color::Muted))
        };

        let header = h_flex()
            .justify_between()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(colors.border)
            .child(Label::new("Context").size(LabelSize::Small).weight(FontWeight::SEMIBOLD))
            .child(
                h_flex()
                    .gap_1()
                    .when(can_follow, |el| {
                        el.child(
                            IconButton::new("context-follow", IconName::Crosshair)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Follow the agent: show the file it works in here"))
                                .on_click(cx.listener(|this, _, window, cx| this.jump_to_agent(window, cx))),
                        )
                    })
                    .child(IconButton::new("context-close", IconName::Close).icon_size(IconSize::Small).tooltip(Tooltip::text("Hide the thread's context")).on_click(cx.listener(|this, _, _, cx| this.toggle_context(cx)))),
            );

        let mut body = v_flex().id("thread-context").flex_1().min_h_0().overflow_y_scroll().pb_2();

        if let Some(items) = plan {
            let done = items.iter().filter(|(_, status)| status == "completed").count();
            body = body.child(section("PLAN", format!("{done}/{}", items.len())));
            for (text, status) in items {
                let icon = match status.as_str() {
                    "completed" => Icon::new(IconName::Check).size(IconSize::XSmall).color(Color::Success).into_any_element(),
                    "in_progress" if busy => super::turns::spinner(IconSize::XSmall, Color::Accent),
                    "in_progress" => Icon::new(IconName::ArrowRight).size(IconSize::XSmall).color(Color::Accent).into_any_element(),
                    _ => Icon::new(IconName::Circle).size(IconSize::XSmall).color(Color::Muted).into_any_element(),
                };
                let color = match status.as_str() {
                    "completed" => Color::Muted,
                    "in_progress" => Color::Default,
                    _ => Color::Muted,
                };
                body = body.child(
                    h_flex().items_start().gap_2().px_3().py_0p5().child(div().pt_0p5().flex_none().child(icon)).child(
                        div().flex_1().min_w_0().child(Label::new(text).size(LabelSize::Small).color(color).when(status == "completed", |l| l.strikethrough())),
                    ),
                );
            }
        }

        let mut row_ix = 0usize;
        let mut rows = |files: Vec<SessionFile>, cx: &mut Context<Self>| -> Vec<AnyElement> {
            files
                .into_iter()
                .map(|file| {
                    row_ix += 1;
                    let ix = row_ix;
                    let shown = file.path.strip_prefix(&root).unwrap_or(&file.path);
                    let name = shown.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| shown.to_string_lossy().into_owned());
                    let dir = shown.parent().map(|d| d.to_string_lossy().into_owned()).filter(|d| !d.is_empty());
                    let stats = pending.get(&file.path).copied();
                    let note = file_note(&file);
                    let icon = file_icons::FileIcons::get_icon(&file.path, cx).map(Icon::from_path).unwrap_or_else(|| Icon::new(IconName::File));
                    let group = format!("context-file-{ix}");
                    let (open_path, keep_path, undo_path) = (file.path.clone(), file.path.clone(), file.path.clone());
                    let (deleted, is_new) = (file.deleted, file.created);
                    let tooltip = match (stats.is_some(), deleted) {
                        (true, _) => "Open its diff against before the agent",
                        (false, true) => "The agent deleted it",
                        (false, false) => "Open the file",
                    };
                    h_flex()
                        .id(("context-file", ix))
                        .group(group.clone())
                        .gap_1p5()
                        .px_3()
                        .h(ui::rems_from_px(24_f32))
                        .when(!deleted || stats.is_some(), |el| el.cursor_pointer().hover(|el| el.bg(colors.element_hover)))
                        .tooltip(Tooltip::text(tooltip))
                        .child(icon.size(IconSize::Small).color(Color::Muted))
                        .child(div().flex_none().max_w(px(170.)).child(Label::new(name).size(LabelSize::Small).color(note.map_or(Color::Default, |(_, color)| color)).when(deleted, |l| l.strikethrough()).truncate()))
                        .child(div().flex_1().min_w_0().children(dir.map(|d| Label::new(d).size(LabelSize::XSmall).color(Color::Muted).truncate())))
                        .when_some(stats, |el, (a, r)| {
                            el.child(
                                h_flex()
                                    .flex_none()
                                    .gap_0p5()
                                    .visible_on_hover(group.clone())
                                    .child(
                                        IconButton::new(("context-keep", ix), IconName::Check)
                                            .icon_size(IconSize::XSmall)
                                            .tooltip(Tooltip::text("Keep these changes"))
                                            .on_click(cx.listener(move |this, _, _, cx| this.thread.update(cx, |t, cx| t.keep_changes(Some(&keep_path), cx)))),
                                    )
                                    .child(
                                        IconButton::new(("context-undo", ix), IconName::Undo)
                                            .icon_size(IconSize::XSmall)
                                            .tooltip(Tooltip::text(if is_new { "Undo: delete the file the agent created" } else { "Undo: back to before the agent" }))
                                            .on_click(cx.listener(move |this, _, _, cx| this.thread.update(cx, |t, cx| t.undo_changes(Some(undo_path.clone()), cx)))),
                                    ),
                            )
                            .child(Label::new(format!("+{a}")).size(LabelSize::XSmall).color(Color::Created))
                            .child(Label::new(format!("−{r}")).size(LabelSize::XSmall).color(Color::Deleted))
                        })
                        .when(stats.is_none(), |el| el.children(note.map(|(text, color)| Label::new(text).size(LabelSize::XSmall).color(color))))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if stats.is_some() {
                                this.open_review(Some(open_path.clone()), window, cx);
                            } else if !deleted {
                                this.open_file(open_path.clone(), window, cx);
                            }
                        }))
                        .into_any_element()
                })
                .collect()
        };

        if !changed.is_empty() {
            let waiting = changed.iter().filter(|f| pending.contains_key(&f.path)).count();
            let count = if waiting > 0 { format!("{} · {waiting} to review", changed.len()) } else { changed.len().to_string() };
            body = body.child(section("CHANGED", count)).children(rows(changed, cx));
        }
        if !read.is_empty() {
            body = body.child(section("READ", read.len().to_string())).children(rows(read, cx));
        }

        if !commands.is_empty() {
            let failed = commands.iter().filter(|c| c.state == RunState::Failed).count();
            let count = if failed > 0 { format!("{} · {failed} failed", commands.len()) } else { commands.len().to_string() };
            body = body.child(section("COMMANDS", count));
            let earlier = commands.len().saturating_sub(COMMANDS_SHOWN);
            if earlier > 0 {
                body = body.child(div().px_3().child(Label::new(format!("{earlier} earlier")).size(LabelSize::XSmall).color(Color::Muted)));
            }
            for (ix, command) in commands.into_iter().skip(earlier).enumerate() {
                let icon = match command.state {
                    RunState::Running => super::turns::spinner(IconSize::XSmall, Color::Accent),
                    RunState::Waiting => Icon::new(IconName::Warning).size(IconSize::XSmall).color(Color::Warning).into_any_element(),
                    RunState::Done => Icon::new(IconName::Check).size(IconSize::XSmall).color(Color::Muted).into_any_element(),
                    RunState::Failed => Icon::new(IconName::Close).size(IconSize::XSmall).color(Color::Error).into_any_element(),
                };
                let tooltip = match command.state {
                    RunState::Running => "Running: click to see it in the conversation",
                    RunState::Waiting => "Waiting for you: click to see it in the conversation",
                    RunState::Done => "Click to see it and its output in the conversation",
                    RunState::Failed => "It failed: click to see it and its output in the conversation",
                };
                let entry = command.entry;
                body = body.child(
                    h_flex()
                        .id(("context-command", ix))
                        .gap_1p5()
                        .px_3()
                        .h(ui::rems_from_px(24_f32))
                        .cursor_pointer()
                        .hover(|el| el.bg(colors.element_hover))
                        .tooltip(Tooltip::text(tooltip))
                        .child(div().flex_none().w(px(16.)).flex().justify_center().child(icon))
                        .child(div().flex_1().min_w_0().child(Label::new(command.text).size(LabelSize::Small).buffer_font(cx).color(if command.state == RunState::Failed { Color::Error } else { Color::Default }).truncate()))
                        .on_click(cx.listener(move |this, _, _, cx| this.reveal_entry(entry, cx))),
                );
            }
        }

        let on = mcp.iter().filter(|s| matches!(s.state, McpState::Given | McpState::Waiting | McpState::Pending | McpState::SignIn | McpState::NotSignedIn)).count();
        let count = if on == mcp.len() { on.to_string() } else { format!("{on}/{}", mcp.len()) };
        let mcp_rows = self.render_mcp(mcp, mcp_stale, can_restart, cx);
        body = body.child(section("MCP SERVERS", count)).children(mcp_rows);
        let guidance_rows = self.render_guidance(&sent, cx);
        body = body.children(guidance_rows);

        Some(v_flex().w(px(300.)).flex_shrink_0().h_full().border_l_1().border_color(colors.border).bg(colors.panel_background).child(header).child(body).into_any_element())
    }

    /// The header's button for the panel.
    pub(super) fn render_context_toggle(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shown = self.context_visible(cx);
        Some(
            IconButton::new("thread-context-toggle", if shown { IconName::ThreadsSidebarRightOpen } else { IconName::ThreadsSidebarRightClosed })
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(if shown { "Hide the thread's context" } else { "The thread's context: its plan, the files the agent touched and its MCP servers" }))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_context(cx)))
                .into_any_element(),
        )
    }
}
