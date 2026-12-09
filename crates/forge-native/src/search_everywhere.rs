//! Search Everywhere (⌘T, like *Go to All* in Visual Studio and Rider, or JetBrains'
//! Search Everywhere): one box for the project's files, its symbols, the commands and the
//! settings, with a last row that searches the text in every file. A prefix keeps one kind:
//! `/` files, `#` symbols, `>` commands, `@` settings.

use std::sync::Arc;

use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::{Action, App, Context, DismissEvent, FocusHandle, SharedString, Task, WeakEntity, Window, actions, rems};
use picker::{Picker, PickerDelegate};
use project::{Project, ProjectPath, Symbol};
use ui::{HighlightedLabel, Icon, IconName, IconSize, KeyBinding, Label, LabelCommon as _, LabelSize, ListItem, ListItemSpacing, Toggleable as _, prelude::*};
use workspace::Workspace;

actions!(forge, [
    /// Searches files, symbols, commands and settings in one box.
    SearchEverywhere
]);

/// Most rows of each kind when the kinds are mixed; with a prefix, up to [`MAX_ONE_KIND`].
const PER_KIND: usize = 6;
const MAX_ONE_KIND: usize = 100;

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &SearchEverywhere, window, cx| open(workspace, window, cx));
    })
    .detach();
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    File,
    Symbol,
    Command,
    Setting,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::File => "File",
            Kind::Symbol => "Symbol",
            Kind::Command => "Command",
            Kind::Setting => "Setting",
        }
    }
}

/// The kind a prefix asks for, and the query without it.
pub fn split_prefix(query: &str) -> (Option<Kind>, &str) {
    let kind = match query.chars().next() {
        Some('/') => Kind::File,
        Some('#') => Kind::Symbol,
        Some('>') => Kind::Command,
        Some('@') => Kind::Setting,
        _ => return (None, query.trim()),
    };
    (Some(kind), query[1..].trim())
}

enum Target {
    File(ProjectPath),
    Symbol(Symbol),
    Command(Box<dyn Action>),
    Setting { page: String, title: String },
    FindInFiles(String),
}

struct Hit {
    kind: Option<Kind>,
    label: SharedString,
    detail: Option<SharedString>,
    positions: Vec<usize>,
    target: Target,
}

struct Setting {
    page: String,
    page_title: String,
    title: String,
}

pub struct SearchDelegate {
    workspace: WeakEntity<Workspace>,
    project: gpui::Entity<Project>,
    previous_focus: Option<FocusHandle>,
    /// (path, the path as shown: with the folder's name when several are open).
    files: Arc<Vec<(ProjectPath, String)>>,
    commands: Vec<(String, Box<dyn Action>)>,
    settings: Arc<Vec<Setting>>,
    hits: Vec<Hit>,
    selected: usize,
}

fn open(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    crate::settings_view::register_core_pages(cx);
    let project = workspace.project().clone();
    let several = project.read(cx).visible_worktrees(cx).count() > 1;
    let files: Vec<(ProjectPath, String)> = project
        .read(cx)
        .visible_worktrees(cx)
        .flat_map(|tree| {
            let tree = tree.read(cx);
            let (id, root) = (tree.id(), tree.root_name().as_unix_str().to_string());
            tree.snapshot()
                .files(false, 0)
                .map(|entry| {
                    let shown = if several { format!("{root}/{}", entry.path.as_unix_str()) } else { entry.path.as_unix_str().to_string() };
                    (ProjectPath { worktree_id: id, path: entry.path.clone() }, shown)
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let filter = command_palette_hooks::CommandPaletteFilter::try_global(cx);
    let mut commands: Vec<(String, Box<dyn Action>)> = window
        .available_actions(cx)
        .into_iter()
        .filter(|action| !filter.is_some_and(|filter| filter.is_hidden(&**action)))
        .map(|action| (command_palette::humanize_action_name(action.name()), action))
        .collect();
    commands.sort_by(|a, b| a.0.cmp(&b.0));
    commands.dedup_by(|a, b| a.0 == b.0);
    let registry = forge_ui::settings_registry::SettingsRegistry::global(cx);
    let settings: Vec<Setting> = registry
        .read(cx)
        .pages()
        .iter()
        .flat_map(|page| {
            forge_ui::settings_registry::rows(page)
                .into_iter()
                .map(|row| Setting { page: page.id.clone(), page_title: page.title.clone(), title: row.title })
                .collect::<Vec<_>>()
        })
        .collect();
    let delegate = SearchDelegate {
        workspace: workspace.weak_handle(),
        project,
        previous_focus: window.focused(cx),
        files: Arc::new(files),
        commands,
        settings: Arc::new(settings),
        hits: Vec::new(),
        selected: 0,
    };
    workspace.toggle_modal(window, cx, |window, cx| Picker::uniform_list(delegate, window, cx).initial_width(rems(42.)));
}

/// Fuzzy matches of `query` among `candidates`, best first.
async fn best(candidates: Vec<StringMatchCandidate>, query: &str, max: usize, executor: gpui::BackgroundExecutor) -> Vec<StringMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    fuzzy::match_strings(&candidates, query, false, true, max, &Default::default(), executor).await
}

/// `positions` within the whole string, kept for the part from `start` on and moved to it.
fn shift(positions: &[usize], start: usize) -> Vec<usize> {
    positions.iter().filter(|&&p| p >= start).map(|p| p - start).collect()
}

impl SearchDelegate {
    fn symbol_hits(&self, symbols: Vec<Symbol>, query: &str, max: usize, cx: &App) -> Vec<Hit> {
        let project = self.project.read(cx);
        let candidates: Vec<StringMatchCandidate> = symbols.iter().enumerate().map(|(i, s)| StringMatchCandidate::new(i, s.label.filter_text())).collect();
        let matches = cx.foreground_executor().block_on(best(candidates, query, symbols.len().max(1), cx.background_executor().clone()));
        let mut hits: Vec<(f64, bool, Hit)> = matches
            .into_iter()
            .map(|m| {
                let symbol = symbols[m.candidate_id].clone();
                let (detail, in_project) = match &symbol.path {
                    project::lsp_store::SymbolLocation::InProject(path) => (
                        Some(path.path.as_unix_str().to_string()),
                        project.entry_for_path(path, cx).is_some_and(|entry| !entry.is_ignored),
                    ),
                    project::lsp_store::SymbolLocation::OutsideProject { abs_path, .. } => (Some(abs_path.to_string_lossy().into_owned()), false),
                };
                let start = symbol.label.filter_range.start;
                let positions = m.positions.iter().map(|p| p + start).collect();
                (m.score, in_project, Hit { kind: Some(Kind::Symbol), label: symbol.label.text.clone().into(), detail: detail.map(Into::into), positions, target: Target::Symbol(symbol) })
            })
            .collect();
        // The project's own symbols before the libraries'.
        hits.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.total_cmp(&a.0)));
        hits.into_iter().take(max).map(|(_, _, hit)| hit).collect()
    }

    /// Puts the symbols after the files (where they go when kinds are mixed).
    fn insert_symbols(&mut self, symbols: Vec<Hit>) {
        self.hits.retain(|hit| hit.kind != Some(Kind::Symbol));
        let at = self.hits.iter().take_while(|hit| hit.kind == Some(Kind::File)).count();
        self.hits.splice(at..at, symbols);
    }

    fn open_symbol(&self, symbol: Symbol, window: &mut Window, cx: &mut App) {
        let buffer = self.project.update(cx, |project, cx| project.open_buffer_for_symbol(&symbol, cx));
        let workspace = self.workspace.clone();
        window
            .spawn(cx, async move |cx| {
                let buffer = buffer.await?;
                workspace.update_in(cx, |workspace, window, cx| {
                    let snapshot = buffer.read(cx).snapshot();
                    let point = language::ToPoint::to_point(&symbol.range.start, &snapshot);
                    let editor = workspace.open_project_item::<editor::Editor>(None, buffer, true, true, true, true, window, cx);
                    editor.update(cx, |editor, cx| {
                        editor.change_selections(editor::SelectionEffects::scroll(editor::scroll::Autoscroll::center()), window, cx, |s| s.select_ranges([point..point]));
                    });
                })?;
                anyhow::Ok(())
            })
            .detach();
    }
}

impl PickerDelegate for SearchDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "ForgeSearchEverywhere"
    }

    fn match_count(&self) -> usize {
        self.hits.len()
    }

    fn selected_index(&self) -> usize {
        self.selected
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = ix;
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Files, symbols, commands and settings (/ files, # symbols, > commands, @ settings)".into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        None
    }

    fn update_matches(&mut self, raw: String, window: &mut Window, cx: &mut Context<Picker<Self>>) -> Task<()> {
        let (only, query) = split_prefix(&raw);
        let query = query.to_string();
        let wants = |kind: Kind| only.is_none_or(|only| only == kind);
        let max = if only.is_some() { MAX_ONE_KIND } else { PER_KIND };
        let executor = cx.background_executor().clone();
        let files = wants(Kind::File).then(|| self.files.clone());
        let commands: Option<Vec<StringMatchCandidate>> =
            wants(Kind::Command).then(|| self.commands.iter().enumerate().map(|(i, (name, _))| StringMatchCandidate::new(i, name)).collect());
        let settings = wants(Kind::Setting).then(|| self.settings.clone());
        let symbols = (wants(Kind::Symbol) && query.chars().count() >= 2).then(|| self.project.update(cx, |project, cx| project.symbols(&query, cx)));
        cx.spawn_in(window, async move |picker, cx| {
            let mut hits = Vec::new();
            if let Some(files) = files {
                let candidates = files.iter().enumerate().map(|(i, (_, shown))| StringMatchCandidate::new(i, shown)).collect();
                for m in best(candidates, &query, max, executor.clone()).await {
                    let (path, shown) = &files[m.candidate_id];
                    let (dir, name) = shown.rsplit_once('/').map_or((None, shown.as_str()), |(dir, name)| (Some(dir), name));
                    let start = shown.len() - name.len();
                    hits.push(Hit { kind: Some(Kind::File), label: name.to_string().into(), detail: dir.map(|d| d.to_string().into()), positions: shift(&m.positions, start), target: Target::File(path.clone()) });
                }
            }
            let mut command_matches = Vec::new();
            if let Some(candidates) = commands {
                command_matches = best(candidates, &query, max, executor.clone()).await;
            }
            let mut setting_hits = Vec::new();
            if let Some(settings) = settings {
                let candidates = settings.iter().enumerate().map(|(i, s)| StringMatchCandidate::new(i, &s.title)).collect();
                for m in best(candidates, &query, max, executor.clone()).await {
                    let setting = &settings[m.candidate_id];
                    setting_hits.push(Hit {
                        kind: Some(Kind::Setting),
                        label: setting.title.clone().into(),
                        detail: Some(setting.page_title.clone().into()),
                        positions: m.positions,
                        target: Target::Setting { page: setting.page.clone(), title: setting.title.clone() },
                    });
                }
            }
            picker
                .update(cx, |picker, cx| {
                    let delegate = &mut picker.delegate;
                    for m in command_matches {
                        let (name, action) = &delegate.commands[m.candidate_id];
                        hits.push(Hit { kind: Some(Kind::Command), label: name.clone().into(), detail: None, positions: m.positions, target: Target::Command(action.boxed_clone()) });
                    }
                    hits.extend(setting_hits);
                    if !query.is_empty() && only.is_none() {
                        hits.push(Hit { kind: None, label: format!("Find “{query}” in files").into(), detail: None, positions: Vec::new(), target: Target::FindInFiles(query.clone()) });
                    }
                    delegate.hits = hits;
                    delegate.selected = 0;
                    cx.notify();
                })
                .ok();
            // Language servers answer later: their symbols join the list when they do.
            let Some(symbols) = symbols else { return };
            let Ok(symbols) = symbols.await else { return };
            picker
                .update(cx, |picker, cx| {
                    let hits = picker.delegate.symbol_hits(symbols, &query, max, cx);
                    picker.delegate.insert_symbols(hits);
                    cx.notify();
                })
                .ok();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.hits.is_empty() {
            return;
        }
        let hit = self.hits.swap_remove(self.selected.min(self.hits.len() - 1));
        let workspace = self.workspace.clone();
        let previous_focus = self.previous_focus.clone();
        cx.emit(DismissEvent);
        match hit.target {
            Target::Symbol(symbol) => self.open_symbol(symbol, window, cx),
            Target::Command(action) => window.defer(cx, move |window, cx| {
                if let Some(focus) = previous_focus {
                    window.focus(&focus, cx);
                }
                window.dispatch_action(action, cx);
            }),
            Target::FindInFiles(query) => window.defer(cx, move |window, cx| {
                if let Some(focus) = previous_focus {
                    window.focus(&focus, cx);
                }
                window.dispatch_action(Box::new(workspace::DeploySearch { query: Some(query), ..Default::default() }), cx);
            }),
            Target::File(path) => forge_ui::pick::defer_workspace(workspace, window, cx, move |workspace, window, cx| {
                workspace.open_path(path, None, true, window, cx).detach();
            }),
            Target::Setting { page, title } => forge_ui::pick::defer_workspace(workspace, window, cx, move |workspace, window, cx| {
                crate::settings_view::open_setting(workspace, &page, &title, window, cx);
            }),
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(&self, ix: usize, selected: bool, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<Self::ListItem> {
        let hit = self.hits.get(ix)?;
        let icon = match (&hit.target, hit.kind) {
            (Target::File(path), _) => file_icons::FileIcons::get_icon(path.path.as_std_path(), cx).map(Icon::from_path).unwrap_or(Icon::new(IconName::File)),
            (_, Some(Kind::Symbol)) => Icon::new(IconName::Code),
            (_, Some(Kind::Command)) => Icon::new(IconName::Terminal),
            (_, Some(Kind::Setting)) => Icon::new(IconName::Settings),
            _ => Icon::new(IconName::MagnifyingGlass),
        };
        let binding = match (&hit.target, &self.previous_focus) {
            (Target::Command(action), Some(focus)) => Some(KeyBinding::for_action_in(&**action, focus, cx)),
            _ => None,
        };
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(icon.size(IconSize::Small).color(Color::Muted))
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(HighlightedLabel::new(hit.label.clone(), hit.positions.clone()).single_line())
                        .children(hit.detail.clone().map(|d| div().min_w_0().flex_1().child(Label::new(d).size(LabelSize::Small).color(Color::Muted).truncate())))
                        .when(hit.detail.is_none(), |el| el.child(div().flex_1()))
                        .children(binding)
                        .children(hit.kind.map(|kind| Label::new(kind.label()).size(LabelSize::XSmall).color(Color::Muted))),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prefix_keeps_one_kind() {
        assert_eq!(split_prefix("/main.rs"), (Some(Kind::File), "main.rs"));
        assert_eq!(split_prefix("# Parse"), (Some(Kind::Symbol), "Parse"));
        assert_eq!(split_prefix(">toggle"), (Some(Kind::Command), "toggle"));
        assert_eq!(split_prefix("@font"), (Some(Kind::Setting), "font"));
        assert_eq!(split_prefix(" main "), (None, "main"));
    }

    /// Files, commands and settings in one list, then a row to find the text in files.
    #[gpui::test]
    async fn mixes_files_commands_and_settings(cx: &mut gpui::TestAppContext) {
        use serde_json::json;
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(::theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            init(cx);
        });
        params.fs.as_fake().insert_tree("/root", json!({ "src": { "theme_loader.rs": "" }, "notes.md": "" })).await;
        let project = project::Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let workspace = window.read_with(cx, |multi, _| multi.workspace().clone()).unwrap();
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| open(workspace, window, cx));
        let picker = workspace.read_with(cx, |workspace, cx| workspace.active_modal::<Picker<SearchDelegate>>(cx)).expect("the search shows");
        let hits = |query: &str, cx: &mut gpui::VisualTestContext| {
            picker.update_in(cx, |picker, window, cx| picker.delegate.update_matches(query.into(), window, cx)).detach();
            cx.run_until_parked();
            picker.read_with(cx, |picker, _| picker.delegate.hits.iter().map(|hit| (hit.kind, hit.label.to_string())).collect::<Vec<_>>())
        };

        let found = hits("theme", cx);
        assert_eq!(found.first(), Some(&(Some(Kind::File), "theme_loader.rs".to_string())), "files first: {found:?}");
        assert!(found.iter().any(|(kind, _)| *kind == Some(Kind::Setting)), "the theme settings: {found:?}");
        assert_eq!(found.last(), Some(&(None, "Find “theme” in files".to_string())));

        let found = hits(">theme", cx);
        assert!(!found.is_empty() && found.iter().all(|(kind, _)| *kind == Some(Kind::Command)), "only commands: {found:?}");
        assert_eq!(hits("/notes", cx), [(Some(Kind::File), "notes.md".to_string())]);
    }
}
