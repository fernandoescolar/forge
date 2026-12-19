//! Run's tools for agents: `run_app`, `app_output` and `stop_app` drive the title bar's
//! Run as the user would (several targets at once, or a group of them), and `start_debugging` starts sessions through the launcher
//! registered here (run targets here, tests through the Tests panel).

use std::sync::Arc;

use forge_ui::ide_tools::{DebugWhat, IdeTool, ToolContext, ToolEffect, ToolReply, closed, ide_tools, str_arg, tail};
use gpui::{App, AsyncWindowContext, Entity};
use serde_json::{Value, json};

use crate::targets::RunTarget;
use crate::{RunController, State, Status};

/// Lines of output `app_output` quotes when not told.
const TAIL_LINES: usize = 80;

pub(crate) fn init(_: &mut App) {
    let tools = ide_tools();
    tools.register(IdeTool::new(
        "run_app",
        "Run the app",
        "Start a run target as the title bar's Run button does (.NET app or Aspire host, Cargo binary, Go main package, package.json \
script, Python program), in a terminal the user sees, or a group of them (`.forge/run.json`). Returns its first seconds of output; \
then use `app_output` and `stop_app`. Several targets can run at once: start each one with its own call.",
        json!({ "type": "object", "properties": { "target": { "type": "string", "description": "The target's or the group's name. Leave it out for what is selected in the title bar; a wrong name lists them." } } }),
        ToolEffect::RunsCode,
        |ide, args, mut cx| Box::pin(async move { run_app(ide, args, &mut cx).await }),
    ));
    tools.register(IdeTool::new(
        "app_output",
        "App output",
        "The latest output of what `run_app` (or the user's Run button) started, and whether it still runs. Without `target`, lists what runs and quotes the one that started last.",
        json!({ "type": "object", "properties": {
            "target": { "type": "string", "description": "The target's name, when several run (or to read one that ended)." },
            "lines": { "type": "integer", "minimum": 1, "description": "How many of the last lines (default 80)." }
        } }),
        ToolEffect::Reads,
        |ide, args, mut cx| Box::pin(async move { app_output(ide, args, &mut cx) }),
    ));
    tools.register(IdeTool::new(
        "stop_app",
        "Stop the app",
        "Stop what `run_app` (or the user's Run button) started: the one running, or with several, the one `target` names (\"all\" stops every one).",
        json!({ "type": "object", "properties": { "target": { "type": "string", "description": "The target's name, or \"all\". Needed when several run." } } }),
        ToolEffect::Reads,
        |ide, args, mut cx| Box::pin(async move { stop_app(ide, args, &mut cx) }),
    ));
    tools.set_debug_launcher(Arc::new(|ide, what, cx| match what {
        DebugWhat::Target(target) => start_target_session(ide, target, cx),
        DebugWhat::Tests { path, name } => forge_tests::agent_tools::start_test_session(ide, path.as_deref(), name.as_deref(), cx),
    }));
}

fn run_controller(ide: &ToolContext, cx: &mut AsyncWindowContext) -> Result<Entity<RunController>, String> {
    let workspace = ide.workspace.upgrade().ok_or_else(closed)?;
    cx.update(|_, cx| RunController::for_workspace(&workspace, cx)).ok().flatten().ok_or_else(|| "Run isn't set up for this window.".to_string())
}

/// What runs, for a reply: `api (.NET, running, http://localhost:5000), web (Node, starting)`.
fn running_list(controller: &RunController) -> String {
    let runs: Vec<String> = controller
        .executions()
        .iter()
        .map(|run| {
            let status = match run.status() {
                Status::Starting => "starting",
                Status::Running => "running",
                Status::Debugging => "in the debugger",
                Status::Stopping => "stopping",
            };
            match &run.url {
                Some(url) => format!("{} ({}, {status}, {url})", run.target.name, run.target.kind.label()),
                None => format!("{} ({}, {status})", run.target.name, run.target.kind.label()),
            }
        })
        .collect();
    runs.join(", ")
}

/// What the agent may name: the targets, then the groups.
fn names(controller: &RunController) -> String {
    let mut names: Vec<String> = controller.targets().iter().map(|t| format!("{} ({})", t.name, t.kind.label())).collect();
    names.extend(controller.groups().iter().map(|g| format!("{} (group)", g.name)));
    names.join(", ")
}

/// A target's output so far (its terminal), the last `lines`.
fn output_of(controller: &RunController, target: &RunTarget, lines: usize, cx: &App) -> Option<String> {
    Some(tail(&controller.terminal_of(target)?.read(cx).get_content(), lines))
}

/// What `run_app` starts.
enum Picked {
    Target(RunTarget),
    /// A group's name, and its targets.
    Group(String, Vec<RunTarget>),
}

/// Starts a run target or a group (the title bar's Run) and reports its first output.
async fn run_app(ide: ToolContext, args: Value, cx: &mut AsyncWindowContext) -> ToolReply {
    let controller = run_controller(&ide, cx)?;
    let wanted = str_arg(&args, "target");
    let picked = cx
        .update(|_, cx| {
            let c = controller.read(cx);
            if c.targets().is_empty() {
                return Err("Forge found nothing to run in this project.".to_string());
            }
            let group = match &wanted {
                Some(w) => c.groups().iter().find(|g| g.name.to_lowercase() == w.to_lowercase()).filter(|_| c.target_named(w).is_none()),
                None => c.selected_group(),
            };
            if let Some(group) = group {
                if let Some(problem) = c.group_problem(group) {
                    return Err(problem);
                }
                let members: Vec<RunTarget> = group.members.iter().filter_map(|m| c.target_named(&m.target)).cloned().collect();
                if members.iter().all(|t| c.execution_of(&t.id()).is_some()) {
                    return Err(format!("Every target of the group {} runs already: {}.", group.name, running_list(c)));
                }
                return Ok(Picked::Group(group.name.clone(), members));
            }
            let target = match &wanted {
                Some(w) => c.target_named(w).ok_or_else(|| format!("No run target or group is called that. They are: {}", names(c)))?,
                None => c.selected().or(c.targets().first()).ok_or("Forge found nothing to run in this project.")?,
            };
            if c.execution_of(&target.id()).is_some() {
                return Err(format!("{} runs already; `app_output` reads its output, `stop_app` stops it.", target.name));
            }
            Ok(Picked::Target(target.clone()))
        })
        .map_err(|_| closed())??;
    cx.update(|window, cx| {
        let controller = controller.clone();
        match &picked {
            Picked::Target(target) => {
                controller.update(cx, |c, cx| c.select(target.id(), cx));
                // As the Run action does: starting a task updates the workspace.
                window.defer(cx, move |window, cx| controller.update(cx, |c, cx| c.run(window, cx)));
            }
            Picked::Group(name, _) => {
                let name = name.clone();
                window.defer(cx, move |window, cx| controller.update(cx, |c, cx| c.run_group(&name, window, cx)));
            }
        }
    })
    .map_err(|_| closed())?;
    // Its first output: startup errors, the address it listens on…
    cx.background_executor().timer(std::time::Duration::from_secs(5)).await;
    let (name, targets) = match picked {
        Picked::Target(target) => (target.name.clone(), vec![target]),
        Picked::Group(name, members) => (format!("the group {name}"), members),
    };
    cx.update(|_, cx| {
        let c = controller.read(cx);
        let several = targets.len() > 1;
        let mut reply = format!("Started {name} in {} the user can see.", if several { "terminals" } else { "a terminal" });
        for target in &targets {
            let status = match c.execution_of(&target.id()) {
                Some(run) => match &run.url {
                    Some(url) => format!("It is running, at {url}."),
                    None => "It is running.".to_string(),
                },
                None => "It already ended (or hasn't started yet).".to_string(),
            };
            let lines = if several { 20 } else { 40 };
            reply.push_str(&format!("\n\n{} — {status} Output so far:\n{}", target.name, output_of(c, target, lines, cx).unwrap_or_default()));
        }
        reply.push_str("\n\n`app_output` reads more of the output, `stop_app` stops it.");
        reply
    })
    .map_err(|_| closed())
}

/// The output of a run target, while it runs or after.
fn app_output(ide: ToolContext, args: Value, cx: &mut AsyncWindowContext) -> ToolReply {
    let controller = run_controller(&ide, cx)?;
    let lines = args.get("lines").and_then(Value::as_u64).map(|l| l.clamp(1, 1000) as usize).unwrap_or(TAIL_LINES);
    let wanted = str_arg(&args, "target");
    cx.update(|_, cx| {
        let c = controller.read(cx);
        let running = running_list(c);
        let summary = if running.is_empty() { "Nothing is running.".to_string() } else { format!("Running: {running}.") };
        let target = match &wanted {
            Some(w) => Some(c.target_named(w).ok_or_else(|| format!("No run target is called that. {summary}"))?.clone()),
            None => c.executions().last().map(|run| run.target.clone()),
        };
        let (name, output) = match &target {
            Some(target) => (target.name.clone(), output_of(c, target, lines, cx)),
            // Nothing runs: what ended last.
            None => ("The last run".to_string(), c.terminal().map(|terminal| tail(&terminal.read(cx).get_content(), lines))),
        };
        let output = output.ok_or_else(|| match &target {
            Some(target) => format!("{} has no output yet. {summary}", target.name),
            None => "Nothing has run yet.".to_string(),
        })?;
        let state = match &target {
            Some(target) if c.execution_of(&target.id()).is_some() => "still runs",
            _ => "isn't running anymore",
        };
        Ok(format!("{summary}\n\n{name} {state}. Its output:\n{output}"))
    })
    .map_err(|_| closed())?
}

fn stop_app(ide: ToolContext, args: Value, cx: &mut AsyncWindowContext) -> ToolReply {
    let controller = run_controller(&ide, cx)?;
    let wanted = str_arg(&args, "target");
    cx.update(|_, cx| {
        let (running, list, state) = {
            let c = controller.read(cx);
            (c.executions().len(), running_list(c), c.state(cx))
        };
        if wanted.as_deref().is_some_and(|w| w.eq_ignore_ascii_case("all")) || (wanted.is_none() && running <= 1) {
            if state == State::Idle {
                return Ok("Nothing is running.".to_string());
            }
            controller.update(cx, |c, cx| c.stop_all(cx));
            return Ok(if running > 1 { format!("Stopping them all (Ctrl+C): {list}.") } else { "Stopping it (Ctrl+C).".to_string() });
        }
        let Some(wanted) = wanted else {
            return Err(format!("Several things run: {list}. Name the one to stop in `target`, or \"all\"."));
        };
        let id = {
            let c = controller.read(cx);
            let target = c.target_named(&wanted).ok_or_else(|| format!("No run target is called that. Running: {list}."))?;
            c.execution_of(&target.id()).map(|run| run.id).ok_or_else(|| format!("{} isn't running. Running: {list}.", target.name))?
        };
        controller.update(cx, |c, cx| c.stop_execution(id, cx));
        Ok(format!("Stopping {wanted} (Ctrl+C)."))
    })
    .map_err(|_| closed())?
}

/// Starts debugging a run target, as the title bar's Debug does.
fn start_target_session(ide: &ToolContext, target: Option<String>, cx: &mut AsyncWindowContext) -> Result<(), String> {
    let controller = run_controller(ide, cx)?;
    let wanted = target;
    let id = cx
        .update(|_, cx| {
            let c = controller.read(cx);
            let names = || c.targets().iter().map(|t| t.name.clone()).collect::<Vec<_>>().join(", ");
            let target = match &wanted {
                Some(w) => c.target_named(w).ok_or_else(|| format!("No run target is called that. The targets are: {}", names()))?,
                None => c.selected().or(c.targets().first()).ok_or("Forge found nothing to run in this project.")?,
            };
            if c.execution_of(&target.id()).is_some() {
                return Err(format!("{} runs already; stop it first with `stop_app`.", target.name));
            }
            Ok(target.id())
        })
        .map_err(|_| closed())??;
    cx.update(|window, cx| {
        controller.update(cx, |c, cx| c.select(id, cx));
        let controller = controller.clone();
        window.defer(cx, move |window, cx| controller.update(cx, |c, cx| c.debug(window, cx)));
    })
    .map_err(|_| closed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn registers_the_app_tools_and_the_debug_launcher(cx: &mut gpui::TestAppContext) {
        cx.update(init);
        assert_eq!(ide_tools().get("run_app").map(|t| t.effect), Some(ToolEffect::RunsCode));
        assert_eq!(ide_tools().get("stop_app").map(|t| t.effect), Some(ToolEffect::Reads));
        assert!(ide_tools().get("app_output").is_some() && ide_tools().debug_launcher().is_some());
    }
}
