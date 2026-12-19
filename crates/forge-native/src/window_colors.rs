//! Window colours: each window's title bar and frame in a colour of its own, to tell windows
//! apart at a glance.
//!
//! `layout.json`'s `window_colors` (Settings › Layout) says how a window gets its colour:
//! `"off"` (the theme's, as without this feature), `"per_project"` (from the folders it has
//! open, so a project always gets the same one) or `"per_window"` (the next colour no open
//! window has). The colours go to Zed through `workspace::WindowChromeColorsHook`; the title
//! bar is a tint of the theme's, so its text stays readable, and the frame (drawn by Forge
//! on Linux only) is the colour itself.

use forge_ui::settings_registry::{SettingChanged, SettingsFile, SettingsRegistry};
use gpui::{AnyWindowHandle, App, Global, Window, WindowId, hsla};
use std::collections::HashMap;
use std::sync::Arc;
use theme::ActiveTheme as _;
use workspace::{MultiWorkspace, WindowChromeColors, WindowChromeColorsHook, Workspace};

/// The settings file the option lives in (the Layout page).
pub(crate) const SETTINGS_FILE: &str = "layout.json";
pub(crate) const SETTING: &str = "window_colors";

/// Hues (in turns) far enough apart to tell apart: blue, green, amber, magenta, cyan, red,
/// purple, lime.
const HUES: [f32; 8] = [0.58, 0.39, 0.10, 0.92, 0.51, 0.0, 0.75, 0.22];
/// How much of the colour the title bar takes over the theme's, active and inactive.
const TITLE_BAR_TINT: f32 = 0.28;
const INACTIVE_TINT: f32 = 0.14;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    #[default]
    Off,
    PerProject,
    PerWindow,
}

impl Mode {
    fn parse(value: Option<&serde_json::Value>) -> Self {
        match value.and_then(serde_json::Value::as_str) {
            Some("per_project") => Mode::PerProject,
            Some("per_window") => Mode::PerWindow,
            _ => Mode::Off,
        }
    }
}

/// The mode, the colour each window got for `per_window`, and the colour of the project each
/// window shows for `per_project` (indices into [`HUES`]).
///
/// Both are kept here rather than worked out when Zed asks: it asks while it draws the
/// window, when its workspaces can't be read.
#[derive(Default)]
struct WindowColors {
    mode: Mode,
    slots: HashMap<WindowId, usize>,
    project_slots: HashMap<WindowId, usize>,
}

impl Global for WindowColors {}

pub fn init(cx: &mut App) {
    let file = SettingsFile::Config(SETTINGS_FILE.into());
    let mode = Mode::parse(file.read().get(SETTING));
    cx.set_global(WindowColors { mode, ..Default::default() });
    cx.set_global(WindowChromeColorsHook(Arc::new(chrome_colors)));

    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else { return };
        let handle = window.window_handle();
        // Every window gets a slot when it opens, whatever the mode, so switching to
        // `per_window` later doesn't reshuffle them.
        assign_slot(handle.window_id(), cx);
        // Its folders change its project's colour.
        cx.observe(workspace.project(), move |_, _, cx| update_project_slot(handle, cx)).detach();
        cx.defer(move |cx| update_project_slot(handle, cx));
    })
    .detach();
    // So does switching to another of the window's workspaces.
    cx.observe_new(|_: &mut MultiWorkspace, window, cx| {
        let Some(window) = window else { return };
        let handle = window.window_handle();
        let entity = cx.entity();
        cx.defer(move |cx| {
            cx.observe(&entity, move |_, cx| update_project_slot(handle, cx)).detach();
        });
    })
    .detach();

    let registry = SettingsRegistry::global(cx);
    cx.subscribe(&registry, move |_, event: &SettingChanged, cx| {
        if event.file == file && event.path.first().map(String::as_str) == Some(SETTING) {
            cx.global_mut::<WindowColors>().mode = Mode::parse(event.value.as_ref());
            refresh_windows(cx);
        }
    })
    .detach();
}

/// The least used colour among the open windows (the first of them on a tie).
fn assign_slot(id: WindowId, cx: &mut App) {
    let open: Vec<WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
    let colors = cx.global_mut::<WindowColors>();
    colors.slots.retain(|window, _| open.contains(window) || *window == id);
    colors.project_slots.retain(|window, _| open.contains(window) || *window == id);
    if colors.slots.contains_key(&id) {
        return;
    }
    let mut uses = [0usize; HUES.len()];
    for &slot in colors.slots.values() {
        uses[slot] += 1;
    }
    let slot = (0..HUES.len()).min_by_key(|&slot| uses[slot]).unwrap_or(0);
    colors.slots.insert(id, slot);
}

/// Works out the colour of the folders the window's active workspace has open; none without
/// folders (the welcome page keeps the theme's). Redraws the window when it changed.
fn update_project_slot(handle: AnyWindowHandle, cx: &mut App) {
    let Some(multi_workspace) = handle.downcast::<MultiWorkspace>().and_then(|window| window.read(cx).ok()) else { return };
    let project = multi_workspace.workspace().read(cx).project().read(cx);
    let mut roots: Vec<String> = project.visible_worktrees(cx).map(|worktree| worktree.read(cx).abs_path().to_string_lossy().into_owned()).collect();
    roots.sort();
    let slot = (!roots.is_empty()).then(|| slot_for_key(&roots.join("\n")));
    let colors = cx.global_mut::<WindowColors>();
    let id = handle.window_id();
    let changed = match slot {
        Some(slot) => colors.project_slots.insert(id, slot) != Some(slot),
        None => colors.project_slots.remove(&id).is_some(),
    };
    if changed && colors.mode == Mode::PerProject {
        handle.update(cx, |_, window, _| window.refresh()).ok();
    }
}

fn refresh_windows(cx: &mut App) {
    for window in cx.windows() {
        window.update(cx, |_, window, _| window.refresh()).ok();
    }
}

/// The hook Zed asks when it draws a window's title bar and frame.
fn chrome_colors(window: &Window, cx: &App) -> Option<WindowChromeColors> {
    let colors = cx.try_global::<WindowColors>()?;
    let id = window.window_handle().window_id();
    let slot = match colors.mode {
        Mode::Off => return None,
        Mode::PerWindow => colors.slots.get(&id)?,
        Mode::PerProject => colors.project_slots.get(&id)?,
    };
    Some(chrome_for(*slot, cx))
}

/// FNV-1a, so a project keeps its colour across Forge's versions.
fn slot_for_key(key: &str) -> usize {
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3));
    (hash % HUES.len() as u64) as usize
}

fn chrome_for(slot: usize, cx: &App) -> WindowChromeColors {
    let theme = cx.theme();
    let lightness = if theme.appearance().is_light() { 0.48 } else { 0.58 };
    let accent = hsla(HUES[slot % HUES.len()], 0.65, lightness, 1.0);
    let theme_colors = theme.colors();
    WindowChromeColors {
        title_bar: theme_colors.title_bar_background.blend(accent.opacity(TITLE_BAR_TINT)),
        title_bar_inactive: theme_colors.title_bar_inactive_background.blend(accent.opacity(INACTIVE_TINT)),
        border: accent,
    }
}

/// So the Layout page can offer the option.
pub(crate) fn setting_schema() -> serde_json::Value {
    serde_json::json!({
        "title": "Window colours",
        "description": "Give each window's title bar and frame a colour of its own, to tell windows apart: \
from the folders it has open (a project always gets the same colour), or the next colour no open window has.",
        "enum": ["off", "per_project", "per_window"],
        "enumDescriptions": ["Off", "Per project", "Per window"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_mode() {
        assert_eq!(Mode::parse(None), Mode::Off);
        assert_eq!(Mode::parse(Some(&serde_json::json!("per_project"))), Mode::PerProject);
        assert_eq!(Mode::parse(Some(&serde_json::json!("per_window"))), Mode::PerWindow);
        assert_eq!(Mode::parse(Some(&serde_json::json!("rainbow"))), Mode::Off);
    }

    #[test]
    fn a_project_keeps_its_colour() {
        assert_eq!(slot_for_key("/home/me/api"), slot_for_key("/home/me/api"));
        assert!(slot_for_key("/home/me/api") < HUES.len());
        let slots: std::collections::HashSet<usize> = ["/a", "/b", "/c", "/d", "/e", "/f"].iter().map(|k| slot_for_key(k)).collect();
        assert!(slots.len() > 1);
    }
}
