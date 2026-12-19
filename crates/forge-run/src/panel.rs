//! The Running panel: everything Run and Debug started that still runs, one row each, with
//! where it stands, how long it has run, the address it listens on, and buttons to stop
//! it, restart it or restart it in the debugger. Clicking a row shows its terminal (or
//! the debugger). Below, the project's groups (`"groups"` in `.forge/run.json`), to start
//! one without selecting it in the title bar.

use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Action, App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, WeakEntity, Window, actions, div, px,
};
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonCommon as _, ButtonStyle, Clickable as _, Color, Disableable as _, Icon, IconButton, IconName, IconSize, Label, LabelCommon as _,
    LabelSize, Tooltip, h_flex, v_flex,
};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::controller::{Execution, Mode, RunController, RunId, Status, StopAll};
use crate::environments::Group;

actions!(running, [ToggleFocus]);

const PANEL_ICON: IconName = IconName::PlayOutlined;

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<RunningPanel>(window, cx);
        });
    })
    .detach();
}

pub struct RunningPanel {
    controller: Option<Entity<RunController>>,
    focus_handle: FocusHandle,
    position: DockPosition,
    /// Redraws the elapsed times while something runs.
    _tick: Task<()>,
    _subscription: Option<Subscription>,
}

/// What a row shows of a run.
struct Row {
    id: RunId,
    kind: &'static str,
    name: SharedString,
    group: Option<SharedString>,
    environment: Option<SharedString>,
    mode: Mode,
    status: Status,
    restarting: bool,
    elapsed: Duration,
    url: Option<String>,
    can_watch: bool,
}

impl Row {
    fn of(run: &Execution) -> Self {
        Self {
            id: run.id,
            kind: run.target.kind.label(),
            name: run.target.name.clone().into(),
            group: run.group.clone().map(Into::into),
            environment: run.environment.clone().map(Into::into),
            mode: run.mode,
            status: run.status(),
            restarting: run.is_restarting(),
            elapsed: run.started.elapsed(),
            url: run.url.clone(),
            can_watch: run.target.watch_task().is_some(),
        }
    }

    fn status_label(&self) -> &'static str {
        match self.status {
            _ if self.restarting => "Restarting…",
            Status::Starting => "Starting…",
            Status::Stopping => "Stopping…",
            Status::Debugging => "Debugging",
            Status::Running if self.mode == Mode::Watch => "Hot reload",
            Status::Running if self.mode == Mode::Debug => "Debugging",
            Status::Running => "Running",
        }
    }

    fn status_color(&self) -> Color {
        match self.status {
            Status::Starting | Status::Stopping => Color::Muted,
            _ if self.restarting => Color::Muted,
            Status::Debugging => Color::Accent,
            Status::Running if self.mode == Mode::Debug => Color::Accent,
            Status::Running if self.mode == Mode::Watch => Color::Warning,
            Status::Running => Color::Success,
        }
    }
}

/// `12s`, `3m 04s`, `1h 02m`.
pub(crate) fn elapsed_label(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// `localhost:5173`, for `http://localhost:5173/`.
pub(crate) fn url_label(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or(rest).to_string()
}

impl RunningPanel {
    pub fn new(workspace: &mut Workspace, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let controller = workspace.weak_handle().upgrade().and_then(|workspace| RunController::for_workspace(&workspace, cx));
        let subscription = controller.as_ref().map(|controller| cx.observe(controller, |_, _, cx| cx.notify()));
        let tick = cx.spawn(async move |this: WeakEntity<Self>, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update(cx, |this, cx| {
                    if this.controller.as_ref().is_some_and(|controller| !controller.read(cx).executions().is_empty()) {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        Self {
            controller,
            focus_handle: cx.focus_handle(),
            position: forge_ui::dock_position::load(<Self as Panel>::panel_key(), cx).unwrap_or(DockPosition::Bottom),
            _tick: tick,
            _subscription: subscription,
        }
    }

    fn with_controller(&self, cx: &mut Context<Self>, act: impl FnOnce(&mut RunController, &mut Context<RunController>)) {
        if let Some(controller) = &self.controller {
            controller.update(cx, act);
        }
    }

    fn render_row(&self, row: Row, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let id = row.id;
        let stopping = row.status == Status::Stopping;
        let debugging = row.mode == Mode::Debug;
        let status = row.status_label();
        let status_color = row.status_color();
        let buttons = h_flex()
            .flex_none()
            .gap_0p5()
            .when(!debugging, |el| {
                el.child(
                    IconButton::new(("running-debug", id as usize), IconName::Debug)
                        .icon_size(IconSize::Small)
                        .disabled(row.restarting)
                        .tooltip(Tooltip::text("Restart in the debugger"))
                        .on_click(cx.listener(move |this, _, _, cx| this.with_controller(cx, |c, cx| c.restart(id, Some(Mode::Debug), cx)))),
                )
            })
            .when(row.can_watch && row.mode == Mode::Run, |el| {
                el.child(
                    IconButton::new(("running-watch", id as usize), IconName::Flame)
                        .icon_size(IconSize::Small)
                        .disabled(row.restarting)
                        .tooltip(Tooltip::text("Restart with hot reload (dotnet watch)"))
                        .on_click(cx.listener(move |this, _, _, cx| this.with_controller(cx, |c, cx| c.restart(id, Some(Mode::Watch), cx)))),
                )
            })
            .child(
                IconButton::new(("running-restart", id as usize), IconName::RotateCw)
                    .icon_size(IconSize::Small)
                    .disabled(row.restarting)
                    .tooltip(Tooltip::text("Restart"))
                    .on_click(cx.listener(move |this, _, _, cx| this.with_controller(cx, |c, cx| c.restart(id, None, cx)))),
            )
            .child(
                IconButton::new(("running-stop", id as usize), IconName::Stop)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Error)
                    .tooltip(Tooltip::text(if stopping { "Stop now (it is shutting down; this kills it)" } else { "Stop" }))
                    .on_click(cx.listener(move |this, _, _, cx| this.with_controller(cx, |c, cx| c.stop_execution(id, cx)))),
            );
        h_flex()
            .id(("running-row", id as usize))
            .w_full()
            .h(px(28.))
            .px_2()
            .gap_2()
            .cursor_pointer()
            .hover(|el| el.bg(colors.element_hover))
            .tooltip(Tooltip::text(if row.status == Status::Debugging || row.mode == Mode::Debug && row.status != Status::Running { "Show the debugger" } else { "Show its terminal" }))
            .on_click(cx.listener(move |this, _, window, cx| {
                let Some(controller) = this.controller.clone() else { return };
                // Showing a terminal updates the workspace, which may be what handles this click.
                window.defer(cx, move |window, cx| controller.update(cx, |c, cx| c.reveal(id, window, cx)));
            }))
            .child(Icon::new(IconName::Circle).size(IconSize::XSmall).color(status_color))
            .child(Label::new(row.kind).size(LabelSize::XSmall).color(Color::Muted))
            .child(div().min_w_0().child(Label::new(row.name).size(LabelSize::Small).single_line().truncate()))
            .children(row.environment.map(|environment| Label::new(format!("· {environment}")).size(LabelSize::XSmall).color(Color::Accent)))
            .child(Label::new(status).size(LabelSize::XSmall).color(status_color))
            .children(row.url.map(|url| {
                let label = url_label(&url);
                // Its own click, not the row's.
                div().on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(
                    Button::new(("running-url", id as usize), label)
                        .style(ButtonStyle::Subtle)
                        .label_size(LabelSize::XSmall)
                        .color(Color::Accent)
                        .tooltip(Tooltip::text(format!("Open {url}")))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            cx.open_url(&url)
                        }),
                )
            }))
            .child(div().flex_1())
            .child(Label::new(elapsed_label(row.elapsed)).size(LabelSize::XSmall).color(Color::Muted))
            .child(div().on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(buttons))
    }

    fn render_group(&self, ix: usize, group: &Group, problem: Option<String>, running: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let name = group.name.clone();
        let members = group.members.iter().map(|member| member.target.as_str()).collect::<Vec<_>>().join(", ");
        let all_running = running >= group.members.len() && !group.members.is_empty();
        let detail = match &problem {
            Some(problem) => problem.clone(),
            None if running > 0 => format!("{running} of {} running · {members}", group.members.len()),
            None => members,
        };
        h_flex()
            .id(("running-group", ix))
            .w_full()
            .h(px(26.))
            .px_2()
            .gap_2()
            .hover(|el| el.bg(colors.element_hover))
            .child(
                IconButton::new(("running-group-run", ix), IconName::PlayFilled)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Success)
                    .disabled(problem.is_some() || all_running)
                    .tooltip(Tooltip::text(format!("Run “{name}”")))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let Some(controller) = this.controller.clone() else { return };
                        let name = name.clone();
                        window.defer(cx, move |window, cx| controller.update(cx, |c, cx| c.run_group(&name, window, cx)));
                    })),
            )
            .child(Label::new(group.name.clone()).size(LabelSize::Small).single_line())
            .when(problem.is_some(), |el| el.child(Icon::new(IconName::Warning).size(IconSize::XSmall).color(Color::Warning)))
            .child(div().flex_1().min_w_0().child(Label::new(detail.clone()).size(LabelSize::XSmall).color(Color::Muted).single_line().truncate()))
            .tooltip(Tooltip::text(detail))
    }
}

impl Render for RunningPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        // Each group with what is wrong with it, if anything, and how many of its targets run.
        type GroupRow = (Group, Option<String>, usize);
        let (rows, groups, has_targets): (Vec<Row>, Vec<GroupRow>, bool) = match &self.controller {
            Some(controller) => {
                let c = controller.read(cx);
                let rows = c.executions().iter().map(Row::of).collect();
                let groups = c
                    .groups()
                    .iter()
                    .map(|group| {
                        let running = group.members.iter().filter_map(|member| c.target_named(&member.target)).filter(|target| c.execution_of(&target.id()).is_some()).count();
                        (group.clone(), c.group_problem(group), running)
                    })
                    .collect();
                (rows, groups, !c.targets().is_empty())
            }
            None => (Vec::new(), Vec::new(), false),
        };
        let count = rows.len();
        let section = |title: &'static str| div().px_2().pt_2().pb_0p5().child(Label::new(title).size(LabelSize::XSmall).color(Color::Muted));

        let mut list = v_flex().w_full();
        // Runs of a group together, under its name, in the order they started.
        let mut seen: Vec<Option<SharedString>> = Vec::new();
        for row in &rows {
            if !seen.contains(&row.group) {
                seen.push(row.group.clone());
            }
        }
        let grouped = seen.iter().any(Option::is_some);
        let mut rows: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
        for group in seen {
            if grouped {
                list = list.child(div().px_2().pt_2().pb_0p5().child(
                    Label::new(group.clone().unwrap_or_else(|| "On their own".into())).size(LabelSize::XSmall).color(Color::Muted),
                ));
            }
            for slot in rows.iter_mut().filter(|slot| slot.as_ref().is_some_and(|row| row.group == group)) {
                if let Some(row) = slot.take() {
                    list = list.child(self.render_row(row, cx));
                }
            }
        }
        if count == 0 {
            let hint = if has_targets {
                "Nothing is running. Run and Debug, in the title bar, start what is selected there; more than one thing can run at once."
            } else {
                "Nothing is running, and Forge found nothing to run in this project."
            };
            list = list.child(div().p_3().child(Label::new(hint).size(LabelSize::Small).color(Color::Muted)));
        }
        if !groups.is_empty() {
            list = list.child(section("Groups"));
            for (ix, (group, problem, running)) in groups.iter().enumerate() {
                list = list.child(self.render_group(ix, group, problem.clone(), *running, cx));
            }
        } else if has_targets {
            list = list.child(
                h_flex().px_2().pt_1().gap_2().child(Label::new("To start several targets together, name them as a group.").size(LabelSize::XSmall).color(Color::Muted)).child(
                    Button::new("running-edit-groups", "Edit run.json")
                        .style(ButtonStyle::Subtle)
                        .label_size(LabelSize::XSmall)
                        .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::environment_ui::EditRunEnvironments), cx)),
                ),
            );
        }

        let header = forge_ui::panel_header(forge_ui::panel_grip("running-grip", Arc::new(cx.entity()), "Running", Some(PANEL_ICON)), "Running")
            .when(count > 0, |header| header.meta(Label::new(format!("{count}")).size(LabelSize::XSmall).color(Color::Muted)))
            .action(
                IconButton::new("running-stop-all", IconName::Stop)
                    .icon_color(if count > 0 { Color::Error } else { Color::Muted })
                    .disabled(count == 0)
                    .tooltip(Tooltip::for_action_title("Stop all", &StopAll))
                    .on_click(cx.listener(|this, _, _, cx| this.with_controller(cx, |c, cx| c.stop_all(cx)))),
            );
        v_flex()
            .key_context("ForgeRunning")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(colors.panel_background)
            .child(header)
            .child(div().id("running-list").flex_1().min_h_0().overflow_y_scroll().py_1().child(list))
    }
}

impl Focusable for RunningPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for RunningPanel {}

impl Panel for RunningPanel {
    fn persistent_name() -> &'static str {
        "ForgeRunningPanel"
    }
    fn panel_key() -> &'static str {
        "ForgeRunningPanel"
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
        // Docks re-check panel positions when settings change; poke the store so the
        // workspace moves the panel now (see AgentPanel::set_position).
        gpui::BorrowAppContext::update_global::<settings::SettingsStore, _>(cx, |_, _| {});
        cx.notify();
    }
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(220.)
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(PANEL_ICON)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Running")
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }
    fn activation_priority(&self) -> u32 {
        // Forge panels use 10–19; Zed's use 1–7 and extension slots 8 and 20+.
        18
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_times_and_addresses() {
        assert_eq!(elapsed_label(Duration::from_secs(12)), "12s");
        assert_eq!(elapsed_label(Duration::from_secs(184)), "3m 04s");
        assert_eq!(elapsed_label(Duration::from_secs(3725)), "1h 02m");
        assert_eq!(url_label("http://localhost:5173/"), "localhost:5173");
        assert_eq!(url_label("https://localhost:17043/login?t=3f2a"), "localhost:17043");
    }
}
