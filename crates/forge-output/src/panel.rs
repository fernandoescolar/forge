//! The Output panel: Forge's own log, the output of what Run started, and each language
//! server's log messages, in a read-only editor (so they can be searched, selected and
//! copied). Lines can be filtered by level and text; structured ones (JSON, logfmt) are
//! shown as readable lines, and the source location a line points at (a stack frame, a
//! compiler message) opens with Open Location (Enter).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use editor::{Editor, EditorEvent, actions::MoveToEnd};
use gpui::{
    Action, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, Styled as _, Subscription, Task, WeakEntity, Window, actions, div, px, rems,
};
use language::{LanguageServerId, Point};
use project::{LanguageServerLogType, Project};
use theme::ActiveTheme as _;
use ui::{
    ButtonCommon as _, ButtonLike, ButtonStyle, Clickable as _, Color, ContextMenu, Icon, IconButton, IconName, IconPosition, IconSize, Label,
    LabelCommon as _, LabelSize, PopoverMenu, Toggleable as _, Tooltip, h_flex, v_flex,
};
use workspace::{
    OpenOptions, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::app_log;
use crate::structured::{self, Level, Line, Reader};

actions!(
    output,
    [
        ToggleFocus,
        ClearOutput,
        /// Opens the file and line the Output panel's current line points at (a stack frame, a compiler message).
        OpenLocation
    ]
);

/// Lines kept per language server.
const SERVER_CAPACITY: usize = 5_000;
/// Lines of Forge's own log kept (as many as `app_log` keeps).
const APP_CAPACITY: usize = 10_000;
/// Lines of Run's output kept, over the runs since Forge started.
const RUN_CAPACITY: usize = 20_000;
/// How often Run's terminal is read for new output.
const RUN_POLL: Duration = Duration::from_millis(500);

/// Keeps the last `capacity` lines.
fn trim(lines: &mut Vec<Line>, capacity: usize) {
    if lines.len() > capacity {
        let excess = lines.len() - capacity;
        lines.drain(..excess);
    }
}

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<OutputPanel>(window, cx);
        });
    })
    .detach();
}

/// Enter on a line of the Output panel opens the place it points at.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([forge_ui::key_binding("enter", OpenLocation, Some("ForgeOutputPanel > Editor && mode == full"), cx)]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Forge,
    /// What Run started (its terminal's output).
    Run,
    Server(LanguageServerId),
}

/// The new complete lines of a terminal whose whole text is read again each time: those
/// after the last one seen (found again when old lines scrolled out of the terminal).
#[derive(Default)]
struct Tail {
    count: usize,
    last: Option<String>,
}

impl Tail {
    fn take(&mut self, content: &str) -> Vec<String> {
        let mut lines: Vec<&str> = content.lines().collect();
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        // The last line may still be being written.
        lines.pop();
        let start = match &self.last {
            None => 0,
            Some(last) if self.count <= lines.len() && lines.get(self.count.wrapping_sub(1)) == Some(&last.as_str()) => self.count,
            Some(last) => lines.iter().rposition(|l| l == last).map(|i| i + 1).unwrap_or(0),
        };
        self.count = lines.len();
        self.last = lines.last().map(|l| l.to_string());
        lines[start.min(lines.len())..].iter().map(|l| l.to_string()).collect()
    }
}

/// What one run's terminal has shown, for the Run source.
struct RunCapture {
    terminal: gpui::WeakEntity<terminal::Terminal>,
    tail: Tail,
    name: SharedString,
    reader: Reader,
}

pub struct OutputPanel {
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    position: DockPosition,
    editor: Entity<Editor>,
    filter: Entity<Editor>,
    source: Source,
    follow: bool,
    /// Show only lines of this level or above.
    min_level: Option<Level>,
    /// Show JSON and logfmt records as readable lines.
    pretty: bool,
    app_lines: Vec<Line>,
    app_reader: Reader,
    app_seen: u64,
    run_lines: Vec<Line>,
    /// The terminals of what runs (several targets can run at once), read in turn.
    runs: Vec<RunCapture>,
    /// The run whose lines came last: when another one writes, a line says which.
    run_writer: Option<gpui::EntityId>,
    /// The run (or how many) the Run source shows, for its label.
    run_name: Option<SharedString>,
    servers: BTreeMap<LanguageServerId, (SharedString, Vec<Line>, Reader)>,
    /// Lines of the source on show that haven't reached the editor yet: they go in
    /// batches (a chatty language server sends hundreds a second).
    unshown: Vec<Line>,
    /// Lines in the editor; past twice the source's capacity it is filled again from it.
    editor_lines: usize,
    _poll: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl OutputPanel {
    pub fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let editor = cx.new(|cx| {
            let mut editor = Editor::multi_line(window, cx);
            editor.set_read_only(true);
            editor.set_show_gutter(false, cx);
            editor
        });
        let filter = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Filter", window, cx);
            editor
        });
        let mut subscriptions = vec![cx.subscribe_in(&project, window, |this, _, event, window, cx| {
            if let project::Event::LanguageServerLog(id, kind, message) = event {
                let prefix = match kind {
                    LanguageServerLogType::Log(typ) => match *typ {
                        lsp::MessageType::ERROR => "error",
                        lsp::MessageType::WARNING => "warn",
                        lsp::MessageType::INFO => "info",
                        _ => "log",
                    },
                    LanguageServerLogType::Trace { .. } => "trace",
                    LanguageServerLogType::Rpc { .. } => return,
                };
                let time = chrono::Local::now().format("%H:%M:%S");
                let lines: Vec<String> = message.lines().map(|line| format!("{time} {prefix:<5} {line}")).collect();
                this.append_server(*id, lines, window, cx);
            }
        })];
        subscriptions.push(cx.subscribe_in(&filter, window, |this, _, event: &EditorEvent, window, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                this.show(this.source, window, cx);
            }
        }));
        // Forge's own log and Run's terminal have no event for new lines: check a few
        // times a second.
        let poll = cx.spawn_in(window, async move |this, cx| {
            let mut last_run_read = std::time::Instant::now();
            loop {
                cx.background_executor().timer(Duration::from_millis(150)).await;
                let read_run = last_run_read.elapsed() >= RUN_POLL;
                if read_run {
                    last_run_read = std::time::Instant::now();
                }
                let Ok(()) = this.update_in(cx, |this, window, cx| {
                    let (lines, seen) = app_log::lines_since(this.app_seen);
                    this.app_seen = seen;
                    if !lines.is_empty() {
                        let lines: Vec<Line> = lines.into_iter().map(|l| this.app_reader.read(l)).collect();
                        this.app_lines.extend(lines.iter().cloned());
                        trim(&mut this.app_lines, APP_CAPACITY);
                        if this.source == Source::Forge {
                            this.unshown.extend(lines);
                        }
                    }
                    if read_run {
                        this.read_run(cx);
                    }
                    this.flush(window, cx);
                }) else {
                    break;
                };
            }
        });
        let mut panel = Self {
            project,
            workspace: workspace.weak_handle(),
            focus_handle: cx.focus_handle(),
            position: forge_ui::dock_position::load(<Self as Panel>::panel_key(), cx).unwrap_or(DockPosition::Bottom),
            editor,
            filter,
            source: Source::Forge,
            follow: true,
            min_level: None,
            pretty: true,
            app_lines: Vec::new(),
            app_reader: Reader::default(),
            app_seen: 0,
            run_lines: Vec::new(),
            runs: Vec::new(),
            run_writer: None,
            run_name: None,
            servers: BTreeMap::new(),
            unshown: Vec::new(),
            editor_lines: 0,
            _poll: poll,
            _subscriptions: subscriptions,
        };
        panel.show(Source::Forge, window, cx);
        panel
    }

    /// Reads what the terminals of what runs printed since last time. Lines of several
    /// runs come in turns, each turn under a line that names its run.
    fn read_run(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        let Some(controller) = forge_run::RunController::for_workspace(&workspace, cx) else { return };
        let current = controller.read(cx).terminals();
        for (name, terminal) in &current {
            if self.runs.iter().any(|run| run.terminal.entity_id() == terminal.entity_id()) {
                continue;
            }
            self.runs.push(RunCapture { terminal: terminal.downgrade(), tail: Tail::default(), name: name.clone(), reader: Reader::default() });
            self.run_writer = Some(terminal.entity_id());
            let started = Line { level: None, text: format!("──── {name} · started {} ────", chrono::Local::now().format("%H:%M:%S")) };
            self.push_run(vec![started]);
        }
        let mut read = Vec::new();
        let mut ended = Vec::new();
        for run in &mut self.runs {
            let id = run.terminal.entity_id();
            let new = run.terminal.upgrade().map(|terminal| run.tail.take(&terminal.read(cx).get_content())).unwrap_or_default();
            // A run that ended is read once more (its last lines), then forgotten.
            if new.is_empty() && !current.iter().any(|(_, terminal)| terminal.entity_id() == id) {
                ended.push(id);
            }
            if !new.is_empty() {
                let lines: Vec<Line> = new.into_iter().map(|l| run.reader.read(l)).collect();
                read.push((id, run.name.clone(), lines));
            }
        }
        self.runs.retain(|run| !ended.contains(&run.terminal.entity_id()));
        self.run_name = match self.runs.as_slice() {
            [] => self.run_name.take(),
            [run] => Some(run.name.clone()),
            runs => Some(format!("{} targets", runs.len()).into()),
        };
        if read.is_empty() {
            return;
        }
        for (id, name, mut lines) in read {
            if self.run_writer != Some(id) {
                self.run_writer = Some(id);
                lines.insert(0, Line { level: None, text: format!("──── {name} ────") });
            }
            self.push_run(lines);
        }
        cx.notify();
    }

    fn push_run(&mut self, lines: Vec<Line>) {
        self.run_lines.extend(lines.iter().cloned());
        trim(&mut self.run_lines, RUN_CAPACITY);
        if self.source == Source::Run {
            self.unshown.extend(lines);
        }
    }

    fn server_name(&self, id: LanguageServerId, cx: &App) -> SharedString {
        self.project
            .read(cx)
            .language_server_statuses(cx)
            .find(|(server, _)| *server == id)
            .map(|(_, status)| SharedString::from(status.name.to_string()))
            .unwrap_or_else(|| format!("Server {id}").into())
    }

    fn append_server(&mut self, id: LanguageServerId, lines: Vec<String>, _window: &mut Window, cx: &mut Context<Self>) {
        let name = self.server_name(id, cx);
        let entry = self.servers.entry(id).or_insert_with(|| (name, Vec::new(), Reader::default()));
        let lines: Vec<Line> = lines.into_iter().map(|l| entry.2.read(l)).collect();
        entry.1.extend(lines.iter().cloned());
        trim(&mut entry.1, SERVER_CAPACITY);
        if self.source == Source::Server(id) {
            self.unshown.extend(lines);
        }
    }

    fn capacity(&self) -> usize {
        match self.source {
            Source::Forge => APP_CAPACITY,
            Source::Run => RUN_CAPACITY,
            Source::Server(_) => SERVER_CAPACITY,
        }
    }

    /// How `line` shows with the filters and formatting chosen; `None`: filtered out.
    fn display(&self, line: &Line, query: &str) -> Option<String> {
        if let Some(min) = self.min_level
            && line.level.is_none_or(|level| level < min)
        {
            return None;
        }
        let text = if self.pretty { structured::pretty(&line.text).unwrap_or_else(|| line.text.clone()) } else { line.text.clone() };
        if !query.is_empty() && !text.to_lowercase().contains(query) {
            return None;
        }
        Some(text)
    }

    fn query(&self, cx: &App) -> String {
        self.filter.read(cx).text(cx).trim().to_lowercase()
    }

    /// Puts the lines waiting for the editor in it, in one edit.
    fn flush(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unshown.is_empty() {
            return;
        }
        let lines = std::mem::take(&mut self.unshown);
        if self.editor_lines + lines.len() > 2 * self.capacity() {
            // Start again from the kept lines, so the editor doesn't grow without end.
            self.show(self.source, window, cx);
        } else {
            let query = self.query(cx);
            let shown: Vec<String> = lines.iter().filter_map(|l| self.display(l, &query)).collect();
            if !shown.is_empty() {
                self.append_to_editor(&shown, window, cx);
            }
        }
        cx.notify();
    }

    fn append_to_editor(&mut self, lines: &[String], window: &mut Window, cx: &mut Context<Self>) {
        self.editor_lines += lines.len();
        let mut text = lines.join("\n");
        text.push('\n');
        let follow = self.follow;
        self.editor.update(cx, |editor, cx| {
            editor.buffer().update(cx, |buffer, cx| {
                let end = buffer.len(cx);
                buffer.edit([(end..end, text)], None, cx);
            });
            if follow {
                editor.move_to_end(&MoveToEnd, window, cx);
            }
        });
    }

    fn lines_of(&self, source: Source) -> &[Line] {
        match source {
            Source::Forge => &self.app_lines,
            Source::Run => &self.run_lines,
            Source::Server(id) => self.servers.get(&id).map(|(_, lines, _)| lines.as_slice()).unwrap_or_default(),
        }
    }

    /// Shows `source` in the editor.
    pub fn show(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        self.source = source;
        self.unshown.clear();
        let query = self.query(cx);
        let shown: Vec<String> = self.lines_of(source).iter().filter_map(|l| self.display(l, &query)).collect();
        self.editor_lines = shown.len();
        let mut text = shown.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        let follow = self.follow;
        self.editor.update(cx, |editor, cx| {
            editor.set_text(text, window, cx);
            if follow {
                editor.move_to_end(&MoveToEnd, window, cx);
            }
        });
        cx.notify();
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.source {
            Source::Forge => self.app_lines.clear(),
            Source::Run => self.run_lines.clear(),
            Source::Server(id) => {
                if let Some((_, lines, _)) = self.servers.get_mut(&id) {
                    lines.clear();
                }
            }
        }
        self.show(self.source, window, cx);
    }

    fn set_min_level(&mut self, level: Option<Level>, window: &mut Window, cx: &mut Context<Self>) {
        self.min_level = level;
        self.show(self.source, window, cx);
    }

    /// The text of the line the cursor is on.
    fn cursor_line(&self, cx: &mut Context<Self>) -> Option<String> {
        self.editor.update(cx, |editor, cx| {
            let display = editor.display_snapshot(cx);
            let row = editor.selections.newest::<Point>(&display).head().row;
            editor.text(cx).lines().nth(row as usize).map(str::to_string)
        })
    }

    /// Opens the file and line the current line (or the nearest one above it that has one,
    /// within a stack trace) points at.
    fn open_location(&mut self, _: &OpenLocation, window: &mut Window, cx: &mut Context<Self>) {
        let Some(current) = self.cursor_line(cx) else { return };
        let Some(location) = structured::location_in(&current) else {
            if let Some(workspace) = self.workspace.upgrade() {
                workspace.update(cx, |ws, cx| ws.show_error(anyhow::anyhow!("This line doesn't point at a file."), cx));
            }
            return;
        };
        let Some(path) = self.resolve(&location.path, cx) else {
            if let Some(workspace) = self.workspace.upgrade() {
                let message = format!("{} isn't in the project.", location.path);
                workspace.update(cx, |ws, cx| ws.show_error(anyhow::anyhow!(message), cx));
            }
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else { return };
        let open = workspace.update(cx, |ws, cx| ws.open_abs_path(path, OpenOptions::default(), window, cx));
        let point = Point::new(location.line.saturating_sub(1), location.column.unwrap_or(1).saturating_sub(1));
        cx.spawn_in(window, async move |_, cx| {
            let item = open.await?;
            if let Some(editor) = item.downcast::<Editor>() {
                editor.update_in(cx, |editor, window, cx| editor.go_to_singleton_buffer_point(point, window, cx))?;
            }
            anyhow::Ok(())
        })
        .detach();
    }

    /// `path` on disk: as written when absolute, else under one of the project's folders
    /// (or Run's target folder).
    fn resolve(&self, path: &str, cx: &App) -> Option<PathBuf> {
        let path = Path::new(path);
        if path.is_absolute() {
            return path.exists().then(|| path.to_path_buf());
        }
        let mut roots: Vec<PathBuf> = self.project.read(cx).visible_worktrees(cx).map(|t| t.read(cx).abs_path().to_path_buf()).collect();
        if let Some(workspace) = self.workspace.upgrade()
            && let Some(controller) = forge_run::RunController::for_workspace(&workspace, cx)
        {
            // What runs first, then what is selected.
            let controller = controller.read(cx);
            let dirs = controller.executions().iter().map(|run| &run.target).chain(controller.selected()).map(|target| target.dir.clone());
            for dir in dirs.collect::<Vec<_>>().into_iter().rev() {
                if !roots.contains(&dir) {
                    roots.insert(0, dir);
                }
            }
        }
        roots.into_iter().map(|root| root.join(path)).find(|p| p.exists())
    }

    fn source_label(&self, source: Source, cx: &App) -> SharedString {
        match source {
            Source::Forge => "Forge".into(),
            Source::Run => self.run_name.clone().map(|n| format!("Run · {n}").into()).unwrap_or_else(|| "Run".into()),
            Source::Server(id) => self.servers.get(&id).map(|(name, _, _)| name.clone()).unwrap_or_else(|| self.server_name(id, cx)),
        }
    }

    /// Forge, Run, then every server the project runs, plus those that logged before
    /// stopping.
    fn sources(&self, cx: &App) -> Vec<(Source, SharedString)> {
        let mut servers: HashMap<LanguageServerId, SharedString> =
            self.project.read(cx).language_server_statuses(cx).map(|(id, status)| (id, SharedString::from(status.name.to_string()))).collect();
        for (id, (name, _, _)) in &self.servers {
            servers.entry(*id).or_insert_with(|| name.clone());
        }
        let mut servers: Vec<_> = servers.into_iter().collect();
        servers.sort_by(|a, b| a.1.cmp(&b.1));
        [(Source::Forge, "Forge".into()), (Source::Run, self.source_label(Source::Run, cx))]
            .into_iter()
            .chain(servers.into_iter().map(|(id, name)| (Source::Server(id), name)))
            .collect()
    }
}

fn level_choice(level: Option<Level>) -> &'static str {
    match level {
        None => "All levels",
        Some(Level::Trace) => "Trace and above",
        Some(Level::Debug) => "Debug and above",
        Some(Level::Info) => "Info and above",
        Some(Level::Warn) => "Warnings and errors",
        Some(Level::Error) => "Errors only",
    }
}

impl Render for OutputPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let current = self.source;
        let sources = self.sources(cx);
        let this = cx.entity().downgrade();
        let picker = PopoverMenu::new("output-source")
            .trigger(
                ButtonLike::new("output-source-trigger")
                    .style(ButtonStyle::Subtle)
                    .child(
                        h_flex()
                            .gap_1()
                            .child(Label::new(self.source_label(current, cx)).size(LabelSize::Small))
                            .child(Icon::new(IconName::ChevronDown).size(IconSize::XSmall).color(Color::Muted)),
                    )
                    .tooltip(Tooltip::text("Which log to show")),
            )
            .menu(move |window, cx| {
                let (sources, this) = (sources.clone(), this.clone());
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    for (i, (source, name)) in sources.into_iter().enumerate() {
                        if i == 2 {
                            menu = menu.header("Language servers");
                        }
                        let this = this.clone();
                        menu = menu.toggleable_entry(name, source == current, IconPosition::Start, None, move |window, cx| {
                            this.update(cx, |panel, cx| panel.show(source, window, cx)).ok();
                        });
                    }
                    menu
                }))
            });

        let min_level = self.min_level;
        let this = cx.entity().downgrade();
        let levels = PopoverMenu::new("output-level")
            .trigger(
                ButtonLike::new("output-level-trigger")
                    .style(ButtonStyle::Subtle)
                    .child(
                        h_flex()
                            .gap_1()
                            .child(Icon::new(IconName::Filter).size(IconSize::XSmall).color(if min_level.is_some() { Color::Accent } else { Color::Muted }))
                            .child(Label::new(level_choice(min_level)).size(LabelSize::Small))
                            .child(Icon::new(IconName::ChevronDown).size(IconSize::XSmall).color(Color::Muted)),
                    )
                    .tooltip(Tooltip::text("Which levels to show (lines with no level are hidden when filtering)")),
            )
            .menu(move |window, cx| {
                let this = this.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    for level in std::iter::once(None).chain([Level::Debug, Level::Info, Level::Warn, Level::Error].map(Some)) {
                        let this = this.clone();
                        menu = menu.toggleable_entry(level_choice(level), level == min_level, IconPosition::Start, None, move |window, cx| {
                            this.update(cx, |panel, cx| panel.set_min_level(level, window, cx)).ok();
                        });
                    }
                    menu
                }))
            });

        let header = forge_ui::panel_header(forge_ui::panel_grip("output-panel-grip", Arc::new(cx.entity()), "Output", Some(IconName::ListTree)), "Output")
            .meta(h_flex().gap_1().child(picker).child(levels))
            .action(
                h_flex()
                    .gap_0p5()
                    .child(div().w(rems(10.)).px_1().rounded_sm().border_1().border_color(colors.border_variant).child(self.filter.clone()))
                    .child(
                        IconButton::new("pretty", IconName::Json)
                            .toggle_state(self.pretty)
                            .tooltip(Tooltip::text("Show JSON and logfmt records as readable lines"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.pretty = !this.pretty;
                                this.show(this.source, window, cx);
                            })),
                    )
                    .child(
                        IconButton::new("open-location", IconName::ArrowUpRight)
                            .tooltip(Tooltip::for_action_title("Open the file and line the current line points at", &OpenLocation))
                            .on_click(cx.listener(|this, _, window, cx| this.open_location(&OpenLocation, window, cx))),
                    )
                    .child(
                        IconButton::new("follow", IconName::ArrowDown)
                            .toggle_state(self.follow)
                            .tooltip(Tooltip::text("Follow new output"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.follow = !this.follow;
                                if this.follow {
                                    this.editor.update(cx, |editor, cx| editor.move_to_end(&MoveToEnd, window, cx));
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        IconButton::new("clear", IconName::Trash)
                            .tooltip(Tooltip::text("Clear"))
                            .on_click(cx.listener(|this, _, window, cx| this.clear(window, cx))),
                    ),
            );

        v_flex()
            .key_context("ForgeOutputPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::open_location))
            .size_full()
            .bg(colors.panel_background)
            .child(header)
            .child(div().flex_1().min_h_0().child(self.editor.clone()))
    }
}

impl Focusable for OutputPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl EventEmitter<PanelEvent> for OutputPanel {}

impl Panel for OutputPanel {
    fn persistent_name() -> &'static str {
        "ForgeOutputPanel"
    }
    fn panel_key() -> &'static str {
        "ForgeOutputPanel"
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        self.position
    }
    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }
    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        self.position = position;
        forge_ui::dock_position::save(Self::panel_key(), position, cx);
        gpui::BorrowAppContext::update_global::<settings::SettingsStore, _>(cx, |_, _| {});
        cx.notify();
    }
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(260.)
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::ListTree)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Output")
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }
    fn activation_priority(&self) -> u32 {
        // Forge panels use 10–19; Zed's use 1–7 and extension slots 8 and 20+.
        12
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn filters_and_formats_lines(cx: &mut gpui::TestAppContext) {
        use gpui::VisualTestContext;
        cx.update(|cx| {
            let params = workspace::AppState::test(cx);
            drop(params);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({ "a.txt": "a" })).await;
        let project = Project::test(fs.clone(), ["/project".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, |ws, window, cx| cx.new(|cx| OutputPanel::new(ws, window, cx)));
        let text = |cx: &mut VisualTestContext| panel.read_with(cx, |p, cx| p.editor.read(cx).text(cx));

        panel.update_in(cx, |panel, window, cx| {
            let mut reader = Reader::default();
            panel.run_lines = [
                r#"{"level":"info","msg":"listening","port":8080}"#,
                "fail: Shop.Orders[0]",
                "      Order failed",
                "   at Shop.Orders.Ship() in /src/Orders.cs:line 12",
                "plain line",
            ]
            .into_iter()
            .map(|l| reader.read(l.to_string()))
            .collect();
            panel.show(Source::Run, window, cx);
        });
        assert_eq!(text(cx), "INFO  listening  port=8080\nfail: Shop.Orders[0]\n      Order failed\n   at Shop.Orders.Ship() in /src/Orders.cs:line 12\nplain line\n");

        panel.update_in(cx, |panel, window, cx| panel.set_min_level(Some(Level::Error), window, cx));
        assert_eq!(text(cx), "fail: Shop.Orders[0]\n      Order failed\n   at Shop.Orders.Ship() in /src/Orders.cs:line 12\n", "the stack trace goes with its record");

        panel.update_in(cx, |panel, window, cx| {
            panel.set_min_level(None, window, cx);
            panel.filter.update(cx, |f, cx| f.set_text("LISTEN", window, cx));
        });
        cx.run_until_parked();
        assert_eq!(text(cx), "INFO  listening  port=8080\n", "case-insensitive, on what is shown");

        panel.update_in(cx, |panel, window, cx| {
            panel.pretty = false;
            panel.show(Source::Run, window, cx);
        });
        assert_eq!(text(cx), "{\"level\":\"info\",\"msg\":\"listening\",\"port\":8080}\n");
    }

    #[test]
    fn reads_only_new_terminal_lines() {
        let mut tail = Tail::default();
        assert_eq!(tail.take("one\ntwo\nthr"), ["one", "two"], "the last line may be unfinished");
        assert_eq!(tail.take("one\ntwo\nthree\nfou"), ["three"]);
        assert!(tail.take("one\ntwo\nthree\nfour").is_empty());
        // Old lines scrolled out of the terminal.
        assert_eq!(tail.take("three\nfour\nfive\nsix\n"), ["four", "five"]);
        // A cleared terminal starts again.
        assert_eq!(tail.take("new\nlines\n\n"), ["new"]);
    }
}
