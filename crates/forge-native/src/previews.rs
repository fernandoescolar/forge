//! Zed's table preview for CSV, TSV and JSON Lines files (`tabular_data_preview`): the
//! editor's context menu offers it next to Zed's own *Open Markdown Preview* and *Open SVG
//! Preview*, and Ctrl+Shift+V (⌘⇧V) opens it as Zed's keymap says. Zed shows it from a
//! toolbar button Forge doesn't have.

use std::sync::Arc;

use editor::EditorContextMenuExtension;
use gpui::{App, Window};
use workspace::MultiWorkspace;

pub fn init(cx: &mut App) {
    // The hook holds one function: keep what was there (forge-languages' entries) after ours.
    let earlier = cx.try_global::<EditorContextMenuExtension>().cloned();
    cx.set_global(EditorContextMenuExtension(Arc::new(move |mut menu, window, cx| {
        if active_editor_is_tabular(window, cx) {
            menu = menu.action("Open Table Preview", Box::new(tabular_data_preview::OpenPreview));
        }
        match &earlier {
            Some(earlier) => (earlier.0)(menu, window, cx),
            None => menu,
        }
    })));
}

/// File extensions the table preview reads (`tabular_data_preview`'s formats).
const TABULAR_EXTENSIONS: &[&str] = &["csv", "tsv", "psv", "ssv", "jsonl", "ndjson"];

/// Whether the window's active item is on a file the table preview reads. The context menu
/// opens on the focused editor, which is the active item. The hook runs while that editor
/// is being updated, so it can't be read: the project's active entry (the active item's
/// file, which the workspace keeps) says which file it is.
fn active_editor_is_tabular(window: &Window, cx: &App) -> bool {
    let Some(Some(root)) = window.root::<MultiWorkspace>() else { return false };
    let workspace = root.read(cx).workspace().read(cx);
    let project = workspace.project().read(cx);
    let Some(path) = project.active_entry().and_then(|entry| project.path_for_entry(entry, cx)) else { return false };
    let extension = path.path.extension().unwrap_or_default();
    TABULAR_EXTENSIONS.iter().any(|known| known.eq_ignore_ascii_case(extension))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The context menu offers the table preview on a CSV file, not on others, and still runs
    /// the function the hook had before.
    #[gpui::test]
    async fn the_table_preview_is_offered_for_csv_files(cx: &mut TestAppContext) {
        let params = cx.update(workspace::AppState::test);
        let earlier_calls = Arc::new(AtomicUsize::new(0));
        cx.update(|cx| {
            theme_settings::init(::theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            let earlier_calls = earlier_calls.clone();
            cx.set_global(EditorContextMenuExtension(Arc::new(move |menu, _, _| {
                earlier_calls.fetch_add(1, Ordering::SeqCst);
                menu
            })));
            init(cx);
        });
        params.fs.as_fake().insert_tree("/root", json!({ "a.csv": "a,b\n1,2\n", "a.txt": "one\n" })).await;
        let project = project::Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = VisualTestContext::from_window(window.into(), cx).into_mut();
        let worktree = workspace.read_with(cx, |ws, cx| ws.project().read(cx).worktrees(cx).next().unwrap().read(cx).id());

        for (file, tabular) in [("a.csv", true), ("a.txt", false)] {
            workspace.update_in(cx, |ws, window, cx| ws.open_path((worktree, util::rel_path::rel_path(file)), None, true, window, cx)).await.unwrap();
            cx.run_until_parked();
            assert_eq!(cx.update(|window, cx| active_editor_is_tabular(window, cx)), tabular, "{file}");
        }

        // Zed builds the menu inside the active editor's update: the hook must not read it.
        let editor = workspace.read_with(cx, |ws, cx| ws.active_item(cx).and_then(|item| item.act_as::<editor::Editor>(cx)).unwrap());
        editor.update_in(cx, |_, window, cx| {
            let extension = cx.global::<EditorContextMenuExtension>().clone();
            ui::ContextMenu::build(window, cx, |menu, window, cx| (extension.0)(menu, window, cx));
        });
        assert_eq!(earlier_calls.load(Ordering::SeqCst), 1, "the earlier entries are still added");
    }
}
