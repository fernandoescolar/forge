//! The Dependencies tab (Tools › Dependencies…): every manifest of the workspace with its
//! dependencies, the version each asks for and the newest one. *Update* moves one to the
//! newest, *Update All* every outdated one of a manifest; the manifest is edited through
//! its buffer (so undo works) and saved, then the package manager brings the lockfile up to
//! date in a terminal: `cargo update --workspace`, `npm|pnpm|yarn|bun install` or `go mod
//! tidy`.

use std::path::{Path, PathBuf};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Task, WeakEntity, Window, div,
};
use project::Project;
use theme::ActiveTheme as _;
use ui::{Button, ButtonCommon as _, ButtonSize, ButtonStyle, Checkbox, Clickable as _, Color, Disableable as _, Icon, IconName, Label, LabelCommon as _, LabelSize, ToggleState, Tooltip, h_flex, v_flex};
use workspace::{Item, Workspace, item::ItemEvent};

use crate::manifest::{self, DepRef, Ecosystem};
use crate::{OpenDependencies, config, version};

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        if forge_ui::is_remote(workspace.project().read(cx)) {
            workspace.register_action(|workspace, _: &OpenDependencies, _, cx| forge_ui::show_not_on_remote(workspace, "The Dependencies tab", cx));
            return;
        }
        workspace.register_action(|workspace, _: &OpenDependencies, window, cx| open(workspace, window, cx));
    })
    .detach();
}

pub fn open(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let existing = workspace.items_of_type::<DependenciesView>(cx).next();
    if let Some(existing) = existing {
        existing.update(cx, |view, cx| view.reload(cx));
        workspace.activate_item(&existing, true, true, window, cx);
        return;
    }
    let project = workspace.project().clone();
    let weak = workspace.weak_handle();
    let view = cx.new(|cx| DependenciesView::new(weak, project, cx));
    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
}

/// One dependency as the tab shows it.
#[derive(Clone, Debug)]
struct Row {
    dependency: DepRef,
    latest: Option<String>,
}

impl Row {
    fn outdated(&self) -> bool {
        self.latest.as_ref().is_some_and(|latest| version::is_newer(latest, &self.dependency.version))
    }
}

#[derive(Clone, Debug)]
struct Manifest {
    path: PathBuf,
    ecosystem: Ecosystem,
    rows: Vec<Row>,
}

pub struct DependenciesView {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    manifests: Vec<Manifest>,
    loading: bool,
    only_outdated: bool,
    busy: Option<PathBuf>,
    error: Option<String>,
    focus_handle: FocusHandle,
    _task: Option<Task<()>>,
}

impl DependenciesView {
    fn new(workspace: WeakEntity<Workspace>, project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let mut view = Self { workspace, project, manifests: Vec::new(), loading: false, only_outdated: true, busy: None, error: None, focus_handle: cx.focus_handle(), _task: None };
        view.reload(cx);
        view
    }

    /// Finds the manifests again and looks their dependencies up (the registry's answers
    /// are cached for a while).
    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(registry) = crate::registry(cx) else { return };
        let include_prerelease = config::get(cx).include_prerelease;
        let files = forge_ui::worktree::files(&self.project, cx);
        self.loading = true;
        cx.notify();
        self._task = Some(cx.spawn(async move |this, cx| {
            let listed = files.await;
            let found: Vec<(PathBuf, Ecosystem, Vec<DepRef>)> = cx
                .background_spawn(async move {
                    let mut found: Vec<(PathBuf, Ecosystem, Vec<DepRef>)> = listed
                        .into_iter()
                        .flat_map(|(_, files)| files)
                        .filter_map(|path| Some((Ecosystem::of(&path)?, path)))
                        .filter_map(|(ecosystem, path)| {
                            let text = std::fs::read_to_string(&path).ok()?;
                            let refs = manifest::references(ecosystem, &path, &text);
                            (!refs.is_empty()).then_some((path, ecosystem, refs))
                        })
                        .collect();
                    found.sort_by(|a, b| a.0.cmp(&b.0));
                    found
                })
                .await;
            let mut manifests = Vec::new();
            for (path, ecosystem, refs) in found {
                let latest = futures::future::join_all(refs.iter().map(|r| {
                    let prerelease = include_prerelease || version::Version::parse(&r.version).is_some_and(|v| v.is_prerelease());
                    let registry = registry.clone();
                    async move { registry.latest(ecosystem, &r.name, prerelease).await }
                }))
                .await;
                let rows = refs.into_iter().zip(latest).map(|(dependency, latest)| Row { dependency, latest }).collect();
                manifests.push(Manifest { path, ecosystem, rows });
            }
            this.update(cx, |this, cx| {
                this.manifests = manifests;
                this.loading = false;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Moves the dependencies at `versions` (their version's start) of the manifest at
    /// `path` to their newest version, saves it and runs the package manager.
    fn update(&mut self, path: PathBuf, only: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(manifest) = self.manifests.iter().find(|m| m.path == path).cloned() else { return };
        let rows: Vec<Row> = manifest.rows.into_iter().filter(|r| r.outdated() && only.is_none_or(|at| r.dependency.version_range.start == at)).collect();
        if rows.is_empty() {
            return;
        }
        let ecosystem = manifest.ecosystem;
        let open = self.project.update(cx, |project, cx| project.open_local_buffer(&path, cx));
        let project = self.project.clone();
        self.busy = Some(path.clone());
        self.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result: anyhow::Result<()> = async {
                let buffer = open.await?;
                buffer.update(cx, |buffer, cx| {
                    // The rows were read from the file on disk: find each again in the buffer's text.
                    let text = buffer.text();
                    let current = manifest::references(ecosystem, &path, &text);
                    let edits: Vec<_> = rows
                        .iter()
                        .filter_map(|row| {
                            let found = current.iter().find(|r| r.name == row.dependency.name && r.section == row.dependency.section && r.version == row.dependency.version)?;
                            Some((found.version_range.clone(), manifest::written_version(ecosystem, &found.version, row.latest.as_deref()?)))
                        })
                        .collect();
                    buffer.edit(edits, None, cx);
                });
                project.update(cx, |project, cx| project.save_buffer(buffer, cx)).await?;
                Ok(())
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.busy = None;
                match result {
                    Ok(()) => {
                        this.run_package_manager(ecosystem, &path, window, cx);
                        this.reload(cx);
                    }
                    Err(error) => this.error = Some(format!("{error:#}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Brings the lockfile in line with the manifest, in a terminal the user watches.
    fn run_package_manager(&self, ecosystem: Ecosystem, manifest: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = manifest.parent() else { return };
        let Some(command) = package_manager_command(ecosystem, dir) else { return };
        let Some(workspace) = self.workspace.upgrade() else { return };
        let template = task::TaskTemplate {
            label: command.clone(),
            command,
            cwd: Some(dir.to_string_lossy().into_owned()),
            use_new_terminal: false,
            allow_concurrent_runs: false,
            reveal: task::RevealStrategy::Always,
            ..task::TaskTemplate::default()
        };
        let Some(resolved) = template.resolve_task("forge-dependencies", &task::TaskContext::default()) else { return };
        workspace.update(cx, |workspace, cx| workspace.schedule_resolved_task(project::TaskSourceKind::UserInput, resolved, false, window, cx));
    }

    fn render_manifest(&self, index: usize, manifest: &Manifest, cx: &mut Context<Self>) -> Option<AnyElement> {
        let colors = cx.theme().colors().clone();
        let rows: Vec<&Row> = manifest.rows.iter().filter(|r| !self.only_outdated || r.outdated()).collect();
        if rows.is_empty() {
            return None;
        }
        let outdated = manifest.rows.iter().filter(|r| r.outdated()).count();
        let root = self.project.read(cx).visible_worktrees(cx).map(|wt| wt.read(cx).abs_path().to_path_buf()).find(|root| manifest.path.starts_with(root));
        let shown = root.and_then(|root| manifest.path.strip_prefix(root).ok().map(|p| p.to_string_lossy().into_owned())).unwrap_or_else(|| manifest.path.to_string_lossy().into_owned());
        let busy = self.busy.is_some();
        let path = manifest.path.clone();
        let header = h_flex()
            .justify_between()
            .px_3()
            .py_1p5()
            .bg(colors.surface_background)
            .border_b_1()
            .border_color(colors.border_variant)
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new(shown).weight(FontWeight::SEMIBOLD))
                    .child(Label::new(manifest.ecosystem.registry_name()).size(LabelSize::Small).color(Color::Muted))
                    .when(outdated > 0, |row| row.child(Label::new(format!("{outdated} outdated")).size(LabelSize::Small).color(Color::Warning))),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(Button::new(SharedString::from(format!("open-{index}")), "Open").style(ButtonStyle::Subtle).size(ButtonSize::Compact).on_click(cx.listener({
                        let path = path.clone();
                        move |this, _, window, cx| {
                            let path = path.clone();
                            this.workspace.update(cx, |workspace, cx| workspace.open_abs_path(path, Default::default(), window, cx).detach()).ok();
                        }
                    })))
                    .child(
                        Button::new(SharedString::from(format!("update-all-{index}")), "Update All")
                            .style(ButtonStyle::Filled)
                            .size(ButtonSize::Compact)
                            .disabled(busy || outdated == 0)
                            .on_click(cx.listener(move |this, _, window, cx| this.update(path.clone(), None, window, cx))),
                    ),
            );
        let list = v_flex().children(rows.into_iter().enumerate().map(|(i, row)| {
            let at = row.dependency.version_range.start;
            let path = manifest.path.clone();
            let latest = row.latest.clone().unwrap_or_else(|| "?".into());
            h_flex()
                .id(SharedString::from(format!("dep-{index}-{i}")))
                .px_3()
                .py_1()
                .gap_3()
                .border_b_1()
                .border_color(colors.border_variant)
                .child(div().flex_1().min_w_0().child(Label::new(row.dependency.name.clone()).single_line()))
                .child(div().w_32().child(Label::new(row.dependency.section.clone()).size(LabelSize::Small).color(Color::Muted).single_line()))
                .child(div().w_24().child(Label::new(row.dependency.version.clone()).size(LabelSize::Small)))
                .child(div().w_24().child(Label::new(latest).size(LabelSize::Small).color(if row.outdated() { Color::Warning } else { Color::Success })))
                .child(
                    div().w_20().child(
                        Button::new(SharedString::from(format!("update-{index}-{i}")), if row.outdated() { "Update" } else { "Newest" })
                            .style(ButtonStyle::Subtle)
                            .size(ButtonSize::Compact)
                            .disabled(busy || !row.outdated())
                            .on_click(cx.listener(move |this, _, window, cx| this.update(path.clone(), Some(at), window, cx))),
                    ),
                )
        }));
        Some(v_flex().border_1().border_color(colors.border).rounded_md().overflow_hidden().child(header).child(list).into_any_element())
    }
}

/// The command that brings the lockfile next to a manifest up to date after its versions
/// changed; `None` where there is nothing to run (Python's requirements).
pub fn package_manager_command(ecosystem: Ecosystem, dir: &Path) -> Option<String> {
    match ecosystem {
        Ecosystem::Cargo => Some("cargo update --workspace".into()),
        Ecosystem::Go => Some("go mod tidy".into()),
        Ecosystem::Npm => Some(format!("{} install", node_package_manager(dir))),
        Ecosystem::Python => None,
    }
}

/// The package manager of the package in `dir`: its `packageManager` field, else the
/// nearest lockfile, else npm.
fn node_package_manager(dir: &Path) -> &'static str {
    let declared = std::fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|json| json.get("packageManager").and_then(|m| m.as_str()).map(|m| m.split('@').next().unwrap_or_default().to_string()));
    match declared.as_deref() {
        Some("pnpm") => return "pnpm",
        Some("yarn") => return "yarn",
        Some("bun") => return "bun",
        Some("npm") => return "npm",
        _ => {}
    }
    for folder in dir.ancestors() {
        for (lockfile, manager) in [("pnpm-lock.yaml", "pnpm"), ("yarn.lock", "yarn"), ("bun.lock", "bun"), ("bun.lockb", "bun"), ("package-lock.json", "npm")] {
            if folder.join(lockfile).is_file() {
                return manager;
            }
        }
    }
    "npm"
}

impl Render for DependenciesView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let manifests = self.manifests.clone();
        let sections: Vec<AnyElement> = manifests.iter().enumerate().filter_map(|(i, m)| self.render_manifest(i, m, cx)).collect();
        let outdated: usize = self.manifests.iter().map(|m| m.rows.iter().filter(|r| r.outdated()).count()).sum();
        let empty = if self.loading {
            "Looking dependencies up…"
        } else if self.manifests.is_empty() {
            "No Cargo.toml, package.json, go.mod, pyproject.toml or requirements file with versioned dependencies in this workspace."
        } else {
            "Every dependency is at its newest version."
        };
        let header = h_flex()
            .justify_between()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(colors.border)
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new("Dependencies").size(LabelSize::Large).weight(FontWeight::BOLD))
                    .when(!self.loading, |row| row.child(Label::new(format!("{outdated} outdated")).size(LabelSize::Small).color(Color::Muted))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Checkbox::new("only-outdated", if self.only_outdated { ToggleState::Selected } else { ToggleState::Unselected })
                            .label("Only outdated")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.only_outdated = !this.only_outdated;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("refresh", "Refresh")
                            .style(ButtonStyle::Subtle)
                            .size(ButtonSize::Compact)
                            .disabled(self.loading)
                            .tooltip(Tooltip::text("Look the versions up again"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(registry) = crate::registry(cx) {
                                    registry.invalidate();
                                }
                                this.reload(cx);
                            })),
                    ),
            );
        v_flex()
            .key_context("Dependencies")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(colors.editor_background)
            .child(header)
            .children(self.error.clone().map(|error| h_flex().px_3().py_1().child(Label::new(error).size(LabelSize::Small).color(Color::Error))))
            .child(
                v_flex()
                    .id("dependencies-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_3()
                    .gap_3()
                    .when(sections.is_empty(), |list| list.child(Label::new(empty).color(Color::Muted)))
                    .children(sections),
            )
    }
}

impl Focusable for DependenciesView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ItemEvent> for DependenciesView {}

impl Item for DependenciesView {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "Dependencies".into()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Box))
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_managers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(package_manager_command(Ecosystem::Npm, dir.path()).as_deref(), Some("npm install"));
        std::fs::write(dir.path().join("yarn.lock"), "").unwrap();
        assert_eq!(package_manager_command(Ecosystem::Npm, dir.path()).as_deref(), Some("yarn install"));
        assert_eq!(package_manager_command(Ecosystem::Python, dir.path()), None);
    }
}
