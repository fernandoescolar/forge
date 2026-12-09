//! TODO: the `TODO`, `FIXME`, `HACK`, `XXX` and `BUG` comments of the project, grouped by
//! file (like JetBrains' TODO tool window or Visual Studio's Task List). Found with the
//! project search, so ignored files are skipped and unsaved edits count. The list is
//! refreshed when files change, while the panel shows; *Changed files* keeps the files
//! with uncommitted changes. A dock panel like the others.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    Action, App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, UniformListScrollHandle, WeakEntity, Window, actions, div, px,
    uniform_list,
};
use project::search::{SearchQuery, SearchResult};
use project::{Project, ProjectPath};
use theme::ActiveTheme as _;
use ui::{
    ButtonCommon as _, Clickable as _, Color, Icon, IconButton, IconName, IconSize, Label, LabelCommon as _, LabelSize, Toggleable as _, Tooltip,
    WithScrollbar as _, h_flex, v_flex,
};
use util::paths::PathMatcher;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

actions!(todo_panel, [
    /// Shows the TODO panel.
    ToggleFocus,
    /// Searches the project for TODO comments again.
    Refresh
]);

/// The words that mark a comment as something to do, in the order they rank.
pub const TAGS: &[&str] = &["FIXME", "BUG", "HACK", "TODO", "XXX"];

/// Most items listed: the project search stops there too.
const MAX_ITEMS: usize = 5000;

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<TodoPanel>(window, cx);
        });
    })
    .detach();
}

/// One comment.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub row: u32,
    pub tag: &'static str,
    pub text: String,
}

struct File {
    path: ProjectPath,
    name: SharedString,
    dir: SharedString,
    items: Vec<Item>,
}

/// A line of the list: a file's header or one of its comments.
enum Line {
    File(usize),
    Item(usize, usize),
}

pub struct TodoPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    position: DockPosition,
    scroll: UniformListScrollHandle,
    files: Vec<File>,
    collapsed: HashSet<ProjectPath>,
    changed_only: bool,
    active: bool,
    /// Files changed since the last search: searched again when the panel shows.
    stale: bool,
    scanning: bool,
    truncated: bool,
    scan: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// Finds the tag in a comment `line`: the tag, and what follows it (without the `:`,
/// `(author)` or `-` that often comes after). `None` when the word isn't in a comment.
pub fn parse_line(line: &str) -> Option<(&'static str, String)> {
    const COMMENT_MARKERS: &[&str] = &["//", "#", "/*", "*", "--", "<!--", ";", "%", "'", "\"\"\"", "{-", "(*"];
    let (start, tag) = TAGS
        .iter()
        .filter_map(|tag| {
            line.match_indices(tag)
                .find(|(i, _)| {
                    let before = line[..*i].chars().next_back();
                    let after = line[i + tag.len()..].chars().next();
                    !before.is_some_and(|c| c.is_alphanumeric() || c == '_') && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
                })
                .map(|(i, _)| (i, *tag))
        })
        .min_by_key(|(i, _)| *i)?;
    if !COMMENT_MARKERS.iter().any(|marker| line[..start].contains(marker)) {
        return None;
    }
    let mut rest = line[start + tag.len()..].trim_start();
    if rest.starts_with('(') {
        if let Some(end) = rest.find(')') {
            rest = rest[end + 1..].trim_start();
        }
    }
    let rest = rest.trim_end().trim_end_matches("*/").trim_end_matches("-->").trim_end();
    let rest = rest.trim_start_matches([':', '-', '!']).trim();
    Some((tag, rest.to_string()))
}

impl TodoPanel {
    pub fn new(workspace: &mut Workspace, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let subscriptions = vec![
            cx.subscribe(&project, |this, _, event: &project::Event, cx| {
                if matches!(event, project::Event::WorktreeUpdatedEntries(..) | project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_)) {
                    this.files_changed(cx);
                }
            }),
            cx.observe(&project.read(cx).git_store().clone(), |this, _, cx| {
                if this.changed_only {
                    cx.notify();
                }
            }),
        ];
        Self {
            workspace: workspace.weak_handle(),
            project,
            focus_handle: cx.focus_handle(),
            position: forge_ui::dock_position::load(<Self as Panel>::panel_key(), cx).unwrap_or(DockPosition::Bottom),
            scroll: UniformListScrollHandle::new(),
            files: Vec::new(),
            collapsed: HashSet::default(),
            changed_only: false,
            active: false,
            stale: true,
            scanning: false,
            truncated: false,
            scan: None,
            _subscriptions: subscriptions,
        }
    }

    fn files_changed(&mut self, cx: &mut Context<Self>) {
        self.stale = true;
        if self.active {
            self.refresh_soon(cx);
        }
    }

    /// Searches again after a short pause, so a burst of changes (a build, a checkout)
    /// searches once.
    fn refresh_soon(&mut self, cx: &mut Context<Self>) {
        self.scan = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(800)).await;
            this.update(cx, |this, cx| this.refresh(cx)).ok();
        }));
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.stale = false;
        self.scanning = true;
        cx.notify();
        let pattern = format!(r"\b({})\b", TAGS.join("|"));
        let query = SearchQuery::regex(pattern, false, true, false, true, PathMatcher::default(), PathMatcher::default(), false, None);
        let Ok(query) = query else { return };
        let results = self.project.update(cx, |project, cx| project.search(query, cx));
        self.scan = Some(cx.spawn(async move |this, cx| {
            let _search = results.task_handle;
            let rx = results.rx;
            futures::pin_mut!(rx);
            let mut found: BTreeMap<ProjectPath, Vec<Item>> = BTreeMap::new();
            let (mut count, mut truncated) = (0, false);
            while let Some(result) = rx.next().await {
                let (buffer, ranges) = match result {
                    SearchResult::Buffer { buffer, ranges } => (buffer, ranges),
                    SearchResult::LimitReached => {
                        truncated = true;
                        break;
                    }
                    _ => continue,
                };
                let items = cx.update(|cx| {
                    let buffer = buffer.read(cx);
                    let path = buffer.file().map(|file| ProjectPath { worktree_id: file.worktree_id(cx), path: file.path().clone() })?;
                    let snapshot = buffer.snapshot();
                    let mut rows: Vec<u32> = ranges.iter().map(|r| language::ToPoint::to_point(&r.start, &snapshot).row).collect();
                    rows.dedup();
                    let items: Vec<Item> = rows
                        .into_iter()
                        .filter_map(|row| {
                            let line: String = snapshot.text_for_range(language::Point::new(row, 0)..language::Point::new(row, snapshot.line_len(row))).collect();
                            let (tag, text) = parse_line(&line)?;
                            Some(Item { row, tag, text })
                        })
                        .collect();
                    Some((path, items))
                });
                let Some((path, items)) = items else { continue };
                if items.is_empty() {
                    continue;
                }
                count += items.len();
                found.insert(path, items);
                if count >= MAX_ITEMS {
                    truncated = true;
                    break;
                }
            }
            this.update(cx, |this, cx| {
                let project = this.project.read(cx);
                this.files = found
                    .into_iter()
                    .map(|(path, items)| {
                        let full = project
                            .worktree_for_id(path.worktree_id, cx)
                            .map(|tree| tree.read(cx).root_name().join(&path.path).as_unix_str().to_string())
                            .unwrap_or_else(|| path.path.as_unix_str().to_string());
                        let (dir, name) = match full.rsplit_once('/') {
                            Some((dir, name)) => (dir.to_string(), name.to_string()),
                            None => (String::new(), full),
                        };
                        File { path, name: name.into(), dir: dir.into(), items }
                    })
                    .collect();
                this.scanning = false;
                this.truncated = truncated;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Files with uncommitted changes (untracked ones too).
    fn changed_paths(&self, cx: &App) -> HashSet<ProjectPath> {
        let git_store = self.project.read(cx).git_store().read(cx);
        git_store
            .repositories()
            .values()
            .flat_map(|repo| {
                let repo = repo.read(cx);
                repo.cached_status().filter_map(|entry| repo.repo_path_to_project_path(&entry.repo_path, cx)).collect::<Vec<_>>()
            })
            .collect()
    }

    fn visible_files(&self, cx: &App) -> Vec<usize> {
        let changed = self.changed_only.then(|| self.changed_paths(cx));
        (0..self.files.len()).filter(|&ix| changed.as_ref().is_none_or(|changed| changed.contains(&self.files[ix].path))).collect()
    }

    fn lines(&self, cx: &App) -> Vec<Line> {
        let mut lines = Vec::new();
        for ix in self.visible_files(cx) {
            lines.push(Line::File(ix));
            if !self.collapsed.contains(&self.files[ix].path) {
                lines.extend((0..self.files[ix].items.len()).map(|item| Line::Item(ix, item)));
            }
        }
        lines
    }

    fn open(&mut self, file: usize, item: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        let (Some(path), Some(row)) = (self.files.get(file).map(|f| f.path.clone()), self.files.get(file).and_then(|f| f.items.get(item)).map(|i| i.row)) else {
            return;
        };
        let open = workspace.update(cx, |workspace, cx| workspace.open_path(path, None, true, window, cx));
        cx.spawn_in(window, async move |_, cx| {
            let item = open.await?;
            if let Some(editor) = item.downcast::<editor::Editor>() {
                editor.update_in(cx, |editor, window, cx| {
                    let point = language::Point::new(row, 0);
                    editor.change_selections(editor::SelectionEffects::scroll(editor::scroll::Autoscroll::center()), window, cx, |s| s.select_ranges([point..point]));
                })?;
            }
            anyhow::Ok(())
        })
        .detach();
    }

    fn render_lines(&mut self, range: Range<usize>, _window: &mut Window, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let lines = self.lines(cx);
        let colors = cx.theme().colors().clone();
        lines[range.start.min(lines.len())..range.end.min(lines.len())]
            .iter()
            .enumerate()
            .map(|(offset, line)| {
                let ix = range.start + offset;
                match *line {
                    Line::File(file) => {
                        let f = &self.files[file];
                        let collapsed = self.collapsed.contains(&f.path);
                        let path = f.path.clone();
                        let icon = file_icons::FileIcons::get_icon(f.path.path.as_std_path(), cx).map(Icon::from_path);
                        h_flex()
                            .id(("todo-file", ix))
                            .w_full()
                            .h(ui::rems_from_px(24_f32))
                            .px_2()
                            .gap_1p5()
                            .cursor_pointer()
                            .hover(|el| el.bg(colors.element_hover))
                            .child(Icon::new(if collapsed { IconName::ChevronRight } else { IconName::ChevronDown }).size(IconSize::XSmall).color(Color::Muted))
                            .children(icon.map(|icon| icon.size(IconSize::Small)))
                            .child(Label::new(f.name.clone()).size(LabelSize::Small))
                            .child(div().min_w_0().child(Label::new(f.dir.clone()).size(LabelSize::XSmall).color(Color::Muted).truncate()))
                            .child(Label::new(f.items.len().to_string()).size(LabelSize::XSmall).color(Color::Muted))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.collapsed.remove(&path) {
                                    this.collapsed.insert(path.clone());
                                }
                                cx.notify();
                            }))
                            .into_any_element()
                    }
                    Line::Item(file, item) => {
                        let it = &self.files[file].items[item];
                        let color = match it.tag {
                            "FIXME" | "BUG" => Color::Error,
                            "HACK" | "XXX" => Color::Warning,
                            _ => Color::Accent,
                        };
                        h_flex()
                            .id(("todo-item", ix))
                            .w_full()
                            .h(ui::rems_from_px(24_f32))
                            .pl(ui::rems_from_px(36_f32))
                            .pr_2()
                            .gap_2()
                            .cursor_pointer()
                            .hover(|el| el.bg(colors.element_hover))
                            .child(Label::new(it.tag).size(LabelSize::XSmall).color(color))
                            .child(div().flex_1().min_w_0().child(Label::new(if it.text.is_empty() { "—".to_string() } else { it.text.clone() }).size(LabelSize::Small).single_line().truncate()))
                            .child(Label::new(format!("{}", it.row + 1)).size(LabelSize::XSmall).color(Color::Muted))
                            .on_click(cx.listener(move |this, _, window, cx| this.open(file, item, window, cx)))
                            .into_any_element()
                    }
                }
            })
            .collect()
    }

    #[cfg(test)]
    pub fn listed(&self) -> Vec<(String, Vec<Item>)> {
        self.files.iter().map(|f| (f.path.path.as_unix_str().to_string(), f.items.clone())).collect()
    }
}

impl Render for TodoPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let count = self.lines(cx).len();
        let items: usize = self.visible_files(cx).iter().map(|&ix| self.files[ix].items.len()).sum();
        let meta = if self.scanning && self.files.is_empty() {
            "Searching…".to_string()
        } else if self.truncated {
            format!("first {items}")
        } else {
            items.to_string()
        };
        let header = forge_ui::panel_header(forge_ui::panel_grip("todo-grip", Arc::new(cx.entity()), "TODO", Some(IconName::ListTodo)), "TODO")
            .meta(Label::new(meta).size(LabelSize::XSmall).color(Color::Muted))
            .action(
                h_flex()
                    .gap_0p5()
                    .child(
                        IconButton::new("todo-changed-only", IconName::GitBranch)
                            .icon_size(IconSize::Small)
                            .toggle_state(self.changed_only)
                            .tooltip(Tooltip::text(if self.changed_only { "Show every file" } else { "Only files with uncommitted changes" }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.changed_only = !this.changed_only;
                                cx.notify();
                            })),
                    )
                    .child(
                        IconButton::new("todo-refresh", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::for_action_title("Search again", &Refresh))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            );
        let empty = if self.scanning {
            "Searching the project…"
        } else if self.changed_only {
            "No TODO comments in the files you changed."
        } else {
            "No TODO, FIXME, HACK, XXX or BUG comments."
        };
        v_flex()
            .key_context("ForgeTodo")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Refresh, _, cx| this.refresh(cx)))
            .size_full()
            .bg(colors.panel_background)
            .child(header)
            .when(count == 0, |el| el.child(div().p_3().child(Label::new(empty).size(LabelSize::Small).color(Color::Muted))))
            .when(count > 0, |el| {
                el.child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .child(uniform_list("todo-lines", count, cx.processor(Self::render_lines)).flex_1().size_full().py_1().track_scroll(&self.scroll))
                        .vertical_scrollbar_for(&self.scroll, window, cx),
                )
            })
    }
}

impl Focusable for TodoPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for TodoPanel {}

impl Panel for TodoPanel {
    fn persistent_name() -> &'static str {
        "ForgeTodoPanel"
    }
    fn panel_key() -> &'static str {
        "ForgeTodoPanel"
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
        Some(IconName::ListTodo)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("TODO")
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }
    fn activation_priority(&self) -> u32 {
        // Forge panels use 10–19; Zed's use 1–7 and extension slots 8 and 20+.
        17
    }
    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        if active && self.stale {
            self.refresh(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_tags_in_comments_only() {
        assert_eq!(parse_line("    // TODO: handle errors"), Some(("TODO", "handle errors".into())));
        assert_eq!(parse_line("# FIXME(fer) - flaky on CI"), Some(("FIXME", "flaky on CI".into())));
        assert_eq!(parse_line("/* HACK until 2.0 */"), Some(("HACK", "until 2.0".into())));
        assert_eq!(parse_line("<!-- XXX -->"), Some(("XXX", "".into())));
        assert_eq!(parse_line("let x = 1; // BUG! off by one"), Some(("BUG", "off by one".into())));
        // Not a comment, or part of a longer word.
        assert_eq!(parse_line("enum Kind { BUG, FEATURE }"), None);
        assert_eq!(parse_line("// TODOS and TODO_LIST"), None);
        assert_eq!(parse_line("let todo = TODO;"), None);
    }

    /// The project's comments, by file; a change on disk is found again.
    #[gpui::test]
    async fn lists_the_projects_todo_comments(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        use serde_json::json;
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(::theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        params
            .fs
            .as_fake()
            .insert_tree(
                "/root",
                json!({
                    "a.rs": "fn main() {\n    // TODO: parse the arguments\n    let bug = BUG;\n}\n",
                    "src": { "b.py": "# FIXME(ana) - slow\nx = 1\n# XXX\n" },
                    "c.txt": "nothing to do\n",
                }),
            )
            .await;
        let project = project::Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let workspace = window.read_with(cx, |multi, _| multi.workspace().clone()).unwrap();
        let panel = workspace.update_in(cx, |workspace, window, cx| cx.new(|cx| TodoPanel::new(workspace, window, cx)));
        panel.update(cx, |panel, cx| panel.refresh(cx));
        cx.run_until_parked();
        let item = |row, tag, text: &str| Item { row, tag, text: text.into() };
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.listed()),
            [
                ("a.rs".to_string(), vec![item(1, "TODO", "parse the arguments")]),
                ("src/b.py".to_string(), vec![item(0, "FIXME", "slow"), item(2, "XXX", "")]),
            ]
        );

        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        params.fs.as_fake().insert_file("/root/c.txt", "// HACK for now\n".into()).await;
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        let files: Vec<String> = panel.read_with(cx, |panel, _| panel.listed()).into_iter().map(|(path, _)| path).collect();
        assert_eq!(files, ["a.rs", "c.txt", "src/b.py"], "found again when a file changes");
    }
}
