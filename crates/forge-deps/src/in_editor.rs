//! Manifests in the editor: a hint after each dependency with a newer version (`⬆ 1.4.0`,
//! or `✓` when it is the newest), package names and versions as completions (crates.io and
//! npm search; versions everywhere a version is being typed), and code actions (⌘.) on a
//! dependency: update it to the newest version, pick another one, or update every
//! dependency of the file. Edits go into the buffer, to review and save.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use editor::{CodeActionProvider, CompletionProvider, Editor, Inlay, MultiBufferOffset};
use gpui::{App, AppContext as _, Context, Entity, Task, WeakEntity, Window};
use language::{Buffer, CodeLabel, ToOffset as _};
use project::{CodeAction, Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource, InlayHint, InlayHintLabel, InlayId, LspAction, ProjectTransaction, ResolveState};

use crate::manifest::{self, CompletionSite, DepRef, Ecosystem};
use crate::{config, version};

/// Inlay ids far above the ones language servers use, and apart from NuGet's (`1 << 48`).
const HINT_ID_BASE: usize = 1 << 49;

const ACTIONS_ID: &str = "forge-dependencies";

fn buffer_path(buffer: &Entity<Buffer>, cx: &App) -> Option<PathBuf> {
    Some(buffer.read(cx).file()?.as_local()?.abs_path(cx))
}

pub fn init(cx: &mut App) {
    cx.observe_new(|editor: &mut Editor, window, cx| {
        if !editor.mode().is_full() {
            return;
        }
        let Some(buffer) = editor.buffer().read(cx).as_singleton() else { return };
        let Some(path) = buffer_path(&buffer, cx) else { return };
        let Some(ecosystem) = Ecosystem::of(&path) else { return };
        let config = config::get(cx);
        if config.completions {
            let fallback: Option<Rc<dyn CompletionProvider>> = editor.project().map(|p| Rc::new(p.clone()) as Rc<dyn CompletionProvider>);
            editor.set_completion_provider(Some(Rc::new(DependencyCompletions { fallback, ecosystem, path: path.clone() })));
        }
        if let Some(window) = window {
            let provider = DependencyActions { editor: cx.entity().downgrade(), ecosystem, path: path.clone() };
            editor.push_code_action_provider(Rc::new(provider), window, cx);
        }
        if config.version_hints {
            let editor_handle = cx.weak_entity();
            let hints = cx.new(|cx| VersionHints::new(editor_handle, buffer.clone(), ecosystem, path, cx));
            editor.register_addon(HintsAddon { _hints: hints });
        }
    })
    .detach();
}

/// Whether to look at prereleases for a dependency now at `current`.
fn prerelease(current: &str, cx: &App) -> bool {
    config::get(cx).include_prerelease || version::Version::parse(current).is_some_and(|v| v.is_prerelease())
}

struct DependencyCompletions {
    fallback: Option<Rc<dyn CompletionProvider>>,
    ecosystem: Ecosystem,
    path: PathBuf,
}

impl CompletionProvider for DependencyCompletions {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        position: language::Anchor,
        trigger: editor::CompletionContext,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let text = snapshot.text();
        let Some((site, value_start)) = manifest::completion_site(self.ecosystem, &self.path, &text, offset) else {
            return match &self.fallback {
                Some(fallback) => fallback.completions(buffer, position, trigger, window, cx),
                None => Task::ready(Ok(Vec::new())),
            };
        };
        let Some(registry) = crate::registry(cx) else { return Task::ready(Ok(Vec::new())) };
        let replace_range = snapshot.anchor_before(value_start)..position;
        let ecosystem = self.ecosystem;
        let include_prerelease = config::get(cx).include_prerelease;
        cx.background_spawn(async move {
            let completion = |label: String, filter: &str, new_text: String, detail: Option<String>| Completion {
                replace_range: replace_range.clone(),
                label: CodeLabel::plain(label, Some(filter)),
                new_text,
                documentation: detail.map(|d| project::lsp_store::CompletionDocumentation::SingleLine(d.into())),
                source: CompletionSource::Custom,
                icon_path: None,
                icon_color: None,
                group: None,
                match_start: None,
                snippet_deduplication_key: None,
                insert_text_mode: None,
                confirm: None,
            };
            let completions: Vec<Completion> = match site {
                CompletionSite::Name { query } if query.trim().len() < 2 => Vec::new(),
                CompletionSite::Name { query } => registry
                    .search(ecosystem, query.trim())
                    .await
                    .into_iter()
                    .map(|found| {
                        let detail = (!found.description.is_empty()).then(|| found.description.lines().next().unwrap_or("").to_string());
                        completion(format!("{}  {}", found.name, found.version), &found.name, found.name.clone(), detail)
                    })
                    .collect(),
                CompletionSite::Version { name, query } => {
                    let prerelease = include_prerelease || query.contains('-');
                    registry
                        .sorted_versions(ecosystem, &name, prerelease)
                        .await
                        .into_iter()
                        .filter(|v| v.starts_with(query.trim()))
                        .take(50)
                        .enumerate()
                        .map(|(i, v)| completion(if i == 0 { format!("{v}  latest") } else { v.clone() }, &v, v.clone(), None))
                        .collect()
                }
            };
            Ok(vec![CompletionResponse { completions, display_options: CompletionDisplayOptions { dynamic_width: true }, is_incomplete: true }])
        })
    }

    fn is_completion_trigger(&self, buffer: &Entity<Buffer>, position: language::Anchor, typed: &str, trigger_in_words: bool, cx: &mut Context<Editor>) -> bool {
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        if manifest::completion_site(self.ecosystem, &self.path, &snapshot.text(), offset).is_some() {
            return typed == "\"" || typed == "." || typed == "=" || typed.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '@' | '/'));
        }
        match &self.fallback {
            Some(fallback) => fallback.is_completion_trigger(buffer, position, typed, trigger_in_words, cx),
            None => false,
        }
    }

    fn sort_completions(&self) -> bool {
        false
    }

    fn filter_completions(&self) -> bool {
        false
    }
}

/// The code actions on dependencies.
struct DependencyActions {
    editor: WeakEntity<Editor>,
    ecosystem: Ecosystem,
    path: PathBuf,
}

fn code_action(title: String, range: Range<text::Anchor>, data: serde_json::Value) -> CodeAction {
    CodeAction {
        server_id: lsp::LanguageServerId(usize::MAX),
        range,
        lsp_action: LspAction::Action(Box::new(lsp::CodeAction { title, kind: Some(lsp::CodeActionKind::QUICKFIX), data: Some(data), ..Default::default() })),
        resolved: true,
    }
}

/// The dependency whose line holds `offset`.
fn dependency_at(refs: &[DepRef], text: &str, offset: usize) -> Option<DepRef> {
    let (_, line_start) = manifest::line_at(text, offset);
    let line_end = text[offset.min(text.len())..].find('\n').map_or(text.len(), |i| offset + i);
    refs.iter().find(|r| r.name_range.start <= line_end && r.end >= line_start).cloned()
}

impl CodeActionProvider for DependencyActions {
    fn id(&self) -> Arc<str> {
        ACTIONS_ID.into()
    }

    fn code_actions(&self, buffer: &Entity<Buffer>, range: Range<text::Anchor>, _: &mut Window, cx: &mut App) -> Task<Result<Vec<CodeAction>>> {
        let snapshot = buffer.read(cx).snapshot();
        let text = snapshot.text();
        let refs = manifest::references(self.ecosystem, &self.path, &text);
        let Some(dependency) = dependency_at(&refs, &text, range.start.to_offset(&snapshot)) else { return Task::ready(Ok(vec![])) };
        let Some(registry) = crate::registry(cx) else { return Task::ready(Ok(vec![])) };
        let prerelease = prerelease(&dependency.version, cx);
        let ecosystem = self.ecosystem;
        let outdated = refs.len();
        cx.background_spawn(async move {
            let mut actions = Vec::new();
            let data = |kind: &str| serde_json::json!({ "kind": kind, "name": dependency.name, "at": dependency.version_range.start });
            if let Some(latest) = registry.latest(ecosystem, &dependency.name, prerelease).await
                && version::is_newer(&latest, &dependency.version)
            {
                let mut update = data("update");
                update["version"] = latest.clone().into();
                actions.push(code_action(format!("Update {} to {latest}", dependency.name), range.clone(), update));
            }
            actions.push(code_action(format!("Choose a version of {}…", dependency.name), range.clone(), data("choose")));
            if outdated > 1 {
                actions.push(code_action("Update every dependency in this file".into(), range, data("all")));
            }
            Ok(actions)
        })
    }

    fn apply_code_action(&self, buffer: Entity<Buffer>, action: CodeAction, _push_to_history: bool, window: &mut Window, cx: &mut App) -> Task<Result<ProjectTransaction>> {
        let LspAction::Action(lsp_action) = &action.lsp_action else { return Task::ready(Ok(ProjectTransaction::default())) };
        let data = lsp_action.data.clone().unwrap_or_default();
        let at = data["at"].as_u64().unwrap_or_default() as usize;
        let (ecosystem, path) = (self.ecosystem, self.path.clone());
        match data["kind"].as_str() {
            Some("update") => {
                let version = data["version"].as_str().unwrap_or_default().to_string();
                buffer.update(cx, |buffer, cx| set_version(buffer, ecosystem, &path, at, &version, cx));
            }
            Some("choose") => {
                // Code actions are applied inside the editor's update: reading it (for its
                // workspace) has to wait until that is over.
                let editor = self.editor.clone();
                window.defer(cx, move |window, cx| {
                    if let Some(editor) = editor.upgrade() {
                        choose_version(editor, buffer, ecosystem, path, at, window, cx);
                    }
                });
            }
            Some("all") => update_all(buffer, ecosystem, path, cx),
            _ => {}
        }
        Task::ready(Ok(ProjectTransaction::default()))
    }
}

/// Puts `version` in place of the version of the dependency whose version starts at `at`,
/// if it is still there.
fn set_version(buffer: &mut Buffer, ecosystem: Ecosystem, path: &Path, at: usize, version: &str, cx: &mut Context<Buffer>) {
    let text = buffer.text();
    let Some(dependency) = manifest::references(ecosystem, path, &text).into_iter().find(|r| r.version_range.start == at) else { return };
    let written = manifest::written_version(ecosystem, &dependency.version, version);
    buffer.edit([(dependency.version_range, written)], None, cx);
}

/// Lists the versions of the dependency at `at` and puts the chosen one in the file.
fn choose_version(editor: Entity<Editor>, buffer: Entity<Buffer>, ecosystem: Ecosystem, path: PathBuf, at: usize, window: &mut Window, cx: &mut App) {
    let Some(workspace) = editor.read(cx).workspace() else { return };
    let text = buffer.read(cx).text();
    let Some(dependency) = manifest::references(ecosystem, &path, &text).into_iter().find(|r| r.version_range.start == at) else { return };
    let Some(registry) = crate::registry(cx) else { return };
    let prerelease = prerelease(&dependency.version, cx);
    let name = dependency.name.clone();
    let lookup = cx.background_spawn(async move { registry.sorted_versions(ecosystem, &name, prerelease).await });
    let workspace = workspace.downgrade();
    window
        .spawn(cx, async move |cx| {
            let versions = lookup.await;
            let latest = versions.first().cloned();
            let current = dependency.version.trim_start_matches('v').to_string();
            let versions: Vec<String> = versions.into_iter().filter(|v| v.trim_start_matches('v') != current).take(30).collect();
            if versions.is_empty() {
                return;
            }
            let choices = versions
                .iter()
                .map(|v| {
                    let detail = if Some(v) == latest.as_ref() {
                        "latest"
                    } else if version::is_newer(v, &dependency.version) {
                        "update"
                    } else {
                        "downgrade"
                    };
                    forge_ui::pick::Choice::new(v.clone()).detail(detail)
                })
                .collect();
            let placeholder = format!("{} {} → which version?", dependency.name, dependency.version);
            cx.update(|window, cx| {
                forge_ui::pick::defer_workspace(workspace, window, cx, move |workspace, window, cx| {
                    forge_ui::pick::pick(workspace, &placeholder, choices, window, cx, move |ix, _, cx| {
                        let version = versions[ix].clone();
                        buffer.update(cx, |buffer, cx| set_version(buffer, ecosystem, &path, at, &version, cx));
                    });
                });
            })
            .ok();
        })
        .detach();
}

/// Moves every dependency of the buffer to its newest version.
fn update_all(buffer: Entity<Buffer>, ecosystem: Ecosystem, path: PathBuf, cx: &mut App) {
    let Some(registry) = crate::registry(cx) else { return };
    let include_prerelease = config::get(cx).include_prerelease;
    let text = buffer.read(cx).text();
    let refs = manifest::references(ecosystem, &path, &text);
    cx.spawn(async move |cx| {
        let latest = futures::future::join_all(refs.iter().map(|r| {
            let prerelease = include_prerelease || version::Version::parse(&r.version).is_some_and(|v| v.is_prerelease());
            let registry = registry.clone();
            async move { registry.latest(ecosystem, &r.name, prerelease).await }
        }))
        .await;
        buffer.update(cx, |buffer, cx| {
            // Only if nobody typed meanwhile: the ranges are this text's.
            if buffer.text() != text {
                return;
            }
            let edits = updates(ecosystem, &refs, &latest);
            if !edits.is_empty() {
                buffer.edit(edits, None, cx);
            }
        });
    })
    .detach();
}

/// The edits that move each dependency to its latest version, when that is newer.
pub fn updates(ecosystem: Ecosystem, refs: &[DepRef], latest: &[Option<String>]) -> Vec<(Range<usize>, String)> {
    refs.iter()
        .zip(latest)
        .filter_map(|(r, latest)| {
            let latest = latest.as_ref()?;
            version::is_newer(latest, &r.version).then(|| (r.version_range.clone(), manifest::written_version(ecosystem, &r.version, latest)))
        })
        .collect()
}

struct HintsAddon {
    _hints: Entity<VersionHints>,
}

impl editor::Addon for HintsAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Shows, after each dependency, whether a newer version exists.
struct VersionHints {
    editor: WeakEntity<Editor>,
    buffer: Entity<Buffer>,
    ecosystem: Ecosystem,
    path: PathBuf,
    shown: Vec<InlayId>,
    task: Option<Task<()>>,
    _subscription: gpui::Subscription,
}

impl VersionHints {
    fn new(editor: WeakEntity<Editor>, buffer: Entity<Buffer>, ecosystem: Ecosystem, path: PathBuf, cx: &mut Context<Self>) -> Self {
        let subscription = cx.subscribe(&buffer, |this, _, event: &language::BufferEvent, cx| {
            if matches!(event, language::BufferEvent::Edited { .. } | language::BufferEvent::Reloaded) {
                this.refresh(Duration::from_millis(800), cx);
            }
        });
        let mut hints = Self { editor, buffer, ecosystem, path, shown: Vec::new(), task: None, _subscription: subscription };
        hints.refresh(Duration::from_millis(50), cx);
        hints
    }

    fn refresh(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let Some(registry) = crate::registry(cx) else { return };
        let include_prerelease = config::get(cx).include_prerelease;
        let (ecosystem, path) = (self.ecosystem, self.path.clone());
        // Typing restarts the wait.
        self.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let Ok(text) = this.update(cx, |this, cx| this.buffer.read(cx).text()) else { return };
            let refs = manifest::references(ecosystem, &path, &text);
            let latest = futures::future::join_all(refs.iter().map(|r| {
                let prerelease = include_prerelease || version::Version::parse(&r.version).is_some_and(|v| v.is_prerelease());
                let registry = registry.clone();
                async move { registry.latest(ecosystem, &r.name, prerelease).await }
            }))
            .await;
            this.update(cx, |this, cx| {
                // The text may have changed while looking versions up; only use fresh results.
                if this.buffer.read(cx).text() != text {
                    return;
                }
                let hints: Vec<(usize, String)> = refs
                    .iter()
                    .zip(latest)
                    .filter_map(|(r, latest)| {
                        let latest = latest?;
                        Some(if version::is_newer(&latest, &r.version) { (r.end, format!("  ⬆ {latest}")) } else { (r.end, "  ✓".to_string()) })
                    })
                    .collect();
                this.show(hints, cx);
            })
            .ok();
        }));
    }

    fn show(&mut self, hints: Vec<(usize, String)>, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.upgrade() else { return };
        let old = std::mem::take(&mut self.shown);
        let mut new_ids = Vec::new();
        editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let buffer_snapshot = self.buffer.read(cx).snapshot();
            let inlays: Vec<Inlay> = hints
                .into_iter()
                .enumerate()
                .map(|(i, (offset, label))| {
                    let id = InlayId::Hint(HINT_ID_BASE + i);
                    new_ids.push(id);
                    let hint = InlayHint {
                        position: buffer_snapshot.anchor_after(offset),
                        label: InlayHintLabel::String(label),
                        kind: None,
                        padding_left: false,
                        padding_right: false,
                        tooltip: None,
                        text_edits: None,
                        resolve_state: ResolveState::Resolved,
                    };
                    Inlay::hint(id, snapshot.anchor_after(MultiBufferOffset(offset)), &hint)
                })
                .collect();
            editor.splice_inlays(&old, inlays, cx);
        });
        self.shown = new_ids;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_dependency_of_a_line() {
        let text = "[dependencies]\nserde = \"1.0\"\nanyhow = \"1.0.80\"\n";
        let refs = manifest::references(Ecosystem::Cargo, Path::new("Cargo.toml"), text);
        assert_eq!(dependency_at(&refs, text, text.find("anyhow").unwrap() + 2).map(|r| r.name), Some("anyhow".into()));
        assert_eq!(dependency_at(&refs, text, 3), None);
    }

    #[test]
    fn updates_only_what_is_newer() {
        let text = "require (\n\ta.com/x v1.0.0\n\tb.com/y v2.1.0\n)\n";
        let refs = manifest::references(Ecosystem::Go, Path::new("go.mod"), text);
        let edits = updates(Ecosystem::Go, &refs, &[Some("v1.2.0".into()), Some("v2.0.0".into())]);
        assert_eq!(edits.len(), 1);
        assert_eq!((&text[edits[0].0.clone()], edits[0].1.as_str()), ("v1.0.0", "v1.2.0"));
    }
}
