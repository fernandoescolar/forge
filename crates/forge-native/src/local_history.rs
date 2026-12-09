//! Local history: earlier versions of the files you work on, kept apart from git.
//!
//! Forge keeps a copy of a file's text when it is opened, each time it is saved and each
//! time it is reloaded because something else changed it (an agent, a tool, a checkout):
//! the last [`DEFAULT_MAX_VERSIONS`] that differ, under `history/` in Forge's data folder.
//! File › Local History… lists a file's versions and shows what changed since the one
//! picked; File › Restore from Local History… puts a version's text back in the editor
//! (an edit like any other: it can be undone, and nothing is saved until you save).
//!
//! Only files on this machine, up to [`MAX_SIZE`]: not a remote project's.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use gpui::{App, AppContext as _, Context, Entity, EntityId, Subscription, TaskExt as _, WeakEntity, Window};
use language::{Buffer, BufferEvent};
use project::buffer_store::BufferStoreEvent;
use workspace::Workspace;

gpui::actions!(
    forge,
    [
        /// Lists the earlier versions Forge kept of the file and shows what changed since one.
        ShowLocalHistory,
        /// Puts the text of an earlier version of the file back in the editor.
        RestoreFromLocalHistory,
    ]
);

/// The settings file of the Local History page.
const SETTINGS_FILE: &str = "history.json";
const DEFAULT_MAX_VERSIONS: usize = 50;
/// Bigger files aren't kept.
const MAX_SIZE: usize = 1024 * 1024;

/// Where versions are kept; tests give theirs, and their settings.
#[derive(Clone)]
pub struct HistoryStore {
    pub root: PathBuf,
    /// (enabled, versions kept per file) instead of the settings file's.
    pub settings: Option<(bool, usize)>,
}
impl gpui::Global for HistoryStore {}

impl HistoryStore {
    fn global(cx: &App) -> Self {
        cx.try_global::<HistoryStore>().cloned().unwrap_or_else(|| HistoryStore { root: paths::data_dir().join("history"), settings: None })
    }

    /// Read where files may be read (not on the main thread).
    fn settings(&self) -> (bool, usize) {
        self.settings.unwrap_or_else(|| {
            let values = forge_ui::settings_registry::SettingsFile::Config(SETTINGS_FILE.into()).read();
            let enabled = values.get("enabled").and_then(serde_json::Value::as_bool).unwrap_or(true);
            let max = values.get("max_versions").and_then(serde_json::Value::as_u64).map_or(DEFAULT_MAX_VERSIONS, |n| n as usize);
            (enabled, max.max(1))
        })
    }
}

/// A kept version of a file.
#[derive(Clone, Debug, PartialEq)]
pub struct Version {
    /// When it was kept, in milliseconds since the Unix epoch.
    pub at: u64,
    pub file: PathBuf,
}

/// FNV-1a: the same folder for a path on every run (std's hasher doesn't promise that).
fn folder_name(path: &Path) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in path.to_string_lossy().as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// The versions kept of the file at `path`, newest first.
pub fn versions(root: &Path, path: &Path) -> Vec<Version> {
    let dir = root.join(folder_name(path));
    let mut versions: Vec<Version> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Some(Version { at: entry.file_name().to_str()?.parse().ok()?, file: entry.path() }))
        .collect();
    versions.sort_by(|a, b| b.at.cmp(&a.at));
    versions
}

/// Keeps `text` as the newest version of the file at `path`, unless it is what the newest
/// one already holds; then drops the oldest beyond `max`. Returns whether it was kept.
pub fn record(root: &Path, path: &Path, text: &str, at: u64, max: usize) -> std::io::Result<bool> {
    if text.len() > MAX_SIZE {
        return Ok(false);
    }
    let existing = versions(root, path);
    if let Some(newest) = existing.first() {
        if std::fs::read_to_string(&newest.file).is_ok_and(|kept| kept == text) {
            return Ok(false);
        }
    }
    let dir = root.join(folder_name(path));
    std::fs::create_dir_all(&dir)?;
    if existing.is_empty() {
        // Which file the folder is for, for whoever looks in it.
        std::fs::write(dir.join("path"), path.to_string_lossy().as_bytes())?;
    }
    // Two in the same millisecond: after the newest.
    let at = existing.first().map_or(at, |newest| at.max(newest.at + 1));
    std::fs::write(dir.join(at.to_string()), text)?;
    for old in existing.iter().skip(max.saturating_sub(1)) {
        std::fs::remove_file(&old.file).ok();
    }
    Ok(true)
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// One watcher per workspace, dropped with it.
#[derive(Default)]
struct Watchers(HashMap<EntityId, Entity<LocalHistory>>);
impl gpui::Global for Watchers {}

pub fn init(cx: &mut App) {
    register_settings(cx);
    cx.observe_new(|workspace: &mut Workspace, _, cx| {
        workspace.register_action(|workspace, _: &ShowLocalHistory, window, cx| pick_version(workspace, Then::Compare, window, cx));
        workspace.register_action(|workspace, _: &RestoreFromLocalHistory, window, cx| pick_version(workspace, Then::Restore, window, cx));
        // A remote project's files are on its host.
        if forge_ui::is_remote(workspace.project().read(cx)) {
            return;
        }
        let watcher = cx.new(|cx| LocalHistory::new(workspace, cx));
        let id = cx.entity_id();
        cx.default_global::<Watchers>().0.insert(id, watcher);
        cx.on_release(move |_, cx| {
            cx.default_global::<Watchers>().0.remove(&id);
        })
        .detach();
    })
    .detach();
}

/// The Local History page of the Settings tab.
fn register_settings(cx: &mut App) {
    use forge_ui::settings_registry::{SettingsFile, SettingsPage, SettingsRegistry};
    let page = SettingsPage {
        id: "history".into(),
        title: "Local History".into(),
        file: SettingsFile::Config(SETTINGS_FILE.into()),
        schema: serde_json::json!({ "properties": {
            "enabled": {
                "type": "boolean",
                "title": "Keep earlier versions",
                "description": "Keep a copy of each file when you open it, save it, or something else changes it, to compare with or go back to (File › Local History…)."
            },
            "max_versions": {
                "type": "integer",
                "minimum": 1,
                "title": "Versions per file",
                "description": "How many versions of a file are kept; the oldest go first."
            }
        } }),
        keys: None,
        defaults: serde_json::json!({ "enabled": true, "max_versions": DEFAULT_MAX_VERSIONS }),
        order: 16,
        actions: vec![],
        project_keys: None,
    };
    let registry = SettingsRegistry::global(cx);
    registry.update(cx, |registry, cx| registry.register(page, cx));
}

/// Keeps versions of a workspace's buffers.
struct LocalHistory {
    buffers: HashMap<EntityId, Subscription>,
    _store: Subscription,
}

impl LocalHistory {
    fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let store = project.read(cx).buffer_store().clone();
        let subscription = cx.subscribe(&store, |this, _, event: &BufferStoreEvent, cx| {
            if let BufferStoreEvent::BufferAdded(buffer) = event {
                this.watch(buffer, cx);
            }
        });
        let mut this = Self { buffers: HashMap::new(), _store: subscription };
        for buffer in project.read(cx).opened_buffers(cx) {
            this.watch(&buffer, cx);
        }
        this
    }

    fn watch(&mut self, buffer: &Entity<Buffer>, cx: &mut Context<Self>) {
        let id = buffer.entity_id();
        let subscription = cx.subscribe(buffer, |_, buffer, event: &BufferEvent, cx| {
            if matches!(event, BufferEvent::Saved | BufferEvent::Reloaded) {
                keep(&buffer, cx);
            }
        });
        self.buffers.insert(id, subscription);
        cx.observe_release(buffer, move |this, _, _| {
            this.buffers.remove(&id);
        })
        .detach();
        // As it is on disk before anything changes it here; unsaved edits restored with
        // the session aren't the file's.
        if !buffer.read(cx).is_dirty() {
            keep(buffer, cx);
        }
    }
}

/// The path of the file `buffer` shows, when it is one on this machine's disk.
fn local_path(buffer: &Buffer, cx: &App) -> Option<PathBuf> {
    let file = buffer.file()?.as_local()?;
    file.disk_state().exists().then(|| file.abs_path(cx))
}

/// Keeps the buffer's text as a version of its file.
fn keep(buffer: &Entity<Buffer>, cx: &mut App) {
    let Some(path) = local_path(buffer.read(cx), cx) else { return };
    let text = buffer.read(cx).text();
    let store = HistoryStore::global(cx);
    cx.background_spawn(async move {
        let (enabled, max) = store.settings();
        if enabled {
            if let Err(error) = record(&store.root, &path, &text, now(), max) {
                log::warn!("local history of {}: {error}", path.display());
            }
        }
    })
    .detach();
}

#[derive(Clone, Copy)]
enum Then {
    Compare,
    Restore,
}

/// When a version was kept, as the list shows it.
fn when(at: u64, now: chrono::DateTime<chrono::Local>) -> String {
    let Some(at) = chrono::DateTime::from_timestamp_millis(at as i64).map(|utc| utc.with_timezone(&chrono::Local)) else { return String::new() };
    if at.date_naive() == now.date_naive() {
        at.format("Today, %H:%M:%S").to_string()
    } else if at.date_naive().succ_opt() == Some(now.date_naive()) {
        at.format("Yesterday, %H:%M").to_string()
    } else {
        at.format("%b %-d %Y, %H:%M").to_string()
    }
}

fn pick_version(workspace: &mut Workspace, then: Then, window: &mut Window, cx: &mut Context<Workspace>) {
    let buffer = workspace.active_item(cx).and_then(|item| item.act_as::<editor::Editor>(cx)).and_then(|editor| editor.read(cx).buffer().read(cx).as_singleton());
    let Some((buffer, path)) = buffer.and_then(|buffer| Some((buffer.clone(), local_path(buffer.read(cx), cx)?))) else {
        return tell(workspace, "Local history is kept for files on this machine: open one first.", cx);
    };
    let store = HistoryStore::global(cx);
    let current = buffer.read(cx).text();
    let listed = cx.background_spawn(async move {
        versions(&store.root, &path)
            .into_iter()
            .filter_map(|version| {
                let text = std::fs::read_to_string(&version.file).ok()?;
                Some((version, text))
            })
            .collect::<Vec<_>>()
    });
    cx.spawn_in(window, async move |workspace, cx| {
        let listed = listed.await;
        workspace.update_in(cx, |workspace, window, cx| {
            if listed.is_empty() {
                return tell(workspace, "No earlier versions of this file yet: Forge keeps one each time it is saved or changed.", cx);
            }
            let now = chrono::Local::now();
            let choices = listed
                .iter()
                .map(|(version, text)| {
                    let lines = text.lines().count();
                    let detail = if *text == current { "same as the editor".to_string() } else { format!("{lines} {}", if lines == 1 { "line" } else { "lines" }) };
                    forge_ui::pick::Choice::new(when(version.at, now)).detail(detail)
                })
                .collect();
            let placeholder = match then {
                Then::Compare => "Show what changed since which version?",
                Then::Restore => "Put which version back in the editor?",
            };
            let weak = workspace.weak_handle();
            forge_ui::pick::pick(workspace, placeholder, choices, window, cx, move |ix, window, cx| {
                let Some((_, text)) = listed.into_iter().nth(ix) else { return };
                match then {
                    Then::Compare => compare(buffer, text, &weak, window, cx),
                    Then::Restore => restore(&buffer, text, cx),
                }
            });
        })
    })
    .detach_and_log_err(cx);
}

fn tell(workspace: &mut Workspace, message: &'static str, cx: &mut Context<Workspace>) {
    workspace.show_toast(workspace::Toast::new(workspace::notifications::NotificationId::unique::<LocalHistory>(), message).autohide(), cx);
}

/// The file as it is now next to its editor, with what changed since `version` shown
/// inline (the version's lines removed, the current ones added).
fn compare(buffer: Entity<Buffer>, version: String, workspace: &WeakEntity<Workspace>, window: &mut Window, cx: &mut App) {
    let Some(workspace) = workspace.upgrade() else { return };
    workspace.update(cx, |workspace, cx| {
        let project = workspace.project().clone();
        let languages = workspace.app_state().languages.clone();
        let editor = cx.new(|cx| editor::Editor::for_buffer(buffer, Some(project), window, cx));
        let diff = forge_agents::diff::show_changes_since(&editor, version, languages, cx);
        editor.update(cx, |editor, _| {
            editor.set_read_only(true);
            // The diff stays current while the tab is open.
            editor.register_addon(CompareAddon { _diff: diff });
        });
        workspace.split_item(workspace::SplitDirection::Right, Box::new(editor), window, cx);
    });
}

struct CompareAddon {
    _diff: gpui::Task<()>,
}

impl editor::Addon for CompareAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Puts `version` back as the buffer's text: an edit, undone like any other.
fn restore(buffer: &Entity<Buffer>, version: String, cx: &mut App) {
    buffer.update(cx, |buffer, cx| {
        if buffer.text() != version {
            buffer.set_text(version, cx);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;

    #[test]
    fn keeps_versions_that_differ_and_drops_the_oldest() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, path) = (tmp.path(), Path::new("/proj/a.rs"));
        assert!(versions(root, path).is_empty());
        assert!(record(root, path, "one", 10, 3).unwrap());
        assert!(!record(root, path, "one", 20, 3).unwrap(), "what the newest already holds isn't kept again");
        assert!(record(root, path, "two", 20, 3).unwrap());
        assert!(record(root, path, "three", 20, 3).unwrap(), "the same millisecond");
        assert!(record(root, path, "four", 40, 3).unwrap());
        let kept: Vec<(u64, String)> = versions(root, path).into_iter().map(|v| (v.at, std::fs::read_to_string(v.file).unwrap())).collect();
        assert_eq!(kept, [(40, "four".into()), (21, "three".into()), (20, "two".into())], "newest first, the oldest dropped");
        assert!(versions(root, Path::new("/proj/b.rs")).is_empty(), "each file has its own");
        assert!(!record(root, path, &"x".repeat(MAX_SIZE + 1), 50, 3).unwrap(), "big files aren't kept");
    }

    /// A file's text is kept when it is opened and when it is saved, and a version can be
    /// put back.
    #[gpui::test]
    async fn keeps_a_version_on_open_and_on_save(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let tmp = tempfile::tempdir().unwrap();
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(::theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            cx.set_global(HistoryStore { root: tmp.path().to_path_buf(), settings: Some((true, 10)) });
            init(cx);
        });
        params.fs.as_fake().insert_tree("/root", json!({ "a.txt": "one\n" })).await;
        let project = project::Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let buffer = project.update(cx, |p, cx| p.open_local_buffer("/root/a.txt", cx)).await.unwrap();
        cx.run_until_parked();
        let kept = |root: &Path| -> Vec<String> { versions(root, Path::new("/root/a.txt")).into_iter().map(|v| std::fs::read_to_string(v.file).unwrap()).collect() };
        assert_eq!(kept(tmp.path()), ["one\n"], "as it was when opened");

        buffer.update(cx, |b, cx| b.edit([(0..3, "two")], None, cx));
        cx.run_until_parked();
        assert_eq!(kept(tmp.path()).len(), 1, "edits aren't versions until saved");
        project.update(cx, |p, cx| p.save_buffer(buffer.clone(), cx)).await.unwrap();
        cx.run_until_parked();
        assert_eq!(kept(tmp.path()), ["two\n", "one\n"]);

        cx.update(|_, cx| restore(&buffer, "one\n".into(), cx));
        assert_eq!(buffer.read_with(cx, |b, _| (b.text(), b.is_dirty())), ("one\n".to_string(), true), "back in the editor, unsaved");
    }

    #[test]
    fn says_when_a_version_was_kept() {
        use chrono::TimeZone as _;
        let now = chrono::Local.with_ymd_and_hms(2026, 3, 10, 12, 0, 0).unwrap();
        let at = |d: u32, h: u32| chrono::Local.with_ymd_and_hms(2026, 3, d, h, 5, 9).unwrap().timestamp_millis() as u64;
        assert_eq!(when(at(10, 9), now), "Today, 09:05:09");
        assert_eq!(when(at(9, 23), now), "Yesterday, 23:05");
        assert_eq!(when(at(2, 8), now), "Mar 2 2026, 08:05");
    }
}
