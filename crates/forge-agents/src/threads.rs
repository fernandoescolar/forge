//! Threads in the editor area: one tab per conversation, shown as a document (your
//! messages, the agent's answers, the code it reads and the changes it proposes, editable
//! and accepted or rejected right there), with the file the agent works in alongside while
//! it works. The workspace's threads are listed in the Threads panel and the thread picker.

use std::collections::{HashMap, HashSet};

mod activity_panel;
mod context_panel;
mod search;
mod turns;


use editor::{Editor, EditorEvent};
use gpui::prelude::FluentBuilder as _;
use gpui::TaskExt as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable, FontWeight, Global, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window,
    FollowMode, ListAlignment, ListState, Task, actions, div, list, px, relative,
};
use std::rc::Rc;
use theme::ActiveTheme as _;
use ui::StyledTypography as _;
use ui::{
    Button, ButtonCommon as _, ButtonLike, ButtonSize, ButtonStyle, Clickable as _, Color, ContextMenu, Disableable as _, Icon, IconButton, IconName,
    IconSize, Label, LabelCommon as _, LabelSize, PopoverMenu, Toggleable as _, Tooltip, VisibleOnHover as _, WithScrollbar as _, h_flex, v_flex,
};
use workspace::{
    Workspace,
    item::{Item, ItemEvent},
};

/// How long the agent may say nothing before the working bar says so.
const QUIET_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

use crate::{
    mentions::{FileMentions, active_context},
    thread::{AgentLocation, Status, Thread, ThreadEvent},
};
use editor::RowHighlightOptions;
use language::Point;

actions!(agents, [
    NewThread,
    OpenThreads,
    Send,
    Cancel,
    /// Starts a thread that works in a git worktree of its own.
    NewThreadInWorktree,
    /// Applies or removes the project's thread worktrees.
    ManageWorktrees
]);

/// The threads of one workspace.
pub struct ThreadStore {
    threads: Vec<Entity<Thread>>,
    /// Where notifications about the threads lead.
    window: Option<gpui::AnyWindowHandle>,
    workspace: WeakEntity<Workspace>,
    _subscriptions: Vec<Subscription>,
}

impl ThreadStore {
    pub fn threads(&self) -> &[Entity<Thread>] {
        &self.threads
    }

    /// Drops `thread` from the list (its conversation stays saved).
    pub fn remove(&mut self, thread: &Entity<Thread>, cx: &mut Context<Self>) {
        self.threads.retain(|t| t != thread);
        cx.notify();
    }

    fn add(&mut self, thread: Entity<Thread>, cx: &mut Context<Self>) {
        // Lists show each thread's state; follow their changes.
        self._subscriptions.push(cx.subscribe(&thread, |store, thread, _: &ThreadEvent, cx| {
            crate::presence::thread_updated(&thread, store.window, store.workspace.clone(), cx);
            cx.notify();
        }));
        self.threads.insert(0, thread);
        cx.notify();
    }
}

#[derive(Default)]
struct Stores(HashMap<EntityId, WeakEntity<ThreadStore>>);
impl Global for Stores {}

/// Over Zed's keymap: Ctrl+C copies what is selected in a thread's terminal (a command
/// the agent ran, stopped with the thread's Stop) instead of sending it an interrupt.
pub(crate) fn bind_keys(cx: &mut App) {
    if cfg!(not(target_os = "macos")) {
        cx.bind_keys([gpui::KeyBinding::new("ctrl-c", terminal::Copy, Some("ForgeThread > Terminal"))]);
    }
}

pub fn init(cx: &mut App) {
    cx.bind_keys([
        forge_ui::key_binding("secondary-alt-n", NewThread, None, cx),
        forge_ui::key_binding("secondary-shift-a", OpenThreads, None, cx),
        gpui::KeyBinding::new("enter", Send, Some("ForgeAgentInput > Editor")),
        gpui::KeyBinding::new("shift-enter", editor::actions::Newline, Some("ForgeAgentInput > Editor")),
        gpui::KeyBinding::new("escape", Cancel, Some("ForgeThread")),
    ]);
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let window = window.map(|w| w.window_handle());
        let weak = cx.weak_entity();
        let store = cx.new(|_| ThreadStore { threads: Vec::new(), window, workspace: weak, _subscriptions: Vec::new() });
        let id = cx.entity_id();
        cx.default_global::<Stores>().0.insert(id, store.downgrade());
        // Keep the store alive as long as the workspace.
        let keep = store.clone();
        cx.on_release(move |_, _| drop(keep)).detach();

        workspace.register_action(|workspace, _: &NewThread, window, cx| {
            new_thread(workspace, None, window, cx);
        });
        workspace.register_action(|workspace, _: &NewThreadInWorktree, window, cx| new_thread_in_worktree(workspace, window, cx));
        workspace.register_action(|workspace, _: &ManageWorktrees, window, cx| manage_worktrees(workspace, window, cx));
        // Stop the agent of the thread on screen (Agents › Stop the Agent).
        workspace.register_action(|workspace, _: &Cancel, _, cx| {
            let view = workspace.active_item(cx).and_then(|item| item.downcast::<ThreadView>()).or_else(|| workspace.items_of_type::<ThreadView>(cx).next());
            if let Some(view) = view {
                let thread = view.read(cx).thread().clone();
                thread.update(cx, |t, cx| t.cancel(cx));
            }
        });
        // "Fix with agent" and friends go to the thread on screen when it is free, or
        // start a new thread with the default agent.
        workspace.register_action(|workspace, action: &forge_ui::AskAgent, window, cx| ask_agent(workspace, action.prompt.clone(), window, cx));
        // Merge conflicts: Zed's "Resolve with Agent" buttons, answered by Forge's threads.
        workspace.register_action(|workspace, action: &zed_actions::agent::ResolveConflictsWithAgent, window, cx| {
            ask_agent(workspace, crate::conflicts::prompt_for_conflicts(&action.conflicts), window, cx)
        });
        workspace.register_action(|workspace, action: &zed_actions::agent::ResolveConflictedFilesWithAgent, window, cx| {
            let mut paths = action.conflicted_file_paths.clone();
            if paths.is_empty() {
                paths = crate::conflicts::conflicted_paths(workspace.project().read(cx), cx);
            }
            if paths.is_empty() {
                let id = workspace::notifications::NotificationId::named("forge-conflicts".into());
                return workspace.show_toast(workspace::Toast::new(id, "There are no merge conflicts."), cx);
            }
            ask_agent(workspace, crate::conflicts::prompt_for_files(&paths), window, cx)
        });
    })
    .detach();
}

/// Sends `prompt` to the thread on screen when it is free, or to a new thread with the
/// default agent.
fn ask_agent(workspace: &mut Workspace, prompt: String, window: &mut Window, cx: &mut Context<Workspace>) {
    let thread = match visible_idle_thread(workspace, cx) {
        Some(thread) => {
            open_view(workspace, thread.clone(), window, cx);
            thread
        }
        None => new_thread(workspace, None, window, cx),
    };
    thread.update(cx, |t, cx| t.ask(prompt, window, cx));
}

/// A thread shown in one of the panes (its tab is the active one) that isn't working.
fn visible_idle_thread(workspace: &Workspace, cx: &App) -> Option<Entity<Thread>> {
    workspace.panes().iter().find_map(|pane| {
        let view = pane.read(cx).active_item()?.downcast::<ThreadView>()?;
        let thread = view.read(cx).thread().clone();
        (thread.read(cx).status() != Status::Busy).then_some(thread)
    })
}

pub(crate) fn store_for(workspace: EntityId, cx: &App) -> Option<Entity<ThreadStore>> {
    cx.try_global::<Stores>()?.0.get(&workspace)?.upgrade()
}

/// Creates a thread with `agent` (an index into the configured agents; the default agent
/// if `None`), shows it in a tab of its own and returns it.
pub fn new_thread(workspace: &mut Workspace, agent: Option<usize>, window: &mut Window, cx: &mut Context<Workspace>) -> Entity<Thread> {
    let thread = cx.new(|cx| Thread::new(workspace, agent, window, cx));
    add_thread(workspace, thread.clone(), window, cx);
    // The agent starts now rather than with the first message, so it is ready (its MCP
    // servers connected) when that message comes.
    thread.update(cx, |t, cx| t.connect(window, cx));
    thread
}

fn first_root(workspace: &Workspace, cx: &App) -> Option<std::path::PathBuf> {
    workspace.visible_worktrees(cx).next().map(|t| t.read(cx).abs_path().to_path_buf())
}

fn toast(workspace: &mut Workspace, message: String, cx: &mut Context<Workspace>) {
    workspace.show_toast(workspace::Toast::new(workspace::notifications::NotificationId::named("forge-worktrees".into()), message), cx);
}

/// Creates a git worktree for a new thread with the default agent, then shows the thread.
pub fn new_thread_in_worktree(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    // The worktree would be made with this machine's git, under a path on the host.
    if forge_ui::is_remote(workspace.project().read(cx)) {
        return forge_ui::show_not_on_remote(workspace, "Agents", cx);
    }
    let Some(root) = first_root(workspace, cx) else { return toast(workspace, "Open a project first.".into(), cx) };
    let create = cx.background_spawn(async move { crate::worktree::create(&root) });
    cx.spawn_in(window, async move |workspace, cx| {
        let result = create.await;
        workspace.update_in(cx, |workspace, window, cx| match result {
            Ok(worktree) => {
                let branch = worktree.branch();
                let thread = cx.new(|cx| Thread::new_in(workspace, None, Some(worktree), window, cx));
                thread.update(cx, |t, cx| {
                    t.system(format!("This thread works on branch {branch}, in a worktree started from your last commit: your uncommitted changes aren't in it, and its changes stay out of your files until you apply them."), ui::Color::Muted);
                    cx.notify();
                });
                add_thread(workspace, thread, window, cx);
            }
            Err(e) => toast(workspace, format!("Can't start a thread in a worktree: {e:#}"), cx),
        })
    })
    .detach_and_log_err(cx);
}

/// Lists the project's thread worktrees; applies or removes the one picked.
fn manage_worktrees(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(root) = first_root(workspace, cx) else { return };
    let worktrees = crate::worktree::list(&root);
    if worktrees.is_empty() {
        return toast(workspace, "No thread worktrees. Agents › New Thread in Worktree starts one.".into(), cx);
    }
    let threads: Vec<Entity<Thread>> = store_for(cx.entity_id(), cx).map(|s| s.read(cx).threads.clone()).unwrap_or_default();
    let choices = worktrees
        .iter()
        .map(|w| {
            let open = threads.iter().any(|t| t.read(cx).worktree() == Some(w));
            forge_ui::pick::Choice::new(w.branch()).detail(if open { "its thread is open" } else { "no open thread" })
        })
        .collect();
    let weak = cx.entity().downgrade();
    forge_ui::pick::pick(workspace, "Which worktree?", choices, window, cx, move |ix, window, cx| {
        let Some(worktree) = worktrees.get(ix).cloned() else { return };
        let thread = threads.into_iter().find(|t| t.read(cx).worktree() == Some(&worktree));
        let actions = ["Apply its changes to the project", "Remove it and its branch", "Remove it, keep the branch"];
        let choices = actions.iter().map(|a| forge_ui::pick::Choice::new(*a)).collect();
        forge_ui::pick::defer_workspace(weak.clone(), window, cx, move |workspace, window, cx| {
                forge_ui::pick::pick(workspace, &format!("{}…", worktree.branch()), choices, window, cx, move |action, _, cx| {
                    if let Some(thread) = thread {
                        thread.update(cx, |t, cx| match action {
                            0 => t.apply_worktree(cx),
                            _ => t.remove_worktree(action == 2, cx),
                        });
                        return;
                    }
                    let task = cx.background_spawn(async move {
                        match action {
                            0 => crate::worktree::apply(&worktree).map(|applied| match applied {
                                crate::worktree::Applied::Clean { files } => format!("Applied the changes to {files} file(s); review them in the Git panel."),
                                crate::worktree::Applied::Conflicts(files) => format!("Applied with conflicts in {}.", files.join(", ")),
                            }),
                            _ => crate::worktree::remove(&worktree, action == 2).map(|_| "Removed the worktree.".to_string()),
                        }
                    });
                    cx.spawn(async move |cx| {
                        let message = task.await.unwrap_or_else(|e| format!("{e:#}"));
                        weak.update(cx, |workspace, cx| toast(workspace, message, cx)).ok();
                    })
                    .detach();
                });
        });
    });
}

/// Adds `thread` to the workspace's threads without showing it.
pub fn register_thread(_workspace: &mut Workspace, thread: Entity<Thread>, cx: &mut Context<Workspace>) {
    if let Some(store) = store_for(cx.entity_id(), cx) {
        store.update(cx, |store, cx| store.add(thread, cx));
    }
}

/// Adds `thread` to the workspace's threads and shows it.
pub fn add_thread(workspace: &mut Workspace, thread: Entity<Thread>, window: &mut Window, cx: &mut Context<Workspace>) {
    if let Some(store) = store_for(cx.entity_id(), cx) {
        store.update(cx, |store, cx| store.add(thread.clone(), cx));
    }
    open_view(workspace, thread, window, cx);
}

/// Shows `thread` in its tab, opening one if it has none.
pub fn open_view(workspace: &mut Workspace, thread: Entity<Thread>, window: &mut Window, cx: &mut Context<Workspace>) {
    let existing = workspace.items_of_type::<ThreadView>(cx).find(|view| *view.read(cx).thread() == thread);
    if let Some(view) = existing {
        workspace.activate_item(&view, true, true, window, cx);
        return;
    }
    let view = cx.new(|cx| ThreadView::new(workspace, thread, window, cx));
    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
}

pub struct ThreadView {
    thread: Entity<Thread>,
    workspace: WeakEntity<Workspace>,
    input: Entity<Editor>,
    /// What the active-file chip showed last: repaint only when it changes.
    active_shown: Option<(std::path::PathBuf, Option<std::ops::Range<u32>>)>,
    /// The conversation: a row per message, answer and tool call (see `turns::render_row`),
    /// worked out when the thread changes rather than on every repaint.
    list: ListState,
    rows: Vec<turns::Row>,
    /// The permission request each tool call's row shows (its entry), by tool call id.
    tool_permissions: HashMap<String, usize>,
    /// The entries and status `rows` was worked out from.
    rows_from: (usize, bool),
    /// When entries that came while the thread was shown appeared (they fade in), by index.
    appeared: HashMap<usize, std::time::Instant>,
    focus_handle: FocusHandle,
    include_active: bool,
    /// Images pasted or dropped in the composer, sent with the next message.
    images: Vec<std::sync::Arc<gpui::Image>>,
    seen_entries: usize,
    /// The file the agent is working in, shown next to the thread while it works.
    follow: Option<Follow>,
    /// The write waiting for review in the followed file, shown in the follow pane as a diff
    /// of what the agent proposes: its entry and the view.
    follow_review: Option<(usize, crate::diff::DiffView)>,
    follow_paused: bool,
    follow_hidden: bool,
    /// The context panel (plan and files) is open; it shows once it has something.
    context_open: bool,
    /// Opened by hand, so it shows even with nothing in it yet.
    context_asked: bool,
    /// The context panel's sections the user folded (by title), the lists shown whole
    /// ("changed", "read", "activity") and the kind of step the activity shows (all: `None`).
    collapsed: HashSet<String>,
    expanded: HashSet<&'static str>,
    activity_filter: Option<crate::thread::activity::ActivityKind>,
    /// Adding an MCP server from the context panel.
    mcp_form: Option<context_panel::McpForm>,
    /// The instructions, memory, skills and prompts the panel lists, as last read.
    guidance: crate::guidance::Guidance,
    /// The thread's status when they were read: read again when the agent starts or ends a turn.
    guidance_at: Option<Status>,
    _guidance_task: Option<Task<()>>,
    /// The title being edited in the header (Enter renames the thread, Escape leaves it).
    renaming: Option<Entity<Editor>>,
    /// The changed-files list under the conversation is open (it is, until folded).
    changes_open: bool,
    /// The review tab this thread opened last: the next one takes its place.
    review: Option<gpui::WeakEntity<Editor>>,
    /// Tool calls and thoughts the user folded or unfolded against their default.
    toggled: HashSet<String>,
    /// The user's messages as Markdown (by entry, with the text they were made from).
    user_markdown: HashMap<usize, (String, Entity<markdown::Markdown>)>,
    /// Commands and tool output as code blocks, so they select and copy (by key, with the
    /// text they were made from).
    code_markdown: HashMap<String, (String, Entity<markdown::Markdown>)>,
    /// Repaints the working time while the agent works.
    _ticker: Option<Task<()>>,
    /// Tool calls rendered, for tests to see what a repaint costs.
    #[cfg(test)]
    rendered_tools: usize,
    _thread_subscription: Subscription,
    _subscriptions: Vec<Subscription>,
}

/// Highlights the agent's line in the followed file.
struct AgentLine;

struct Follow {
    location: AgentLocation,
    editor: Option<Entity<Editor>>,
    _open: Option<Task<()>>,
    /// The file before the agent's changes, shown as a diff in the editor.
    diff_base: Option<String>,
    _diff: Option<Task<()>>,
}

impl ThreadView {
    /// Message `ix`, if it is the user's, as Markdown (kept until its text changes).
    pub(crate) fn user_markdown(&mut self, ix: usize, cx: &mut Context<Self>) -> Option<Entity<markdown::Markdown>> {
        let text = match self.thread.read(cx).entries.get(ix) {
            Some(crate::thread::Entry::User(text, _)) => text.clone(),
            _ => return None,
        };
        if let Some((_, md)) = self.user_markdown.get(&ix).filter(|(known, _)| *known == text) {
            return Some(md.clone());
        }
        let languages = self.thread.read(cx).languages().clone();
        let md = cx.new(|cx| markdown::Markdown::new(text.clone().into(), Some(languages), None, cx));
        self.user_markdown.insert(ix, (text, md.clone()));
        Some(md)
    }

    /// `text` as a code block that selects with the mouse and copies (kept under `key`
    /// until the text changes).
    pub(crate) fn code_markdown(&mut self, key: String, text: &str, cx: &mut Context<Self>) -> Entity<markdown::Markdown> {
        if let Some((_, md)) = self.code_markdown.get(&key).filter(|(known, _)| known == text) {
            return md.clone();
        }
        let source = code_block(text);
        let md = match self.code_markdown.get(&key) {
            // The same entity, so a selection in output that grows stays where it is.
            Some((_, md)) => {
                let md = md.clone();
                md.update(cx, |md, cx| md.replace(source, cx));
                md
            }
            None => {
                let languages = self.thread.read(cx).languages().clone();
                cx.new(|cx| markdown::Markdown::new(source.into(), Some(languages), None, cx))
            }
        };
        self.code_markdown.insert(key, (text.to_string(), md.clone()));
        md
    }

    fn new(workspace: &Workspace, thread: Entity<Thread>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let input = cx.new(|cx| {
            let mut editor = Editor::auto_height(1, 12, window, cx);
            editor.set_placeholder_text("Ask the agent — @ for files, symbols, @problems, @diff, @terminal; / for commands", window, cx);
            editor.set_completion_provider(Some(Rc::new(FileMentions::new(project.downgrade()).with_commands(thread.downgrade()))));
            editor
        });
        // The input repaints itself (and so this view) as you type; nothing else to do here.
        let mut subscriptions = vec![cx.subscribe(&input, |_, _, event: &EditorEvent, cx| {
            if matches!(event, EditorEvent::Focused | EditorEvent::Blurred) {
                cx.notify();
            }
        })];
        if let Some(ws) = workspace.weak_handle().upgrade() {
            // Keep the active-file chip current.
            subscriptions.push(cx.observe(&ws, |this: &mut Self, ws, cx| {
                let shown = active_context(ws.read(cx), cx).map(|a| (a.path, a.selection.map(|(lines, _)| lines)));
                if shown != this.active_shown {
                    this.active_shown = shown;
                    cx.notify();
                }
            }));
        }
        let thread_subscription = Self::subscribe_thread(&thread, window, cx);
        Self {
            user_markdown: HashMap::new(),
            code_markdown: HashMap::new(),
            thread,
            workspace: workspace.weak_handle(),
            input,
            active_shown: None,
            list: {
                let list = ListState::new(0, ListAlignment::Top, px(1024.));
                list.set_follow_mode(FollowMode::Tail);
                list
            },
            rows: Vec::new(),
            tool_permissions: HashMap::new(),
            rows_from: (0, false),
            appeared: HashMap::new(),
            focus_handle: cx.focus_handle(),
            include_active: true,
            images: Vec::new(),
            seen_entries: 0,
            follow: None,
            follow_review: None,
            follow_paused: false,
            // As the user left it last: closing the follow pane turns following off for
            // the threads after, "Follow agent" back on.
            follow_hidden: !follow_by_default(cx),
            context_open: context_panel::context_by_default(cx),
            context_asked: false,
            collapsed: activity_panel::collapsed_by_default(cx),
            expanded: HashSet::new(),
            activity_filter: None,
            mcp_form: None,
            guidance: Default::default(),
            guidance_at: None,
            _guidance_task: None,
            renaming: None,
            changes_open: true,
            review: None,
            toggled: HashSet::new(),
            _ticker: None,
            #[cfg(test)]
            rendered_tools: 0,
            _thread_subscription: thread_subscription,
            _subscriptions: subscriptions,
        }
    }

    fn subscribe_thread(thread: &Entity<Thread>, window: &mut Window, cx: &mut Context<Self>) -> Subscription {
        cx.subscribe_in(thread, window, |this, thread, event, window, cx| match event {
            ThreadEvent::Updated => {
                // Also when no entry came: the agent stopped or started working.
                this.sync_list(cx);
                // Notes, memory and prompts change while the agent works: read when it stops.
                let status = thread.read(cx).status();
                if this.guidance_at != Some(status) {
                    this.guidance_at = Some(status);
                    if status != Status::Busy {
                        this.refresh_guidance(cx);
                    }
                }
                let count = thread.read(cx).entries.len();
                if count != this.seen_entries {
                    this.seen_entries = count;
                    this.list.scroll_to_end();
                }
                this.sync_follow(window, cx);
                this.sync_follow_review(window, cx);
                this.tick_while_working(cx);
                cx.emit(ItemEvent::UpdateTab);
                cx.notify();
            }
            ThreadEvent::RestoreInput(text) => {
                this.input.update(cx, |e, cx| {
                    e.set_text(text.clone(), window, cx);
                    e.move_to_end(&editor::actions::MoveToEnd, window, cx);
                });
                window.focus(&this.input.focus_handle(cx), cx);
            }
            ThreadEvent::ChangesUpdated => {
                this.update_follow_diff(window, cx);
                cx.notify();
            }
            ThreadEvent::ShowChanges(focus) => this.open_review(focus.clone(), window, cx),
            ThreadEvent::Fork { record, cursor, input } => {
                let (record, cursor, input) = ((**record).clone(), cursor.clone(), input.clone());
                this.open_in_new_thread(window, cx, move |t, cx| t.start_fork(record, cursor, input, cx));
            }
            ThreadEvent::OpenAgentSession { agent_id, session_id, title } => {
                // One Forge saved opens with its conversation as saved; another is loaded.
                let saved = thread.read(cx).history().into_iter().find(|s| s.session_id == *session_id);
                let (agent_id, session_id, title) = (agent_id.clone(), session_id.clone(), title.clone());
                match saved {
                    Some(summary) => this.open_in_new_thread(window, cx, move |t, cx| t.open_session(&summary, cx)),
                    None => this.open_in_new_thread(window, cx, move |t, cx| t.import_session(agent_id, session_id, title, cx)),
                }
            }
        })
    }

    pub fn thread(&self) -> &Entity<Thread> {
        &self.thread
    }

    /// A new thread tab, set up by `setup` and then connected (once this view is done
    /// updating: adding a tab reads the others).
    fn open_in_new_thread(&mut self, window: &mut Window, cx: &mut Context<Self>, setup: impl FnOnce(&mut Thread, &mut Context<Thread>) + 'static) {
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |ws, cx| {
                    let thread = cx.new(|cx| Thread::new(ws, None, window, cx));
                    thread.update(cx, setup);
                    add_thread(ws, thread.clone(), window, cx);
                    thread.update(cx, |t, cx| t.connect(window, cx));
                })
                .ok();
        });
    }

    /// Repaints every second while the agent works, so its working time stays current.
    fn tick_while_working(&mut self, cx: &mut Context<Self>) {
        let busy = self.thread.read(cx).status() == Status::Busy;
        if !busy {
            self._ticker = None;
            return;
        }
        if self._ticker.is_none() {
            self._ticker = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                    let busy = this.update(cx, |this, cx| {
                        cx.notify();
                        this.thread.read(cx).status() == Status::Busy
                    });
                    if !matches!(busy, Ok(true)) {
                        break;
                    }
                }
                this.update(cx, |this, _| this._ticker = None).ok();
            }));
        }
    }

    fn follow_visible(&self) -> bool {
        self.follow.is_some() && !self.follow_hidden
    }

    /// Rolls back the turn that started at the message `user_ix` (only `path` if given),
    /// asking first when a later turn changed those files again.
    fn undo_turn(&mut self, user_ix: usize, path: Option<std::path::PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let later = self.thread.read(cx).later_turns_touching(user_ix, path.as_deref());
        if later.is_empty() {
            self.thread.update(cx, |t, cx| t.undo_turn(user_ix, path, cx));
            return;
        }
        let root = self.thread.read(cx).root().clone();
        let names: Vec<String> = later.iter().map(|p| p.strip_prefix(&root).unwrap_or(p).to_string_lossy().into_owned()).collect();
        let detail = format!("Later turns changed {} again; undoing this turn loses those changes too.", names.join(", "));
        let answer = window.prompt(gpui::PromptLevel::Warning, "Undo this turn's changes?", Some(&detail), &["Undo", "Cancel"], cx);
        let thread = self.thread.downgrade();
        cx.spawn(async move |_, cx| {
            if answer.await.ok() == Some(0) {
                thread.update(cx, |t, cx| t.undo_turn(user_ix, path, cx)).ok();
            }
        })
        .detach();
    }

    /// A tab beside the thread (split to the right) with each file against `baseline`.
    fn open_diffs(&mut self, baselines: Vec<(std::path::PathBuf, String)>, focus: Option<std::path::PathBuf>, title: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        let languages = self.thread.read(cx).languages().clone();
        let project = workspace.read(cx).project().clone();
        let opens: Vec<_> = baselines.iter().map(|(path, _)| project.update(cx, |p, cx| p.open_local_buffer(path, cx))).collect();
        cx.spawn_in(window, async move |this, cx| {
            let mut files = Vec::new();
            let mut focus_ix = None;
            for ((path, baseline), open) in baselines.into_iter().zip(opens) {
                let Ok(buffer) = open.await else { continue };
                if focus.as_ref() == Some(&path) {
                    focus_ix = Some(files.len());
                }
                files.push((buffer, baseline));
            }
            let Some(view) = this.upgrade() else { return };
            workspace
                .update_in(cx, |workspace, window, cx| {
                    let editor = crate::diff::review_editor(files, focus_ix, title, project, languages, window, cx);
                    // In the tab group the review tab is in (and in its place), or else the
                    // thread's: a click never makes another group.
                    let old = view.read(cx).review.as_ref().and_then(|r| r.upgrade());
                    let old_place = old.as_ref().and_then(|old| {
                        let pane = workspace.pane_for(old)?;
                        let ix = pane.read(cx).index_for_item(old)?;
                        Some((pane, ix, old.entity_id()))
                    });
                    let (pane, ix) = match &old_place {
                        Some((pane, ix, _)) => (pane.clone(), Some(*ix)),
                        None => (workspace.pane_for(&view).unwrap_or_else(|| workspace.active_pane().clone()), None),
                    };
                    workspace.add_item(pane.clone(), Box::new(editor.clone()), ix, true, true, window, cx);
                    if let Some((_, _, old_id)) = old_place {
                        pane.update(cx, |pane, cx| pane.remove_item(old_id, false, false, window, cx));
                    }
                    view.update(cx, |view, _| view.review = Some(editor.downgrade()));
                })
                .ok();
        })
        .detach();
    }

    /// Shows the followed file against its content before the agent, when the agent
    /// changed it; back to the plain file once those changes are kept or undone.
    /// Shows the write waiting for review in the followed file, or stops showing it once
    /// it is answered.
    fn sync_follow_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending = self.follow.as_ref().and_then(|f| self.thread.read(cx).pending_review_for(&f.location.path)).map(|(ix, _, _)| ix);
        match pending {
            Some(ix) if self.follow_review.as_ref().map(|(shown, _)| *shown) != Some(ix) => {
                let thread = self.thread.read(cx);
                let Some(crate::thread::Entry::Review { diff, .. }) = thread.entries.get(ix) else { return };
                // The proposal as the thread's card has it (the user may have edited it there).
                let mut edit = diff.edit.clone();
                if let Some(text) = diff.edited_text(cx) {
                    edit.new_text = text;
                }
                let languages = thread.languages().clone();
                let first_change = crate::diff::hunks(edit.old_text.as_deref().unwrap_or_default(), &edit.new_text).first().map(|h| h.new.start);
                let view = crate::diff::DiffView::whole_file(edit, languages, window, cx);
                if let Some(line) = first_change {
                    let editor = view.editor.clone();
                    // Once the file is in the view: the first change in sight.
                    cx.spawn_in(window, async move |_, cx| {
                        cx.background_executor().timer(std::time::Duration::from_millis(150)).await;
                        cx.update(|window, cx| show_line(&editor, Some(line), window, cx)).ok();
                    })
                    .detach();
                }
                self.follow_review = Some((ix, view));
            }
            Some(_) => {}
            None => self.follow_review = None,
        }
    }

    fn update_follow_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(follow) = self.follow.as_ref() else { return };
        let Some(editor) = follow.editor.clone() else { return };
        let thread = self.thread.read(cx);
        let base = thread.changes.iter().find(|c| c.path == follow.location.path).map(|c| c.original.clone().unwrap_or_default());
        match (base, follow.diff_base.is_some()) {
            (Some(base), _) if follow.diff_base.as_ref() != Some(&base) => {
                let languages = thread.languages().clone();
                let task = crate::diff::show_changes_since(&editor, base.clone(), languages, cx);
                let follow = self.follow.as_mut().unwrap();
                follow.diff_base = Some(base);
                follow._diff = Some(task);
            }
            (None, true) => {
                // Reopen the file without the diff.
                let location = follow.location.clone();
                self.follow = None;
                self.follow_to(location, window, cx);
            }
            _ => {}
        }
    }

    /// Lists the files the agent changed (until kept or undone), like Copilot's working
    /// set: each opens in the review tab (its diff against before the agent), and can be
    /// kept or undone; or all at once.
    fn render_changes(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Not the files' contents: this runs on every repaint, keystrokes included.
        let thread = self.thread.read(cx);
        let changes: Vec<(std::path::PathBuf, bool, (usize, usize))> = thread.changes.iter().map(|c| (c.path.clone(), c.original.is_none(), thread.change_stats(c))).collect();
        if changes.is_empty() {
            return None;
        }
        let colors = cx.theme().colors().clone();
        let root = self.thread.read(cx).root().clone();
        let (added, removed) = changes.iter().map(|(_, _, stats)| *stats).fold((0, 0), |(a, r), (x, y)| (a + x, r + y));
        let count = changes.len();
        // The last finished turn that changed files not undone yet.
        let last_turn = self.thread.read(cx).checkpoints.iter().rev().find(|c| c.duration.is_some() && c.turn_files.keys().any(|p| !c.undone.contains(p))).map(|c| c.entry);
        let in_panel = self.context_visible(cx);
        let header = h_flex()
            .id("changes-header")
            .flex_wrap()
            .gap_2()
            .px_3()
            .py_1()
            .cursor_pointer()
            // (Nothing to fold while the context panel lists the files.)
            .when(!in_panel, |el| el.child(Icon::new(if self.changes_open { IconName::ChevronDown } else { IconName::ChevronRight }).size(IconSize::XSmall).color(Color::Muted)))
            .child(Icon::new(IconName::FileDiff).size(IconSize::Small).color(Color::Accent))
            .child(Label::new(format!("{count} file{} changed", if count == 1 { "" } else { "s" })).size(LabelSize::Small).weight(FontWeight::SEMIBOLD))
            .child(Label::new(format!("+{added}")).size(LabelSize::XSmall).color(Color::Created))
            .child(Label::new(format!("−{removed}")).size(LabelSize::XSmall).color(Color::Deleted))
            .child(div().flex_1())
            .child(
                // Wraps under the summary as one group when the pane is narrow.
                h_flex().gap_1().child(
                Button::new("changes-review", "Review")
                    .style(ButtonStyle::Subtle)
                    .size(ButtonSize::Compact)
                    .start_icon(Icon::new(IconName::Diff).size(IconSize::XSmall))
                    .tooltip(Tooltip::text("Every change in one tab, against before the agent"))
                    .on_click(cx.listener(|this, _, window, cx| this.open_review(None, window, cx))),
            )
            .child(
                Button::new("changes-keep-all", "Keep all")
                    .style(ButtonStyle::Filled)
                    .size(ButtonSize::Compact)
                    .start_icon(Icon::new(IconName::Check).size(IconSize::XSmall))
                    .tooltip(Tooltip::text("Accept every change: they stop being listed here"))
                    .on_click(cx.listener(|this, _, _, cx| this.thread.update(cx, |t, cx| t.keep_changes(None, cx)))),
            )
            .when_some(last_turn, |el, user_ix| {
                el.child(
                    Button::new("changes-undo-turn", "Undo turn")
                        .style(ButtonStyle::Subtle)
                        .size(ButtonSize::Compact)
                        .start_icon(Icon::new(IconName::Undo).size(IconSize::XSmall))
                        .tooltip(Tooltip::text("Put the files the last turn changed back as they were before it"))
                        .on_click(cx.listener(move |this, _, window, cx| this.undo_turn(user_ix, None, window, cx))),
                )
            })
            .child(
                Button::new("changes-undo-all", "Undo all")
                    .style(ButtonStyle::Subtle)
                    .size(ButtonSize::Compact)
                    .start_icon(Icon::new(IconName::Undo).size(IconSize::XSmall))
                    .tooltip(Tooltip::text("Put every file back as it was before the agent"))
                    .on_click(cx.listener(|this, _, _, cx| this.thread.update(cx, |t, cx| t.undo_changes(None, cx)))),
            ))
            .on_click(cx.listener(|this, _, _, cx| {
                this.changes_open = !this.changes_open;
                cx.notify();
            }));
        // The context panel lists the files while it shows: here, the summary and what to
        // do with all of them.
        let listed = self.changes_open && !self.context_visible(cx);
        let mut list = v_flex().id("changes-list").max_h(px(220.)).overflow_y_scroll().py_0p5();
        if listed {
            for (ix, (path, is_new, (a, r))) in changes.iter().enumerate() {
                let shown = path.strip_prefix(&root).unwrap_or(path);
                let name = shown.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let dir = shown.parent().map(|d| d.to_string_lossy().into_owned()).filter(|d| !d.is_empty());
                let (open_path, keep_path, undo_path) = (path.clone(), path.clone(), path.clone());
                let icon = file_icons::FileIcons::get_icon(path, cx).map(Icon::from_path).unwrap_or_else(|| Icon::new(IconName::File));
                list = list.child(
                    h_flex()
                        .id(("change-row", ix))
                        .gap_2()
                        .px_3()
                        .py_0p5()
                        .cursor_pointer()
                        .hover(|el| el.bg(colors.element_hover))
                        .tooltip(Tooltip::text("Open its diff"))
                        .child(icon.size(IconSize::Small).color(Color::Muted))
                        .child(Label::new(name).size(LabelSize::Small).color(if *is_new { Color::Created } else { Color::Modified }))
                        .children(dir.map(|d| div().min_w_0().child(Label::new(d).size(LabelSize::XSmall).color(Color::Muted).truncate())))
                        .when(*is_new, |el| el.child(Label::new("new").size(LabelSize::XSmall).color(Color::Created)))
                        .child(Label::new(format!("+{a}")).size(LabelSize::XSmall).color(Color::Created))
                        .child(Label::new(format!("−{r}")).size(LabelSize::XSmall).color(Color::Deleted))
                        .child(div().flex_1())
                        .child(
                            IconButton::new(("change-keep", ix), IconName::Check)
                                .icon_size(IconSize::XSmall)
                                .tooltip(Tooltip::text("Keep these changes"))
                                .on_click(cx.listener(move |this, _, _, cx| this.thread.update(cx, |t, cx| t.keep_changes(Some(&keep_path), cx)))),
                        )
                        .child(
                            IconButton::new(("change-undo", ix), IconName::Undo)
                                .icon_size(IconSize::XSmall)
                                .tooltip(Tooltip::text(if *is_new { "Undo: delete the file the agent created" } else { "Undo: back to before the agent" }))
                                .on_click(cx.listener(move |this, _, _, cx| this.thread.update(cx, |t, cx| t.undo_changes(Some(undo_path.clone()), cx)))),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| this.open_review(Some(open_path.clone()), window, cx))),
                );
            }
        }
        Some(centered(
            v_flex()
                .w_full()
                .mb_2()
                .rounded_md()
                .border_1()
                .border_color(colors.border)
                .bg(colors.surface_background)
                .child(header)
                .when(listed, |el| el.child(div().border_t_1().border_color(colors.border_variant).child(list))),
        ))
    }

    /// The review tab: every changed file against before the agent, at `focus` if given,
    /// in the thread's tab group (in place of the one it opened before).
    fn open_review(&mut self, focus: Option<std::path::PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let thread = self.thread.read(cx);
        let baselines = thread.changes.iter().map(|c| (c.path.clone(), c.original.clone().unwrap_or_default())).collect();
        let title = format!("Changes · {}", thread.title().unwrap_or_else(|| "agent".into()));
        self.open_diffs(baselines, focus, title, window, cx);
    }

    /// Moves the follow pane to where the agent is, unless paused or closed.
    fn sync_follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(location) = self.thread.read(cx).location().cloned() else { return };
        if self.follow_paused || self.follow_hidden || self.follow.as_ref().is_some_and(|f| f.location == location) {
            return;
        }
        self.follow_to(location, window, cx);
    }

    fn follow_to(&mut self, location: AgentLocation, window: &mut Window, cx: &mut Context<Self>) {
        let same_file = self.follow.as_ref().is_some_and(|f| f.location.path == location.path && f.editor.is_some());
        if same_file {
            let follow = self.follow.as_mut().unwrap();
            follow.location = location.clone();
            if let Some(editor) = follow.editor.clone() {
                show_line(&editor, location.line, window, cx);
            }
            cx.notify();
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else { return };
        let project = workspace.read(cx).project().clone();
        let open = project.update(cx, |p, cx| p.open_local_buffer(&location.path, cx));
        let line = location.line;
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(buffer) = open.await else { return };
            this.update_in(cx, |this, window, cx| {
                let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
                show_line(&editor, line, window, cx);
                if let Some(follow) = this.follow.as_mut() {
                    follow.editor = Some(editor);
                }
                this.update_follow_diff(window, cx);
                cx.notify();
            })
            .ok();
        });
        self.follow = Some(Follow { location, editor: None, _open: Some(task), diff_base: None, _diff: None });
        cx.notify();
    }

    #[cfg(test)]
    fn render_follow_visible(&self, _: &App) -> bool {
        self.follow.is_some() && !self.follow_hidden
    }

    fn pause_follow(&mut self, cx: &mut Context<Self>) {
        self.follow_paused = true;
        cx.notify();
    }

    /// Back to where the agent is now.
    fn jump_to_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.follow_paused = false;
        if self.follow_hidden {
            remember_follow(true, cx);
        }
        self.follow_hidden = false;
        if let Some(location) = self.thread.read(cx).location().cloned() {
            self.follow_to(location, window, cx);
        }
        cx.notify();
    }

    fn close_follow(&mut self, cx: &mut Context<Self>) {
        self.follow_hidden = true;
        remember_follow(false, cx);
        cx.notify();
    }

    fn render_follow(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let follow = self.follow.as_ref().filter(|_| !self.follow_hidden)?;
        let colors = cx.theme().colors().clone();
        let root = self.thread.read(cx).root().clone();
        let shown = follow.location.path.strip_prefix(&root).unwrap_or(&follow.location.path).to_string_lossy().into_owned();
        let agent_at = self.thread.read(cx).location().cloned();
        let review = self.thread.read(cx).pending_review_for(&follow.location.path);
        let line_label = follow.location.line.map(|l| format!("line {}", l + 1)).unwrap_or_default();
        // While a command runs, its terminal; otherwise the file the agent is in.
        let terminal = self.follow_terminal(cx).and_then(|_| {
            let thread = self.thread.read(cx);
            let (_, terminal) = thread.running_terminal()?;
            thread.terminal_view(&terminal)
        });
        // What the pane shows, said as what the agent does: "Editing src/main.rs  line 12",
        // "Running cargo test".
        let what = if terminal.is_some() {
            let running = self.thread.read(cx).running_tool().unwrap_or("a command").to_string();
            h_flex()
                .gap_2()
                .min_w_0()
                .child(Icon::new(IconName::Terminal).size(IconSize::Small).color(Color::Accent))
                .child(Label::new("Running").size(LabelSize::Small).color(Color::Accent))
                .child(Label::new(running).size(LabelSize::Small).truncate())
        } else {
            let verb = match follow.location.kind.as_deref() {
                _ if review.is_some() => "Proposing a change to",
                Some("edit" | "delete" | "move") => "Editing",
                Some("read") => "Reading",
                Some("search") => "Searching in",
                _ => "Looking at",
            };
            h_flex()
                .gap_2()
                .min_w_0()
                .child(Icon::new(IconName::File).size(IconSize::Small).color(Color::Muted))
                .child(div().flex_none().child(Label::new(verb).size(LabelSize::Small).color(if self.follow_paused { Color::Muted } else { Color::Accent })))
                .child(Label::new(shown).size(LabelSize::Small).buffer_font(cx).truncate())
                .child(Label::new(line_label).size(LabelSize::XSmall).color(Color::Muted))
        };
        let status = if self.follow_paused {
            let at = agent_at
                .map(|l| {
                    let file = l.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    match l.line {
                        Some(line) => format!("{file}:{}", line + 1),
                        None => file,
                    }
                })
                .unwrap_or_default();
            h_flex().gap_2().child(Label::new(format!("Paused · the agent is in {at}")).size(LabelSize::XSmall).color(Color::Muted)).child(
                Button::new("follow-jump", "Jump to agent").style(ButtonStyle::Subtle).size(ButtonSize::Compact).on_click(cx.listener(|this, _, window, cx| this.jump_to_agent(window, cx))),
            )
        } else {
            h_flex().child(
                IconButton::new("follow-pause", IconName::DebugPause)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Stay here (stop following the agent)"))
                    .on_click(cx.listener(|this, _, _, cx| this.pause_follow(cx))),
            )
        };
        let header = h_flex()
            .justify_between()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(colors.border)
            .child(what)
            .child(
                h_flex().gap_1().child(status).child(
                    IconButton::new("follow-close", IconName::Close).icon_size(IconSize::Small).tooltip(Tooltip::text("Close (the agent keeps working)")).on_click(cx.listener(|this, _, _, cx| this.close_follow(cx))),
                ),
            );
        // The proposed change, shown as a diff of what it adds and removes, to accept here.
        let proposal = self.follow_review.as_ref().filter(|(ix, _)| review.is_some_and(|(r, _, _)| r == *ix)).map(|(ix, view)| (*ix, view.editor.clone()));
        let banner = review.map(|(ix, added, removed)| {
            let thread = self.thread.downgrade();
            let answer = move |accept: bool| {
                let thread = thread.clone();
                move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                    thread.update(cx, |t, cx| t.answer_review(ix, accept, cx)).ok();
                }
            };
            h_flex()
                .gap_2()
                .px_3()
                .py_1()
                .bg(cx.theme().status().info_background)
                .child(Icon::new(IconName::Pencil).size(IconSize::XSmall).color(Color::Info))
                .child(div().flex_1().min_w_0().child(Label::new(format!("The agent proposes this change (+{added} −{removed})")).size(LabelSize::XSmall).truncate()))
                .child(Button::new("follow-accept", "Accept").style(ButtonStyle::Filled).size(ButtonSize::Compact).start_icon(Icon::new(IconName::Check).size(IconSize::XSmall)).on_click(answer(true)))
                .child(Button::new("follow-reject", "Reject").size(ButtonSize::Compact).start_icon(Icon::new(IconName::Close).size(IconSize::XSmall)).on_click(answer(false)))
        });
        // What the agent is doing besides the pane's tool call: waiting for you, thinking…
        let running = self.thread.read(cx).running_tool().map(str::to_string);
        let activity = self.thread.read(cx).activity().filter(|(text, waiting)| *waiting || running.as_deref() != Some(text.as_str())).map(|(text, waiting)| {
            h_flex()
                .gap_2()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(colors.border_variant)
                .child(if waiting { Icon::new(IconName::Warning).size(IconSize::XSmall).color(Color::Warning).into_any_element() } else { turns::spinner(IconSize::XSmall, Color::Accent) })
                .child(div().min_w_0().flex_1().child(Label::new(text).size(LabelSize::Small).color(if waiting { Color::Warning } else { Color::Accent }).truncate()))
        });
        let body = match (&terminal, &follow.editor) {
            (Some(view), _) => div().flex_1().min_h_0().p_1().child(view.clone()).into_any_element(),
            (None, _) if proposal.is_some() => div().flex_1().min_h_0().child(proposal.clone().map(|(_, editor)| editor).unwrap()).into_any_element(),
            (None, Some(editor)) => div().flex_1().min_h_0().child(editor.clone()).into_any_element(),
            (None, None) => div().p_4().child(Label::new("Opening…").size(LabelSize::Small).color(Color::Muted)).into_any_element(),
        };
        Some(
            v_flex()
                .w(relative(0.48))
                .flex_shrink_0()
                .h_full()
                .border_l_1()
                .border_color(colors.border)
                .bg(colors.editor_background)
                .child(header)
                .children(activity)
                .when_some(banner.filter(|_| terminal.is_none()), |el, b| el.child(b))
                .child(body)
                .into_any_element(),
        )
    }

    fn send(&mut self, _: &Send, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text(cx).trim().to_string();
        if text.is_empty() {
            return;
        }
        let active = if self.include_active { self.workspace.upgrade().and_then(|w| active_context(w.read(cx), cx)) } else { None };
        let status = self.thread.read(cx).status();
        let images = self.images.clone();
        let sent = match status {
            Status::Ready => self.thread.update(cx, |t, cx| t.send_with_images(text, active, images, cx)),
            // Not connected yet: connect the selected agent, then send.
            Status::Disconnected => {
                self.thread.update(cx, |t, cx| t.ask(text, window, cx));
                true
            }
            // Working: the message waits for the end of the turn.
            Status::Connecting | Status::Busy => {
                self.thread.update(cx, |t, cx| t.enqueue(text, active, images, cx));
                true
            }
        };
        if sent {
            self.images.clear();
            self.input.update(cx, |e, cx| e.set_text("", window, cx));
        }
    }

    /// Paste: images become attachments; anything else is pasted as usual.
    fn paste(&mut self, _: &editor::actions::Paste, _: &mut Window, cx: &mut Context<Self>) {
        let images: Vec<gpui::Image> = cx
            .read_from_clipboard()
            .map(|item| item.entries().iter().filter_map(|e| if let gpui::ClipboardEntry::Image(image) = e { Some(image.clone()) } else { None }).collect())
            .unwrap_or_default();
        if images.is_empty() {
            cx.propagate();
            return;
        }
        self.images.extend(images.into_iter().map(std::sync::Arc::new));
        cx.notify();
    }

    /// Files dropped from Finder: images are attached, project files mentioned.
    fn drop_paths(&mut self, paths: &gpui::ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.thread.read(cx).root().clone();
        let mut mentions = String::new();
        for path in paths.paths() {
            let format = path.extension().and_then(|e| e.to_str()).and_then(|e| match e.to_ascii_lowercase().as_str() {
                "png" => Some(gpui::ImageFormat::Png),
                "jpg" | "jpeg" => Some(gpui::ImageFormat::Jpeg),
                "gif" => Some(gpui::ImageFormat::Gif),
                "webp" => Some(gpui::ImageFormat::Webp),
                _ => None,
            });
            match (format, std::fs::read(path)) {
                (Some(format), Ok(bytes)) => self.images.push(std::sync::Arc::new(gpui::Image::from_bytes(format, bytes))),
                _ => {
                    if let Ok(rel) = path.strip_prefix(&root) {
                        mentions.push_str(&format!("@{} ", rel.to_string_lossy()));
                    }
                }
            }
        }
        if !mentions.is_empty() {
            self.input.update(cx, |e, cx| e.insert(&mentions, window, cx));
        }
        cx.notify();
    }

    /// Edits the thread's title in the header.
    fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.thread.read(cx).title().unwrap_or_default();
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(title, window, cx);
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor
        });
        // Clicking elsewhere keeps what was typed.
        cx.subscribe_in(&editor, window, |this, _, event: &EditorEvent, window, cx| {
            if matches!(event, EditorEvent::Blurred) {
                this.finish_rename(true, window, cx);
            }
        })
        .detach();
        editor.focus_handle(cx).focus(window, cx);
        self.renaming = Some(editor);
        cx.notify();
    }

    fn finish_rename(&mut self, keep: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.renaming.take() else { return };
        if keep {
            let title = editor.read(cx).text(cx);
            if Some(title.trim()) != self.thread.read(cx).title().as_deref() {
                self.thread.update(cx, |t, cx| t.rename(title, cx));
            }
        }
        self.input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        self.thread.update(cx, |t, cx| t.cancel(cx));
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let thread = self.thread.read(cx);
        let title = thread.title().unwrap_or_else(|| "New thread".into());
        let (summary, color) = thread.summary();
        let status = thread.status();
        let agents: Vec<(usize, String)> = thread.agents().iter().enumerate().map(|(i, a)| (i, a.id.clone())).collect();
        let agent_label = thread.agent_label();
        let current = thread.selected_agent();
        let handle = self.thread.downgrade();
        // Before starting: which agent to start. Once started (and idle): hand the thread to
        // another one, which carries on with a summary of it.
        let started = status != Status::Disconnected;
        let can_pick = !matches!(status, Status::Busy | Status::Connecting) && agents.len() > 1;
        let can_sign_out = thread.can_sign_out() && status != Status::Connecting;
        let can_list = thread.can_list_sessions() && status == Status::Ready;
        let can_fork = thread.can_fork_thread();
        let agent = PopoverMenu::new("thread-agent")
            .trigger(
                ButtonLike::new("thread-agent-trigger")
                    .style(ButtonStyle::Subtle)
                    .disabled(!can_pick && !can_sign_out && !can_list && !can_fork)
                    .child(
                        h_flex()
                            .gap_1()
                            .child(Icon::from_path("icons/forge_agents.svg").size(IconSize::XSmall).color(Color::Accent))
                            .child(Label::new(agent_label).size(LabelSize::Small))
                            .when(can_pick || can_sign_out || can_list || can_fork, |el| el.child(Icon::new(IconName::ChevronDown).size(IconSize::XSmall).color(Color::Muted))),
                    )
                    .tooltip(Tooltip::text(if started { "The agent this thread talks to: hand it to another one" } else { "The agent this thread talks to" })),
            )
            .menu(move |window, cx| {
                let (agents, handle) = (agents.clone(), handle.clone());
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    if started && can_pick {
                        menu = menu.header("Continue with another agent");
                    }
                    for (i, id) in agents.into_iter().filter(|_| can_pick) {
                        if started && i == current {
                            continue;
                        }
                        let handle = handle.clone();
                        menu = menu.entry(id, None, move |window, cx| {
                            handle
                                .update(cx, |t, cx| if started { t.hand_off(i, window, cx) } else { t.select_agent(i, cx) })
                                .ok();
                        });
                    }
                    if can_fork || can_list {
                        menu = menu.when(can_pick, |m| m.separator());
                    }
                    if can_fork {
                        let handle = handle.clone();
                        menu = menu.entry("Fork This Thread", None, move |_, cx| {
                            handle.update(cx, |t, cx| t.fork_thread(cx)).ok();
                        });
                    }
                    if can_list {
                        let handle = handle.clone();
                        menu = menu.entry("Open One of Its Sessions…", None, move |_, cx| {
                            handle.update(cx, |t, cx| t.list_agent_sessions(cx)).ok();
                        });
                    }
                    if can_sign_out {
                        let handle = handle.clone();
                        menu = menu.when(can_pick || can_list || can_fork, |m| m.separator()).entry("Sign out", None, move |_, cx| {
                            handle.update(cx, |t, cx| t.sign_out(cx)).ok();
                        });
                    }
                    menu
                }))
            });
        h_flex()
            .justify_between()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(colors.border)
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .group("thread-title")
                    .child(match self.renaming.clone() {
                        Some(editor) => div()
                            .id("thread-title-input")
                            .w(px(320.))
                            .px_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(colors.border_focused)
                            .bg(colors.editor_background)
                            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.finish_rename(true, window, cx)))
                            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.finish_rename(false, window, cx)))
                            .child(editor)
                            .into_any_element(),
                        None => h_flex()
                            .gap_1()
                            .min_w_0()
                            .child(Label::new(title).weight(FontWeight::SEMIBOLD).truncate())
                            .child(
                                IconButton::new("thread-rename", IconName::Pencil)
                                    .icon_size(IconSize::XSmall)
                                    .tooltip(Tooltip::text("Rename thread"))
                                    .visible_on_hover("thread-title")
                                    .on_click(cx.listener(|this, _, window, cx| this.start_rename(window, cx))),
                            )
                            .into_any_element(),
                    })
                    .child(div().px_2().rounded_full().bg(colors.element_background).child(Label::new(summary).size(LabelSize::XSmall).color(color))),
            )
            .child(
                h_flex()
                    .gap_1()
                    // Once the agent is somewhere (it opens nothing until followed).
                    // (From the context panel while it shows.)
                    .when(self.follow_hidden && !self.context_visible(cx) && (self.follow.is_some() || self.thread.read(cx).location().is_some()), |el| {
                        el.child(Button::new("follow-open", "Follow agent").style(ButtonStyle::Subtle).size(ButtonSize::Compact).on_click(cx.listener(|this, _, window, cx| this.jump_to_agent(window, cx))))
                    })
                    .when(status == Status::Busy, |el| {
                        el.child(Button::new("thread-stop", "Stop").size(ButtonSize::Compact).start_icon(Icon::new(IconName::Stop).size(IconSize::XSmall)).on_click(cx.listener(|this, _, window, cx| this.cancel(&Cancel, window, cx))))
                    })
                    .child(agent)
                    .children(self.render_context_toggle(cx)),
            )
            .into_any_element()
    }

    /// For threads in a worktree: where they work, and applying or removing their changes.
    fn render_worktree(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = self.thread.read(cx);
        let worktree = thread.worktree()?;
        let busy = thread.status() == Status::Busy;
        let colors = cx.theme().colors().clone();
        let _ = window;
        Some(
            h_flex()
                .justify_between()
                .gap_2()
                .px_4()
                .py_1()
                .border_b_1()
                .border_color(colors.border)
                .bg(colors.surface_background)
                .child(
                    h_flex()
                        .gap_2()
                        .min_w_0()
                        .child(Icon::new(IconName::GitBranch).size(IconSize::Small).color(Color::Muted))
                        .child(Label::new(worktree.branch()).size(LabelSize::Small))
                        .child(Label::new("its own copy of the project").size(LabelSize::Small).color(Color::Muted).truncate()),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Button::new("worktree-apply", "Apply to project")
                                .size(ButtonSize::Compact)
                                .disabled(busy)
                                .tooltip(Tooltip::text("Copy the agent's changes into your files, uncommitted, to review"))
                                .on_click(cx.listener(|this, _, _, cx| this.thread.update(cx, |t, cx| t.apply_worktree(cx)))),
                        )
                        .child(
                            Button::new("worktree-remove", "Remove…")
                                .size(ButtonSize::Compact)
                                .style(ButtonStyle::Subtle)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let answer = window.prompt(
                                        gpui::PromptLevel::Warning,
                                        "Remove this thread's worktree?",
                                        Some("Changes you haven't applied are lost, unless you keep the branch (committed changes only)."),
                                        &["Remove", "Remove, keep the branch", "Cancel"],
                                        cx,
                                    );
                                    let thread = this.thread.downgrade();
                                    cx.spawn(async move |_, cx| {
                                        let answer = answer.await.ok()?;
                                        if answer < 2 {
                                            thread.update(cx, |t, cx| t.remove_worktree(answer == 1, cx)).ok();
                                        }
                                        Some(())
                                    })
                                    .detach();
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// While the agent works: what it is doing, for how long, and Stop. Waiting for you is
    /// shown in the warning colour.
    fn render_working(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = self.thread.read(cx);
        let (activity, waiting) = thread.activity()?;
        let elapsed = thread.checkpoints.last().map(|c| turns::duration(c.started.elapsed())).unwrap_or_default();
        // A long silence, said: a model thinking hard from one that is stuck.
        let quiet = thread.quiet_for();
        let activity = if !waiting && quiet >= QUIET_AFTER && thread.running_tool().is_none() { format!("{activity} · nothing new for {}", turns::duration(quiet)) } else { activity };
        let colors = cx.theme().colors().clone();
        let status = cx.theme().status().clone();
        let label = if waiting {
            Label::new(activity).size(LabelSize::Small).color(Color::Warning).truncate().into_any_element()
        } else {
            div().text_ui_sm(cx).text_color(colors.text_muted).overflow_hidden().whitespace_nowrap().text_ellipsis().child(turns::shimmer("working-shimmer", activity.into(), colors.text_muted, colors.text)).into_any_element()
        };
        Some(centered(
            h_flex()
                .w_full()
                .mb_2()
                .px_3()
                .py_1p5()
                .gap_2()
                .rounded_md()
                .border_1()
                .border_color(if waiting { status.warning_border } else { colors.border })
                .bg(if waiting { status.warning_background } else { colors.surface_background })
                .child(if waiting { Icon::new(IconName::Warning).size(IconSize::Small).color(Color::Warning).into_any_element() } else { turns::spinner(IconSize::Small, Color::Accent) })
                .child(div().flex_1().min_w_0().child(label))
                .child(Label::new(elapsed).size(LabelSize::Small).color(Color::Muted))
                .child(
                    Button::new("working-stop", "Stop")
                        .style(ButtonStyle::Subtle)
                        .size(ButtonSize::Compact)
                        .start_icon(Icon::new(IconName::Stop).size(IconSize::XSmall))
                        .on_click(cx.listener(|this, _, window, cx| this.cancel(&Cancel, window, cx))),
                ),
        ))
    }

    /// Above the input of a conversation opened from history (or whose agent stopped): a
    /// button to start the agent on its session again.
    fn render_resume(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = self.thread.read(cx);
        if !thread.can_resume() {
            return None;
        }
        let agent = thread.agent_label();
        Some(
            h_flex()
                .gap_2()
                .px_3()
                .py_1p5()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().panel_background)
                .child(Icon::new(IconName::HistoryRerun).size(IconSize::Small).color(Color::Muted))
                .child(div().flex_1().min_w_0().child(Label::new(format!("Not connected · {agent} can pick this conversation up where it left off")).size(LabelSize::Small).color(Color::Muted).truncate()))
                .child(
                    Button::new("thread-resume", "Resume session")
                        .style(ButtonStyle::Filled)
                        .size(ButtonSize::Compact)
                        .start_icon(Icon::new(IconName::PlayOutlined).size(IconSize::XSmall))
                        .tooltip(Tooltip::text("Start the agent again on this conversation's session"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.thread.update(cx, |t, cx| t.resume_session(window, cx));
                            window.focus(&this.input.focus_handle(cx), cx);
                        })),
                )
                .into_any_element(),
        )
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let status = self.thread.read(cx).status();
        let root = self.thread.read(cx).root().clone();
        let has_text = !self.input.read(cx).text(cx).trim().is_empty();
        let can_send = matches!(status, Status::Ready | Status::Disconnected) && has_text;
        let queued: Vec<String> = self.thread.read(cx).queue.iter().map(|q| q.text.clone()).collect();
        let steers = self.thread.read(cx).steers();
        let handle = self.thread.downgrade();
        let input = self.input.clone();
        let queue = (!queued.is_empty()).then(|| {
            v_flex().gap_0p5().pb_1().children(queued.into_iter().enumerate().map(|(ix, text)| {
                let first_line: String = text.lines().next().unwrap_or_default().chars().take(120).collect();
                let (h1, h2, h3, input) = (handle.clone(), handle.clone(), handle.clone(), input.clone());
                h_flex()
                    .gap_1()
                    .px_1()
                    .rounded_sm()
                    .bg(colors.element_background)
                    .child(Icon::new(IconName::ListTodo).size(IconSize::XSmall).color(Color::Muted))
                    .child(div().flex_1().min_w_0().child(Label::new(first_line).size(LabelSize::Small).color(Color::Muted).truncate()))
                    .child(Label::new("queued").size(LabelSize::XSmall).color(Color::Muted))
                    .child(
                        IconButton::new(("queued-now", ix), IconName::Send)
                            .icon_size(IconSize::XSmall)
                            .tooltip(Tooltip::text(if steers { "Send now (the agent reads it during this turn)" } else { "Send now (stops the current turn)" }))
                            .on_click(move |_, _, cx| {
                                h1.update(cx, |t, cx| t.send_queued_now(ix, cx)).ok();
                            }),
                    )
                    .child(
                        IconButton::new(("queued-edit", ix), IconName::Pencil)
                            .icon_size(IconSize::XSmall)
                            .tooltip(Tooltip::text("Back to the input to edit it"))
                            .on_click(move |_, window, cx| {
                                if let Some(Some(text)) = h2.update(cx, |t, cx| t.unqueue(ix, cx)).ok() {
                                    input.update(cx, |e, cx| e.set_text(text, window, cx));
                                }
                            }),
                    )
                    .child(
                        IconButton::new(("queued-remove", ix), IconName::Close)
                            .icon_size(IconSize::XSmall)
                            .tooltip(Tooltip::text("Don't send it"))
                            .on_click(move |_, _, cx| {
                                h3.update(cx, |t, cx| t.unqueue(ix, cx)).ok();
                            }),
                    )
            }))
        });
        let active = self.workspace.upgrade().and_then(|w| active_context(w.read(cx), cx));
        let chip = match (&active, self.include_active) {
            (Some(a), true) => Some(
                Button::new("thread-active-context", a.label(&root))
                    .style(ButtonStyle::Subtle)
                    .size(ButtonSize::Compact)
                    .start_icon(Icon::new(IconName::File).size(IconSize::XSmall))
                    .end_icon(Icon::new(IconName::Close).size(IconSize::XSmall))
                    .tooltip(Tooltip::text("Sent with your message. Click to leave it out."))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.include_active = false;
                        cx.notify();
                    }))
                    .into_any_element(),
            ),
            (Some(_), false) => Some(
                Button::new("thread-active-context", "Include the active file")
                    .style(ButtonStyle::Transparent)
                    .size(ButtonSize::Compact)
                    .start_icon(Icon::new(IconName::Plus).size(IconSize::XSmall))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.include_active = true;
                        cx.notify();
                    }))
                    .into_any_element(),
            ),
            (None, _) => None,
        };
        h_flex().w_full().justify_center().px_4().pb_4().child(
            v_flex()
                .w_full()
                .max_w(px(880.))
                .gap_1()
                .p_2()
                .rounded_lg()
                .border_1()
                .border_color(colors.border)
                .bg(colors.elevated_surface_background)
                .children(queue)
                .when(!self.images.is_empty(), |el| {
                    let accepts = self.thread.read(cx).accepts_images() || status == Status::Disconnected;
                    el.child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .children(self.images.iter().enumerate().map(|(ix, image)| {
                                h_flex()
                                    .gap_0p5()
                                    .p_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(colors.border)
                                    .child(gpui::img(image.clone()).h(px(40.)).max_w(px(80.)).rounded_sm())
                                    .child(
                                        IconButton::new(("remove-image", ix), IconName::Close)
                                            .icon_size(IconSize::XSmall)
                                            .tooltip(Tooltip::text("Remove"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if ix < this.images.len() {
                                                    this.images.remove(ix);
                                                }
                                                cx.notify();
                                            })),
                                    )
                            }))
                            .when(!accepts, |el| el.child(Label::new("This agent doesn't take images").size(LabelSize::XSmall).color(Color::Warning))),
                    )
                })
                .when_some(chip, |el, chip| el.child(h_flex().child(chip)))
                .child(
                    h_flex()
                        .gap_2()
                        .items_end()
                        .child(
                            div()
                                .key_context("ForgeAgentInput")
                                .flex_1()
                                .min_w_0()
                                .px_1()
                                .capture_action(cx.listener(Self::paste))
                                .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, window, cx| this.drop_paths(paths, window, cx)))
                                .child(self.input.clone()),
                        )
                        .when(status == Status::Busy && has_text, |el| {
                            el.child(
                                IconButton::new("thread-queue", IconName::Send)
                                    .icon_color(Color::Muted)
                                    .tooltip(Tooltip::text("Send when the agent finishes (Enter)"))
                                    .on_click(cx.listener(|this, _, window, cx| this.send(&Send, window, cx))),
                            )
                        })
                        .child(match status {
                            Status::Busy => IconButton::new("thread-cancel", IconName::Stop)
                                .icon_color(Color::Error)
                                .tooltip(Tooltip::text("Stop the agent"))
                                .on_click(cx.listener(|this, _, window, cx| this.cancel(&Cancel, window, cx)))
                                .into_any_element(),
                            _ => IconButton::new("thread-send", IconName::Send)
                                .icon_color(Color::Accent)
                                .disabled(!can_send)
                                .tooltip(Tooltip::text("Send (Enter)"))
                                .on_click(cx.listener(|this, _, window, cx| this.send(&Send, window, cx)))
                                .into_any_element(),
                        }),
                )
                .children(self.render_session_bar(cx)),
        )
        .into_any_element()
    }

    /// Under the input: the agent's session settings (mode, model, effort…), then what
    /// the session has used (the plan's limits, the context window).
    fn render_session_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = self.thread.read(cx);
        let handle = self.thread.downgrade();
        let mut settings: Vec<AnyElement> = Vec::new();
        for (ix, option) in thread.config_options.iter().enumerate() {
            let tooltip: SharedString = option.description.clone().map(|d| format!("{}: {d}", option.name)).unwrap_or_else(|| option.name.clone()).into();
            match &option.value {
                crate::thread::ConfigValue::Select { current, choices } => {
                    let (id, current, choices, handle) = (option.id.clone(), current.clone(), choices.clone(), handle.clone());
                    let icon = match option.category.as_deref() {
                        Some("mode") => IconName::Settings,
                        Some("model") => IconName::ZedAgent,
                        _ => IconName::Sparkle,
                    };
                    settings.push(
                        PopoverMenu::new(("thread-option", ix))
                            .trigger(
                                ButtonLike::new(("thread-option-trigger", ix))
                                    .style(ButtonStyle::Subtle)
                                    .size(ButtonSize::Compact)
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .child(Icon::new(icon).size(IconSize::XSmall).color(Color::Muted))
                                            .child(Label::new(option.current_label()).size(LabelSize::XSmall))
                                            .child(Icon::new(IconName::ChevronDown).size(IconSize::XSmall).color(Color::Muted)),
                                    )
                                    .tooltip(Tooltip::text(tooltip)),
                            )
                            .menu(move |window, cx| {
                                let (id, current, choices, handle) = (id.clone(), current.clone(), choices.clone(), handle.clone());
                                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                                    for (value, name, description) in choices {
                                        let label = match description {
                                            Some(d) if !d.is_empty() => format!("{name} — {d}"),
                                            _ => name,
                                        };
                                        let (id, handle, checked) = (id.clone(), handle.clone(), value == current);
                                        menu = menu.toggleable_entry(label, checked, ui::IconPosition::Start, None, move |_, cx| {
                                            handle.update(cx, |t, cx| t.set_config_option(id.clone(), serde_json::Value::String(value.clone()), cx)).ok();
                                        });
                                    }
                                    menu
                                }))
                            })
                            .into_any_element(),
                    );
                }
                crate::thread::ConfigValue::Boolean(on) => {
                    let (id, on, handle) = (option.id.clone(), *on, handle.clone());
                    settings.push(
                        Button::new(("thread-option-toggle", ix), option.name.clone())
                            .style(if on { ButtonStyle::Filled } else { ButtonStyle::Subtle })
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::XSmall)
                            .toggle_state(on)
                            .tooltip(Tooltip::text(tooltip))
                            .on_click(move |_, _, cx| {
                                handle.update(cx, |t, cx| t.set_config_option(id.clone(), serde_json::Value::Bool(!on), cx)).ok();
                            })
                            .into_any_element(),
                    );
                }
            }
        }
        // Agents with modes but no settings list (ACP `modes` only).
        let has_mode_setting = thread.config_options.iter().any(|o| o.category.as_deref() == Some("mode"));
        if !has_mode_setting && !thread.modes.is_empty() {
            let modes = thread.modes.clone();
            let current_mode = thread.current_mode.clone();
            let current_name = modes.iter().find(|m| Some(&m.id) == current_mode.as_ref()).map(|m| m.name.clone()).unwrap_or_else(|| "Mode".into());
            let handle = handle.clone();
            settings.push(
                PopoverMenu::new("thread-mode")
                    .trigger(
                        ButtonLike::new("thread-mode-trigger")
                            .style(ButtonStyle::Subtle)
                            .size(ButtonSize::Compact)
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(Icon::new(IconName::Settings).size(IconSize::XSmall).color(Color::Muted))
                                    .child(Label::new(current_name).size(LabelSize::XSmall))
                                    .child(Icon::new(IconName::ChevronDown).size(IconSize::XSmall).color(Color::Muted)),
                            )
                            .tooltip(Tooltip::text("How much the agent asks before acting")),
                    )
                    .menu(move |window, cx| {
                        let (modes, current_mode, handle) = (modes.clone(), current_mode.clone(), handle.clone());
                        Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                            for mode in modes {
                                let checked = Some(&mode.id) == current_mode.as_ref();
                                let label = match &mode.description {
                                    Some(d) => format!("{} — {d}", mode.name),
                                    None => mode.name.clone(),
                                };
                                let (handle, id) = (handle.clone(), mode.id.clone());
                                menu = menu.toggleable_entry(label, checked, ui::IconPosition::Start, None, move |_, cx| {
                                    handle.update(cx, |t, cx| t.set_mode(id.clone(), cx)).ok();
                                });
                            }
                            menu
                        }))
                    })
                    .into_any_element(),
            );
        }
        let plan = thread.plan_usage(cx).and_then(|plan| render_plan_usage(&plan));
        let usage = render_usage(&thread.usage, cx);
        if settings.is_empty() && plan.is_none() && usage.is_none() {
            return None;
        }
        Some(
            h_flex()
                .gap_1()
                .flex_wrap()
                .pt_1()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .children(settings)
                .child(div().flex_1())
                .children(plan)
                .children(usage)
                .into_any_element(),
        )
    }
}

/// Scrolls `editor` to `line` and highlights it as the agent's.
fn show_line(editor: &Entity<Editor>, line: Option<u32>, window: &mut Window, cx: &mut App) {
    editor.update(cx, |editor, cx| {
        editor.clear_row_highlights::<AgentLine>();
        let Some(line) = line else { return };
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let line = line.min(snapshot.max_point().row);
        let anchor = snapshot.anchor_before(Point::new(line, 0));
        let color = |cx: &App| cx.theme().colors().border_focused.opacity(0.18);
        editor.highlight_rows::<AgentLine>(anchor..anchor, color, RowHighlightOptions { autoscroll: true, include_gutter: true }, cx);
        editor.go_to_singleton_buffer_point(Point::new(line, 0), window, cx);
    });
}

/// `12.3k`, `1.2M`.
pub(crate) fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1_000.0).replace(".0k", "k"),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0).replace(".0M", "M"),
    }
}

/// How much of the account's limits are used (Claude's 5-hour and weekly windows): the
/// tightest one in the header, all of them in the tooltip.
fn render_plan_usage(plan: &crate::plan_usage::PlanUsage) -> Option<AnyElement> {
    let tightest = plan.tightest()?;
    let color = if tightest.percent >= 90.0 {
        Color::Error
    } else if tightest.percent >= 70.0 {
        Color::Warning
    } else {
        Color::Muted
    };
    let mut lines: Vec<String> = Vec::new();
    lines.push(match &plan.subscription {
        Some(s) => format!("Claude {s} plan"),
        None => "Plan usage".into(),
    });
    for limit in &plan.limits {
        let resets = limit.resets.as_ref().map(|r| format!(" · resets {r}")).unwrap_or_default();
        lines.push(format!("{}: {}% used{resets}", limit.label, limit.percent.round()));
    }
    let short = if tightest.label.starts_with("5-hour") { "5h" } else if tightest.label.starts_with("Weekly") { "week" } else { "plan" };
    Some(
        div()
            .id("thread-plan-usage")
            .px_1()
            .child(
                h_flex()
                    .gap_1()
                    .child(Label::new("Plan").size(LabelSize::XSmall).color(Color::Muted))
                    .child(Label::new(format!("{}%", tightest.percent.round())).size(LabelSize::XSmall).color(color))
                    .child(Label::new(short).size(LabelSize::XSmall).color(Color::Muted)),
            )
            .tooltip(Tooltip::text(SharedString::from(lines.join("\n"))))
            .into_any_element(),
    )
}

/// How full the context window is (and, in the tooltip, what the session has spent).
fn render_usage(usage: &crate::thread::Usage, cx: &App) -> Option<AnyElement> {
    if usage.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    if let (Some(used), Some(size)) = (usage.context_used, usage.context_size) {
        lines.push(format!("Context: {} of {} tokens ({} left)", tokens(used), tokens(size), tokens(size.saturating_sub(used))));
    }
    if usage.turns > 0 {
        lines.push(format!("This session: {} in, {} out", tokens(usage.input), tokens(usage.output)));
        if usage.cached_read > 0 {
            lines.push(format!("Read from cache: {}", tokens(usage.cached_read)));
        }
        if usage.thought > 0 {
            lines.push(format!("Reasoning: {}", tokens(usage.thought)));
        }
        lines.push(format!("{} turn{}", usage.turns, if usage.turns == 1 { "" } else { "s" }));
    }
    if let Some((amount, currency)) = &usage.cost {
        lines.push(format!("Cost: {amount:.2} {currency}"));
    }
    let tooltip: SharedString = lines.join("\n").into();
    let chip = match usage.context_ratio() {
        Some(ratio) => {
            // Nearly full: the agent will soon compact or forget the start of the thread.
            let (color, fill) = if ratio >= 0.9 {
                (Color::Error, cx.theme().status().error)
            } else if ratio >= 0.7 {
                (Color::Warning, cx.theme().status().warning)
            } else {
                (Color::Muted, cx.theme().colors().text_accent)
            };
            h_flex()
                .gap_1()
                .child(
                    div()
                        .w(px(36.))
                        .h(px(4.))
                        .rounded_full()
                        .bg(cx.theme().colors().element_background)
                        .child(div().h_full().rounded_full().w(relative(ratio)).bg(fill)),
                )
                .child(Label::new(format!("{}%", (ratio * 100.0).round() as u32)).size(LabelSize::XSmall).color(color))
                .child(Label::new(format!("{} / {}", tokens(usage.context_used.unwrap_or(0)), tokens(usage.context_size.unwrap_or(0)))).size(LabelSize::XSmall).color(Color::Muted))
        }
        None => h_flex().child(Label::new(format!("{} tokens", tokens(usage.input + usage.output))).size(LabelSize::XSmall).color(Color::Muted)),
    };
    Some(div().id("thread-usage").px_1().child(chip).tooltip(Tooltip::text(tooltip)).into_any_element())
}

impl ThreadView {
    /// Works the rows out again from the thread, and tells the list which changed (from
    /// the first that did: rows only change at the end, as the agent works). Rows on screen
    /// are measured on every repaint, so an answer that grows needs nothing here.
    fn sync_list(&mut self, cx: &App) {
        let thread = self.thread.read(cx);
        let busy = thread.status() == Status::Busy;
        let (rows, tool_permissions) = turns::rows(&thread.entries, busy);
        // New entries fade in; a conversation opened or restored doesn't.
        let now = std::time::Instant::now();
        self.appeared.retain(|_, at| now.duration_since(*at) < turns::FADE_IN * 4);
        if self.rows_from.0 > 0 {
            self.appeared.extend((self.rows_from.0..thread.entries.len()).map(|ix| (ix, now)));
        }
        self.rows_from = (thread.entries.len(), busy);
        self.tool_permissions = tool_permissions;
        let old = self.list.item_count();
        if old == 0 || old != self.rows.len() {
            self.list.reset(rows.len());
        } else {
            let same = self.rows.iter().zip(&rows).take_while(|(a, b)| a == b).count();
            if same < old || rows.len() != old {
                self.list.splice(same..old, rows.len() - same);
            }
            // The latest turn's rows change size as tool calls finish, also off screen
            // (where the list keeps the heights it measured): measured again when seen.
            let turn = rows.iter().rposition(|r| matches!(r, turns::Row::User(_))).unwrap_or(0);
            if turn < same {
                self.list.remeasure_items(turn..same);
            }
        }
        self.rows = rows;
    }

    /// The conversation, or what to ask when it hasn't started.
    fn render_document(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // Changes that came without an event (a restored conversation).
        let thread = self.thread.read(cx);
        if self.rows_from != (thread.entries.len(), thread.status() == Status::Busy) {
            self.sync_list(cx);
        }
        if self.list.item_count() == 0 {
            return v_flex()
                .flex_1()
                .min_h_0()
                .gap_1()
                .pt_16()
                .px_4()
                .items_center()
                .child(Icon::from_path("icons/forge_agents.svg").size(IconSize::Medium).color(Color::Accent))
                .child(Label::new("What should we work on?").size(LabelSize::Large))
                .child(Label::new("The agent reads and changes your code right here; you review every change before it is written.").color(Color::Muted))
                .into_any_element();
        }
        let list_state = self.list.clone();
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            // `Auto`: its height is the column's, not its rows' (which would render them twice a frame).
            .child(list(self.list.clone(), cx.processor(|this, ix, window, cx| this.render_row(ix, window, cx))).with_sizing_behavior(gpui::ListSizingBehavior::Auto).flex_1().min_h_0().w_full())
            .vertical_scrollbar_for(&list_state, window, cx)
            .into_any_element()
    }
}

impl Render for ThreadView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let header = self.render_header(cx);
        let worktree = self.render_worktree(window, cx);
        let changes = self.render_changes(window, cx);
        let resume = self.render_resume(cx);
        let composer = self.render_composer(cx);
        let follow = self.render_follow(cx);
        let context = self.render_context(cx);

        let working = self.render_working(cx);
        let document = self.render_document(window, cx);

        h_flex()
            .key_context("ForgeThread")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::send))
            .on_action(cx.listener(Self::cancel))
            .size_full()
            .bg(colors.editor_background)
            .child(v_flex().flex_1().min_w_0().h_full().child(header).children(worktree).child(document).children(working).children(changes).children(resume).child(composer))
            .children(follow)
            .children(context)
    }
}

const FOLLOW_KEY: &str = "forge-agents-follow";

#[cfg(test)]
thread_local! {
    /// Tests share one store; each keeps its own choice (a gpui test runs on its thread).
    static FOLLOW: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Whether a new thread follows the agent: as the user left it last, off until then.
fn follow_by_default(cx: &App) -> bool {
    #[cfg(test)]
    {
        let _ = cx;
        FOLLOW.with(|f| f.get()).unwrap_or(false)
    }
    #[cfg(not(test))]
    {
        db::kvp::KeyValueStore::global(cx).read_kvp(FOLLOW_KEY).ok().flatten().as_deref() == Some("true")
    }
}

fn remember_follow(on: bool, cx: &App) {
    #[cfg(test)]
    {
        let _ = cx;
        FOLLOW.with(|f| f.set(Some(on)));
        return;
    }
    #[allow(unreachable_code)]
    let kvp = db::kvp::KeyValueStore::global(cx);
    cx.background_spawn(async move { if let Err(e) = kvp.write_kvp(FOLLOW_KEY.to_string(), on.to_string()).await { log::warn!("remembering whether to follow the agent: {e:#}") } }).detach();
}

/// `text` as a fenced code block, its fence longer than any run of backticks in it.
fn code_block(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{}\n{fence}", text.trim_end_matches('\n'))
}

/// `element` in the conversation's column: as wide as the messages and the input, centered.
fn centered(element: impl IntoElement) -> AnyElement {
    h_flex().w_full().justify_center().px_4().child(v_flex().w_full().min_w_0().max_w(px(880.)).child(element)).into_any_element()
}

impl Focusable for ThreadView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl EventEmitter<ItemEvent> for ThreadView {}

impl Item for ThreadView {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        let title = self.thread.read(cx).title().unwrap_or_else(|| "New thread".into());
        let title: String = title.chars().take(32).collect();
        title.into()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::from_path("icons/forge_agents.svg"))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        self.thread.read(cx).title().map(SharedString::from)
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    /// ⌘F finds in the conversation (see `search`).
    fn as_searchable(&self, handle: &Entity<Self>, _: &App) -> Option<Box<dyn workspace::searchable::SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::Entry;
    use fs::Fs as _;
    use gpui::{TestAppContext, VisualTestContext, point, size};
    use ide_api::AgentSpec;
    use project::Project;
    use serde_json::json;
    use std::time::{Duration, Instant};

    async fn wait_for(cx: &mut VisualTestContext, thread: &Entity<Thread>, what: &str, pred: impl Fn(&Thread) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            if thread.read_with(cx, |t, _| pred(t)) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            cx.background_executor.timer(Duration::from_millis(20)).await;
        }
    }

    fn draw(view: &Entity<ThreadView>, cx: &mut VisualTestContext) {
        let view = view.clone();
        cx.draw(point(px(0.), px(0.)), size(px(1280.), px(800.)), move |_, _| div().size_full().child(view));
    }

    /// Typing in a long thread repaints the rows on screen, not every tool call of the turn
    /// (a turn of hundreds made each keystroke slow).
    #[gpui::test]
    async fn typing_in_a_long_thread_repaints_only_what_shows(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "a.txt": "a\n" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        let view = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).unwrap();
        thread.update(cx, |t, cx| {
            t.entries.push(Entry::User("look around".into(), vec![]));
            for n in 0..2000 {
                let tool = Entry::Tool { id: format!("t{n}"), title: format!("Read src/file{n}.rs"), kind: "read".into(), status: "completed".into(), detail: Some("fn main() {}".into()), terminal: None, diffs: vec![], command: None, parent: None };
                t.entries.push(tool);
            }
            t.changed(cx);
        });
        cx.run_until_parked();
        draw(&view, cx);
        view.update(cx, |v, _| v.rendered_tools = 0);
        view.update_in(cx, |v, window, cx| v.input.update(cx, |e, cx| e.set_text("h", window, cx)));
        draw(&view, cx);
        let rendered = view.read_with(cx, |v, _| v.rendered_tools);
        // About a screenful (it was the whole turn, several times over).
        assert!(rendered > 0 && rendered < 200, "one keystroke repainted {rendered} of the turn's 2000 tool calls");
    }

    /// [`diff_rows`] once both are non-zero (diffs are computed in the background, later on a
    /// busy machine), or whatever they are after 20 seconds, for the test to report.
    async fn changed_rows(editor: &Entity<Editor>, view: &Entity<ThreadView>, cx: &mut VisualTestContext) -> (usize, usize) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            draw(view, cx);
            let (added, deleted) = diff_rows(editor, cx);
            if (added > 0 && deleted > 0) || Instant::now() >= deadline {
                return (added, deleted);
            }
            cx.background_executor.timer(Duration::from_millis(20)).await;
        }
    }

    /// (added, deleted) rows the editor shows as diff, expanded.
    fn diff_rows(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> (usize, usize) {
        editor.update(cx, |e, cx| {
            let snapshot = e.buffer().read(cx).snapshot(cx);
            snapshot.row_infos(multi_buffer::MultiBufferRow(0)).filter_map(|r| r.diff_status).fold((0, 0), |(a, d), s| match s.kind {
                buffer_diff::DiffHunkStatusKind::Added => (a + 1, d),
                buffer_diff::DiffHunkStatusKind::Deleted => (a, d + 1),
                _ => (a, d),
            })
        })
    }

    /// While the agent edits the followed file, the pane shows the change as a diff: the
    /// proposal while it waits for review, then the file against before the agent.
    #[gpui::test]
    async fn the_follow_pane_shows_changes_as_diffs(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
            crate::thread_picker::init(cx);
            crate::agent_review::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "a.txt": "old\nsame\n" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let agent = AgentSpec {
            id: "mock".into(),
            command: "python3".into(),
            args: vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py").to_string_lossy().into_owned()],
            env: vec![],
            cwd: Some(tmp.path().to_path_buf()),
        };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        let view = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).unwrap();
        // Following is off until the user turns it on.
        view.update(cx, |v, _| v.follow_hidden = false);
        draw(&view, cx);
        view.update_in(cx, |v, window, cx| {
            v.input.update(cx, |e, cx| e.set_text("edit a.txt new", window, cx));
            v.send(&Send, window, cx);
        });
        wait_for(cx, &thread, "the change to review", |t| t.pending_reviews() == 1).await;
        cx.run_until_parked();
        draw(&view, cx);
        let proposal = view.read_with(cx, |v, _| v.follow_review.as_ref().map(|(_, d)| d.editor.clone())).expect("the pane shows the proposal");
        let (added, deleted) = changed_rows(&proposal, &view, cx).await;
        assert!(added > 0 && deleted > 0, "the proposal shows added and deleted rows: {added} added, {deleted} deleted");

        let review = thread.read_with(cx, |t, _| t.entries.iter().position(|e| matches!(e, Entry::Review { .. })).unwrap());
        thread.update(cx, |t, cx| t.answer_review(review, true, cx));
        wait_for(cx, &thread, "the turn to end", |t| t.status() == Status::Ready && t.pending_reviews() == 0).await;
        cx.run_until_parked();
        draw(&view, cx);
        assert!(view.read_with(cx, |v, _| v.follow_review.is_none()), "answered: back to the file");
        let editor = view.read_with(cx, |v, _| v.follow.as_ref().and_then(|f| f.editor.clone())).expect("the pane shows the file");
        let (added, deleted) = changed_rows(&editor, &view, cx).await;
        assert!(added > 0 && deleted > 0, "the file shows the agent's change: {added} added, {deleted} deleted");
        // Filled red and green, not git's hollow staged hunks.
        let staged = editor.update(cx, |e, cx| {
            let snapshot = e.buffer().read(cx).snapshot(cx);
            let statuses: Vec<_> = snapshot.row_infos(multi_buffer::MultiBufferRow(0)).filter_map(|r| r.diff_status).collect();
            statuses.iter().map(|s| e.diff_hunk_renderer().render_hunk_as_staged(s, cx)).collect::<Vec<_>>()
        });
        assert!(staged.iter().all(|s| !s), "the follow pane's hunks render as staged (hollow): {staged:?}");
        let staged = proposal.update(cx, |e, cx| {
            let snapshot = e.buffer().read(cx).snapshot(cx);
            let statuses: Vec<_> = snapshot.row_infos(multi_buffer::MultiBufferRow(0)).filter_map(|r| r.diff_status).collect();
            statuses.iter().map(|s| e.diff_hunk_renderer().render_hunk_as_staged(s, cx)).collect::<Vec<_>>()
        });
        assert!(staged.iter().all(|s| !s), "the proposal's hunks render as staged (hollow): {staged:?}");
    }

    /// As with Claude Code in auto mode: the agent reads the file (the pane opens it), then
    /// writes it straight away (no review); the pane shows the change as a diff.
    #[gpui::test]
    async fn the_follow_pane_shows_direct_writes_as_diffs(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
            crate::thread_picker::init(cx);
            crate::agent_review::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "a.txt": "old\nsame\n" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let agent = AgentSpec {
            id: "mock".into(),
            command: "python3".into(),
            args: vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py").to_string_lossy().into_owned()],
            env: vec![],
            cwd: Some(tmp.path().to_path_buf()),
        };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: false, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        let view = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).unwrap();
        // Following is off until the user turns it on.
        view.update(cx, |v, _| v.follow_hidden = false);
        draw(&view, cx);
        for message in ["read a.txt 0", "edit a.txt new"] {
            view.update_in(cx, |v, window, cx| {
                v.input.update(cx, |e, cx| e.set_text(message, window, cx));
                v.send(&Send, window, cx);
            });
            wait_for(cx, &thread, "the turn to end", |t| t.status() == Status::Ready && t.entries.iter().filter(|e| matches!(e, Entry::Agent(_))).count() >= 1).await;
            cx.run_until_parked();
            draw(&view, cx);
        }
        wait_for(cx, &thread, "the change", |t| !t.changes.is_empty()).await;
        cx.run_until_parked();
        draw(&view, cx);
        let editor = view.read_with(cx, |v, _| v.follow.as_ref().and_then(|f| f.editor.clone())).expect("the pane shows the file");
        let text = editor.update(cx, |e, cx| e.buffer().read(cx).snapshot(cx).text());
        assert!(text.contains("new"), "the pane shows the written file: {text:?}");
        let (added, deleted) = changed_rows(&editor, &view, cx).await;
        assert!(added > 0 && deleted > 0, "the pane shows the agent's change: {added} added, {deleted} deleted");
    }

    /// The context panel: the files the agent read and changed in the session (they stay
    /// once the changes are kept, and go when undone) and its plan as it stands.
    #[gpui::test]
    async fn the_context_panel_lists_files_and_the_plan(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
            crate::thread_picker::init(cx);
            crate::agent_review::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "a.txt": "old\nsame\n" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let agent = AgentSpec {
            id: "mock".into(),
            command: "python3".into(),
            args: vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py").to_string_lossy().into_owned()],
            env: vec![],
            cwd: Some(tmp.path().to_path_buf()),
        };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: false, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        let view = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).unwrap();
        draw(&view, cx);
        assert!(!view.read_with(cx, |v, cx| v.context_visible(cx)), "nothing to show yet");
        for message in ["read a.txt 0", "edit a.txt new", "edit b.txt made", "plan"] {
            let before = thread.read_with(cx, |t, _| t.entries.len());
            thread.update_in(cx, |t, window, cx| t.ask(message.into(), window, cx));
            wait_for(cx, &thread, message, |t| t.status() == Status::Ready && t.entries.len() > before).await;
            cx.run_until_parked();
        }
        wait_for(cx, &thread, "the changes", |t| t.changes.len() == 2).await;

        // What the agent did, step by step: the message each step answers, and its time.
        use crate::thread::activity::ActivityKind;
        cx.run_until_parked();
        let steps = thread.read_with(cx, |t, _| t.steps().iter().map(|s| (s.kind, s.turn, s.finished.is_some())).collect::<Vec<_>>());
        assert!(steps.contains(&(ActivityKind::Read, 1, true)), "{steps:?}");
        // (The mock's edits are writes through Forge, without a tool call: the changes list them.)
        assert!(steps.iter().all(|(kind, ..)| *kind != ActivityKind::Edit), "{steps:?}");
        assert_eq!(thread.read_with(cx, |t, _| t.usage.per_turn.len()), 4, "each turn's tokens");
        // Every list whole, one kind only, a section folded: they all paint.
        view.update(cx, |v, _| {
            v.expanded.extend(["changed", "read", "activity"]);
            v.activity_filter = Some(ActivityKind::Read);
        });
        draw(&view, cx);
        view.update(cx, |v, _| {
            v.collapsed.insert("SESSION".into());
            v.activity_filter = None;
        });
        draw(&view, cx);
        assert!(view.read_with(cx, |v, _| v.is_folded("SESSION")));
        let savers = thread.read_with(cx, |t, _| t.savers());
        thread.update(cx, |t, cx| t.set_savers(crate::thread::savers::Savers { lean_output: true, ..savers }, cx));
        assert!(thread.read_with(cx, |t, _| t.savers().lean_output));
        assert!(cx.update(|_, cx| crate::thread::savers::savers_by_default(cx).lean_output), "the next threads' too");
        draw(&view, cx);

        let files = |cx: &mut VisualTestContext| thread.read_with(cx, |t, _| t.files().iter().map(|f| (f.path.file_name().unwrap().to_string_lossy().into_owned(), f.read, f.written, f.created)).collect::<Vec<_>>());
        assert_eq!(files(cx), vec![("a.txt".to_string(), true, true, false), ("b.txt".to_string(), false, true, true)]);
        assert_eq!(thread.read_with(cx, |t, _| t.current_plan().map(<[_]>::to_vec)), Some(vec![("main step".to_string(), "pending".to_string())]));
        draw(&view, cx);
        assert!(view.read_with(cx, |v, cx| v.context_visible(cx)));
        assert!(view.update(cx, |v, cx| v.render_context(cx).is_some() && v.render_context_toggle(cx).is_some()));

        // Kept: no longer waiting for review, still a file of the session.
        thread.update(cx, |t, cx| t.keep_changes(Some(std::path::Path::new("/root/a.txt")), cx));
        // Undone: as if the agent hadn't made it.
        thread.update(cx, |t, cx| t.undo_changes(Some("/root/b.txt".into()), cx));
        wait_for(cx, &thread, "the undo", |t| t.changes.is_empty()).await;
        assert_eq!(files(cx), vec![("a.txt".to_string(), true, true, false)]);
        draw(&view, cx);

        // Saved with the conversation.
        thread.update(cx, |t, cx| t.persist(cx));
        // (Each turn saved it too, with the files as they stood then.)
        loop {
            let saved = thread.read_with(cx, |t, _| t.history().into_iter().next()).and_then(|s| crate::history::load(&s.file).ok());
            if let Some(saved) = saved.filter(|s| s.files.len() == 1 && s.files[0].read && s.files[0].written) {
                // The steps too: opened again, they are the saved session's.
                assert!(saved.activity.iter().any(|s| s.kind == ActivityKind::Read), "{:?}", saved.activity);
                let mut log = crate::thread::activity::ActivityLog::default();
                log.restore(saved.activity.clone());
                assert!(log.items.iter().all(|s| s.key.starts_with("saved:") && !s.state.is_open()));
                break;
            }
            cx.executor().timer(std::time::Duration::from_millis(20)).await;
        }

        // What guides the agent was read when it stopped; every kind of row paints.
        loop {
            if view.read_with(cx, |v, _| v.guidance.instructions.iter().any(|i| i.label == "Your AGENTS.md")) {
                break;
            }
            cx.executor().timer(std::time::Duration::from_millis(20)).await;
        }
        let doc = |name: &str| crate::library::Doc { name: name.into(), description: "What it does".into(), body: String::new(), path: format!("/root/.forge/{name}.md").into() };
        let file = |label: &str, exists: bool, source, notes| crate::guidance::InstructionFile { label: label.into(), path: format!("/root/{label}").into(), exists, source, sent_as: Some(label.into()), notes };
        view.update(cx, |v, _| {
            use crate::guidance::Source;
            v.set_guidance(crate::guidance::Guidance {
                instructions: vec![file("Your AGENTS.md", false, Source::Yours, 0), file("AGENTS.md", true, Source::Project, 2), file("CLAUDE.md", true, Source::Agent, 0), file("Its memory", true, Source::Memory, 0)],
                skills: vec![doc("release")],
                prompts: vec![doc("review")],
            })
        });
        draw(&view, cx);
        view.update_in(cx, |v, window, cx| v.insert_prompt("review", window, cx));
        assert_eq!(view.read_with(cx, |v, cx| v.input.read(cx).text(cx)), "/review ");

        // Closed: it stays closed (the next threads' too), and the header opens it again.
        view.update(cx, |v, cx| v.toggle_context(cx));
        assert!(!view.read_with(cx, |v, cx| v.context_visible(cx)));
        assert!(view.update(cx, |v, cx| v.render_context(cx).is_none() && v.render_context_toggle(cx).is_some()));
        view.update(cx, |v, cx| v.toggle_context(cx));
        assert!(view.read_with(cx, |v, cx| v.context_visible(cx)));
    }

    /// Claude Code's adapter writes files itself and only reports the edit (a tool call
    /// with the whole file before and after): the edit still joins the changes, and the
    /// follow pane shows it as a diff.
    #[gpui::test]
    async fn edits_the_agent_writes_itself_show_as_diffs(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
            crate::thread_picker::init(cx);
            crate::agent_review::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "a.rs": "fn a() {}\nfn b() {}\n" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        let view = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).unwrap();
        // Following is off until the user turns it on.
        view.update(cx, |v, _| v.follow_hidden = false);
        let (before, after) = ("fn a() {}\nfn b() {}\n", "fn a() {}\nfn c() {}\n");
        let update = |u: serde_json::Value, cx: &mut VisualTestContext| {
            thread.update_in(cx, |t, window, cx| {
                t.apply_update(u, window, cx);
                t.changed(cx);
            });
            cx.run_until_parked();
        };
        // The edit is announced (the pane opens the file), written by the agent, then done.
        update(json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit a.rs", "kind": "edit", "status": "pending",
            "locations": [{ "path": "/root/a.rs", "line": 1 }],
            "content": [{ "type": "diff", "path": "/root/a.rs", "oldText": before, "newText": after }] }), cx);
        draw(&view, cx);
        fs.save("/root/a.rs".as_ref(), &after.into(), Default::default()).await.unwrap();
        update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed" }), cx);
        draw(&view, cx);
        let changes = thread.read_with(cx, |t, _| t.changes.iter().map(|c| (c.path.clone(), c.original.clone(), c.current.clone())).collect::<Vec<_>>());
        assert_eq!(changes, [(std::path::PathBuf::from("/root/a.rs"), Some(before.to_string()), after.to_string())]);
        let editor = view.read_with(cx, |v, _| v.follow.as_ref().and_then(|f| f.editor.clone())).expect("the pane shows the file");
        let (added, deleted) = changed_rows(&editor, &view, cx).await;
        assert!(added > 0 && deleted > 0, "the pane shows the agent's change: {added} added, {deleted} deleted");

        // Claude Code's Edit: a diff of the snippet only. The file is what is on disk, and
        // what it was comes from undoing the snippet.
        update(json!({ "sessionUpdate": "tool_call", "toolCallId": "t2", "title": "Edit a.rs", "kind": "edit", "status": "pending",
            "content": [{ "type": "diff", "path": "/root/a.rs", "oldText": "fn c() {}", "newText": "fn d() {}" }] }), cx);
        fs.save("/root/a.rs".as_ref(), &"fn a() {}\nfn d() {}\n".into(), Default::default()).await.unwrap();
        update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t2", "status": "completed" }), cx);
        let changes = thread.read_with(cx, |t, _| t.changes.iter().map(|c| (c.original.clone(), c.current.clone())).collect::<Vec<_>>());
        assert_eq!(changes, [(Some(before.to_string()), "fn a() {}\nfn d() {}\n".to_string())], "still one change, from the file before the first edit");

        // A file only ever changed by snippets.
        fs.insert_file("/root/b.rs", b"use x;\nfn b() {}\nfn b2() {}\n".to_vec()).await;
        update(json!({ "sessionUpdate": "tool_call", "toolCallId": "t3", "title": "Edit b.rs", "kind": "edit", "status": "pending",
            "content": [{ "type": "diff", "path": "/root/b.rs", "oldText": "fn b() {}", "newText": "fn b() { todo!() }" }] }), cx);
        fs.save("/root/b.rs".as_ref(), &"use x;\nfn b() { todo!() }\nfn b2() {}\n".into(), Default::default()).await.unwrap();
        update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t3", "status": "completed" }), cx);
        let b = thread.read_with(cx, |t, _| t.changes.iter().find(|c| c.path.ends_with("b.rs")).map(|c| (c.original.clone(), c.current.clone())));
        assert_eq!(b, Some((Some("use x;\nfn b() {}\nfn b2() {}\n".into()), "use x;\nfn b() { todo!() }\nfn b2() {}\n".into())), "an Edit counts as a change");
    }

    #[test]
    fn undoes_snippet_edits_to_find_the_file_before() {
        use crate::thread::file_before;
        let now = "a\nB\nc\nD\n";
        assert_eq!(file_before(now, &[(Some("b".into()), "B".into()), (Some("d".into()), "D".into())]), Some(Some("a\nb\nc\nd\n".into())));
        assert_eq!(file_before("x x\n", &[(Some("y".into()), "x".into())]), Some(Some("y y\n".into())), "replace_all");
        assert_eq!(file_before("new\n", &[(None, "new\n".into())]), Some(None), "a new file");
        assert_eq!(file_before("a\n", &[(Some("b".into()), "zzz".into())]), None, "the snippet isn't there");
    }

    /// Tools extensions offer (`forge.agents.registerTool`) reach agents through Forge's MCP
    /// server: one that only reads runs at once; any other waits for the user in the thread.
    #[gpui::test]
    async fn extension_tools_run_for_agents_with_the_users_leave(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        use forge_ui::agent_tools::{AgentTool, AgentToolReply, AgentToolRunner, agent_tools};
        struct Echo;
        impl AgentToolRunner for Echo {
            fn run(&self, tool: &AgentTool, args: serde_json::Value, _cwd: std::path::PathBuf) -> futures::channel::oneshot::Receiver<AgentToolReply> {
                let (tx, rx) = futures::channel::oneshot::channel();
                tx.send(Ok(format!("{} ran with {args}", tool.tool))).ok();
                rx
            }
        }
        let tool = |name: &str, read_only: bool| AgentTool {
            name: forge_ui::agent_tools::mcp_name("demo-ext", name),
            tool: name.into(),
            extension: "demo-ext".into(),
            title: format!("Demo {name}"),
            description: format!("Does {name}."),
            input_schema: json!({ "type": "object", "properties": {} }),
            read_only,
        };
        agent_tools().register(tool("lookup", true));
        agent_tools().register(tool("change", false));
        agent_tools().set_runner(std::sync::Arc::new(Echo));
        assert!(crate::forge_mcp::instructions(std::path::Path::new("/nowhere")).contains("`demo_ext__lookup` (Demo lookup, from the demo-ext extension)"));
        assert_eq!(crate::forge_mcp::tool_title("mcp__forge__demo_ext__change").as_deref(), Some("Demo change"));

        let tmp = tempfile::tempdir().unwrap();
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let (thread, _view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        let call = |name: &str, cx: &mut VisualTestContext| {
            let (reply, answer) = futures::channel::oneshot::channel();
            let request = crate::forge_mcp::ToolRequest { name: name.into(), args: json!({ "q": 1 }), reply };
            thread.update_in(cx, |t, window, cx| t.handle_tool_request(request, window, cx));
            cx.run_until_parked();
            answer
        };
        let mut lookup = call("demo_ext__lookup", cx);
        assert_eq!(lookup.try_recv().unwrap(), Some(Ok("lookup ran with {\"q\":1}".into())), "reading tools run at once");
        assert!(thread.read_with(cx, |t, _| !t.entries.iter().any(|e| matches!(e, Entry::ExtensionTool { .. }))));

        let mut allowed = call("demo_ext__change", cx);
        assert_eq!(allowed.try_recv().unwrap(), None, "it waits for the user");
        assert_eq!(thread.read_with(cx, |t, _| t.pending_reviews()), 1);
        let card = thread.read_with(cx, |t, _| t.entries.iter().position(|e| matches!(e, Entry::ExtensionTool { .. })).unwrap());
        draw(&_view, cx);
        thread.update_in(cx, |t, window, cx| t.answer_extension_tool(card, true, window, cx));
        cx.run_until_parked();
        assert_eq!(allowed.try_recv().unwrap(), Some(Ok("change ran with {\"q\":1}".into())));

        let mut denied = call("demo_ext__change", cx);
        let card = thread.read_with(cx, |t, _| t.entries.iter().rposition(|e| matches!(e, Entry::ExtensionTool { .. })).unwrap());
        thread.update_in(cx, |t, window, cx| t.answer_extension_tool(card, false, window, cx));
        cx.run_until_parked();
        assert!(matches!(denied.try_recv().unwrap(), Some(Err(e)) if e.contains("didn't let Demo change run")));
        agent_tools().unregister_extension("demo-ext");
    }

    /// Forge's tools that reach the network or run code wait for the user (unless the mode
    /// lets them run), and the agent hears when the user says no.
    #[gpui::test]
    async fn forge_tools_that_run_code_ask_first(cx: &mut TestAppContext) {
        use forge_ui::ide_tools::{IdeTool, ToolEffect, ide_tools};
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let permissions = crate::permissions::Permissions { mode: crate::permissions::PermissionMode::Ask, ..Default::default() };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None, default_agent: None, permissions };
        let (thread, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        // A tool another crate registers (as the HTTP client does `http_request`).
        ide_tools().register(IdeTool::new("test_send", "Send a test request", "Sends.", json!({}), ToolEffect::Network, |_, args, _| Box::pin(async move { Ok(format!("sent {args}")) })));
        assert_eq!(crate::forge_mcp::tool_title("mcp__forge__test_send").as_deref(), Some("Send a test request"));
        let (reply, mut answer) = futures::channel::oneshot::channel();
        let request = crate::forge_mcp::ToolRequest { name: "test_send".into(), args: json!({ "url": "https://example.com/?k={{$processEnv HOME}}" }), reply };
        thread.update_in(cx, |t, window, cx| t.handle_tool_request(request, window, cx));
        cx.run_until_parked();
        assert_eq!(answer.try_recv().unwrap(), None, "it waits for the user");
        assert_eq!(thread.read_with(cx, |t, _| t.pending_reviews()), 1);
        let card = thread.read_with(cx, |t, _| t.entries.iter().position(|e| matches!(e, Entry::ForgeTool { .. })).unwrap());
        draw(&view, cx);
        thread.update_in(cx, |t, window, cx| t.answer_forge_tool(card, false, window, cx));
        cx.run_until_parked();
        assert!(matches!(answer.try_recv().unwrap(), Some(Err(e)) if e.contains("didn't let you send a test request")));

        // Allowed: it runs, and the agent gets its answer.
        let (reply, mut answer) = futures::channel::oneshot::channel();
        let request = crate::forge_mcp::ToolRequest { name: "test_send".into(), args: json!({ "url": "x" }), reply };
        thread.update_in(cx, |t, window, cx| t.handle_tool_request(request, window, cx));
        cx.run_until_parked();
        let card = thread.read_with(cx, |t, _| t.entries.iter().rposition(|e| matches!(e, Entry::ForgeTool { .. })).unwrap());
        thread.update_in(cx, |t, window, cx| t.answer_forge_tool(card, true, window, cx));
        cx.run_until_parked();
        assert_eq!(answer.try_recv().unwrap(), Some(Ok("sent {\"url\":\"x\"}".into())));
    }

    /// `remember` keeps a note (as the user edited it) in the project's instructions;
    /// `user_context` says where the user is, though the thread is the active tab.
    #[gpui::test]
    async fn agents_remember_and_see_what_the_user_is_on(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "AGENTS.md": "# Repo\n", "a.rs": "fn one() {}\nfn two() {}\nfn three() {}\n" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);

        // The user works in a.rs, with two lines selected; then the thread opens, in front of it.
        let editor = workspace
            .update_in(cx, |ws, window, cx| ws.open_abs_path("/root/a.rs".into(), workspace::OpenOptions::default(), window, cx))
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();
        editor.update_in(cx, |e, window, cx| e.change_selections(Default::default(), window, cx, |s| s.select_ranges([Point::new(1, 0)..Point::new(2, 5)])));
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: vec!["AGENTS.md".into(), ".forge/AGENTS.md".into()], agents: vec![], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        cx.run_until_parked();
        let call = |name: &str, args: serde_json::Value, cx: &mut VisualTestContext| {
            let (reply, answer) = futures::channel::oneshot::channel();
            thread.update_in(cx, |t, window, cx| t.handle_tool_request(crate::forge_mcp::ToolRequest { name: name.into(), args, reply }, window, cx));
            cx.run_until_parked();
            answer
        };

        let mut context = call("user_context", json!({}), cx);
        let deadline = Instant::now() + Duration::from_secs(10);
        let text = loop {
            if let Ok(Some(answer)) = context.try_recv() {
                break answer.unwrap();
            }
            assert!(Instant::now() < deadline, "no context");
            cx.run_until_parked();
            cx.background_executor.timer(Duration::from_millis(20)).await;
        };
        assert!(text.contains("The user is in a.rs at line 2."), "{text}");
        assert!(text.contains("They selected lines 2-3:\n```\nfn two() {}\nfn t"), "{text}");
        assert!(text.contains("Open files: a.rs"), "{text}");

        // A note, edited before keeping it, goes to the first instructions file that exists.
        let mut kept = call("remember", json!({ "note": "Run cargo test." }), cx);
        let card = thread.read_with(cx, |t, _| t.entries.iter().position(|e| matches!(e, Entry::Remember { .. })).unwrap());
        let note = thread.read_with(cx, |t, _| match &t.entries[card] {
            Entry::Remember { note, file, .. } => {
                assert_eq!(file, &std::path::PathBuf::from("/root/AGENTS.md"));
                note.clone()
            }
            _ => unreachable!(),
        });
        note.update_in(cx, |e, window, cx| e.set_text("Run cargo test -q before finishing.", window, cx));
        thread.update(cx, |t, cx| t.answer_remember(card, true, cx));
        cx.run_until_parked();
        assert!(matches!(kept.try_recv().unwrap(), Some(Ok(text)) if text.contains("Kept in AGENTS.md")));
        assert_eq!(fs.load("/root/AGENTS.md".as_ref()).await.unwrap(), "# Repo\n\n## Notes from agents\n\n- Run cargo test -q before finishing.\n");

        let mut declined = call("remember", json!({ "note": "Something else." }), cx);
        let card = thread.read_with(cx, |t, _| t.entries.iter().rposition(|e| matches!(e, Entry::Remember { .. })).unwrap());
        thread.update(cx, |t, cx| t.answer_remember(card, false, cx));
        assert!(matches!(declined.try_recv().unwrap(), Some(Err(_))));
    }

    /// Typing in a new thread connects the agent and answers; an edit waits in the thread
    /// for review and is written once accepted; the rail and tab follow along.
    #[gpui::test]
    async fn a_thread_tab_converses_and_reviews_changes(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
            crate::thread_picker::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "a.txt": "old\n", "b.txt": "one\ntwo\nthree\n", ".forge": { "AGENTS.md": "Be brief." } })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);

        let agent = AgentSpec {
            id: "mock".into(),
            command: "python3".into(),
            args: vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py").to_string_lossy().into_owned()],
            env: vec![],
            // The project lives in a fake file system; the process needs a real directory.
            cwd: Some(tmp.path().to_path_buf()),
        };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        let view = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).expect("the thread opened in a tab");
        // Following is off until the user turns it on.
        view.update(cx, |v, _| v.follow_hidden = false);
        assert_eq!(view.read_with(cx, |v, _| v.thread().clone()), thread);
        draw(&view, cx);

        // Not connected yet: sending connects first.
        view.update_in(cx, |v, window, cx| {
            v.input.update(cx, |e, cx| e.set_text("hello there", window, cx));
            v.send(&Send, window, cx);
        });
        wait_for(cx, &thread, "an answer", |t| t.status() == Status::Ready && t.entries.iter().any(|e| matches!(e, Entry::Agent(_)))).await;
        assert_eq!(view.read_with(cx, |v, cx| v.tab_content_text(0, cx)), "hello there");
        assert_eq!(thread.read_with(cx, |t, _| t.summary().0), "Answered");
        assert_eq!(view.read_with(cx, |v, cx| v.input.read(cx).text(cx)), "", "the input clears once sent");
        // Forge's default policy puts the agent in its own auto mode.
        assert_eq!(thread.read_with(cx, |t, _| t.current_mode.clone()), Some("auto".to_string()));
        // The project's standing instructions go with the session's first message only.
        let notes = |cx: &mut VisualTestContext| thread.read_with(cx, |t, _| t.entries.iter().filter(|e| matches!(e, Entry::System(text, _) if text == "Sent your instructions from .forge/AGENTS.md.")).count());
        assert_eq!(notes(cx), 1);
        let received = |cx: &mut VisualTestContext| thread.read_with(cx, |t, cx| t.entries.iter().filter(|e| matches!(e, Entry::Agent(md) if md.read(cx).source().contains("Instructions received"))).count());
        assert_eq!(received(cx), 1, "the agent got them");
        draw(&view, cx);

        // Following the agent: the file it reads opens next to the thread, at its line.
        let followed_row = |cx: &mut VisualTestContext| {
            view.update_in(cx, |v, _, cx| {
                let editor = v.follow.as_ref()?.editor.clone()?;
                let path = v.follow.as_ref()?.location.path.clone();
                Some((path, editor.update(cx, |e, cx| e.selections.newest::<Point>(&e.display_snapshot(cx)).head().row)))
            })
        };
        view.update_in(cx, |v, window, cx| {
            v.input.update(cx, |e, cx| e.set_text("read b.txt 2", window, cx));
            v.send(&Send, window, cx);
        });
        wait_for(cx, &thread, "the agent to read b.txt", |t| t.location().is_some_and(|l| l.line == Some(2))).await;
        cx.run_until_parked();
        assert_eq!(followed_row(cx), Some((std::path::PathBuf::from("/root/b.txt"), 2)), "the follow pane shows the agent's line");
        draw(&view, cx);

        // Paused: the agent moves on, the pane stays; jumping catches up.
        view.update(cx, |v, cx| v.pause_follow(cx));
        wait_for(cx, &thread, "the turn to end", |t| t.status() == Status::Ready).await;
        assert_eq!((notes(cx), received(cx)), (1, 1), "not sent again with later messages");
        view.update_in(cx, |v, window, cx| {
            v.input.update(cx, |e, cx| e.set_text("read b.txt 0", window, cx));
            v.send(&Send, window, cx);
        });
        wait_for(cx, &thread, "the agent to move", |t| t.location().is_some_and(|l| l.line == Some(0))).await;
        cx.run_until_parked();
        assert_eq!(followed_row(cx).map(|(_, row)| row), Some(2), "paused: still where the user left it");
        view.update_in(cx, |v, window, cx| v.jump_to_agent(window, cx));
        cx.run_until_parked();
        assert_eq!(followed_row(cx).map(|(_, row)| row), Some(0), "jumped to the agent");
        view.update(cx, |v, cx| v.close_follow(cx));
        assert!(view.read_with(cx, |v, cx| v.render_follow_visible(cx)) == false);
        wait_for(cx, &thread, "the turn to end", |t| t.status() == Status::Ready).await;

        // An edit waits for review in the thread.
        view.update_in(cx, |v, window, cx| {
            v.input.update(cx, |e, cx| e.set_text("edit a.txt new", window, cx));
            v.send(&Send, window, cx);
        });
        wait_for(cx, &thread, "the change to review", |t| t.pending_reviews() == 1).await;
        assert_eq!(thread.read_with(cx, |t, _| t.summary().0), "1 to review");
        assert_eq!(thread.read_with(cx, |t, _| t.activity()), Some(("Waiting for you: review the change to a.txt".to_string(), true)), "the working bar says it waits for you");
        let touched = thread.read_with(cx, |t, _| t.touched_files());
        assert_eq!(touched.iter().map(|(p, _, _)| p.clone()).collect::<Vec<_>>(), [std::path::PathBuf::from("/root/a.txt")]);
        draw(&view, cx);

        // The proposal is editable: the user's version is what gets written.
        let review = thread.read_with(cx, |t, _| t.entries.iter().position(|e| matches!(e, Entry::Review { .. })).unwrap());
        let buffer = thread.read_with(cx, |t, _| match &t.entries[review] {
            Entry::Review { diff, .. } => diff.buffer.clone(),
            _ => unreachable!(),
        });
        let editable = thread.read_with(cx, |t, cx| match &t.entries[review] {
            Entry::Review { diff, .. } => !diff.editor.read(cx).read_only(cx),
            _ => unreachable!(),
        });
        assert!(editable, "a pending change can be edited in the thread");
        buffer.update(cx, |b, cx| {
            let len = b.len();
            b.edit([(0..len, "new, tweaked\n")], None, cx);
        });
        cx.run_until_parked();
        thread.update(cx, |t, cx| t.answer_review(review, true, cx));
        wait_for(cx, &thread, "the turn to end", |t| t.status() == Status::Ready && t.pending_reviews() == 0).await;
        cx.run_until_parked();
        assert_eq!(fs.load("/root/a.txt".as_ref()).await.unwrap(), "new, tweaked\n");
        let outcome = thread.read_with(cx, |t, _| match &t.entries[review] {
            Entry::Review { outcome, .. } => *outcome,
            _ => unreachable!(),
        });
        assert_eq!(outcome, Some("Applied with your edits"));
        draw(&view, cx);

        // The turn remembers what it changed and how long it took, so it can be undone.
        let (files, took, activity) = thread.read_with(cx, |t, _| {
            let turn = t.checkpoints.last().unwrap();
            (turn.turn_files.clone(), turn.duration, t.activity())
        });
        assert_eq!(files.into_iter().collect::<Vec<_>>(), [(std::path::PathBuf::from("/root/a.txt"), (Some("old\n".to_string()), "new, tweaked\n".to_string()))]);
        assert!(took.is_some() && activity.is_none());
        draw(&view, cx);
    }

    fn mock_auth_agent(marker: &std::path::Path) -> AgentSpec {
        AgentSpec {
            id: "mock-auth".into(),
            command: "python3".into(),
            args: vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py").to_string_lossy().into_owned()],
            env: vec![("MOCK_REQUIRE_AUTH".into(), "1".into()), ("MOCK_AUTH_MARKER".into(), marker.to_string_lossy().into_owned())],
            cwd: None,
        }
    }

    fn auth_card(t: &Thread) -> Option<(usize, &crate::thread::AuthState, bool)> {
        t.entries.iter().enumerate().find_map(|(i, e)| match e {
            Entry::Auth { state, terminal, .. } => Some((i, state, terminal.is_some())),
            _ => None,
        })
    }

    /// A thread tab for a fresh workspace without folders, with `config`'s agents.
    /// A thread in a worktree changes the worktree's files, not yours; applying brings its
    /// changes over, and removing the worktree ends the thread.
    /// `/name …` sends the user's prompt from `.forge/prompts/name.md`, with what follows
    /// the command in place of `$ARGUMENTS`; the thread shows what was typed.
    #[gpui::test]
    async fn sends_the_users_prompts(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        // The prompts are read from disk; the files the agent reads, from the project.
        std::fs::create_dir_all(root.join(".forge/prompts")).unwrap();
        std::fs::write(root.join(".forge/prompts/peek.md"), "---\ndescription: Read a file\n---\nread $ARGUMENTS").unwrap();
        cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(&root, json!({ "b.txt": "uno" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), [root.as_path()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let agent = AgentSpec {
            id: "mock".into(),
            command: "python3".into(),
            args: vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py").to_string_lossy().into_owned()],
            env: vec![],
            cwd: Some(tmp.path().to_path_buf()),
        };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });

        let peek = thread.read_with(cx, |t, _| t.commands().into_iter().find(|c| c.name == "peek"));
        assert_eq!(peek.map(|c| (c.description, c.hint)), Some(("Read a file (your prompt)".to_string(), Some("…".to_string()))));

        thread.update_in(cx, |t, window, cx| t.ask("/peek b.txt".into(), window, cx));
        wait_for(cx, &thread, "the prompt's answer", |t| t.status() == Status::Ready && t.entries.iter().any(|e| matches!(e, Entry::Agent(_)))).await;
        let (user, answered) = thread.read_with(cx, |t, cx| {
            let user = t.entries.iter().find_map(|e| match e {
                Entry::User(text, labels) => Some((text.clone(), labels.clone())),
                _ => None,
            });
            let answered = t.entries.iter().any(|e| matches!(e, Entry::Agent(md) if md.read(cx).source().contains("Read: uno")));
            (user, answered)
        });
        assert_eq!(user, Some(("/peek b.txt".to_string(), vec!["prompt .forge/prompts/peek.md".to_string()])));
        assert!(answered, "the agent got the prompt, expanded");
    }

    #[gpui::test]
    async fn a_thread_works_in_its_own_worktree(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(args).status().unwrap().success(), "git {args:?}");
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join("lib.txt"), "original\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);

        cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        let fs = fs::RealFs::new(None, cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), [repo.as_path()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);

        let worktree = crate::worktree::create(&repo).unwrap();
        let agent = AgentSpec {
            id: "mock".into(),
            command: "python3".into(),
            args: vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py").to_string_lossy().into_owned()],
            env: vec![],
            cwd: Some(tmp.path().to_path_buf()),
        };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: false, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let history = tmp.path().join("history");
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config_in(ws, Some(config), history, Some(worktree.clone()), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        assert_eq!(thread.read_with(cx, |t, _| t.root().clone()), worktree.path);
        let view = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).unwrap();
        view.update_in(cx, |v, window, cx| {
            v.input.update(cx, |e, cx| e.set_text("edit lib.txt changed", window, cx));
            v.send(&Send, window, cx);
        });
        let has_system = |t: &Thread, text: &str| t.entries.iter().any(|e| matches!(e, Entry::System(s, _) if s.contains(text)));
        wait_for(cx, &thread, "the edit", |t| t.status() == Status::Ready && t.entries.iter().any(|e| matches!(e, Entry::Agent(_)))).await;
        let read = |path: &std::path::Path| std::fs::read_to_string(path).unwrap();
        assert_eq!(read(&worktree.path.join("lib.txt")), "changed\n", "the agent wrote in its worktree");
        assert_eq!(read(&repo.join("lib.txt")), "original\n", "your files are untouched");
        draw(&view, cx);

        thread.update(cx, |t, cx| t.apply_worktree(cx));
        wait_for(cx, &thread, "the changes to apply", |t| has_system(t, "Applied the changes to 1 file")).await;
        assert_eq!(read(&repo.join("lib.txt")), "changed\n");

        thread.update(cx, |t, cx| t.remove_worktree(false, cx));
        wait_for(cx, &thread, "the worktree to go", |t| has_system(t, "Removed the worktree")).await;
        assert!(!worktree.path.exists());
        assert!(thread.read_with(cx, |t, _| t.worktree().is_none()));
        thread.update_in(cx, |t, window, cx| t.connect(window, cx));
        assert!(thread.read_with(cx, |t, _| has_system(t, "start a new thread")), "nowhere left to work");
    }

    /// The editor's "Resolve with Agent" on a merge conflict asks the thread on screen.
    #[gpui::test]
    async fn conflicts_go_to_the_thread_on_screen(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let agent = AgentSpec {
            id: "mock".into(),
            command: "python3".into(),
            args: vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py").to_string_lossy().into_owned()],
            env: vec![],
            cwd: Some(tmp.path().to_path_buf()),
        };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let (thread, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        cx.update(|_, cx| crate::conflicts::init(cx));
        let conflict = zed_actions::agent::ConflictContent { file_path: "/p/a.rs".into(), conflict_text: "<<<<<<< HEAD\na\n=======\nb\n>>>>>>> feature\n".into(), ours_branch_name: "HEAD".into(), theirs_branch_name: "feature".into() };
        view.update_in(cx, |v, window, cx| {
            window.focus(&v.focus_handle(cx), cx);
            window.dispatch_action(Box::new(zed_actions::agent::ResolveConflictsWithAgent { conflicts: vec![conflict] }), cx);
        });
        wait_for(cx, &thread, "the conflict to be asked", |t| t.entries.iter().any(|e| matches!(e, Entry::User(text, _) if text.starts_with("Resolve this merge conflict.")))).await;
    }

    async fn thread_tab(config: crate::config::AgentsConfig, history: std::path::PathBuf, cx: &mut TestAppContext) -> (Entity<Thread>, Entity<ThreadView>, VisualTestContext) {
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        let project = Project::test(params.fs.clone(), [], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.update(|_, cx| crate::settings::set_in_memory(config.clone(), history.clone(), cx));
        let thread = workspace.update_in(&mut cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), history, window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        let view = workspace.read_with(&cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).unwrap();
        (thread, view, cx)
    }

    /// The whole login inside a thread: card appears, login runs in a real Zed terminal, the
    /// agent restarts signed in and the failed prompt is back in the input.
    #[gpui::test]
    async fn signs_in_without_leaving_forge(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("signed-in");
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![mock_auth_agent(&marker)], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let (thread, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;

        thread.update_in(cx, |t, window, cx| t.connect(window, cx));
        wait_for(cx, &thread, "connection", |t| t.status() == Status::Ready).await;
        wait_for(cx, &thread, "sign-in card", |t| auth_card(t).is_some()).await;
        assert_eq!(thread.read_with(cx, |t, _| t.auth_methods[0].id.clone()), "mock-login");

        // A prompt fails for lack of auth; it is remembered for after the login.
        view.update_in(cx, |v, window, cx| {
            v.input.update(cx, |e, cx| e.set_text("hello after login", window, cx));
            v.send(&Send, window, cx);
        });
        wait_for(cx, &thread, "failed prompt", |t| t.retry_prompt.is_some()).await;

        // Click the method: the login runs in an embedded, interactive Zed terminal.
        let ix = thread.read_with(cx, |t, _| auth_card(t).unwrap().0);
        thread.update_in(cx, |t, window, cx| t.run_auth(ix, 0, window, cx));
        wait_for(cx, &thread, "login terminal", |t| auth_card(t).is_some_and(|(_, _, has_terminal)| has_terminal)).await;
        let terminal = thread.read_with(cx, |t, cx| match &t.entries[ix] {
            Entry::Auth { terminal: Some(view), .. } => view.read(cx).terminal().clone(),
            _ => unreachable!(),
        });
        // Wait for the prompt, then press Enter like the user would.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !terminal.read_with(cx, |t, _| t.get_content().contains("Press Enter")) {
            assert!(Instant::now() < deadline, "login prompt never appeared");
            cx.run_until_parked();
            cx.background_executor.timer(Duration::from_millis(20)).await;
        }
        terminal.update(cx, |t, _| t.input(b"\r".to_vec()));

        wait_for(cx, &thread, "signed in", |t| matches!(auth_card(t), Some((_, crate::thread::AuthState::Done, _)))).await;
        assert!(marker.exists());
        wait_for(cx, &thread, "restarted agent", |t| t.status() == Status::Ready && t.retry_prompt.is_none()).await;
        let input = view.read_with(cx, |v, cx| v.input.read(cx).text(cx));
        let kept = thread.read_with(cx, |t, _| t.entries.iter().any(|e| matches!(e, Entry::User(text, _) if text == "hello after login")));
        assert_eq!(input, "hello after login", "failed prompt is back in the input");
        assert!(kept, "transcript kept across the restart");

        // Now the agent answers.
        view.update_in(cx, |v, window, cx| v.send(&Send, window, cx));
        wait_for(cx, &thread, "answer", |t| t.status() == Status::Ready && t.entries.iter().any(|e| matches!(e, Entry::Agent(_)))).await;
        draw(&view, cx);
    }

    /// `ask` (behind "Fix with agent") connects a disconnected agent and sends the prompt;
    /// the conversation is saved and listed under Earlier in a new thread's rail.
    /// Agents like Copilot CLI refuse `session/new` until signed in: the connection fails,
    /// and the sign-in card still offers the login methods `initialize` listed.
    #[gpui::test]
    async fn a_session_refused_for_lack_of_sign_in_offers_the_login(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let mut agent = mock_auth_agent(&tmp.path().join("signed-in"));
        agent.env.push(("MOCK_AUTH_ON_NEW_SESSION".into(), "1".into()));
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let (thread, _view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        thread.update_in(cx, |t, window, cx| t.connect(window, cx));
        wait_for(cx, &thread, "the refused connection", |t| t.status() == Status::Disconnected && t.entries.iter().any(|e| matches!(e, Entry::System(text, _) if text.starts_with("Could not connect")))).await;
        wait_for(cx, &thread, "sign-in card", |t| auth_card(t).is_some()).await;
        assert_eq!(thread.read_with(cx, |t, _| t.auth_methods.iter().map(|m| m.id.clone()).collect::<Vec<_>>()), ["mock-login"]);
    }

    #[gpui::test]
    async fn ask_connects_sends_and_saves(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let mut agent = mock_auth_agent(&tmp.path().join("unused"));
        agent.env.retain(|(key, _)| key != "MOCK_REQUIRE_AUTH");
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let (thread, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;

        thread.update_in(cx, |t, window, cx| t.ask("why does this test fail?".into(), window, cx));
        wait_for(cx, &thread, "answer to the asked prompt", |t| {
            t.status() == Status::Ready
                && t.entries.iter().any(|e| matches!(e, Entry::User(text, _) if text == "why does this test fail?"))
                && t.entries.iter().any(|e| matches!(e, Entry::Agent(_)))
        })
        .await;
        assert!(thread.read_with(cx, |t, _| t.queued_prompt.is_none()));

        // Closed, it is listed under Earlier in the Threads panel; opening it shows the
        // transcript in a tab of its own.
        let workspace = view.read_with(cx, |v, _| v.workspace.upgrade().unwrap());
        let panel = workspace.update_in(cx, |ws, window, cx| cx.new(|cx| crate::threads_panel::ThreadsPanel::new(ws, window, cx)));
        assert!(panel.read_with(cx, |p, _| p.saved().is_empty()), "open threads aren't listed as saved");
        panel.update_in(cx, |p, window, cx| p.close_thread(&thread, window, cx));
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next().is_none()), "closing a thread closes its tab");
        let saved = panel.update(cx, |p, cx| {
            p.refresh_saved(cx);
            p.saved().to_vec()
        });
        assert_eq!(saved.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["why does this test fail?"]);
        panel.update_in(cx, |p, window, cx| p.open_saved(&saved[0], window, cx));
        cx.run_until_parked();
        let reopened = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).expect("a tab for the saved conversation");
        let reopened_thread = reopened.read_with(cx, |v, _| v.thread().clone());
        assert!(reopened_thread != thread, "a saved conversation opens as a new thread");
        assert_eq!(reopened_thread.read_with(cx, |t, _| t.title()), Some("why does this test fail?".into()));
        let view = reopened;
        draw(&view, cx);

        // Deleting it (once confirmed) closes it and drops it from Earlier for good.
        panel.update_in(cx, |p, window, cx| p.delete_thread(&reopened_thread, window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Delete");
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next().is_none()), "its tab is closed");
        let saved = panel.update(cx, |p, cx| {
            p.refresh_saved(cx);
            p.saved().to_vec()
        });
        assert!(saved.is_empty(), "the conversation is deleted, not saved");
    }

    /// Permission requests the policy allows are answered for the user (and say so); the
    /// rest wait. The agent's token usage reaches the thread.
    #[gpui::test]
    async fn answers_allowed_requests_and_tracks_usage(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let mut agent = mock_auth_agent(&tmp.path().join("unused"));
        agent.env.retain(|(key, _)| key != "MOCK_REQUIRE_AUTH");
        let permissions = crate::permissions::Permissions { allow_commands: vec!["echo".into()], ..Default::default() };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions };
        let (thread, _view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        let permission = |t: &Thread| {
            t.entries.iter().rev().find_map(|e| match e {
                Entry::Permission { title, resolved, .. } => Some((title.clone(), resolved.clone())),
                _ => None,
            })
        };

        thread.update_in(cx, |t, window, cx| t.ask("run echo hola".into(), window, cx));
        wait_for(cx, &thread, "the allowed command to finish", |t| t.status() == Status::Ready && permission(t).is_some()).await;
        let (title, resolved) = thread.read_with(cx, |t, _| permission(t)).unwrap();
        assert!(title.contains("echo hola"));
        assert!(resolved.as_deref().is_some_and(|r| r.starts_with("Allowed automatically")), "answered for the user: {resolved:?}");
        let usage = thread.read_with(cx, |t, _| t.usage.clone());
        assert_eq!(usage.context_size, Some(200_000));
        assert!(usage.context_used.is_some_and(|u| u > 8_000) && usage.turns == 1 && usage.cost.is_some(), "{usage:?}");
        // The agent's modes (Forge's default policy picked its auto mode), and its plan
        // limits from the hidden `/usage` session.
        assert_eq!(thread.read_with(cx, |t, _| (t.modes.len(), t.current_mode.clone())), (4, Some("auto".into())));
        let deadline = Instant::now() + Duration::from_secs(20);
        let plan = loop {
            cx.run_until_parked();
            if let Some(plan) = thread.read_with(cx, |t, cx| t.plan_usage(cx)) {
                break plan;
            }
            assert!(Instant::now() < deadline, "timed out waiting for the plan usage");
            cx.background_executor.timer(Duration::from_millis(20)).await;
        };
        assert_eq!(plan.tightest().map(|l| l.percent), Some(42.0));
        let shown_usage = thread.read_with(cx, |t, cx| {
            t.entries.iter().any(|e| match e {
                Entry::Agent(md) => md.read(cx).source().contains("5-hour"),
                Entry::User(text, _) => text == "/usage",
                _ => false,
            })
        });
        assert!(!shown_usage, "the /usage exchange stays out of the conversation");
        thread.update(cx, |t, cx| t.set_mode("acceptEdits".into(), cx));
        wait_for(cx, &thread, "the mode to change", |t| t.current_mode.as_deref() == Some("acceptEdits")).await;
        // The session settings (model…), changed from Forge, as the agent confirms them.
        let model = |t: &Thread| t.config_options.iter().find(|o| o.id == "model").map(|o| o.current_label());
        assert_eq!(thread.read_with(cx, |t, _| model(t)), Some("Sonnet".into()));
        thread.update(cx, |t, cx| t.set_config_option("model".into(), serde_json::Value::String("opus".into()), cx));
        wait_for(cx, &thread, "the model to change", |t| model(t).as_deref() == Some("Opus")).await;

        thread.update_in(cx, |t, window, cx| t.ask("run ls".into(), window, cx));
        wait_for(cx, &thread, "the permission request", |t| permission(t).is_some_and(|(title, _)| title.contains("`ls`"))).await;
        assert_eq!(thread.read_with(cx, |t, _| permission(t)).unwrap().1, None, "not in the list: it waits for the user");
        assert_eq!(thread.read_with(cx, |t, _| t.status()), Status::Busy);
    }

    /// What the agent writes is listed with its original; undo puts the file back, keep
    /// stops listing it.
    #[gpui::test]
    async fn lists_keeps_and_undoes_the_agents_changes(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "a.txt": "old\n" })).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let mut agent = mock_auth_agent(&tmp.path().join("unused"));
        agent.env.retain(|(key, _)| key != "MOCK_REQUIRE_AUTH");
        agent.cwd = Some(tmp.path().to_path_buf());
        let permissions = crate::permissions::Permissions { mode: crate::permissions::PermissionMode::AllowEdits, ..Default::default() };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        let view = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).unwrap();

        thread.update_in(cx, |t, window, cx| t.ask("write a.txt brand new".into(), window, cx));
        wait_for(cx, &thread, "the write to be listed", |t| t.status() == Status::Ready && !t.changes.is_empty()).await;
        let change = thread.read_with(cx, |t, _| t.changes[0].clone());
        assert_eq!((change.path.as_path(), change.original.as_deref(), change.current.as_str()), (std::path::Path::new("/root/a.txt"), Some("old\n"), "brand new"));
        assert_eq!(change.stats(), (1, 1));
        // The review tab: the file against before the agent.
        view.update_in(cx, |v, window, cx| v.open_review(Some("/root/a.txt".into()), window, cx));
        cx.run_until_parked();
        let review = workspace.read_with(cx, |ws, cx| ws.active_item(cx).and_then(|i| i.downcast::<editor::Editor>())).expect("a review tab");
        assert_eq!(review.read_with(cx, |e, cx| e.buffer().read(cx).title(cx).to_string()), "Changes · write a.txt brand new");
        // Opened again: in the same tab group, in place of the first one.
        view.update_in(cx, |v, window, cx| v.open_review(Some("/root/a.txt".into()), window, cx));
        cx.run_until_parked();
        let (panes, reviews) = workspace.read_with(cx, |ws, cx| (ws.panes().len(), ws.items_of_type::<editor::Editor>(cx).filter(|e| e.read(cx).buffer().read(cx).title(cx).starts_with("Changes")).count()));
        assert_eq!((panes, reviews), (1, 1), "one tab group, one review tab");
        draw(&view, cx);

        thread.update(cx, |t, cx| t.undo_changes(None, cx));
        wait_for(cx, &thread, "the undo", |t| t.changes.is_empty()).await;
        assert_eq!(fs.load("/root/a.txt".as_ref()).await.unwrap(), "old\n", "back as before the agent");

        thread.update_in(cx, |t, window, cx| t.ask("write a.txt again".into(), window, cx));
        wait_for(cx, &thread, "the second write", |t| t.status() == Status::Ready && !t.changes.is_empty()).await;
        thread.update(cx, |t, cx| t.keep_changes(None, cx));
        assert!(thread.read_with(cx, |t, _| t.changes.is_empty()));
        assert_eq!(fs.load("/root/a.txt".as_ref()).await.unwrap(), "again", "kept");
    }

    /// A file the agent changed shows its changes in a normal editor, with Keep / Undo per
    /// change; once nothing is left, the editor is back to git's diff.
    #[gpui::test]
    async fn keeps_and_undoes_single_changes_in_the_editor(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        cx.update(crate::agent_review::init);
        let fs = params.fs.as_fake();
        fs.insert_tree("/root", json!({ "a.txt": "a\nB\nc\nD\n" })).await;
        let project = Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let agent = AgentSpec { id: "a".into(), command: "true".into(), args: vec![], env: vec![], cwd: None };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx)));
        // The agent changed lines 2 and 4.
        thread.update(cx, |t, cx| {
            t.changes.push(crate::thread::ChangedFile { path: "/root/a.txt".into(), original: Some("a\nb\nc\nd\n".into()), current: "a\nB\nc\nD\n".into() });
            t.changes_updated(cx);
        });
        let item = workspace.update_in(cx, |ws, window, cx| ws.open_abs_path("/root/a.txt".into(), workspace::OpenOptions::default(), window, cx)).await.unwrap();
        let editor = item.downcast::<editor::Editor>().unwrap();
        cx.run_until_parked();
        let hunk_rows = |cx: &mut VisualTestContext| {
            editor.update(cx, |e, cx| {
                let snapshot = e.buffer().read(cx).snapshot(cx);
                snapshot.diff_hunks().map(|h| h.row_range.start.0).collect::<Vec<_>>()
            })
        };
        let rows = hunk_rows(cx);
        assert_eq!(rows.len(), 2, "both changes show in the editor");

        let at_row = |row: u32, cx: &mut VisualTestContext| {
            editor.update_in(cx, |e, window, cx| {
                e.change_selections(Default::default(), window, cx, |s| s.select_ranges([language::Point::new(row, 0)..language::Point::new(row, 0)]));
            });
        };
        at_row(rows[0], cx);
        workspace.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(crate::agent_review::KeepAgentChange), cx));
        cx.run_until_parked();
        assert_eq!(thread.read_with(cx, |t, _| t.changes[0].original.clone()).as_deref(), Some("a\nB\nc\nd\n"), "kept: part of the baseline");
        let rows = hunk_rows(cx);
        assert_eq!(rows.len(), 1);

        at_row(rows[0], cx);
        workspace.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(crate::agent_review::UndoAgentChange), cx));
        cx.run_until_parked();
        assert_eq!(editor.read_with(cx, |e, cx| e.buffer().read(cx).snapshot(cx).text()), "a\nB\nc\nd\n", "undone: the old line is back");
        assert!(thread.read_with(cx, |t, _| t.changes.is_empty()), "nothing left to review");
        assert_eq!(fs.load("/root/a.txt".as_ref()).await.unwrap(), "a\nB\nc\nd\n", "saved");
        assert!(editor.read_with(cx, |e, _| e.addon::<crate::agent_review::Overlay>().is_none()), "back to git's diff");
    }

    /// Each message is a checkpoint: restoring one puts the files the agent wrote since
    /// back as they were (created files go away), and the changes list follows.
    #[gpui::test]
    async fn restores_checkpoints(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
            <dyn fs::Fs>::set_global(params.fs.clone(), cx);
        });
        let fs = params.fs.as_fake();
        fs.insert_tree("/root", json!({ "a.txt": "v1" })).await;
        let project = Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let agent = AgentSpec { id: "a".into(), command: "true".into(), args: vec![], env: vec![], cwd: None };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx)));
        let message = |text: &str, cx: &mut VisualTestContext| {
            thread.update(cx, |t, _| {
                t.entries.push(Entry::User(text.into(), vec![]));
                t.begin_checkpoint();
                t.entries.len() - 1
            })
        };
        let write = |path: &str, old: Option<&str>, new: &str, cx: &mut VisualTestContext| {
            let record = crate::project_fs::WriteRecord { path: path.into(), old_text: old.map(str::to_string), new_text: new.into(), problems_before: None };
            thread.update(cx, |t, cx| t.record_write(record, cx));
        };

        let first = message("one", cx);
        fs.insert_file("/root/a.txt", b"v2".to_vec()).await;
        write("/root/a.txt", Some("v1"), "v2", cx);
        let second = message("two", cx);
        fs.insert_file("/root/a.txt", b"v3".to_vec()).await;
        write("/root/a.txt", Some("v2"), "v3", cx);
        fs.insert_file("/root/b.txt", b"new".to_vec()).await;
        write("/root/b.txt", None, "new", cx);
        assert_eq!(thread.read_with(cx, |t, _| t.checkpoint_at(first).map(|c| c.files.len())), Some(2));
        assert_eq!(thread.read_with(cx, |t, _| t.checkpoint_at(second).map(|c| c.files.len())), Some(2));

        assert_eq!(cx.update(|_, cx| crate::presence::tests::line(&[thread.clone()], cx)).as_deref(), Some("2 files to review"), "the status bar line");
        thread.update(cx, |t, cx| t.restore_checkpoint(second, cx));
        cx.run_until_parked();
        assert_eq!(fs.load("/root/a.txt".as_ref()).await.unwrap(), "v2");
        assert!(!fs.is_file("/root/b.txt".as_ref()).await, "created after the message: removed");
        let changes = thread.read_with(cx, |t, _| t.changes.iter().map(|c| (c.path.clone(), c.original.clone(), c.current.clone())).collect::<Vec<_>>());
        assert_eq!(changes, vec![("/root/a.txt".into(), Some("v1".into()), "v2".into())], "a.txt still differs from before the agent");
        assert!(thread.read_with(cx, |t, _| t.checkpoint_at(second).is_none()), "nothing to restore there any more");

        thread.update(cx, |t, cx| t.restore_checkpoint(first, cx));
        cx.run_until_parked();
        assert_eq!(fs.load("/root/a.txt".as_ref()).await.unwrap(), "v1");
        assert!(thread.read_with(cx, |t, _| t.changes.is_empty()));
    }

    /// A turn's summary rolls the turn back, or one of its files: they go back as they were
    /// before that turn (created files go away), later turns warn first, and the changes
    /// list follows.
    #[gpui::test]
    async fn undoes_a_turn(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
            <dyn fs::Fs>::set_global(params.fs.clone(), cx);
        });
        let fs = params.fs.as_fake();
        fs.insert_tree("/root", json!({ "a.txt": "v1" })).await;
        let project = Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let agent = AgentSpec { id: "a".into(), command: "true".into(), args: vec![], env: vec![], cwd: None };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx)));
        let message = |text: &str, cx: &mut VisualTestContext| {
            thread.update(cx, |t, _| {
                t.entries.push(Entry::User(text.into(), vec![]));
                t.begin_checkpoint();
                t.entries.len() - 1
            })
        };
        let write = |path: &str, old: Option<&str>, new: &str, cx: &mut VisualTestContext| {
            let record = crate::project_fs::WriteRecord { path: path.into(), old_text: old.map(str::to_string), new_text: new.into(), problems_before: None };
            thread.update(cx, |t, cx| t.record_write(record, cx));
        };
        let a = std::path::PathBuf::from("/root/a.txt");
        let b = std::path::PathBuf::from("/root/b.txt");

        let first = message("one", cx);
        fs.insert_file("/root/a.txt", b"v2".to_vec()).await;
        write("/root/a.txt", Some("v1"), "v2", cx);
        let second = message("two", cx);
        fs.insert_file("/root/a.txt", b"v3".to_vec()).await;
        write("/root/a.txt", Some("v2"), "v3", cx);
        fs.insert_file("/root/b.txt", b"new".to_vec()).await;
        write("/root/b.txt", None, "new", cx);
        assert_eq!(thread.read_with(cx, |t, _| t.later_turns_touching(first, None)), vec![a.clone()], "the second turn changed a.txt again");
        assert!(thread.read_with(cx, |t, _| t.later_turns_touching(second, None)).is_empty());

        // One file of the last turn.
        thread.update(cx, |t, cx| t.undo_turn(second, Some(b.clone()), cx));
        cx.run_until_parked();
        assert!(!fs.is_file(&b).await, "created in the turn: removed");
        assert_eq!(fs.load(&a).await.unwrap(), "v3", "the rest of the turn stays");
        assert_eq!(thread.read_with(cx, |t, _| t.turn_at(second).map(|c| c.undone.iter().cloned().collect::<Vec<_>>())), Some(vec![b.clone()]));

        // The rest of it.
        thread.update(cx, |t, cx| t.undo_turn(second, None, cx));
        cx.run_until_parked();
        assert_eq!(fs.load(&a).await.unwrap(), "v2");
        let changes = thread.read_with(cx, |t, _| t.changes.iter().map(|c| (c.path.clone(), c.original.clone(), c.current.clone())).collect::<Vec<_>>());
        assert_eq!(changes, vec![(a.clone(), Some("v1".into()), "v2".into())], "a.txt still differs from before the agent");
        assert!(thread.read_with(cx, |t, _| t.later_turns_touching(first, None)).is_empty(), "the later change is undone already");

        // The first turn, from the view: nothing later to warn about, so no prompt.
        let view = workspace.update_in(cx, |ws, window, cx| cx.new(|cx| ThreadView::new(ws, thread.clone(), window, cx)));
        view.update_in(cx, |v, window, cx| v.undo_turn(first, None, window, cx));
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert_eq!(fs.load(&a).await.unwrap(), "v1");
        assert!(thread.read_with(cx, |t, _| t.changes.is_empty()));
    }

    /// What you send while the agent works waits for the end of the turn, then goes.
    #[gpui::test]
    async fn queues_messages_while_the_agent_works(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let mut agent = mock_auth_agent(&tmp.path().join("unused"));
        agent.env.retain(|(key, _)| key != "MOCK_REQUIRE_AUTH");
        agent.cwd = Some(tmp.path().to_path_buf());
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: crate::permissions::Permissions { mode: crate::permissions::PermissionMode::Ask, ..Default::default() } };
        let (thread, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        // A write that waits for permission keeps the turn going.
        thread.update_in(cx, |t, window, cx| t.ask("write a.txt hi".into(), window, cx));
        wait_for(cx, &thread, "the permission request", |t| t.pending_reviews() == 1).await;
        view.update_in(cx, |v, window, cx| {
            v.input.update(cx, |e, cx| e.set_text("and then this", window, cx));
            v.send(&Send, window, cx);
        });
        assert_eq!(thread.read_with(cx, |t, _| t.queue.len()), 1, "queued");
        assert_eq!(view.read_with(cx, |v, cx| v.input.read(cx).text(cx)), "", "the input is free again");
        draw(&view, cx);

        let request = thread.read_with(cx, |t, _| {
            t.entries.iter().find_map(|e| match e {
                Entry::Permission { request_id, resolved: None, .. } => Some(request_id.clone()),
                _ => None,
            })
        });
        thread.update(cx, |t, cx| t.answer_permission(request.unwrap(), None, cx));
        wait_for(cx, &thread, "the queued message to be sent and answered", |t| {
            t.queue.is_empty() && t.status() == Status::Ready && t.entries.iter().any(|e| matches!(e, Entry::User(text, _) if text == "and then this"))
        })
        .await;
        let answered = thread.read_with(cx, |t, cx| t.entries.iter().any(|e| matches!(e, Entry::Agent(md) if md.read(cx).source().contains("Echo: and then this"))));
        assert!(answered);

        // A pasted image goes with the next message.
        let png = gpui::Image::from_bytes(gpui::ImageFormat::Png, vec![0x89, b'P', b'N', b'G']);
        cx.write_to_clipboard(gpui::ClipboardItem::new_image(&png));
        view.update_in(cx, |v, window, cx| {
            v.paste(&editor::actions::Paste, window, cx);
            v.input.update(cx, |e, cx| e.set_text("what is this", window, cx));
        });
        assert_eq!(view.read_with(cx, |v, _| v.images.len()), 1, "attached, not pasted as text");
        draw(&view, cx);
        view.update_in(cx, |v, window, cx| v.send(&Send, window, cx));
        wait_for(cx, &thread, "the answer about the image", |t| t.status() == Status::Ready && t.entries.iter().any(|e| matches!(e, Entry::User(text, labels) if text == "what is this" && labels.contains(&"image 1".to_string())))).await;
        let seen = thread.read_with(cx, |t, cx| t.entries.iter().any(|e| matches!(e, Entry::Agent(md) if md.read(cx).source().contains("Images: 1 (image/png)"))));
        assert!(seen, "the agent got the image");
        assert!(view.read_with(cx, |v, _| v.images.is_empty()));

        // A question aside: answered in a hidden session, nothing in the thread.
        let entries = thread.read_with(cx, |t, _| t.entries.len());
        let answer = thread.update(cx, |t, cx| t.ask_aside("on the side".into(), cx)).await.unwrap();
        assert_eq!(answer, "Echo: on the side");
        assert_eq!(thread.read_with(cx, |t, _| t.entries.len()), entries, "the thread shows nothing");

        // Edit: the message goes back to the input.
        let ix = thread.read_with(cx, |t, _| t.entries.iter().position(|e| matches!(e, Entry::User(text, _) if text == "and then this")).unwrap());
        thread.update_in(cx, |t, window, cx| t.edit_message(ix, "and then this".into(), 0, window, cx));
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, cx| v.input.read(cx).text(cx)), "and then this");
    }

    /// A thread with the mock agent, busy with a write that waits for permission.
    async fn thread_waiting_for_permission(tmp: &std::path::Path, cx: &mut TestAppContext) -> (Entity<Thread>, VisualTestContext) {
        let mut agent = mock_auth_agent(&tmp.join("unused"));
        agent.env.retain(|(key, _)| key != "MOCK_REQUIRE_AUTH");
        agent.cwd = Some(tmp.to_path_buf());
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: crate::permissions::Permissions { mode: crate::permissions::PermissionMode::Ask, ..Default::default() } };
        let (thread, _view, mut cx) = thread_tab(config, tmp.join("history"), cx).await;
        thread.update_in(&mut cx, |t, window, cx| t.ask("write out.txt hi".into(), window, cx));
        wait_for(&mut cx, &thread, "the permission request", |t| t.status() == Status::Busy && t.entries.iter().any(|e| matches!(e, Entry::Permission { resolved: None, .. }))).await;
        (thread, cx)
    }

    /// Stopping the turn closes the Forge tool cards still waiting for the user, and their
    /// calls hear that the turn was cancelled.
    #[gpui::test]
    async fn cancelling_closes_the_cards_waiting_for_the_user(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let (thread, mut cx) = thread_waiting_for_permission(tmp.path(), cx).await;
        let cx = &mut cx;
        let (reply, answer) = futures::channel::oneshot::channel();
        let request = crate::forge_mcp::ToolRequest { name: "ask_user".into(), args: json!({ "question": "Which one?", "options": ["a", "b"] }), reply };
        thread.update_in(cx, |t, window, cx| t.handle_tool_request(request, window, cx));
        assert!(thread.read_with(cx, |t, _| t.entries.iter().any(|e| matches!(e, Entry::Question { answer: None, reply: Some(_), .. }))), "the question waits for the user");

        thread.update(cx, |t, cx| t.cancel(cx));
        let closed = thread.read_with(cx, |t, _| t.entries.iter().find_map(|e| match e {
            Entry::Question { answer, reply, .. } => Some((answer.clone(), reply.is_none())),
            _ => None,
        }));
        assert_eq!(closed, Some((Some(String::new()), true)), "the card closed");
        assert_eq!(answer.await.unwrap(), Err("The user cancelled the turn before answering.".to_string()));
        wait_for(cx, &thread, "the turn to end", |t| t.status() == Status::Ready).await;
    }

    /// A thread with the mock agent, connected (permissions: `mode`).
    async fn connected_mock_thread(tmp: &std::path::Path, mode: crate::permissions::PermissionMode, cx: &mut TestAppContext) -> (Entity<Thread>, Entity<ThreadView>, VisualTestContext) {
        let mut agent = mock_auth_agent(&tmp.join("unused"));
        agent.env.retain(|(key, _)| key != "MOCK_REQUIRE_AUTH");
        agent.cwd = Some(tmp.to_path_buf());
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: false, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None, default_agent: None, permissions: crate::permissions::Permissions { mode, ..Default::default() } };
        let (thread, view, mut cx) = thread_tab(config, tmp.join("history"), cx).await;
        thread.update_in(&mut cx, |t, window, cx| t.connect(window, cx));
        wait_for(&mut cx, &thread, "the connection", |t| t.status() == Status::Ready).await;
        (thread, view, cx)
    }

    async fn ask_and_wait(cx: &mut VisualTestContext, thread: &Entity<Thread>, text: &str) {
        let before = thread.read_with(cx, |t, _| t.entries.len());
        thread.update_in(cx, |t, window, cx| t.ask(text.into(), window, cx));
        wait_for(cx, thread, text, |t| t.status() == Status::Ready && t.entries.len() > before).await;
    }

    fn answered(thread: &Entity<Thread>, cx: &mut VisualTestContext, text: &str) -> bool {
        thread.read_with(cx, |t, cx| t.entries.iter().any(|e| matches!(e, Entry::Agent(md) if md.read(cx).source().contains(text))))
    }

    /// The agent's title, renaming, plans by id, a form and signing out.
    #[gpui::test]
    async fn titles_plans_forms_and_signing_out(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let (thread, view, mut cx) = connected_mock_thread(tmp.path(), crate::permissions::PermissionMode::Ask, cx).await;
        let cx = &mut cx;

        ask_and_wait(cx, &thread, "title Fix the parser").await;
        assert_eq!(thread.read_with(cx, |t, _| t.title()), Some("Fix the parser".into()), "the agent's title");
        thread.update(cx, |t, cx| t.rename("  My   name ".into(), cx));
        assert_eq!(thread.read_with(cx, |t, _| t.title()), Some("My name".into()), "the user's title wins");

        ask_and_wait(cx, &thread, "plan").await;
        let plans: Vec<(String, Vec<(String, String)>)> = thread.read_with(cx, |t, _| t.entries.iter().filter_map(|e| if let Entry::Plan(id, items) = e { Some((id.clone(), items.clone())) } else { None }).collect());
        assert_eq!(plans, vec![("plan".to_string(), vec![("main step".to_string(), "pending".to_string())])], "the subagent's plan came and went");

        thread.update_in(cx, |t, window, cx| t.ask("ask".into(), window, cx));
        wait_for(cx, &thread, "the form", |t| t.entries.iter().any(|e| matches!(e, Entry::Form { resolved: None, .. }))).await;
        draw(&view, cx);
        let ix = thread.read_with(cx, |t, _| t.entries.iter().position(|e| matches!(e, Entry::Form { .. })).unwrap());
        thread.update(cx, |t, cx| {
            t.pick_form_option(ix, 0, 0, cx);
            t.answer_form(ix, true, cx);
        });
        wait_for(cx, &thread, "the answer", |t| t.status() == Status::Ready).await;
        assert!(answered(&thread, cx, r#"Answer: {"action": "accept", "content": {"question_0": "Postgres"}}"#));
        let resolved = thread.read_with(cx, |t, _| match &t.entries[ix] {
            Entry::Form { resolved, .. } => resolved.clone(),
            _ => None,
        });
        assert_eq!(resolved.as_deref(), Some("Database: Postgres"));

        assert!(thread.read_with(cx, |t, _| t.can_sign_out()));
        thread.update(cx, |t, cx| t.sign_out(cx));
        wait_for(cx, &thread, "the sign-out", |t| t.entries.iter().any(|e| matches!(e, Entry::System(text, _) if text.starts_with("Signed out of")))).await;
    }

    /// "Send now" while the agent works adds the message to the turn instead of stopping it.
    #[gpui::test]
    async fn sends_messages_into_the_running_turn(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let (thread, _view, mut cx) = connected_mock_thread(tmp.path(), crate::permissions::PermissionMode::Ask, cx).await;
        let cx = &mut cx;
        thread.update_in(cx, |t, window, cx| t.ask("write out.txt hi".into(), window, cx));
        wait_for(cx, &thread, "the permission request", |t| t.entries.iter().any(|e| matches!(e, Entry::Permission { resolved: None, .. }))).await;
        thread.update(cx, |t, cx| t.enqueue("and use tabs".into(), None, vec![], cx));
        assert!(thread.read_with(cx, |t, _| t.steers()));
        thread.update(cx, |t, cx| t.send_queued_now(0, cx));
        assert!(thread.read_with(cx, |t, _| t.queue.is_empty() && t.status() == Status::Busy), "sent, and the turn goes on");
        wait_for(cx, &thread, "the agent to take it", |t| t.steering_in_flight == 0).await;
        let request = thread.read_with(cx, |t, _| t.entries.iter().find_map(|e| match e {
            Entry::Permission { request_id, resolved: None, .. } => Some(request_id.clone()),
            _ => None,
        }));
        // (The test project has no folder to write in.)
        thread.update(cx, |t, cx| t.answer_permission(request.unwrap(), Some(("reject".into(), "No".into())), cx));
        wait_for(cx, &thread, "the turn's end", |t| t.status() == Status::Ready).await;
        assert!(answered(&thread, cx, "Steered: and use tabs"));
        assert!(thread.read_with(cx, |t, _| t.entries.iter().any(|e| matches!(e, Entry::User(text, _) if text == "and use tabs"))));
    }

    /// Forking before a message, and opening one of the agent's sessions Forge didn't save.
    #[gpui::test]
    async fn forks_and_opens_the_agents_sessions(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let (thread, view, mut cx) = connected_mock_thread(tmp.path(), crate::permissions::PermissionMode::Ask, cx).await;
        let cx = &mut cx;
        ask_and_wait(cx, &thread, "one").await;
        ask_and_wait(cx, &thread, "two").await;
        let second = thread.read_with(cx, |t, _| t.entries.iter().position(|e| matches!(e, Entry::User(text, _) if text == "two")).unwrap());
        assert!(thread.read_with(cx, |t, _| t.can_fork_at(second)), "the agent said where the session stood");
        draw(&view, cx);
        thread.update(cx, |t, cx| t.fork_at(second, cx));
        let workspace = view.read_with(cx, |v, _| v.workspace.upgrade().unwrap());
        let views = |cx: &mut VisualTestContext| workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).collect::<Vec<_>>());
        cx.run_until_parked();
        let fork_view = views(cx).into_iter().find(|v| v != &view).expect("a thread for the fork");
        let fork = fork_view.read_with(cx, |v, _| v.thread.clone());
        wait_for(cx, &fork, "the fork", |t| t.status() == Status::Ready).await;
        let (users, forked) = fork.read_with(cx, |t, _| {
            let users: Vec<String> = t.entries.iter().filter_map(|e| if let Entry::User(text, _) = e { Some(text.clone()) } else { None }).collect();
            (users, t.entries.iter().any(|e| matches!(e, Entry::System(text, _) if text.starts_with("Forked the session"))))
        });
        assert_eq!(users, ["one"], "the conversation before the message");
        assert!(forked);
        assert_eq!(fork_view.read_with(cx, |v, cx| v.input.read(cx).text(cx)), "two", "the message to edit");

        // The whole thread, for agents that don't say where each message starts too.
        assert!(thread.read_with(cx, |t, _| t.can_fork_thread()));
        thread.update(cx, |t, cx| t.fork_thread(cx));
        cx.run_until_parked();
        let whole = views(cx).into_iter().map(|v| v.read_with(cx, |v, _| v.thread.clone())).find(|t| t != &thread && t != &fork).expect("a thread for the whole fork");
        wait_for(cx, &whole, "the whole fork", |t| t.status() == Status::Ready).await;
        let users: Vec<String> = whole.read_with(cx, |t, _| t.entries.iter().filter_map(|e| if let Entry::User(text, _) = e { Some(text.clone()) } else { None }).collect());
        assert_eq!(users, ["one", "two"]);
        ask_and_wait(cx, &whole, "three").await;
        assert!(answered(&whole, cx, "Echo: three"), "the fork goes on");
        let known = [thread.clone(), fork.clone(), whole.clone()];

        // The fork is one of the agent's sessions now: open it from the list.
        thread.update(cx, |t, cx| t.list_agent_sessions(cx));
        wait_for(cx, &thread, "the sessions", |t| t.entries.iter().any(|e| matches!(e, Entry::Sessions(_)))).await;
        draw(&view, cx);
        let fork_id = fork.read_with(cx, |t, _| t.session_id().unwrap().to_string());
        let listed = thread.read_with(cx, |t, _| t.entries.iter().find_map(|e| if let Entry::Sessions(s) = e { Some(s.clone()) } else { None }).unwrap());
        let entry = listed.iter().find(|s| s.id == fork_id).expect("the fork is listed");
        thread.update(cx, |t, cx| t.open_agent_session(entry.id.clone(), entry.title.clone(), cx));
        cx.run_until_parked();
        let opened = views(cx).into_iter().map(|v| v.read_with(cx, |v, _| v.thread.clone())).find(|t| !known.contains(t)).expect("a thread for the session");
        wait_for(cx, &opened, "the session to open", |t| t.status() == Status::Ready).await;
        assert!(opened.read_with(cx, |t, cx| t.entries.iter().any(|e| matches!(e, Entry::Agent(md) if md.read(cx).source().contains("Echo: one")))), "its history is in the thread");
        assert_eq!(opened.read_with(cx, |t, _| t.session_id().map(str::to_string)), Some(fork_id));
    }

    /// A saved conversation opened again, or one whose agent stopped: the thread offers to
    /// resume its session, and resuming keeps the conversation and goes on in it.
    #[gpui::test]
    async fn resumes_saved_and_stopped_sessions(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let (thread, view, mut cx) = connected_mock_thread(tmp.path(), crate::permissions::PermissionMode::Ask, cx).await;
        let cx = &mut cx;
        ask_and_wait(cx, &thread, "one").await;
        let session = thread.read_with(cx, |t, _| t.session_id().unwrap().to_string());
        assert!(!thread.read_with(cx, |t, _| t.can_resume()), "connected: nothing to resume");

        // The agent stops: the thread keeps its session to go on with.
        thread.update(cx, |t, cx| t.kill_agent(cx));
        wait_for(cx, &thread, "the agent to stop", |t| t.status() == Status::Disconnected).await;
        assert!(thread.read_with(cx, |t, _| t.can_resume()));
        draw(&view, cx);
        assert!(view.update(cx, |v, cx| v.render_resume(cx).is_some()), "the resume bar shows");
        thread.update_in(cx, |t, window, cx| t.resume_session(window, cx));
        wait_for(cx, &thread, "the session to resume", |t| t.status() == Status::Ready).await;
        assert_eq!(thread.read_with(cx, |t, _| t.session_id().map(str::to_string)), Some(session.clone()));
        assert!(answered(&thread, cx, "Echo: one"), "the conversation is still there");
        ask_and_wait(cx, &thread, "two").await;

        // Saved and opened again (as from the history).
        thread.update(cx, |t, cx| t.persist(cx));
        let summary = loop {
            if let Some(s) = thread.read_with(cx, |t, _| t.history().into_iter().find(|s| s.session_id == session)) {
                break s;
            }
            cx.run_until_parked();
        };
        thread.update(cx, |t, cx| t.open_session(&summary, cx));
        assert!(thread.read_with(cx, |t, _| t.can_resume()), "an opened conversation can be resumed");
        draw(&view, cx);
        thread.update_in(cx, |t, window, cx| t.resume_session(window, cx));
        wait_for(cx, &thread, "the saved session to resume", |t| t.status() == Status::Ready).await;
        assert!(thread.read_with(cx, |t, _| t.entries.iter().any(|e| matches!(e, Entry::System(text, _) if text.starts_with("Resumed the session")))));
        assert_eq!(thread.read_with(cx, |t, _| t.session_id().map(str::to_string)), Some(session));
        assert!(!thread.read_with(cx, |t, _| t.can_resume()));
        ask_and_wait(cx, &thread, "three").await;
        assert!(answered(&thread, cx, "Echo: three"));
    }

    /// The context panel's MCP servers: where each stands, turning one off for the thread
    /// and adding one, which the agent takes when it starts again on the same session.
    #[gpui::test]
    async fn manages_the_threads_mcp_servers(cx: &mut TestAppContext) {
        use crate::thread::McpState;
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let mut agent = mock_auth_agent(&tmp.path().join("unused"));
        agent.env.retain(|(key, _)| key != "MOCK_REQUIRE_AUTH");
        agent.cwd = Some(tmp.path().to_path_buf());
        let server = |name: &str| crate::thread::server_from_input(name, "true --stdio").unwrap();
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: false, verify_changes: false, mcp_servers: vec![server("docs")], tool_timeout_seconds: None, default_agent: None, permissions: Default::default() };
        let (thread, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        let states = |cx: &mut VisualTestContext| thread.read_with(cx, |t, _| t.mcp_overview().into_iter().filter(|s| !s.builtin).map(|s| (s.name, s.state)).collect::<Vec<_>>());
        assert_eq!(states(cx), vec![("docs".to_string(), McpState::Waiting)]);
        assert!(view.read_with(cx, |v, cx| v.context_visible(cx)), "a thread with servers shows them");
        thread.update_in(cx, |t, window, cx| t.connect(window, cx));
        wait_for(cx, &thread, "the connection", |t| t.status() == Status::Ready).await;
        assert_eq!(states(cx), vec![("docs".to_string(), McpState::Given)]);
        assert!(!thread.read_with(cx, |t, _| t.mcp_stale()));
        // A call to one of its tools, counted once, even when the agent says which only
        // in an update (OpenCode's code mode).
        let calls = |cx: &mut VisualTestContext| thread.read_with(cx, |t, _| t.mcp_overview().into_iter().find(|s| s.name == "docs").unwrap().calls);
        thread.update_in(cx, |t, window, cx| {
            t.apply_update(json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "execute", "kind": "other", "rawInput": {} }), window, cx);
            for _ in 0..2 {
                t.apply_update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "title": "execute", "rawInput": { "code": "return await tools.docs.search({});" } }), window, cx);
            }
            t.apply_update(json!({ "sessionUpdate": "tool_call", "toolCallId": "c2", "title": "docs-lookup", "kind": "other" }), window, cx);
        });
        assert_eq!(calls(cx), 2);
        let titles: Vec<String> = thread.read_with(cx, |t, _| t.entries.iter().filter_map(|e| if let Entry::Tool { title, .. } = e { Some(title.clone()) } else { None }).collect());
        assert_eq!(titles, ["search (docs)", "lookup (docs)"]);
        ask_and_wait(cx, &thread, "one").await;
        let session = thread.read_with(cx, |t, _| t.session_id().unwrap().to_string());
        draw(&view, cx);

        // Off for this thread, and one more added from the panel (to agents.json).
        thread.update(cx, |t, cx| t.set_mcp_enabled("docs", false, cx));
        view.update_in(cx, |v, window, cx| {
            v.fill_mcp_form("", "uvx mcp-server-git --quiet", window, cx);
            v.finish_mcp_form(true, cx);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |v, _| v.mcp_form.is_none()), "added");
        assert_eq!(states(cx), vec![("docs".to_string(), McpState::Off), ("mcp-server-git".to_string(), McpState::Pending)]);
        assert!(thread.read_with(cx, |t, _| t.mcp_stale()));
        draw(&view, cx);

        // The agent starts again on the same session with them.
        thread.update_in(cx, |t, window, cx| t.restart_agent(window, cx));
        wait_for(cx, &thread, "the restart", |t| t.status() == Status::Ready).await;
        assert_eq!(states(cx), vec![("docs".to_string(), McpState::Off), ("mcp-server-git".to_string(), McpState::Given)]);
        assert!(!thread.read_with(cx, |t, _| t.mcp_stale()));
        assert_eq!(thread.read_with(cx, |t, _| t.session_id().map(str::to_string)), Some(session));
        assert!(answered(&thread, cx, "Echo: one"), "the conversation is kept");
        cx.run_until_parked();
        assert_eq!(thread.read_with(cx, |t, _| t.status()), Status::Ready, "the old process's exit didn't end the thread");
        ask_and_wait(cx, &thread, "two").await;
        assert!(answered(&thread, cx, "Echo: two"));

        // A bad entry says so in the form.
        view.update_in(cx, |v, window, cx| {
            v.fill_mcp_form("x", "run 'this", window, cx);
            v.finish_mcp_form(true, cx);
        });
        assert!(view.read_with(cx, |v, _| v.mcp_form.is_some()));
        draw(&view, cx);
    }

    /// A page the agent asks the user to open (an MCP server's sign-in): opened in the
    /// browser when the user says so, and done when the agent says it is.
    #[gpui::test]
    async fn opens_the_pages_the_agent_asks_for(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let mut agent = mock_auth_agent(&tmp.path().join("unused"));
        agent.env.retain(|(key, _)| key != "MOCK_REQUIRE_AUTH");
        agent.cwd = Some(tmp.path().to_path_buf());
        // Even when every tool call is allowed, the user decides.
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: false, verify_changes: false, mcp_servers: vec![crate::thread::server_from_input("mock", "true").unwrap(), crate::thread::server_from_input("mock-two", "true").unwrap()], tool_timeout_seconds: None,default_agent: None, permissions: crate::permissions::Permissions { mode: crate::permissions::PermissionMode::SuperUser, ..Default::default() } };
        let (thread, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        thread.update_in(cx, |t, window, cx| t.ask("sign in https://auth.example/oauth?state=1".into(), window, cx));
        wait_for(cx, &thread, "the page to open", |t| t.entries.iter().any(|e| matches!(e, Entry::Permission { resolved: None, .. }))).await;
        let (request, title, options) = thread.read_with(cx, |t, _| {
            t.entries.iter().find_map(|e| match e {
                Entry::Permission { request_id, title, options, .. } => Some((request_id.clone(), title.clone(), options.iter().map(|o| o.name.clone()).collect::<Vec<_>>())),
                _ => None,
            })
        }).unwrap();
        assert_eq!(title, "Authenticate with MCP server mock (auth.example)");
        assert_eq!(options, ["Open in the browser", "Not now"]);
        // The server it is for says so in the context panel (not one whose name starts the same).
        let state = |cx: &mut VisualTestContext, name: &str| thread.read_with(cx, |t, _| t.mcp_overview().into_iter().find(|s| s.name == name).unwrap().state);
        assert_eq!(state(cx, "mock"), crate::thread::McpState::SignIn);
        assert_eq!(state(cx, "mock-two"), crate::thread::McpState::Given);
        draw(&view, cx);
        thread.update(cx, |t, cx| t.answer_permission(request, Some((acp_client::ELICITATION_ACCEPT.into(), "Open in the browser".into())), cx));
        assert_eq!(cx.opened_url().as_deref(), Some("https://auth.example/oauth?state=1"));
        wait_for(cx, &thread, "the agent to finish", |t| t.status() == Status::Ready).await;
        let (resolved, answered) = thread.read_with(cx, |t, cx| {
            let resolved = t.entries.iter().find_map(|e| match e {
                Entry::Permission { resolved, .. } => resolved.clone(),
                _ => None,
            });
            (resolved, t.entries.iter().any(|e| matches!(e, Entry::Agent(md) if md.read(cx).source().contains("Elicitation: accept"))))
        });
        assert_eq!(resolved.as_deref(), Some("Done"));
        assert!(answered);
        assert_eq!(state(cx, "mock"), crate::thread::McpState::Given, "signed in");

        // Turned down: the agent has the server, without access.
        thread.update_in(cx, |t, window, cx| t.ask("sign in https://auth.example/oauth?state=2".into(), window, cx));
        wait_for(cx, &thread, "the second page", |t| t.entries.iter().any(|e| matches!(e, Entry::Permission { resolved: None, .. }))).await;
        let request = thread.read_with(cx, |t, _| t.entries.iter().find_map(|e| if let Entry::Permission { request_id, resolved: None, .. } = e { Some(request_id.clone()) } else { None })).unwrap();
        thread.update(cx, |t, cx| t.answer_permission(request, Some(("decline".into(), "Not now".into())), cx));
        assert_eq!(state(cx, "mock"), crate::thread::McpState::NotSignedIn);
        wait_for(cx, &thread, "the agent to finish again", |t| t.status() == Status::Ready).await;
        draw(&view, cx);
    }

    /// A permission request whose turn is cancelled closes too: the agent stopped waiting.
    #[gpui::test]
    async fn cancelling_resolves_the_permission_request(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let (thread, mut cx) = thread_waiting_for_permission(tmp.path(), cx).await;
        let cx = &mut cx;
        thread.update(cx, |t, cx| t.cancel(cx));
        wait_for(cx, &thread, "the permission card to close", |t| t.entries.iter().any(|e| matches!(e, Entry::Permission { resolved: Some(r), .. } if r == "Cancelled"))).await;
        wait_for(cx, &thread, "the turn to end", |t| t.status() == Status::Ready).await;
        assert_eq!(thread.read_with(cx, |t, _| t.pending_reviews()), 0, "nothing left to answer");
    }

    /// After a turn that wrote files, the thread lists their problems once the language
    /// servers have reported, and tells whether they are new.
    #[gpui::test]
    async fn checks_the_changed_files_after_a_turn(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        let fs = params.fs.as_fake();
        fs.insert_tree("/root", json!({ "a.rs": "fn main() {\n    let x: u8 = \"no\";\n}\n" })).await;
        let project = Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let agent = AgentSpec { id: "a".into(), command: "true".into(), args: vec![], env: vec![], cwd: None };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        let view = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).next()).unwrap();
        // A turn that wrote a.rs, which now has an error.
        thread.update(cx, |t, _| {
            t.entries.push(Entry::User("change a.rs".into(), vec![]));
            t.begin_checkpoint();
            t.checkpoints.last_mut().unwrap().files.insert("/root/a.rs".into(), Some("fn main() {}\n".into()));
        });
        project.read_with(cx, |p, _| p.lsp_store()).update(cx, |store, cx| {
            let diagnostic = language::Diagnostic {
                severity: language::DiagnosticSeverity::ERROR,
                message: language::DiagnosticMessage::from("mismatched types"),
                source_kind: language::DiagnosticSourceKind::Pushed,
                is_primary: true,
                ..Default::default()
            };
            let at = text::Unclipped(text::PointUtf16::new(1, 16));
            store.update_diagnostic_entries(lsp::LanguageServerId(0), "/root/a.rs".into(), None, None, vec![language::DiagnosticEntry::new(at..at, diagnostic)], cx).unwrap();
        });
        thread.update(cx, |t, cx| t.check_changed_files(cx));
        assert!(thread.read_with(cx, |t, _| matches!(t.entries.last(), Some(Entry::Check(None)))), "checking");
        cx.executor().advance_clock(std::time::Duration::from_secs(3));
        cx.run_until_parked();
        let checks = thread.read_with(cx, |t, _| match t.entries.last() {
            Some(Entry::Check(Some(checks))) => checks.clone(),
            _ => panic!("the check should be done"),
        });
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].problems, vec![crate::verify::Problem { line: 1, error: true, message: "mismatched types".into() }]);
        assert!(checks[0].got_worse(), "a new error");
        draw(&view, cx);

        // The server reports again later (a slow build): the check follows.
        project.read_with(cx, |p, _| p.lsp_store()).update(cx, |store, cx| {
            let warning = language::Diagnostic {
                severity: language::DiagnosticSeverity::WARNING,
                message: language::DiagnosticMessage::from("unused variable"),
                source_kind: language::DiagnosticSourceKind::Pushed,
                is_primary: true,
                ..Default::default()
            };
            let at = text::Unclipped(text::PointUtf16::new(1, 8));
            store.update_diagnostic_entries(lsp::LanguageServerId(0), "/root/a.rs".into(), None, None, vec![language::DiagnosticEntry::new(at..at, warning)], cx).unwrap();
        });
        cx.run_until_parked();
        let problems = thread.read_with(cx, |t, _| match t.entries.last() {
            Some(Entry::Check(Some(checks))) => checks[0].problems.clone(),
            _ => vec![],
        });
        assert_eq!(problems, vec![crate::verify::Problem { line: 1, error: false, message: "unused variable".into() }], "the latest report");
    }

    /// `check_file` lists only the problems the agent's changes brought: the ones the file
    /// had before its first write (even on another line now) are only counted.
    #[gpui::test]
    async fn check_file_reports_only_new_problems(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        let fs = params.fs.as_fake();
        fs.insert_tree("/root", json!({ "a.rs": "fn main() {\n    let x = 1;\n}\n", "b.rs": "fn b() {}\n" })).await;
        let project = Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let agent = AgentSpec { id: "a".into(), command: "true".into(), args: vec![], env: vec![], cwd: None };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| {
            let thread = cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx));
            add_thread(ws, thread.clone(), window, cx);
            thread
        });
        let report = |cx: &mut VisualTestContext, problems: Vec<(u32, language::DiagnosticSeverity, &str)>| {
            project.read_with(cx, |p, _| p.lsp_store()).update(cx, |store, cx| {
                let entries = problems
                    .into_iter()
                    .map(|(row, severity, message)| {
                        let diagnostic = language::Diagnostic { severity, message: language::DiagnosticMessage::from(message), source_kind: language::DiagnosticSourceKind::Pushed, is_primary: true, ..Default::default() };
                        let at = text::Unclipped(text::PointUtf16::new(row, 4));
                        language::DiagnosticEntry::new(at..at, diagnostic)
                    })
                    .collect();
                store.update_diagnostic_entries(lsp::LanguageServerId(0), "/root/a.rs".into(), None, None, entries, cx).unwrap();
            });
            cx.run_until_parked();
        };
        // The file is open with a warning it already had.
        let buffer = project.update(cx, |p, cx| p.open_local_buffer("/root/a.rs", cx)).await.unwrap();
        report(cx, vec![(1, language::DiagnosticSeverity::WARNING, "unused variable `x`")]);

        // The agent writes it; the server then reports the old warning two lines down, and a new error.
        thread.update(cx, |t, cx| {
            t.record_write(crate::project_fs::WriteRecord { path: "/root/a.rs".into(), old_text: Some("fn main() {\n    let x = 1;\n}\n".into()), new_text: "fn main() {\n\n\n    let x = 1;\n    y\n}\n".into(), problems_before: None }, cx)
        });
        buffer.update(cx, |b, cx| b.set_text("fn main() {\n\n\n    let x = 1;\n    y\n}\n", cx));
        report(cx, vec![(3, language::DiagnosticSeverity::WARNING, "unused variable `x`"), (4, language::DiagnosticSeverity::ERROR, "cannot find value `y`")]);

        let call = |cx: &mut VisualTestContext, name: &str, args: serde_json::Value| {
            let (reply, answer) = futures::channel::oneshot::channel();
            let request = crate::forge_mcp::ToolRequest { name: name.into(), args, reply };
            thread.update_in(cx, |t, window, cx| t.handle_tool_request(request, window, cx));
            answer
        };
        let answer = call(cx, "check_file", json!({ "path": "a.rs" }));
        cx.executor().advance_clock(std::time::Duration::from_secs(3));
        cx.run_until_parked();
        let text = answer.await.unwrap().unwrap();
        assert_eq!(text, "a.rs: 1 new problem (1 it already had before your changes remain):\n- line 5 error: cannot find value `y`");

        // Without a path: every file the conversation changed (b.rs wasn't).
        let answer = call(cx, "check_file", json!({}));
        cx.executor().advance_clock(std::time::Duration::from_secs(3));
        cx.run_until_parked();
        assert!(answer.await.unwrap().unwrap().starts_with("a.rs: 1 new problem"));

        // `diagnostics` narrowed to the changed files' errors.
        let answer = call(cx, "diagnostics", json!({ "changed": true, "severity": "error" }));
        cx.executor().advance_clock(std::time::Duration::from_secs(3));
        cx.run_until_parked();
        assert_eq!(answer.await.unwrap().unwrap(), "a.rs:5 error: cannot find value `y`\n(1 error, 0 warnings in 1 file)");

        // Fixed: nothing new left.
        report(cx, vec![(3, language::DiagnosticSeverity::WARNING, "unused variable `x`")]);
        let answer = call(cx, "check_file", json!({ "path": "a.rs" }));
        cx.executor().advance_clock(std::time::Duration::from_secs(3));
        cx.run_until_parked();
        assert_eq!(answer.await.unwrap().unwrap(), "a.rs: no new problems (1 it already had before your changes remain).");
    }

    /// Setting Forge up with an agent: it looks settings and keys up, and its proposals wait
    /// for the user on a card; agents' own setup is refused.
    #[gpui::test]
    async fn agents_propose_settings_and_key_bindings(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let (thread, _view, mut cx) = thread_tab(crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: vec![], agents: vec![], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() }, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        cx.update(|_, cx| {
            let registry = forge_ui::settings_registry::SettingsRegistry::global(cx);
            let page = forge_ui::settings_registry::SettingsPage {
                id: "terminal".into(),
                title: "Terminal".into(),
                file: forge_ui::settings_registry::SettingsFile::Config("forge-test-terminal.json".into()),
                schema: json!({ "properties": { "font_size": { "type": "number", "minimum": 6, "maximum": 100, "description": "The terminal's font size." } } }),
                keys: None,
                defaults: json!({ "font_size": 13 }),
                order: 50,
                actions: vec![],
                project_keys: None,
            };
            registry.update(cx, |r, cx| r.register(page, cx));
            cx.bind_keys([gpui::KeyBinding::new("ctrl-alt-shift-t", NewThread, None)]);
        });
        let call = |cx: &mut VisualTestContext, name: &str, args: serde_json::Value| {
            let (reply, answer) = futures::channel::oneshot::channel();
            let request = crate::forge_mcp::ToolRequest { name: name.into(), args, reply };
            thread.update_in(cx, |t, window, cx| t.handle_tool_request(request, window, cx));
            cx.run_until_parked();
            answer
        };

        let found = call(cx, "forge_settings", json!({ "query": "terminal font" })).await.unwrap().unwrap();
        assert!(found.contains("`font_size` on page Terminal") && found.contains("Default: 13"), "{found}");
        let keys = call(cx, "forge_keybindings", json!({ "keys": "ctrl-alt-shift-t" })).await.unwrap().unwrap();
        assert!(keys.contains("agents::NewThread"), "{keys}");

        // A proposal waits on a card; discarded, the agent hears so.
        let answer = call(cx, "change_settings", json!({ "changes": [{ "key": "font_size", "value": 16 }] }));
        let card = thread.read_with(cx, |t, _| t.entries.iter().rposition(|e| matches!(e, Entry::Config { .. })).expect("a card"));
        assert_eq!(thread.read_with(cx, |t, _| t.pending_reviews()), 1, "it waits for the user");
        thread.update(cx, |t, cx| t.answer_config(card, false, cx));
        assert_eq!(answer.await.unwrap(), Err("The user didn't apply the changes.".into()));

        // Mistakes come back to the agent at once, with no card.
        let bad = call(cx, "change_settings", json!({ "changes": [{ "key": "font_size", "value": 200 }] })).await.unwrap();
        assert!(bad.unwrap_err().contains("from 6 to 100"));
        let bad = call(cx, "change_keybinding", json!({ "keys": "ctrl-alt-shift-t", "action": "no_such::Action" })).await.unwrap();
        assert!(bad.unwrap_err().contains("There is no action"));
        assert_eq!(thread.read_with(cx, |t, _| t.entries.iter().filter(|e| matches!(e, Entry::Config { .. })).count()), 1);

        // A key binding proposal says what the keys did before.
        let _answer = call(cx, "change_keybinding", json!({ "keys": "ctrl-alt-shift-t", "action": "agents::OpenThreads" }));
        let before = thread.read_with(cx, |t, _| match t.entries.last() {
            Some(Entry::Config { changes, .. }) => match &changes[0] {
                crate::configure::ConfigChange::Binding(b) => b.before.clone(),
                _ => None,
            },
            _ => None,
        });
        assert!(before.is_some_and(|b| b.contains("agents::NewThread")));
    }

    /// The language-server tools answer from the server: a file's outline, the
    /// implementations of a trait, and who calls a function.
    #[gpui::test]
    async fn agents_navigate_with_the_language_server(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        let source = "trait Shape {\n    fn area(&self);\n}\nstruct Square;\nimpl Shape for Square {\n    fn area(&self) {}\n}\nfn main() {\n    total();\n}\nfn total() {}\n";
        params.fs.as_fake().insert_tree("/root", json!({ "a.rs": source })).await;
        let project = Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let languages = project.read_with(cx, |p, _| p.languages().clone());
        languages.add(language::rust_lang());
        let capabilities = lsp::ServerCapabilities {
            document_symbol_provider: Some(lsp::OneOf::Left(true)),
            implementation_provider: Some(lsp::ImplementationProviderCapability::Simple(true)),
            call_hierarchy_provider: Some(lsp::CallHierarchyServerCapability::Simple(true)),
            ..Default::default()
        };
        let mut servers = languages.register_fake_lsp("Rust", language::FakeLspAdapter { capabilities, ..Default::default() });
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let _buffer = project.update(cx, |p, cx| p.open_local_buffer_with_lsp("/root/a.rs", cx)).await.unwrap();
        let server = futures::StreamExt::next(&mut servers).await.unwrap();
        let uri = lsp::Uri::from_file_path("/root/a.rs").unwrap();
        let range = |line: u32| lsp::Range::new(lsp::Position::new(line, 0), lsp::Position::new(line, 1));
        #[allow(deprecated)]
        let symbol = |name: &str, kind: lsp::SymbolKind, start: u32, end: u32, children: Vec<lsp::DocumentSymbol>| lsp::DocumentSymbol {
            name: name.into(),
            detail: None,
            kind,
            tags: None,
            deprecated: None,
            range: lsp::Range::new(lsp::Position::new(start, 0), lsp::Position::new(end, 1)),
            selection_range: range(start),
            children: Some(children),
        };
        let outline = vec![
            symbol("Shape", lsp::SymbolKind::INTERFACE, 0, 2, vec![symbol("area", lsp::SymbolKind::METHOD, 1, 1, vec![])]),
            symbol("main", lsp::SymbolKind::FUNCTION, 7, 9, vec![]),
        ];
        server.set_request_handler::<lsp::request::DocumentSymbolRequest, _, _>(move |_, _| {
            let outline = outline.clone();
            async move { Ok(Some(lsp::DocumentSymbolResponse::Nested(outline))) }
        });
        let at = uri.clone();
        server.set_request_handler::<lsp::request::GotoImplementation, _, _>(move |_, _| {
            let at = at.clone();
            async move { Ok(Some(lsp::request::GotoImplementationResponse::Scalar(lsp::Location::new(at, range(4))))) }
        });
        let item = |name: &str, kind: lsp::SymbolKind, line: u32| lsp::CallHierarchyItem { name: name.into(), kind, tags: None, detail: None, uri: uri.clone(), range: range(line), selection_range: range(line), data: None };
        let total = item("total", lsp::SymbolKind::FUNCTION, 10);
        server.set_request_handler::<lsp::request::CallHierarchyPrepare, _, _>(move |_, _| {
            let total = total.clone();
            async move { Ok(Some(vec![total])) }
        });
        let main = item("main", lsp::SymbolKind::FUNCTION, 7);
        server.set_request_handler::<lsp::request::CallHierarchyIncomingCalls, _, _>(move |_, _| {
            let main = main.clone();
            async move { Ok(Some(vec![lsp::CallHierarchyIncomingCall { from: main, from_ranges: vec![range(8)] }])) }
        });

        // The server finishes starting up.
        cx.run_until_parked();
        let agent = AgentSpec { id: "a".into(), command: "true".into(), args: vec![], env: vec![], cwd: None };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: vec![], agents: vec![agent], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let thread = workspace.update_in(cx, |ws, window, cx| cx.new(|cx| Thread::with_config(ws, Some(config), tmp.path().join("history"), window, cx)));
        let mut call = async |name: &str, args: serde_json::Value| {
            let (reply, answer) = futures::channel::oneshot::channel();
            let request = crate::forge_mcp::ToolRequest { name: name.into(), args, reply };
            thread.update_in(cx, |t, window, cx| t.handle_tool_request(request, window, cx));
            cx.run_until_parked();
            answer.await.unwrap()
        };

        assert_eq!(call("document_symbols", json!({ "path": "a.rs" })).await.unwrap(), "interface Shape (lines 1-3)\n  method area (line 2)\nfunction main (lines 8-10)");
        assert_eq!(call("go_to_implementation", json!({ "path": "a.rs", "line": 1, "symbol": "Shape" })).await.unwrap(), "1 implementation of `Shape`:\na.rs:5:1  impl Shape for Square {");
        assert_eq!(call("call_hierarchy", json!({ "path": "a.rs", "line": 11, "symbol": "total" })).await.unwrap(), "Callers of `total`:\n- function main: a.rs:8:1  fn main() {");
    }

    /// Handing a thread to another agent: the conversation stays, and the new agent's first
    /// message carries what the previous one did.
    #[gpui::test]
    async fn threads_carry_on_with_another_agent(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let mock = |id: &str| AgentSpec {
            id: id.into(),
            command: "python3".into(),
            args: vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py").to_string_lossy().into_owned()],
            env: vec![],
            cwd: Some(tmp.path().to_path_buf()),
        };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: vec![], agents: vec![mock("first"), mock("second")], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let (thread, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;

        thread.update_in(cx, |t, window, cx| t.ask("hello there".into(), window, cx));
        wait_for(cx, &thread, "the first agent's answer", |t| t.status() == Status::Ready && t.entries.iter().any(|e| matches!(e, Entry::Agent(_)))).await;
        let answers = |t: &Thread| t.entries.iter().filter(|e| matches!(e, Entry::Agent(_))).count();
        let before = thread.read_with(cx, |t, _| answers(t));

        thread.update_in(cx, |t, window, cx| t.hand_off(1, window, cx));
        wait_for(cx, &thread, "the second agent's answer", |t| t.status() == Status::Ready && answers(t) > before).await;
        thread.read_with(cx, |t, _| {
            assert_eq!(t.selected_agent(), 1);
            assert!(t.entries.iter().any(|e| matches!(e, Entry::User(text, _) if text == "hello there")), "the conversation stays");
            assert!(t.entries.iter().any(|e| matches!(e, Entry::System(text, _) if text.starts_with("Handing the thread from"))));
            let carried = t.entries.iter().find_map(|e| match e {
                Entry::User(text, labels) if text.starts_with("Carry on with this conversation") => Some(labels.clone()),
                _ => None,
            });
            assert_eq!(carried, Some(vec!["what the previous agent did".to_string()]), "the summary went with it");
        });

        // The user's messages are shown as Markdown, kept until their text changes.
        let user_ix = thread.read_with(cx, |t, _| t.entries.iter().position(|e| matches!(e, Entry::User(..))).unwrap());
        view.update(cx, |view, cx| {
            let md = view.user_markdown(user_ix, cx).expect("a user message");
            assert_eq!(md.read(cx).source().as_ref(), "hello there");
            assert_eq!(view.user_markdown(user_ix, cx).unwrap().entity_id(), md.entity_id(), "kept");
        });
    }

    /// `run_command`: the card waits for the user (by default), then the command runs in a
    /// terminal embedded in it, and the agent gets its exit code and output.
    #[gpui::test]
    async fn commands_run_where_the_user_sees_them(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: vec![], agents: vec![], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: crate::permissions::Permissions { mode: crate::permissions::PermissionMode::Ask, ..Default::default() } };
        let (thread, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        let (reply, answer) = futures::channel::oneshot::channel();
        let request = crate::forge_mcp::ToolRequest { name: "run_command".into(), args: json!({ "command": "echo first; sleep 0.3; echo second" }), reply };
        thread.update_in(cx, |t, window, cx| t.handle_tool_request(request, window, cx));
        let card = thread.read_with(cx, |t, _| t.entries.iter().rposition(|e| matches!(e, Entry::Command { .. })).expect("a card"));
        assert!(thread.read_with(cx, |t, _| matches!(&t.entries[card], Entry::Command { state: crate::forge_tools::EditState::Waiting, terminal: None, .. })), "it asks first");
        use crate::thread::activity::{ActivityKind, ActivityState};
        cx.run_until_parked();
        let listed = |cx: &mut VisualTestContext| thread.read_with(cx, |t, _| t.steps().iter().filter(|s| s.kind == ActivityKind::Command).map(|s| (t.activity_entry(&s.key), s.label.clone(), s.state, s.finished.is_some())).collect::<Vec<_>>());
        assert_eq!(listed(cx), vec![(Some(card), "echo first; sleep 0.3; echo second".to_string(), ActivityState::Waiting, false)], "the activity lists it, once");
        // Called through Forge's server: counted as its use.
        assert_eq!(thread.read_with(cx, |t, _| t.mcp_overview().into_iter().find(|s| s.builtin).map(|s| s.calls)), Some(1));

        thread.update_in(cx, |t, window, cx| t.answer_command(card, true, window, cx));
        wait_for(cx, &thread, "the terminal", |t| matches!(&t.entries[card], Entry::Command { terminal: Some(_), .. })).await;
        draw(&view, cx);
        wait_for(cx, &thread, "the command to end", |t| matches!(&t.entries[card], Entry::Command { exit: Some(_), .. })).await;
        let text = answer.await.unwrap().unwrap();
        assert!(text.starts_with("Exit code 0.") && text.contains("first") && text.contains("second"), "{text}");
        cx.run_until_parked();
        assert_eq!((listed(cx)[0].2, listed(cx)[0].3), (ActivityState::Done, true), "done, with its time");
        draw(&view, cx);
        view.update(cx, |v, cx| v.reveal_entry(card, cx));
    }

    /// Forge's read-only tools: `search` with Forge's project search (unsaved edits
    /// included), `read_file` for the end of a file, and `run_command` passing on only the
    /// part of the output asked for.
    #[gpui::test]
    async fn agents_read_and_search_through_forge(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        params.fs.as_fake().insert_tree("/root", json!({ "src": { "a.rs": "fn parse() {}\nfn other() {}\n", "b.rs": "// parse here too\n" }, "notes.txt": "one\ntwo\nthree\n" })).await;
        let project = Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: vec![], agents: vec![], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: crate::permissions::Permissions { mode: crate::permissions::PermissionMode::Ask, ..Default::default() } };
        let history = tmp.path().join("history");
        cx.update(|_, cx| crate::settings::set_in_memory(config.clone(), history.clone(), cx));
        let thread = workspace.update_in(cx, |ws, window, cx| cx.new(|cx| Thread::with_config(ws, Some(config), history, window, cx)));
        cx.run_until_parked();
        let call = |name: &str, args: serde_json::Value, cx: &mut VisualTestContext| {
            let (reply, answer) = futures::channel::oneshot::channel();
            let request = crate::forge_mcp::ToolRequest { name: name.into(), args, reply };
            thread.update_in(cx, |t, window, cx| t.handle_tool_request(request, window, cx));
            answer
        };

        let found = call("search", json!({ "query": "parse", "include": "*.rs" }), cx).await.unwrap().unwrap();
        assert!(found.starts_with("2 matches in 2 files"), "{found}");
        assert!(found.contains("src/a.rs:1: fn parse() {}") && found.contains("src/b.rs:1: // parse here too"), "{found}");
        let none = call("search", json!({ "query": "parse", "include": "*.txt" }), cx).await.unwrap().unwrap();
        assert_eq!(none, "No matches for `parse`.");

        let end = call("read_file", json!({ "path": "notes.txt", "tail": 2 }), cx).await.unwrap().unwrap();
        assert_eq!(end, "notes.txt: lines 2-3 of 3\n2  two\n3  three");
        assert_eq!(thread.read_with(cx, |t, _| t.files().iter().map(|f| (f.path.clone(), f.read)).collect::<Vec<_>>()), vec![("/root/notes.txt".into(), true)], "a file of the session");

        let answer = call("run_command", json!({ "command": "echo first; echo second", "tail": 1 }), cx);
        let card = thread.read_with(cx, |t, _| t.entries.iter().rposition(|e| matches!(e, Entry::Command { .. })).expect("a card"));
        thread.update_in(cx, |t, window, cx| t.answer_command(card, true, window, cx));
        let text = answer.await.unwrap().unwrap();
        assert!(text.starts_with("Exit code 0.") && text.ends_with("second") && !text.contains("first"), "{text}");
    }

    /// Two threads changing the same file: both say so, once.
    #[gpui::test]
    async fn warns_when_two_threads_change_a_file(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            editor::init(cx);
            init(cx);
        });
        params.fs.as_fake().insert_tree("/root", json!({ "a.txt": "one\n" })).await;
        let project = Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let agent = AgentSpec { id: "a".into(), command: "true".into(), args: vec![], env: vec![], cwd: None };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let new = |cx: &mut VisualTestContext| {
            let config = config.clone();
            let history = tmp.path().join("history");
            workspace.update_in(cx, |ws, window, cx| cx.new(|cx| Thread::with_config(ws, Some(config), history, window, cx)))
        };
        let (first, second) = (new(cx), new(cx));
        let write = |thread: &Entity<Thread>, old: &str, new: &str, cx: &mut VisualTestContext| {
            let record = crate::project_fs::WriteRecord { path: "/root/a.txt".into(), old_text: Some(old.into()), new_text: new.into(), problems_before: None };
            thread.update(cx, |t, cx| t.record_write(record, cx));
            cx.run_until_parked();
        };
        let warnings = |thread: &Entity<Thread>, cx: &mut VisualTestContext| {
            thread.read_with(cx, |t, _| t.entries.iter().filter(|e| matches!(e, Entry::System(text, _) if text.starts_with("⚠"))).count())
        };
        write(&first, "one\n", "two\n", cx);
        assert_eq!(warnings(&first, cx), 0);
        write(&second, "two\n", "three\n", cx);
        assert_eq!((warnings(&first, cx), warnings(&second, cx)), (1, 1), "both threads say so");
        write(&second, "three\n", "four\n", cx);
        assert_eq!((warnings(&first, cx), warnings(&second, cx)), (1, 1), "once");
    }

    /// New threads start with the default agent; the New menu can pick another.
    #[gpui::test]
    async fn new_threads_use_the_default_agent_unless_told_otherwise(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let agent = |id: &str| AgentSpec { id: id.into(), command: "true".into(), args: vec![], env: vec![], cwd: None };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent("a"), agent("b")], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: Some("b".into()), permissions: Default::default() };
        let (_, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        let workspace = view.read_with(cx, |v, _| v.workspace.upgrade().unwrap());
        let default = workspace.update_in(cx, |ws, window, cx| new_thread(ws, None, window, cx));
        let picked = workspace.update_in(cx, |ws, window, cx| new_thread(ws, Some(0), window, cx));
        assert_eq!(default.read_with(cx, |t, _| t.agent_label()), "b");
        assert_eq!(picked.read_with(cx, |t, _| t.agent_label()), "a");
        let tabs = workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).count());
        assert_eq!(tabs, 3, "one tab per thread");
    }

    /// `cmd-shift-a`: the picker lists a new thread and the open ones, filters as you type
    /// and switches to the chosen thread's tab.
    #[gpui::test]
    async fn the_thread_picker_finds_and_switches_threads(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let agent = |id: &str| AgentSpec { id: id.into(), command: "true".into(), args: vec![], env: vec![], cwd: None };
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![agent("a")], review_writes: true, verify_changes: true, mcp_servers: vec![], tool_timeout_seconds: None,default_agent: None, permissions: Default::default() };
        let (first, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        let workspace = view.read_with(cx, |v, _| v.workspace.upgrade().unwrap());
        first.update(cx, |t, _| t.entries.push(Entry::User("fix the login bug".into(), vec![])));
        let second = workspace.update_in(cx, |ws, window, cx| new_thread(ws, None, window, cx));
        second.update(cx, |t, _| t.entries.push(Entry::User("write release notes".into(), vec![])));

        workspace.update_in(cx, |ws, window, cx| crate::thread_picker::toggle(ws, window, cx));
        cx.run_until_parked();
        let picker = workspace.read_with(cx, |ws, cx| ws.active_modal::<crate::thread_picker::ThreadPicker>(cx)).expect("picker open");
        let labels = picker.read_with(cx, |p, cx| p.delegate_labels(cx));
        assert_eq!(labels, ["New thread with a", "write release notes", "fix the login bug"], "newest first");

        picker.update_in(cx, |p, window, cx| p.set_query("login", window, cx));
        cx.run_until_parked();
        assert_eq!(picker.read_with(cx, |p, cx| p.delegate_labels(cx)), ["fix the login bug"]);
        let inner = picker.read_with(cx, |p, _| p.picker());
        inner.update_in(cx, |p, window, cx| picker::PickerDelegate::confirm(&mut p.delegate, false, window, cx));
        cx.run_until_parked();

        assert!(workspace.read_with(cx, |ws, cx| ws.active_modal::<crate::thread_picker::ThreadPicker>(cx)).is_none(), "picker closed");
        let active = workspace.read_with(cx, |ws, cx| ws.active_item(cx).and_then(|i| i.downcast::<ThreadView>()).map(|v| v.read(cx).thread.clone())).unwrap();
        assert_eq!(active, first);
    }

    /// A new thread doesn't follow the agent until the user turns it on; then the next ones
    /// do, until they close the follow pane.
    #[gpui::test]
    async fn follows_the_agent_as_last_left(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None, default_agent: None, permissions: Default::default() };
        let (_, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        let cx = &mut cx;
        let workspace = view.read_with(cx, |v, _| v.workspace.upgrade().unwrap());
        let newest = |cx: &mut VisualTestContext| workspace.read_with(cx, |ws, cx| ws.items_of_type::<ThreadView>(cx).last()).unwrap();
        assert!(view.read_with(cx, |v, _| v.follow_hidden), "off by default");

        view.update_in(cx, |v, window, cx| v.jump_to_agent(window, cx));
        workspace.update_in(cx, |ws, window, cx| new_thread(ws, None, window, cx));
        let second = newest(cx);
        assert!(!second.read_with(cx, |v, _| v.follow_hidden), "on, as left");

        second.update(cx, |v, cx| v.close_follow(cx));
        workspace.update_in(cx, |ws, window, cx| new_thread(ws, None, window, cx));
        assert!(newest(cx).read_with(cx, |v, _| v.follow_hidden), "off again");
    }

    /// A conversation with a message, an answer with a code block and a thought, on screen.
    async fn chat_on_screen(cx: &mut TestAppContext) -> (Entity<ThreadView>, VisualTestContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let config = crate::config::AgentsConfig { agent_ignore_files: crate::config::default_agent_ignore_files(), instructions_files: crate::config::default_instructions_files(), agents: vec![], review_writes: true, verify_changes: false, mcp_servers: vec![], tool_timeout_seconds: None, default_agent: None, permissions: Default::default() };
        let (thread, view, mut cx) = thread_tab(config, tmp.path().join("history"), cx).await;
        cx.update(|_, cx| cx.bind_keys([gpui::KeyBinding::new("ctrl-c", markdown::Copy, Some("Markdown"))]));
        thread.update_in(&mut cx, |t, _, cx| {
            let languages = t.languages().clone();
            let md = |text: &str, cx: &mut gpui::Context<Thread>| cx.new(|cx| markdown::Markdown::new(text.to_string().into(), Some(languages.clone()), None, cx));
            t.entries.push(Entry::User("where is the needle?".into(), vec![]));
            let answer = md("the agent found a needle here\n\n```rust\nlet needle = 1;\n```\n", cx);
            t.entries.push(Entry::Agent(answer));
            let thought = md("no needle in the haystack", cx);
            t.entries.push(Entry::Thought(thought));
            t.entries.push(Entry::Agent(md("done", cx)));
            t.changed(cx);
        });
        cx.run_until_parked();
        (view, cx)
    }

    /// ⌘F finds in your messages, the answers and the thoughts, in order, and highlights
    /// the matches in each.
    #[gpui::test]
    async fn finds_text_in_the_conversation(cx: &mut TestAppContext) {
        use workspace::searchable::SearchableItem as _;
        let (view, mut cx) = chat_on_screen(cx).await;
        let cx = &mut cx;
        let query = std::sync::Arc::new(project::search::SearchQuery::text("needle", false, false, false, Default::default(), Default::default(), false, None).unwrap());
        let matches = view.update_in(cx, |v, window, cx| v.find_matches(query, window, cx)).await;
        let entries: Vec<usize> = matches.iter().map(|m| m.entry).collect();
        assert_eq!(entries, [0, 1, 1, 2], "the message, the answer and its code, the thought");

        view.update_in(cx, |v, window, cx| {
            v.update_matches(&matches, Some(1), Default::default(), window, cx);
            v.activate_match(3, &matches, Default::default(), window, cx);
        });
        let answer = view.read_with(cx, |v, cx| match &v.thread.read(cx).entries[1] {
            Entry::Agent(md) => md.clone(),
            _ => unreachable!(),
        });
        assert_eq!(answer.read_with(cx, |md, _| md.search_highlights().len()), 2);
        let thought = view.read_with(cx, |v, cx| match &v.thread.read(cx).entries[2] {
            Entry::Thought(md) => md.clone(),
            _ => unreachable!(),
        });
        assert_eq!(thought.read_with(cx, |md, _| md.active_search_highlight()), Some(0), "the active match is the thought's");
        assert_eq!(answer.read_with(cx, |md, _| md.active_search_highlight()), None);
        let next = view.update_in(cx, |v, window, cx| v.active_match_index(workspace::searchable::Direction::Next, &matches, Default::default(), window, cx));
        assert_eq!(next, Some(3));

        view.update_in(cx, |v, window, cx| v.clear_matches(window, cx));
        assert!(answer.read_with(cx, |md, _| md.search_highlights().is_empty()));
    }

    /// Text in an answer selects with the mouse and copies with ctrl-c; a code block's
    /// button copies the code.
    #[gpui::test]
    async fn copies_selected_text_and_code_blocks(cx: &mut TestAppContext) {
        let (_view, mut cx) = chat_on_screen(cx).await;
        let cx = &mut cx;
        let bounds = cx.debug_bounds("chat-markdown-1").expect("the answer on screen");
        let y = bounds.top() + px(8.);
        cx.simulate_mouse_down(point(bounds.left() + px(1.), y), gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(point(bounds.right() - px(1.), y), gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(point(bounds.right() - px(1.), y), gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_keystrokes("ctrl-c");
        let copied = cx.read_from_clipboard().and_then(|c| c.text());
        assert_eq!(copied.as_deref(), Some("the agent found a needle here"));

        let source = "the agent found a needle here\n\n```rust\nlet needle = 1;\n```\n";
        let buttons = (0..=source.len()).find_map(|end| cx.debug_bounds(Box::leak(format!("markdown_code_block_buttons_{end}").into_boxed_str()))).expect("the code block's copy button, without hovering");
        cx.simulate_click(buttons.center(), gpui::Modifiers::none());
        let copied = cx.read_from_clipboard().and_then(|c| c.text());
        assert_eq!(copied.as_deref().map(str::trim_end), Some("let needle = 1;"));
    }

    /// A tool call's output (a test run's, say) selects with the mouse and copies too.
    #[gpui::test]
    async fn copies_selected_tool_output(cx: &mut TestAppContext) {
        let (view, mut cx) = chat_on_screen(cx).await;
        let cx = &mut cx;
        let thread = view.read_with(cx, |v, _| v.thread.clone());
        thread.update(cx, |t, cx| {
            // Failed, so it is open.
            t.entries.push(Entry::Tool { id: "t1".into(), title: "Run tests".into(), kind: "execute".into(), status: "failed".into(), detail: Some("FAIL needle_test\nexpected 1".into()), terminal: None, diffs: vec![], command: None, parent: None });
            t.changed(cx);
        });
        cx.run_until_parked();
        let bounds = cx.debug_bounds("chat-markdown-4").expect("the tool's output on screen");
        let y = bounds.top() + px(14.);
        cx.simulate_mouse_down(point(bounds.left() + px(12.), y), gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(point(bounds.right() - px(1.), y), gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(point(bounds.right() - px(1.), y), gpui::MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_keystrokes("ctrl-c");
        let copied = cx.read_from_clipboard().and_then(|c| c.text());
        assert!(copied.as_deref().is_some_and(|c| c.contains("needle_test")), "{copied:?}");
    }

    /// The text of the other cards selects and copies too: a note, a form's question.
    #[gpui::test]
    async fn copies_selected_text_in_cards(cx: &mut TestAppContext) {
        let (view, mut cx) = chat_on_screen(cx).await;
        let cx = &mut cx;
        let thread = view.read_with(cx, |v, _| v.thread.clone());
        thread.update(cx, |t, cx| {
            t.entries.push(Entry::System("the needle moved to the attic".into(), Color::Muted));
            t.entries.push(Entry::Form { request_id: "f1".into(), message: "which needle do you want".into(), fields: vec![], error: None, resolved: None });
            t.changed(cx);
        });
        cx.run_until_parked();
        for (selector, expected) in [("entry-text-4-system", "the needle moved to the attic"), ("entry-text-5-message", "which needle do you want")] {
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} on screen"));
            let y = bounds.center().y;
            cx.simulate_mouse_down(point(bounds.left() + px(1.), y), gpui::MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_mouse_move(point(bounds.right() - px(1.), y), gpui::MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_mouse_up(point(bounds.right() - px(1.), y), gpui::MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_keystrokes("ctrl-c");
            let copied = cx.read_from_clipboard().and_then(|c| c.text());
            assert_eq!(copied.as_deref(), Some(expected));
        }
    }

    #[test]
    fn code_blocks_fence_longer_than_the_text_s_backticks() {
        assert_eq!(code_block("a\n"), "```\na\n```");
        assert_eq!(code_block("x ```` y"), "`````\nx ```` y\n`````");
    }
}
