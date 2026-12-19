//! Layouts that follow what the user is doing.
//!
//! Debugging has a layout of its own: when a debug session starts, the docks are laid out
//! the way they were the last time one ended, and when it ends they go back to how they
//! were before it started. Whatever is changed while debugging is what the next session
//! gets: there is nothing to save or pick. `layout.json`'s `debug_layout` turns it off.
//!
//! Focus mode (View › Focus Mode) closes the docks, hides the panel buttons and centres
//! the editor, and puts everything back when it ends.

use super::*;
use std::time::Duration;

gpui::actions!(
    forge,
    [
        /// Closes the docks, hides the panel buttons and centres the editor; again to undo.
        ToggleFocusMode,
        /// Puts the panels back where Forge has them out of the box: every button shown, in
        /// its first order, no panels shown together, and the debugging layout forgotten.
        ResetLayout,
    ]
);

/// Where the debugging layout is remembered (global: every project shares it).
pub(super) const DEBUG_LAYOUT_KEY: &str = "forge-debug-layout";
/// The settings file of the Layout page.
pub(super) const SETTINGS_FILE: &str = "layout.json";
const DEBUG_LAYOUT_SETTING: &str = "debug_layout";
/// How long the docks have to stay put to count as the layout the user chose: what
/// starting a session opens (the Debug panel) happens within it.
const SETTLE: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Edit,
    Debug,
}

/// A workspace's layout mode, and the layouts it goes back to.
pub struct LayoutModes {
    mode: Mode,
    /// The docks as they last stayed for a moment (see [`SETTLE`]).
    settled: Option<DockLayout>,
    /// The layout from before debugging, to go back to.
    edit: Option<DockLayout>,
    /// In focus mode: the layout to go back to, and whether the editor was centred.
    focus: Option<(DockLayout, bool)>,
    settling: Option<gpui::Task<()>>,
}

impl LayoutModes {
    #[cfg(test)]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn in_focus(&self) -> bool {
        self.focus.is_some()
    }
}

/// Each workspace's modes.
#[derive(Default)]
struct Modes(std::collections::HashMap<gpui::EntityId, Entity<LayoutModes>>);
impl gpui::Global for Modes {}

pub fn modes_for(workspace: gpui::EntityId, cx: &App) -> Option<Entity<LayoutModes>> {
    cx.try_global::<Modes>().and_then(|m| m.0.get(&workspace).cloned())
}

pub fn init_modes(cx: &mut App) {
    register_settings(cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocusMode, window, cx| toggle_focus_mode(workspace, window, cx));
        workspace.register_action(|workspace, _: &ResetLayout, window, cx| reset_layout(workspace, window, cx));
    })
    .detach();
}

/// The Layout page of the Settings tab.
fn register_settings(cx: &mut App) {
    use forge_ui::settings_registry::{SettingsFile, SettingsPage, SettingsRegistry};
    let page = SettingsPage {
        id: "layout".into(),
        title: "Layout".into(),
        file: SettingsFile::Config(SETTINGS_FILE.into()),
        schema: serde_json::json!({ "properties": {
            DEBUG_LAYOUT_SETTING: {
                "type": "boolean",
                "title": "Debugging layout",
                "description": "Lay the panels out for debugging while a debug session runs, the way you left them last time, \
and put them back as they were when it ends."
            },
            (crate::window_colors::SETTING): crate::window_colors::setting_schema(),
        } }),
        keys: None,
        defaults: serde_json::json!({ DEBUG_LAYOUT_SETTING: true, (crate::window_colors::SETTING): "off" }),
        order: 15,
        actions: vec![],
        project_keys: None,
    };
    let registry = SettingsRegistry::global(cx);
    registry.update(cx, |registry, cx| registry.register(page, cx));
}

fn debug_layout_enabled() -> bool {
    let values = forge_ui::settings_registry::SettingsFile::Config(SETTINGS_FILE.into()).read();
    values.get(DEBUG_LAYOUT_SETTING).and_then(serde_json::Value::as_bool).unwrap_or(true)
}

/// Gives the workspace its modes: watches its docks (to know the layout the user chose) and
/// its debug sessions.
pub(super) fn install_modes(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) -> Entity<LayoutModes> {
    let modes = cx.new(|_| LayoutModes { mode: Mode::Edit, settled: None, edit: None, focus: None, settling: None });
    let workspace_id = cx.entity_id();
    cx.default_global::<Modes>().0.insert(workspace_id, modes.clone());
    cx.on_release(move |_, cx| {
        cx.default_global::<Modes>().0.remove(&workspace_id);
    })
    .detach();
    for dock in [workspace.left_dock().clone(), workspace.bottom_dock().clone(), workspace.right_dock().clone()] {
        let modes = modes.clone();
        cx.observe(&dock, move |workspace, _, cx| settle(workspace, &modes, cx)).detach();
    }
    settle(workspace, &modes, cx);
    let dap_store = workspace.project().read(cx).dap_store();
    let modes_for_debug = modes.clone();
    cx.observe_in(&dap_store, window, move |workspace, store, window, cx| {
        let debugging = store.read(cx).sessions().any(|s| !s.read(cx).is_terminated());
        let mode = if debugging { Mode::Debug } else { Mode::Edit };
        if modes_for_debug.read(cx).mode != mode && (mode == Mode::Edit || debug_layout_enabled()) {
            set_mode(workspace, &modes_for_debug, mode, window, cx);
        }
    })
    .detach();
    modes
}

/// Notes the docks' layout once they stay put for a moment.
fn settle(workspace: &Workspace, modes: &Entity<LayoutModes>, cx: &mut App) {
    let weak = workspace.weak_handle();
    modes.update(cx, |m, cx| {
        m.settling = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            cx.update(|cx| {
                let Some(workspace) = weak.upgrade() else { return };
                let layout = DockLayout::capture(workspace.read(cx), cx);
                this.update(cx, |m, _| m.settled = Some(layout)).ok();
            });
        }));
    });
}

/// Notes the docks' layout right away: one Forge just laid out is the chosen one.
fn settle_now(workspace: &Workspace, modes: &Entity<LayoutModes>, cx: &mut App) {
    let layout = DockLayout::capture(workspace, cx);
    modes.update(cx, |m, _| {
        m.settling = None;
        m.settled = Some(layout);
    });
}

/// The layout the user chose: the settled one (what a session's start just opened isn't
/// part of it), or the docks as they are when nothing settled yet.
fn chosen_layout(workspace: &Workspace, modes: &Entity<LayoutModes>, cx: &mut App) -> DockLayout {
    let settled = modes.update(cx, |m, _| {
        m.settling = None;
        m.settled.clone()
    });
    settled.unwrap_or_else(|| DockLayout::capture(workspace, cx))
}

/// Switches the workspace to `mode`: entering debugging keeps the current layout to go
/// back to and lays the docks out as the last session left them; leaving it remembers the
/// debugging layout and goes back.
pub fn set_mode(workspace: &mut Workspace, modes: &Entity<LayoutModes>, mode: Mode, window: &mut Window, cx: &mut Context<Workspace>) {
    if modes.read(cx).mode == mode {
        return;
    }
    // A session starting in focus mode: the panels it needs come first.
    if modes.read(cx).in_focus() {
        toggle_focus_mode(workspace, window, cx);
    }
    let chosen = chosen_layout(workspace, modes, cx);
    match mode {
        Mode::Debug => {
            modes.update(cx, |m, _| {
                m.mode = Mode::Debug;
                m.edit = Some(chosen);
            });
            if let Some(layout) = saved_debug_layout(cx) {
                layout.apply(workspace, window, cx);
            }
        }
        Mode::Edit => {
            save_debug_layout(&chosen, cx);
            let edit = modes.update(cx, |m, _| {
                m.mode = Mode::Edit;
                m.edit.take()
            });
            if let Some(layout) = edit {
                layout.apply(workspace, window, cx);
            }
        }
    }
    settle_now(workspace, modes, cx);
}

fn saved_debug_layout(cx: &App) -> Option<DockLayout> {
    let saved = db::kvp::KeyValueStore::global(cx).read_kvp(DEBUG_LAYOUT_KEY).ok().flatten()?;
    DockLayout::from_json(&saved)
}

fn save_debug_layout(layout: &DockLayout, cx: &App) {
    let kvp = db::kvp::KeyValueStore::global(cx);
    let value = layout.to_json();
    cx.background_spawn(async move { kvp.write_kvp(DEBUG_LAYOUT_KEY.to_string(), value).await.ok() }).detach();
}

/// View › Focus Mode: closes the docks, hides the panel buttons and centres the editor;
/// again, puts them back.
pub fn toggle_focus_mode(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(modes) = modes_for(cx.entity_id(), cx) else { return };
    let focus = modes.update(cx, |m, cx| {
        cx.notify();
        m.focus.take()
    });
    match focus {
        Some((layout, centered)) => {
            layout.apply(workspace, window, cx);
            if workspace.centered_layout != centered {
                workspace.toggle_centered_layout(&workspace::ToggleCenteredLayout, window, cx);
            }
        }
        None => {
            let layout = chosen_layout(workspace, &modes, cx);
            let centered = workspace.centered_layout;
            modes.update(cx, |m, cx| {
                m.focus = Some((layout, centered));
                cx.notify();
            });
            for dock in [workspace.left_dock().clone(), workspace.bottom_dock().clone(), workspace.right_dock().clone()] {
                dock.update(cx, |dock, cx| dock.set_open(false, window, cx));
            }
            if !centered {
                workspace.toggle_centered_layout(&workspace::ToggleCenteredLayout, window, cx);
            }
        }
    }
    settle_now(workspace, &modes, cx);
    cx.notify();
}

/// View › Reset Layout: every panel button shown, in its first order, nothing shown
/// together, the debugging layout forgotten and the open docks at their first sizes.
pub fn reset_layout(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    HiddenPanels::global(cx).update(cx, |h, cx| h.clear(cx));
    PanelOrder::global(cx).update(cx, |o, cx| o.clear(cx));
    PanelGroups::global(cx).update(cx, |g, cx| g.clear(cx));
    for dock in [workspace.left_dock().clone(), workspace.bottom_dock().clone(), workspace.right_dock().clone()] {
        dock.update(cx, |dock, cx| dock.set_panel_weights(Default::default(), cx));
    }
    let kvp = db::kvp::KeyValueStore::global(cx);
    cx.background_spawn(async move { kvp.delete_kvp(DEBUG_LAYOUT_KEY.to_string()).await.ok() }).detach();
    window.dispatch_action(Box::new(workspace::ResetOpenDocksSize), cx);
    cx.notify();
}
