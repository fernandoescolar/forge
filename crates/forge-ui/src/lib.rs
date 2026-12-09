//! UI pieces shared by Forge's crates: panel drag & drop and dock persistence.
//!
//! Dragging works with two payloads: [`DraggedPanel`] (any dock panel: from its status-bar
//! icon or from the header of Forge's own panels) and [`DraggedExtensionTab`] (an
//! extension panel inside an extension slot). Drop zones along the window edges are drawn
//! by `forge-native` while [`drag_in_progress`] is true.

pub mod agent_tools;
pub mod ide_tools;
pub mod dock_position;
pub mod pick;
pub mod process;
pub mod settings_registry;
pub mod worktree;

use gpui::{
    App, AppContext as _, Entity, Global, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    WeakEntity, Window, div,
};
use std::{sync::Arc, time::Duration};
use theme::ActiveTheme as _;
use ui::{Color, Icon, IconName, IconSize, Label, LabelCommon as _, LabelSize, Tooltip, h_flex};
use workspace::{
    Workspace,
    dock::{DockPosition, PanelHandle},
};

/// Whether the project's folders are on another machine, opened over SSH (File › Open
/// Remote…). Forge's own features that read the project from this machine's disk or run
/// tools on it here (the Solution Explorer's edits, `gh`, extensions…) are off for these
/// until they work through the remote server (`forge-host`); Zed's editor, language
/// servers, terminals, search, Git panel and debugger already do.
pub fn is_remote(project: &project::Project) -> bool {
    project.is_via_remote_server()
}

/// What showing a file in the system's file browser is called here.
pub fn reveal_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Reveal in Finder"
    } else if cfg!(windows) {
        "Reveal in File Explorer"
    } else {
        "Show in File Manager"
    }
}

/// Where a buffer's `file` is, on the machine its project's files are: this one's path for a
/// local project, the host's for a remote one (where `as_local` has none).
pub fn abs_path(file: &std::sync::Arc<dyn language::File>, cx: &gpui::App) -> Option<std::path::PathBuf> {
    let file = project::File::from_dyn(Some(file))?;
    Some(file.worktree.read(cx).absolutize(&file.path))
}

/// The message for a feature that is off in remote projects (see [`is_remote`]).
pub fn not_on_remote(feature: &str) -> String {
    format!("{feature} isn't available yet for folders opened on another machine.")
}

/// Shows [`not_on_remote`] for `feature` as an error notification.
pub fn show_not_on_remote(workspace: &mut Workspace, feature: &str, cx: &mut gpui::Context<Workspace>) {
    workspace.show_error(anyhow::anyhow!(not_on_remote(feature)), cx);
}

/// Sends `prompt` to the agent panel, connecting the default agent first if needed.
/// Lives here so any Forge crate can ask the agent without depending on forge-agents.
#[derive(Clone, PartialEq, serde::Deserialize, schemars::JsonSchema, gpui::Action)]
#[action(namespace = agents)]
#[serde(deny_unknown_fields)]
pub struct AskAgent {
    pub prompt: String,
}

/// Opens the three-pane merge editor (forge-git) on `path`, or on the active file, or lets
/// the user pick a conflicted file. Lives here so any Forge crate can open it.
#[derive(Clone, Default, PartialEq, serde::Deserialize, schemars::JsonSchema, gpui::Action)]
#[action(namespace = git)]
#[serde(deny_unknown_fields)]
pub struct OpenMergeEditor {
    #[serde(default)]
    pub path: Option<String>,
}

/// Opens the Settings tab on one of its pages (`ext:<extension id>` for an extension's).
/// Lives here so any Forge crate can link to its settings.
#[derive(Clone, Default, PartialEq, serde::Deserialize, schemars::JsonSchema, gpui::Action)]
#[action(namespace = forge)]
#[serde(deny_unknown_fields)]
pub struct OpenSettingsPage {
    pub page: String,
}

/// Icons extensions name that Zed no longer has (it drops icons nothing of its own uses):
/// Forge keeps their SVGs under `icons/`, served by forge-native's asset source.
const RETIRED_ICONS: &[(&str, &str)] = &[("database_zap", "icons/database_zap.svg")];

/// The SVG Forge keeps for an icon name Zed dropped.
pub fn retired_icon(name: &str) -> Option<&'static str> {
    RETIRED_ICONS.iter().find(|(n, _)| *n == name).map(|(_, path)| *path)
}

/// The icon an extension names: Zed's (`IconName`, in snake_case), one Forge keeps for a
/// name Zed dropped, or `fallback`.
pub fn named_icon(name: &str, fallback: IconName) -> Icon {
    use std::str::FromStr as _;
    match (IconName::from_str(name), retired_icon(name)) {
        (Ok(icon), _) => Icon::new(icon),
        (Err(_), Some(path)) => Icon::from_path(path),
        _ => Icon::new(fallback),
    }
}

/// Icons panels choose while running (an extension slot shows its first panel's), by
/// `Panel::persistent_name`.
static PANEL_ICONS: std::sync::Mutex<Vec<(&'static str, &'static str)>> = std::sync::Mutex::new(Vec::new());

/// Sets (or, with `None`, clears) the SVG [`panel_icon`] gives the panel `persistent_name`.
pub fn set_panel_icon(persistent_name: &'static str, path: Option<&'static str>) {
    let mut icons = PANEL_ICONS.lock().unwrap_or_else(|e| e.into_inner());
    icons.retain(|(name, _)| *name != persistent_name);
    if let Some(path) = path {
        icons.push((persistent_name, path));
    }
}

/// Forge's own icon for one of its panels (by `Panel::persistent_name`), an SVG under
/// `icons/` served by forge-native's asset source. Zed's panels keep Zed's icons.
pub fn panel_icon(persistent_name: &str) -> Option<&'static str> {
    if let Some((_, path)) = PANEL_ICONS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(name, _)| *name == persistent_name) {
        return Some(path);
    }
    Some(match persistent_name {
        "ForgeTestPanel" => "icons/forge_tests.svg",
        "ForgeThreadsPanel" => "icons/forge_agents.svg",
        "ForgeExtensionsPanel" => "icons/forge_extensions.svg",
        "ForgeOutputPanel" => "icons/forge_output.svg",
        "ForgeHistoryPanel" => "icons/forge_history.svg",
        "GitPanel" => "icons/forge_git.svg",
        "ForgeSolutionExplorer" => "icons/forge_solution.svg",
        _ => return None,
    })
}

/// The icon at the start of a panel's header, which doubles as its drag handle: the
/// panel's own icon when it has one (Forge's SVG, see [`panel_icon`], or `drag_icon`),
/// three dots otherwise.
pub fn panel_grip(id: &'static str, panel: Arc<dyn PanelHandle>, title: impl Into<SharedString>, drag_icon: Option<IconName>) -> impl IntoElement {
    let glyph = match (panel_icon(panel.persistent_name()), drag_icon) {
        (Some(path), _) => Icon::from_path(path).size(IconSize::Small).color(Color::Accent),
        (None, Some(icon)) => Icon::new(icon).size(IconSize::Small).color(Color::Accent),
        (None, None) => Icon::new(IconName::Ellipsis).size(IconSize::Small).color(Color::Muted),
    };
    div()
        .id(id)
        .flex_none()
        .cursor_grab()
        .tooltip(Tooltip::text("Drag to move this panel to another side"))
        .child(glyph)
        .on_drag(DraggedPanel { panel, title: title.into(), icon: drag_icon }, |d, _, _, cx| drag_preview(d.title.clone(), d.icon, cx))
}

/// The header of a Forge panel: its grip (see [`panel_grip`]) and title, things about it
/// next to the title ([`PanelHeader::meta`]) and its buttons at the end
/// ([`PanelHeader::action`]), with the same height and padding in every panel.
#[derive(IntoElement)]
pub struct PanelHeader {
    grip: gpui::AnyElement,
    title: SharedString,
    meta: Vec<gpui::AnyElement>,
    actions: Vec<gpui::AnyElement>,
}

pub fn panel_header(grip: impl IntoElement, title: impl Into<SharedString>) -> PanelHeader {
    PanelHeader { grip: grip.into_any_element(), title: title.into(), meta: Vec::new(), actions: Vec::new() }
}

impl PanelHeader {
    /// Shown after the title (a count, a branch, a picker).
    pub fn meta(mut self, element: impl IntoElement) -> Self {
        self.meta.push(element.into_any_element());
        self
    }

    /// A button at the end of the header.
    pub fn action(mut self, element: impl IntoElement) -> Self {
        self.actions.push(element.into_any_element());
        self
    }
}

impl gpui::RenderOnce for PanelHeader {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        h_flex()
            .justify_between()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(self.grip)
                    .child(Label::new(self.title).weight(gpui::FontWeight::BOLD).single_line())
                    .children(self.meta),
            )
            .child(h_flex().flex_none().gap_0p5().children(self.actions))
    }
}

/// A dock panel being dragged to another dock.
#[derive(Clone)]
pub struct DraggedPanel {
    pub panel: Arc<dyn PanelHandle>,
    pub title: SharedString,
    pub icon: Option<IconName>,
}

/// An extension panel (tab) being dragged between extension slots or to a window edge.
#[derive(Clone, Debug)]
pub struct DraggedExtensionTab {
    pub tab: String,
    pub title: SharedString,
    pub from_slot: usize,
}

/// The chip that follows the cursor while dragging.
pub struct DragPreview {
    title: SharedString,
    icon: Option<IconName>,
}

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(colors.border_focused)
            .bg(colors.elevated_surface_background)
            .shadow_md()
            .children(self.icon.map(|i| Icon::new(i).size(IconSize::Small).color(Color::Accent)))
            .child(Label::new(self.title.clone()).size(LabelSize::Small))
    }
}

#[derive(Default)]
struct DragState(bool);
impl Global for DragState {}

/// Builds the drag preview and marks a Forge drag as in progress (drop zones appear).
pub fn drag_preview(title: SharedString, icon: Option<IconName>, cx: &mut App) -> Entity<DragPreview> {
    cx.set_global(DragState(true));
    cx.new(|_| DragPreview { title, icon })
}

pub fn drag_in_progress(cx: &App) -> bool {
    cx.try_global::<DragState>().is_some_and(|s| s.0)
}

pub fn end_drag(cx: &mut App) {
    if drag_in_progress(cx) {
        cx.set_global(DragState(false));
        cx.refresh_windows();
    }
}

/// Moves `panel` to the dock at `position`, then opens that dock on it.
///
/// Zed's panels persist their dock in settings.json (written asynchronously) and Forge's
/// in the key-value store; either way the workspace re-docks the panel when it notices,
/// so this waits briefly for the panel to arrive before activating it.
pub fn move_panel(panel: Arc<dyn PanelHandle>, position: DockPosition, workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut App) {
    if !panel.position_is_valid(position, cx) {
        return;
    }
    if panel.position(window, cx) != position {
        panel.set_position(position, window, cx);
    }
    let name = panel.persistent_name();
    window
        .spawn(cx, async move |cx| {
            for _ in 0..60 {
                let opened = workspace
                    .update_in(cx, |ws, window, cx| {
                        let dock = ws.dock_at_position(position).clone();
                        let Some(ix) = dock.read(cx).panel_index_for_persistent_name(name, cx) else { return false };
                        dock.update(cx, |dock, cx| {
                            dock.activate_panel(ix, window, cx);
                            dock.set_open(true, window, cx);
                        });
                        true
                    })
                    .unwrap_or(true);
                if opened {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(50)).await;
            }
        })
        .detach();
}

/// "Left" / "Right" / "Bottom".
pub fn dock_label(position: DockPosition) -> &'static str {
    match position {
        DockPosition::Left => "Left",
        DockPosition::Right => "Right",
        DockPosition::Bottom => "Bottom",
    }
}

pub fn dock_name(position: DockPosition) -> &'static str {
    match position {
        DockPosition::Left => "left",
        DockPosition::Right => "right",
        DockPosition::Bottom => "bottom",
    }
}

/// A key binding whose keys may say `secondary-` (⌘ on macOS, Ctrl elsewhere): resolved for
/// the platform Forge runs on. `gpui::KeyBinding::new` panics on `secondary-`.
pub fn key_binding<A: gpui::Action>(keystrokes: &str, action: A, context: Option<&str>, cx: &App) -> gpui::KeyBinding {
    let context = context.map(|context| gpui::KeyBindingContextPredicate::parse(context).expect("a valid key context").into());
    gpui::KeyBinding::load(keystrokes, Box::new(action), context, false, None, cx).expect("valid keystrokes")
}

#[cfg(test)]
mod icon_tests {
    #[test]
    fn retired_icons_and_panel_icons() {
        assert_eq!(super::retired_icon("database_zap"), Some("icons/database_zap.svg"));
        assert_eq!(super::retired_icon("play_filled"), None);
        assert_eq!(super::panel_icon("SlotX"), None);
        super::set_panel_icon("SlotX", Some("icons/database_zap.svg"));
        assert_eq!(super::panel_icon("SlotX"), Some("icons/database_zap.svg"));
        super::set_panel_icon("SlotX", None);
        assert_eq!(super::panel_icon("SlotX"), None);
        assert_eq!(super::panel_icon("ForgeTestPanel"), Some("icons/forge_tests.svg"));
    }
}
