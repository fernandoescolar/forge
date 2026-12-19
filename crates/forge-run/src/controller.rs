//! Per-workspace run state behind the title bar's run controls and the Running panel: what
//! is selected (a target, or a group of them), and everything Run and Debug started that
//! still runs, each in a terminal of its own or under the debugger.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dap::adapters::DebugAdapterName;
use db::kvp::KeyValueStore;
use forge_languages::active_build::ActiveBuild;
use forge_tests::TestPanel;
use gpui::TaskExt as _;
use futures::StreamExt as _;
use gpui::{AnyWindowHandle, App, AppContext as _, Context, Entity, EntityId, Global, SharedString, Subscription, Task, WeakEntity, Window, actions};
use project::Project;
use project::debugger::dap_store::{DapStore, DapStoreEvent};
use dap::client::SessionId;
use project::debugger::session::{OutputToken, Session};
use task::{SaveStrategy, TaskContext, TaskId};
use terminal::{TaskStatus, Terminal};
use terminal_view::{TerminalView, terminal_panel::TerminalPanel};
use anyhow::Context as _;
use util::ResultExt as _;
use workspace::Workspace;

use crate::aspire::{self, Notification};
use crate::environments::{self, Group, Prepared, RunConfig};
use crate::targets::{self, Kind, RunTarget};

/// How long Stop waits after Ctrl+C before it kills what still runs. An Aspire app host
/// takes a while to stop its resources (some 20 s for a few containers); a second Stop
/// doesn't wait.
const STOP_GRACE: Duration = Duration::from_secs(30);

/// How long a project Aspire asked for may take to reach the debugger (it builds first).
const ASPIRE_START_TIMEOUT: Duration = Duration::from_secs(180);

/// How long a debug session may take to show up after it was asked for (it is created
/// before anything builds): one that hasn't by then isn't coming.
const DEBUG_START_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a run's output is watched for the address it listens on.
const URL_WATCH: Duration = Duration::from_secs(180);

/// How many ended runs keep their terminal within reach (for `app_output` and the Output panel).
const FINISHED_KEPT: usize = 8;

actions!(run, [
    Run,
    Debug,
    /// Stops what is selected in the run menu if it runs, or else what started last.
    Stop,
    /// Stops everything Run and Debug started.
    StopAll,
    /// Runs the selected .NET app with hot reload (`dotnet watch`).
    Watch,
    /// Opens the dashboard of the running Aspire app host.
    OpenDashboard
]);

/// The controller of each workspace, so actions, title bar and status bar share one.
#[derive(Default)]
struct Controllers(HashMap<EntityId, WeakEntity<RunController>>);
impl Global for Controllers {}

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let handle = window.map(|window| window.window_handle());
        let controller = cx.new(|cx| RunController::new(workspace, handle, cx));
        let id = cx.entity_id();
        cx.default_global::<Controllers>().0.insert(id, controller.downgrade());
        let (run, debug, stop, stop_all, watch, dashboard) = (controller.clone(), controller.clone(), controller.clone(), controller.clone(), controller.clone(), controller);
        workspace.register_action(move |_, _: &OpenDashboard, _, cx| {
            if let Some(url) = dashboard.read(cx).dashboard_url() {
                cx.open_url(url);
            }
        });
        workspace.register_action(move |_, _: &Watch, window, cx| {
            let watch = watch.clone();
            window.defer(cx, move |window, cx| watch.update(cx, |c, cx| c.watch(window, cx)));
        });
        // Actions run while the workspace is being updated, and running a target updates it
        // (to schedule the task, focus a panel or start a debug session): run right after.
        workspace.register_action(move |_, _: &Run, window, cx| {
            let run = run.clone();
            window.defer(cx, move |window, cx| run.update(cx, |c, cx| c.run(window, cx)));
        });
        workspace.register_action(move |_, _: &Debug, window, cx| {
            let debug = debug.clone();
            window.defer(cx, move |window, cx| debug.update(cx, |c, cx| c.debug(window, cx)));
        });
        workspace.register_action(move |_, _: &Stop, _, cx| stop.update(cx, |c, cx| c.stop(cx)));
        workspace.register_action(move |_, _: &StopAll, _, cx| stop_all.update(cx, |c, cx| c.stop_all(cx)));
    })
    .detach();
}

/// What the workspace is doing, all runs taken together.
#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Idle,
    /// Something is starting or running in a terminal.
    Running,
    /// Running a test project from the Tests panel.
    Testing,
    Debugging,
}

/// One run, among those of a workspace.
pub type RunId = u64;

/// How a target was started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Run,
    /// With hot reload (`dotnet watch`).
    Watch,
    Debug,
}

/// Where a run stands, for whoever lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Asked for; its terminal or debug session isn't there yet.
    Starting,
    Running,
    Debugging,
    /// Stop was sent; it is shutting down.
    Stopping,
}

/// What a run lives in.
enum Process {
    /// A terminal, once the task shows up in one.
    Terminal(Option<WeakEntity<Terminal>>),
    /// A debug session, once the debugger has made it.
    Debugger(Option<SessionId>),
}

/// What to start, and how.
#[derive(Clone)]
struct Launch {
    target: RunTarget,
    mode: Mode,
    /// The group it runs as part of.
    group: Option<String>,
    /// The environment to run it in instead of the one chosen in the run menu
    /// (`Some(None)`: none at all).
    environment: Option<Option<String>>,
}

/// A target that Run or Debug started and that still runs.
pub struct Execution {
    pub id: RunId,
    pub target: RunTarget,
    pub mode: Mode,
    /// The group it was started as part of.
    pub group: Option<String>,
    /// The run environment it got.
    pub environment: Option<String>,
    pub started: Instant,
    /// The address it says it listens on (an Aspire app host's dashboard link), once it
    /// prints one.
    pub url: Option<String>,
    launch: Launch,
    /// The label of its debug session, which ties the two.
    label: SharedString,
    process: Process,
    /// Stop sent Ctrl+C and waits for it to end; a second Stop kills it.
    stopping: bool,
    /// Start it again, this way, once it has ended.
    restart: Option<Mode>,
    _watch: Option<Task<()>>,
    _output_watch: Option<Task<()>>,
}

impl Execution {
    /// The terminal it runs in, once there is one.
    pub fn terminal(&self) -> Option<Entity<Terminal>> {
        match &self.process {
            Process::Terminal(terminal) => terminal.as_ref()?.upgrade(),
            Process::Debugger(_) => None,
        }
    }

    /// Its debug session, when it runs under the debugger.
    pub fn session(&self) -> Option<SessionId> {
        match &self.process {
            Process::Debugger(session) => *session,
            Process::Terminal(_) => None,
        }
    }

    pub fn status(&self) -> Status {
        match &self.process {
            _ if self.stopping => Status::Stopping,
            Process::Terminal(None) | Process::Debugger(None) => Status::Starting,
            Process::Terminal(Some(_)) => Status::Running,
            Process::Debugger(Some(_)) => Status::Debugging,
        }
    }

    /// It will start again once it has stopped.
    pub fn is_restarting(&self) -> bool {
        self.restart.is_some()
    }
}

pub struct RunController {
    workspace: WeakEntity<Workspace>,
    /// The workspace's window: a run that restarts starts again in it.
    window: Option<AnyWindowHandle>,
    project: Entity<Project>,
    targets: Vec<RunTarget>,
    /// The groups of `.forge/run.json`.
    groups: Vec<Group>,
    /// The id of the selected target or group.
    selected: Option<String>,
    /// What runs, in the order it started.
    runs: Vec<Execution>,
    next_run: RunId,
    /// The terminals of the last runs that ended, newest last, by target id and name.
    finished: Vec<(String, SharedString, WeakEntity<Terminal>)>,
    /// Groups still starting their targets (a target may wait for the one before it).
    group_starts: HashMap<String, Task<()>>,
    /// The Aspire app host being debugged, whose projects run under the debugger.
    aspire: Option<AspireDebug>,
    discovery: Option<Task<()>>,
    /// The project's run environments (`.forge/run.json`), and why they couldn't be read.
    config: RunConfig,
    config_error: Option<String>,
    /// The environment chosen in the run menu: `Some(None)` is "no environment" on purpose;
    /// `None`, nothing chosen yet (the files' default applies).
    environment: Option<Option<String>>,
    _subscriptions: Vec<Subscription>,
}

impl RunController {
    /// The terminal of the run that started last (or that ended last, while it is open).
    pub fn terminal(&self) -> Option<Entity<Terminal>> {
        self.runs.iter().rev().find_map(Execution::terminal).or_else(|| self.finished.iter().rev().find_map(|(_, _, terminal)| terminal.upgrade()))
    }

    /// The terminals of what runs, with their targets' names; when nothing runs, the one
    /// of the run that ended last.
    pub fn terminals(&self) -> Vec<(SharedString, Entity<Terminal>)> {
        let running: Vec<_> = self.runs.iter().filter_map(|run| Some((SharedString::from(run.target.name.clone()), run.terminal()?))).collect();
        if !running.is_empty() || !self.runs.is_empty() {
            return running;
        }
        self.finished.iter().rev().find_map(|(_, name, terminal)| Some(vec![(name.clone(), terminal.upgrade()?)])).unwrap_or_default()
    }

    /// The terminal `target` runs in, or ran in last.
    pub fn terminal_of(&self, target: &RunTarget) -> Option<Entity<Terminal>> {
        let id = target.id();
        self.execution_of(&id).and_then(Execution::terminal).or_else(|| self.finished.iter().rev().find(|(target, _, _)| *target == id).and_then(|(_, _, terminal)| terminal.upgrade()))
    }

    /// The controller of `workspace`, once it has been set up.
    pub fn for_workspace(workspace: &Entity<Workspace>, cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<Controllers>()?.0.get(&workspace.entity_id())?.upgrade()
    }

    fn new(workspace: &Workspace, window: Option<AnyWindowHandle>, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let mut subscriptions = vec![cx.subscribe(&project, |this, _, event, cx| match event {
            project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_) => this.discover(cx),
            project::Event::WorktreeUpdatedEntries(_, entries) => {
                let manifests = entries.iter().any(|(path, _, _)| {
                    let file_name = path.file_name().unwrap_or_default();
                    matches!(path.extension(), Some("csproj" | "go" | "py"))
                        || matches!(file_name, "Cargo.toml" | "package.json" | "pyproject.toml" | "setup.py" | "setup.cfg" | "requirements.txt" | "launchSettings.json" | "apphost.cs" | "aspire.config.json")
                        // A file-based app's profiles, or one already found (its directives may change).
                        || file_name.ends_with(".run.json")
                        || (file_name == "settings.json" && path.parent().is_some_and(|p| p.file_name() == Some(".aspire")))
                        || this.targets.iter().any(|t| t.is_file_based() && t.manifest.ends_with(path.as_std_path()))
                });
                let run_files = entries.iter().any(|(path, _, _)| [environments::FILE, environments::USER_FILE].iter().any(|f| path.as_std_path() == Path::new(f)));
                if manifests || run_files {
                    this.discover(cx);
                }
            }
            _ => {}
        })];
        // Debug sessions starting and ending change what runs, and what the run controls show.
        let dap_store = project.read(cx).dap_store();
        subscriptions.push(cx.observe(&dap_store, |this, _, cx| {
            this.sync_debug(cx);
            cx.notify();
        }));
        subscriptions.push(cx.subscribe(&dap_store, |this, store, event, cx| match event {
            DapStoreEvent::DebugClientStarted(id) => {
                this.aspire_session_started(*id, &store, cx);
                this.sync_debug(cx);
            }
            DapStoreEvent::DebugClientShutdown(id) => {
                this.aspire_session_ended(*id);
                this.sync_debug(cx);
            }
            _ => {}
        }));
        let mut this = Self {
            workspace: workspace.weak_handle(),
            window,
            project,
            targets: Vec::new(),
            groups: Vec::new(),
            selected: None,
            runs: Vec::new(),
            next_run: 0,
            finished: Vec::new(),
            group_starts: HashMap::default(),
            aspire: None,
            discovery: None,
            config: RunConfig::default(),
            config_error: None,
            environment: None,
            _subscriptions: subscriptions,
        };
        this.discover(cx);
        this
    }

    pub fn targets(&self) -> &[RunTarget] {
        &self.targets
    }

    /// The groups of targets that run together (`"groups"` in `.forge/run.json`).
    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    /// The group selected in the run menu, if it is one that is.
    pub fn selected_group(&self) -> Option<&Group> {
        let selected = self.selected.as_deref()?;
        self.groups.iter().find(|group| group.id() == selected)
    }

    /// The target selected in the run menu (the first one until one is chosen); none
    /// while a group is selected.
    pub fn selected(&self) -> Option<&RunTarget> {
        if self.selected_group().is_some() {
            return None;
        }
        let selected = self.selected.as_deref();
        self.targets.iter().find(|t| Some(t.id().as_str()) == selected).or_else(|| self.targets.first())
    }

    /// The target a group (or an agent) names: by its name in the run menu, or its id.
    pub fn target_named(&self, name: &str) -> Option<&RunTarget> {
        let lower = name.to_lowercase();
        self.targets
            .iter()
            .find(|t| t.name == name)
            .or_else(|| self.targets.iter().find(|t| t.id() == name))
            .or_else(|| self.targets.iter().find(|t| t.name.to_lowercase() == lower || t.id().to_lowercase() == lower))
    }

    /// The dashboard of an Aspire app host that is running, once it is up.
    pub fn dashboard_url(&self) -> Option<&str> {
        self.runs.iter().filter(|run| run.target.kind == Kind::Aspire).find_map(|run| run.url.as_deref())
    }

    /// Selects a target or a group, by its id.
    pub fn select(&mut self, id: String, cx: &mut Context<Self>) {
        if let Some(key) = self.selection_key(cx) {
            let kvp = KeyValueStore::global(cx);
            let value = id.clone();
            cx.background_spawn(async move { kvp.write_kvp(key, value).await.log_err() }).detach();
        }
        self.selected = Some(id);
        cx.notify();
    }

    /// What runs, in the order it started.
    pub fn executions(&self) -> &[Execution] {
        &self.runs
    }

    /// The run of the target with this id, if it runs.
    pub fn execution_of(&self, target_id: &str) -> Option<&Execution> {
        self.runs.iter().find(|run| run.target.id() == target_id)
    }

    /// The targets of `group` that Forge found, in its order.
    fn members_of(&self, group: &Group) -> Vec<&RunTarget> {
        group.members.iter().filter_map(|member| self.target_named(&member.target)).collect()
    }

    /// The runs of what is selected in the run menu: the target's, or the group's targets'.
    pub fn selected_executions(&self) -> Vec<&Execution> {
        match self.selected_group() {
            Some(group) => self.members_of(group).into_iter().filter_map(|target| self.execution_of(&target.id())).collect(),
            None => self.selected().and_then(|target| self.execution_of(&target.id())).into_iter().collect(),
        }
    }

    fn tests_running(&self, cx: &App) -> bool {
        self.test_panel(cx).is_some_and(|panel| panel.read(cx).is_running())
    }

    /// Whether Run (or Debug) would start something: the selected target doesn't run yet,
    /// or some target of the selected group doesn't.
    pub fn can_start(&self, cx: &App) -> bool {
        match self.selected_group() {
            Some(group) => self.members_of(group).iter().any(|target| self.execution_of(&target.id()).is_none()),
            None => self.selected().is_some_and(|target| self.execution_of(&target.id()).is_none() && !(target.kind == Kind::DotnetTests && self.tests_running(cx))),
        }
    }

    pub fn state(&self, cx: &App) -> State {
        let debugging = self.project.read(cx).dap_store().read(cx).sessions().any(|s| !s.read(cx).is_terminated());
        let testing = self.selected().is_some_and(|t| t.kind == Kind::DotnetTests) && self.tests_running(cx);
        if debugging {
            State::Debugging
        } else if !self.runs.is_empty() {
            State::Running
        } else if testing {
            State::Testing
        } else {
            State::Idle
        }
    }

    fn roots(&self, cx: &App) -> Vec<PathBuf> {
        self.project.read(cx).visible_worktrees(cx).map(|t| t.read(cx).abs_path().to_path_buf()).collect()
    }

    /// The selection is remembered per project (keyed by its first folder).
    fn selection_key(&self, cx: &App) -> Option<String> {
        Some(format!("forge-run-target:{}", self.roots(cx).first()?.display()))
    }

    /// Finds the run targets again, from the worktrees' files as Zed indexed them (what
    /// `.gitignore` ignores left out).
    fn discover(&mut self, cx: &mut Context<Self>) {
        let project = self.project.clone();
        let key = self.selection_key(cx);
        let env_key = self.environment_key(cx);
        let root = self.roots(cx).into_iter().next();
        let remote = forge_ui::is_remote(self.project.read(cx));
        let kvp = KeyValueStore::global(cx);
        self.discovery = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(300)).await;
            let (listed, host) = cx.update(|cx| (forge_tests::discovery::worktree_files(&project, cx), forge_host::Host::of(&project, cx)));
            let listed = listed.await;
            // A remote project's manifests are on its host: discovery reads them there.
            let found = match host {
                Some(host) => {
                    let call = cx.update(|cx| host.call::<Vec<RunTarget>>(crate::host::DISCOVER, &crate::host::DiscoverParams { listed }, None, cx));
                    call.await.context("finding run targets on the host").log_err().unwrap_or_default()
                }
                None => cx.background_spawn(async move { listed.into_iter().flat_map(|(root, files)| targets::discover_in(&root, files)).collect() }).await,
            };
            let (saved, saved_env, config) = cx
                .background_spawn(async move {
                    let read = |key: Option<String>| key.and_then(|key| kvp.read_kvp(&key).ok().flatten());
                    // A remote project's run files are on its host: not read (yet).
                    let config = match root.filter(|_| !remote) {
                        Some(root) => RunConfig::load(&root).map_err(|e| format!("{e:#}")),
                        None => Ok(RunConfig::default()),
                    };
                    (read(key), read(env_key), config)
                })
                .await;
            let targets: Vec<RunTarget> = found;
            this.update(cx, |this, cx| {
                if this.selected.is_none() {
                    this.selected = saved;
                }
                if this.environment.is_none() {
                    this.environment = saved_env.map(|e| Some(e).filter(|e| !e.is_empty()));
                }
                match config {
                    Ok(config) => {
                        this.groups = config.groups();
                        this.config = config;
                        this.config_error = None;
                    }
                    Err(error) => {
                        log::warn!("run environments: {error}");
                        this.config_error = Some(error);
                    }
                }
                this.targets = targets;
                cx.notify();
            })
            .ok();
        }));
    }

    fn environment_key(&self, cx: &App) -> Option<String> {
        Some(format!("forge-run-environment:{}", self.roots(cx).first()?.display()))
    }

    /// The project's run environments, in file order.
    pub fn environments(&self) -> Vec<String> {
        self.config.environments()
    }

    /// The environment Run and Debug use: the one chosen, else the files' default.
    pub fn environment(&self) -> Option<String> {
        let names = self.environments();
        match &self.environment {
            Some(chosen) => chosen.clone().filter(|e| names.contains(e)),
            None => self.config.default_environment(),
        }
    }

    /// Why `.forge/run.json` couldn't be used, if it couldn't.
    pub fn environments_error(&self) -> Option<&str> {
        self.config_error.as_deref()
    }

    /// The first folder of the project, where its `.forge/run.json` is.
    pub fn root(&self, cx: &App) -> Option<PathBuf> {
        self.roots(cx).into_iter().next()
    }

    pub fn select_environment(&mut self, environment: Option<String>, cx: &mut Context<Self>) {
        if let Some(key) = self.environment_key(cx) {
            let kvp = KeyValueStore::global(cx);
            let value = environment.clone().unwrap_or_default();
            cx.background_spawn(async move { kvp.write_kvp(key, value).await.log_err() }).detach();
        }
        self.environment = Some(environment);
        cx.notify();
    }

    /// What the run environment adds to `target`'s run, secrets read from the keychain:
    /// right away when it needs none (the common case), else once they are read.
    /// `environment` is the one to use instead of the one chosen in the run menu.
    fn prepare(&self, target: &RunTarget, environment: Option<Option<String>>, cx: &mut Context<Self>) -> anyhow::Result<Preparing> {
        if let Some(error) = &self.config_error {
            anyhow::bail!("{error} (fix it, or pick no environment in the run menu)");
        }
        let environment = environment.unwrap_or_else(|| self.environment());
        let prepared = self.config.prepare(environment.as_deref(), target)?;
        let names = prepared.secrets();
        let process_env = |name: &str| std::env::var(name).ok();
        if names.is_empty() {
            return Ok(Preparing::Ready(prepared.resolve(&Default::default(), process_env)));
        }
        let root = self.config.root.clone();
        let reads: Vec<_> = names.iter().map(|name| (name.clone(), cx.read_credentials(&environments::secret_url(&root, name)))).collect();
        Ok(Preparing::Reading(cx.background_spawn(async move {
            let mut secrets = std::collections::BTreeMap::new();
            for (name, read) in reads {
                if let Some((_, value)) = read.await.with_context(|| format!("reading the run secret {name} from the keychain"))? {
                    secrets.insert(name, String::from_utf8_lossy(&value).into_owned());
                }
            }
            prepared.resolve(&secrets, |name| std::env::var(name).ok())
        })))
    }

    /// Runs `then` with what the run environment adds to `target`, or tells why it can't.
    fn with_environment(
        &mut self,
        target: &RunTarget,
        environment: Option<Option<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Prepared, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let prepared = match self.prepare(target, environment, cx) {
            Ok(task) => task,
            Err(error) => return self.environment_failed(error, window, cx),
        };
        let prepared = match prepared {
            Preparing::Ready(Ok(prepared)) => return then(self, prepared, window, cx),
            Preparing::Ready(Err(error)) => return self.environment_failed(error, window, cx),
            Preparing::Reading(task) => task,
        };
        cx.spawn_in(window, async move |this, cx| {
            let prepared = prepared.await;
            this.update_in(cx, |this, window, cx| match prepared {
                Ok(prepared) => then(this, prepared, window, cx),
                Err(error) => this.environment_failed(error, window, cx),
            })
            .ok();
        })
        .detach();
    }


    fn environment_failed(&mut self, error: anyhow::Error, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        // A secret that isn't set yet: ask for it.
        let message = format!("{error:#}");
        if let Some(name) = message.split('“').nth(1).and_then(|rest| rest.split('”').next()).filter(|_| message.contains("run secret"))
            && let Some(root) = self.root(cx)
        {
            let name = name.to_string();
            workspace.update(cx, |workspace, cx| crate::environment_ui::ask_secret(workspace, root, Some(name), window, cx));
            return;
        }
        workspace.update(cx, |workspace, cx| workspace.show_error(error.context("The run environment can't be used"), cx));
    }

    fn test_panel(&self, cx: &App) -> Option<Entity<TestPanel>> {
        self.workspace.upgrade()?.read(cx).panel::<TestPanel>(cx)
    }

    fn task_context(target: &RunTarget) -> TaskContext {
        TaskContext { cwd: Some(target.dir.clone()), ..TaskContext::default() }
    }

    /// A task context for debugging in `dir`, with the user's shell environment: a debug
    /// locator runs its tools (`dotnet msbuild`) from Forge itself, whose environment is the
    /// GUI app's minimal one (no `dotnet` on `PATH` when launched from the Dock or Finder).
    fn debug_context(&self, dir: Option<PathBuf>, cx: &mut App) -> Task<TaskContext> {
        let environment = self.project.read(cx).environment().clone();
        let env = dir.clone().map(|dir| environment.update(cx, |env, cx| env.directory_environment(dir.into(), cx)));
        cx.background_spawn(async move {
            let project_env = match env {
                Some(env) => env.await.unwrap_or_default(),
                None => Default::default(),
            };
            TaskContext { cwd: dir, project_env, ..TaskContext::default() }
        })
    }

    /// Runs what is selected: the target, or every target of the group that doesn't run yet.
    pub fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(group) = self.selected_group().cloned() {
            return self.start_group(&group, Mode::Run, window, cx);
        }
        let Some(target) = self.selected().cloned() else { return };
        if !self.can_start(cx) {
            return;
        }
        self.launch(Launch { target, mode: Mode::Run, group: None, environment: None }, window, cx);
    }

    /// Runs the selected target with hot reload, if it can (`RunTarget::watch_task`).
    pub fn watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.selected().cloned() else { return };
        if !self.can_start(cx) {
            return;
        }
        self.launch(Launch { target, mode: Mode::Watch, group: None, environment: None }, window, cx);
    }

    /// Runs a group by its name, selected or not.
    pub fn run_group(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(group) = self.groups.iter().find(|group| group.name == name).cloned() {
            self.start_group(&group, Mode::Run, window, cx);
        }
    }

    /// What is wrong with `group`, if something is: a target Forge can't find, or tests.
    pub fn group_problem(&self, group: &Group) -> Option<String> {
        if group.members.is_empty() {
            return Some(format!("The group “{}” has no targets ({}).", group.name, environments::FILE));
        }
        let missing: Vec<&str> = group.members.iter().filter(|member| self.target_named(&member.target).is_none()).map(|member| member.target.as_str()).collect();
        if !missing.is_empty() {
            let known = self.targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ");
            return Some(format!("The group “{}” names targets Forge can't find: {}. The targets are: {known}.", group.name, missing.join(", ")));
        }
        let tests: Vec<&str> = self.members_of(group).into_iter().filter(|target| target.kind == Kind::DotnetTests).map(|target| target.name.as_str()).collect();
        if !tests.is_empty() {
            return Some(format!("The group “{}” can't run test projects ({}): run them from the Tests panel.", group.name, tests.join(", ")));
        }
        None
    }

    /// Starts the targets of `group` that don't run yet, in its order, each after its
    /// delay. With `Mode::Debug`, the targets marked `"debug"` (the first one when none
    /// is) start in the debugger and the others in terminals.
    fn start_group(&mut self, group: &Group, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(problem) = self.group_problem(group) {
            if let Some(workspace) = self.workspace.upgrade() {
                workspace.update(cx, |workspace, cx| workspace.show_error(anyhow::anyhow!(problem), cx));
            }
            return;
        }
        let marked = group.members.iter().any(|member| member.debug);
        let launches: Vec<(Duration, Launch)> = group
            .members
            .iter()
            .enumerate()
            .filter_map(|(ix, member)| {
                let target = self.target_named(&member.target)?.clone();
                let debug = mode == Mode::Debug && (member.debug || (!marked && ix == 0));
                let environment = member.environment.clone().or_else(|| group.environment.clone()).map(Some);
                Some((member.delay, Launch { target, mode: if debug { Mode::Debug } else { Mode::Run }, group: Some(group.name.clone()), environment }))
            })
            .collect();
        let name = group.name.clone();
        let starting = cx.spawn_in(window, {
            let name = name.clone();
            async move |this, cx| {
                for (delay, launch) in launches {
                    if !delay.is_zero() {
                        cx.background_executor().timer(delay).await;
                    }
                    if this.update_in(cx, |this, window, cx| this.launch(launch, window, cx)).is_err() {
                        return;
                    }
                }
                this.update(cx, |this, _| this.group_starts.remove(&name)).ok();
            }
        });
        self.group_starts.insert(name, starting);
    }

    /// Starts one target, unless it already runs.
    fn launch(&mut self, launch: Launch, window: &mut Window, cx: &mut Context<Self>) {
        let target = launch.target.clone();
        if self.execution_of(&target.id()).is_some() {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else { return };
        if target.kind == Kind::DotnetTests && launch.mode != Mode::Debug {
            // The Tests panel reads the workspace when it starts a run: update it after.
            let panel = workspace.update(cx, |workspace, cx| workspace.focus_panel::<TestPanel>(window, cx));
            if let Some(panel) = panel {
                panel.update(cx, |panel, cx| panel.run_project(&target.manifest, window, cx));
            }
            cx.notify();
            return;
        }
        let environment = launch.environment.clone();
        match launch.mode {
            Mode::Run | Mode::Watch => {
                let build = ActiveBuild::get(cx);
                let template = match launch.mode {
                    Mode::Watch => target.watch_task_with(&build),
                    _ => Some(target.task_with(&build)),
                };
                let Some(template) = template else { return };
                self.with_environment(&target, environment, window, cx, move |this, prepared, window, cx| {
                    let mut template = template;
                    prepared.apply(&mut template, launch.target.kind);
                    this.run_template(template, launch, window, cx);
                });
            }
            Mode::Debug if target.kind == Kind::Aspire => {
                // The app host would call back an endpoint Forge opens on this machine.
                if forge_ui::is_remote(self.project.read(cx)) {
                    workspace.update(cx, |workspace, cx| forge_ui::show_not_on_remote(workspace, "Debugging Aspire app hosts", cx));
                    return;
                }
                if self.aspire.is_some() {
                    workspace.update(cx, |workspace, cx| workspace.show_error(anyhow::anyhow!("An Aspire app host is being debugged already: stop it first."), cx));
                    return;
                }
                self.with_environment(&target, environment, window, cx, move |this, prepared, window, cx| this.debug_aspire(launch, prepared, window, cx));
            }
            Mode::Debug => self.with_environment(&target, environment, window, cx, move |this, prepared, window, cx| this.debug_with(launch, prepared, window, cx)),
        }
    }

    /// Starts `launch` again from the workspace's window, once what calls this is done.
    fn launch_later(&mut self, launch: Launch, cx: &mut Context<Self>) {
        let Some(window) = self.window else { return };
        cx.spawn(async move |this, cx| {
            window.update(cx, |_, window, cx| this.update(cx, |this, cx| this.launch(launch, window, cx)).ok()).ok();
        })
        .detach();
    }

    fn new_execution(&mut self, launch: Launch, process: Process, label: SharedString) -> RunId {
        self.next_run += 1;
        let id = self.next_run;
        let environment = launch.environment.clone().unwrap_or_else(|| self.environment());
        self.runs.push(Execution {
            id,
            target: launch.target.clone(),
            mode: launch.mode,
            group: launch.group.clone(),
            environment,
            started: Instant::now(),
            url: None,
            launch,
            label,
            process,
            stopping: false,
            restart: None,
            _watch: None,
            _output_watch: None,
        });
        id
    }

    /// The run `id` is over: forgets it (keeping its terminal within reach) and, if it was
    /// asked to restart, starts it again.
    fn ended(&mut self, id: RunId, cx: &mut Context<Self>) {
        let Some(ix) = self.runs.iter().position(|run| run.id == id) else { return };
        let run = self.runs.remove(ix);
        if let Some(terminal) = run.terminal() {
            let target = run.target.id();
            self.finished.retain(|(finished, _, terminal)| *finished != target && terminal.upgrade().is_some());
            self.finished.push((target, run.target.name.clone().into(), terminal.downgrade()));
            let extra = self.finished.len().saturating_sub(FINISHED_KEPT);
            self.finished.drain(..extra);
        }
        if self.aspire.as_ref().is_some_and(|aspire| aspire.run == id)
            && let Some(aspire) = self.aspire.take()
        {
            aspire.end(&self.project, cx);
        }
        if let Some(mode) = run.restart {
            self.launch_later(Launch { mode, ..run.launch }, cx);
        }
        cx.notify();
    }

    /// Runs `template` in a terminal and follows it until it ends.
    fn run_template(&mut self, mut template: task::TaskTemplate, launch: Launch, window: &mut Window, cx: &mut Context<Self>) -> Option<RunId> {
        let workspace = self.workspace.upgrade()?;
        // Started meanwhile (its secrets took a moment to read).
        if self.execution_of(&launch.target.id()).is_some() {
            return None;
        }
        template.save = SaveStrategy::All;
        let resolved = template.resolve_task("forge-run", &Self::task_context(&launch.target))?;
        let task_id = resolved.id.clone();
        // Running a task again reuses its terminal tab, which keeps showing the last run's
        // (ended) terminal until the new one replaces it: only a new terminal is this run's.
        let earlier: Vec<EntityId> = self.task_terminals(&task_id, cx).iter().map(|t| t.entity_id()).collect();
        workspace.update(cx, |workspace, cx| {
            workspace.schedule_resolved_task(project::TaskSourceKind::UserInput, resolved, false, window, cx);
        });
        let aspire = launch.target.kind == Kind::Aspire;
        let label = template.label.clone().into();
        let id = self.new_execution(launch, Process::Terminal(None), label);
        let watch = cx.spawn_in(window, async move |this, cx| {
            // This run lasts while a terminal of its own runs the task, wherever that terminal
            // is (Terminal panel or editor area) and even if its tab gets a new terminal. It
            // shows up a little after scheduling (the task saves files first).
            let started = Instant::now();
            let mut seen = false;
            loop {
                let alive = this.update(cx, |this, cx| {
                    let current = this
                        .task_terminals(&task_id, cx)
                        .into_iter()
                        .filter(|t| !earlier.contains(&t.entity_id()))
                        .find(|t| t.read(cx).task().is_some_and(|task| task.status == TaskStatus::Running));
                    let run = this.runs.iter_mut().find(|run| run.id == id)?;
                    let Some(terminal) = current else { return Some(false) };
                    if run.terminal().as_ref() != Some(&terminal) {
                        run.process = Process::Terminal(Some(terminal.downgrade()));
                        // Stopped before it had a terminal to stop.
                        if run.stopping {
                            terminal.update(cx, |terminal, _| terminal.kill_active_task());
                        }
                        run._output_watch = Some(Self::watch_output(id, terminal.downgrade(), aspire, cx));
                        cx.notify();
                    }
                    Some(true)
                });
                match alive {
                    Ok(Some(true)) => seen = true,
                    Ok(Some(false)) if seen || started.elapsed() > Duration::from_secs(60) => break,
                    Ok(Some(false)) => {}
                    Ok(None) | Err(_) => return,
                }
                cx.background_executor().timer(Duration::from_millis(250)).await;
            }
            this.update(cx, |this, cx| this.ended(id, cx)).ok();
        });
        if let Some(run) = self.runs.iter_mut().find(|run| run.id == id) {
            run._watch = Some(watch);
        }
        cx.notify();
        Some(id)
    }

    /// Watches a run's output for the address it listens on (an app host's dashboard
    /// login link) and keeps it, so the title bar and the Running panel can offer it.
    fn watch_output(id: RunId, terminal: WeakEntity<Terminal>, aspire: bool, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            // An app host's dashboard may take as long as its resources do.
            while aspire || started.elapsed() < URL_WATCH {
                let content = terminal.read_with(cx, |terminal, _| terminal.task().is_some_and(|t| t.status == TaskStatus::Running).then(|| terminal.get_content()));
                let Ok(Some(content)) = content else { return };
                let url = if aspire { dashboard_url(&content) } else { listening_url(&content) };
                if let Some(url) = url {
                    this.update(cx, |this, cx| {
                        if let Some(run) = this.runs.iter_mut().find(|run| run.id == id) {
                            run.url = Some(url);
                            cx.notify();
                        }
                    })
                    .ok();
                    return;
                }
                cx.background_executor().timer(Duration::from_millis(500)).await;
            }
        })
    }


    /// The terminals that run (or ran) the task `id`, in the Terminal panel or in the editor
    /// area (where a task's terminal can be moved, or open).
    fn task_terminals(&self, id: &TaskId, cx: &App) -> Vec<Entity<Terminal>> {
        let Some(workspace) = self.workspace.upgrade() else { return Vec::new() };
        let workspace = workspace.read(cx);
        let mut panes: Vec<Entity<workspace::Pane>> = workspace.panes().to_vec();
        if let Some(panel) = workspace.panel::<TerminalPanel>(cx) {
            panes.extend(panel.read(cx).panes().into_iter().cloned());
        }
        panes
            .iter()
            .flat_map(|pane| pane.read(cx).items_of_type::<TerminalView>())
            .map(|view| view.read(cx).terminal().clone())
            .filter(|terminal| terminal.read(cx).task().is_some_and(|task| &task.spawned_task.id == id))
            .collect()
    }

    /// Debugs what is selected: the target, or the group with its targets marked
    /// `"debug"` (its first one, when none is) in the debugger and the others in terminals.
    pub fn debug(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(group) = self.selected_group().cloned() {
            return self.start_group(&group, Mode::Debug, window, cx);
        }
        let Some(target) = self.selected().cloned() else { return };
        if !self.can_start(cx) {
            return;
        }
        self.launch(Launch { target, mode: Mode::Debug, group: None, environment: None }, window, cx);
    }

    fn debug_with(&mut self, launch: Launch, prepared: Prepared, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        let target = launch.target.clone();
        if self.execution_of(&target.id()).is_some() {
            return;
        }
        let worktree_id = self.project.read(cx).visible_worktrees(cx).next().map(|t| t.read(cx).id());
        let mut template = target.task_with(&ActiveBuild::get(cx));
        prepared.apply(&mut template, target.kind);
        let label: gpui::SharedString = format!("Debug {}", target.name).into();
        let scenario = self.project.read(cx).dap_store().update(cx, |store, cx| {
            store.debug_scenario_for_build_task(template, DebugAdapterName(target.kind.debug_adapter().into()), label.clone(), cx)
        });
        let context = self.debug_context(Some(target.dir.clone()), cx);
        let id = self.new_execution(launch, Process::Debugger(None), label);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let mut context = context.await;
            // The debugger launches the program itself, with the context's environment.
            context.project_env.extend(prepared.env.iter().cloned());
            let Some(scenario) = scenario.await else {
                this.update(cx, |this, cx| this.ended(id, cx)).ok();
                anyhow::bail!("Forge does not know how to debug {}", target.name);
            };
            let started = workspace.update_in(cx, |workspace, window, cx| {
                workspace.start_debug_session(scenario, context.into(), None, worktree_id, window, cx);
            });
            // Its session shows up in the debugger right away, before anything builds.
            let asked = Instant::now();
            while started.is_ok() && asked.elapsed() < DEBUG_START_TIMEOUT {
                cx.background_executor().timer(Duration::from_millis(250)).await;
                let waiting = this.update(cx, |this, cx| {
                    this.sync_debug(cx);
                    this.runs.iter().any(|run| run.id == id && run.session().is_none())
                })?;
                if !waiting {
                    return Ok(());
                }
            }
            this.update(cx, |this, cx| {
                if this.runs.iter().any(|run| run.id == id && run.session().is_none()) {
                    this.ended(id, cx);
                }
            })?;
            started
        })
        .detach_and_log_err(cx);
    }

    /// Ties the runs started in the debugger to their sessions, by label, and ends the
    /// ones whose session is over.
    fn sync_debug(&mut self, cx: &mut Context<Self>) {
        if !self.runs.iter().any(|run| matches!(run.process, Process::Debugger(_))) {
            return;
        }
        let live: Vec<(SessionId, Option<SharedString>)> = {
            let store = self.project.read(cx).dap_store().read(cx);
            store.sessions().map(|session| session.read(cx)).filter(|session| !session.is_terminated()).map(|session| (session.session_id(), session.label())).collect()
        };
        let mut taken: Vec<SessionId> = self.runs.iter().filter_map(Execution::session).collect();
        let mut ended = Vec::new();
        let mut changed = false;
        for run in &mut self.runs {
            match run.process {
                Process::Debugger(None) => {
                    if let Some((session, _)) = live.iter().find(|(session, label)| label.as_ref() == Some(&run.label) && !taken.contains(session)) {
                        run.process = Process::Debugger(Some(*session));
                        taken.push(*session);
                        changed = true;
                        // Stopped before the debugger had a session to stop.
                        if run.stopping {
                            let session = *session;
                            self.project.read(cx).dap_store().update(cx, |store, cx| store.shutdown_session(session, cx).detach_and_log_err(cx));
                        }
                    }
                }
                Process::Debugger(Some(session)) if !live.iter().any(|(live, _)| *live == session) => ended.push(run.id),
                _ => {}
            }
        }
        for id in ended {
            self.ended(id, cx);
        }
        if changed {
            cx.notify();
        }
    }

    /// Stops what is selected in the run menu if it runs; else what started last; else
    /// whatever else is being debugged, or the tests.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(group) = self.selected_group().map(|group| group.name.clone()) {
            self.group_starts.remove(&group);
        }
        let selected: Vec<RunId> = self.selected_executions().iter().map(|run| run.id).collect();
        if !selected.is_empty() {
            for id in selected {
                self.stop_execution(id, cx);
            }
        } else if let Some(last) = self.runs.last().map(|run| run.id) {
            self.stop_execution(last, cx);
        } else {
            self.stop_others(cx);
        }
        cx.notify();
    }

    /// Stops everything: every run, any other debug session and the tests.
    pub fn stop_all(&mut self, cx: &mut Context<Self>) {
        self.group_starts.clear();
        for id in self.runs.iter().map(|run| run.id).collect::<Vec<_>>() {
            self.stop_execution(id, cx);
        }
        self.stop_others(cx);
        cx.notify();
    }

    /// Stops what runs without being one of the runs here: debug sessions started
    /// elsewhere (the Tests panel, a debug scenario) and the Tests panel's run.
    fn stop_others(&mut self, cx: &mut Context<Self>) {
        let tracked: Vec<SessionId> = self.runs.iter().filter_map(Execution::session).collect();
        let aspire = self.aspire.is_some();
        self.project.read(cx).dap_store().update(cx, |store, cx| {
            let others: Vec<SessionId> = store.sessions().map(|s| s.read(cx)).filter(|s| !s.is_terminated()).map(|s| s.session_id()).filter(|id| !tracked.contains(id)).collect();
            // An app host's projects end with it.
            for session in others.into_iter().filter(|_| !aspire) {
                store.shutdown_session(session, cx).detach_and_log_err(cx);
            }
        });
        if self.selected().is_some_and(|t| t.kind == Kind::DotnetTests)
            && self.tests_running(cx)
            && let Some(panel) = self.test_panel(cx)
        {
            panel.update(cx, |panel, cx| panel.cancel(cx));
        }
    }

    /// Stops one run: Ctrl+C in its terminal (a second time kills it), or its debug session.
    pub fn stop_execution(&mut self, id: RunId, cx: &mut Context<Self>) {
        let Some(run) = self.runs.iter_mut().find(|run| run.id == id) else { return };
        match run.process {
            Process::Terminal(_) => self.kill_terminal(id, cx),
            Process::Debugger(session) => {
                run.stopping = true;
                // One that isn't in the debugger yet is stopped by `sync_debug` when it gets there.
                if let Some(session) = session {
                    self.project.read(cx).dap_store().update(cx, |store, cx| store.shutdown_session(session, cx).detach_and_log_err(cx));
                }
            }
        }
        cx.notify();
    }

    /// Stops a run and starts it again once it has ended: the same way, or as `mode`
    /// (in the debugger, say).
    pub fn restart(&mut self, id: RunId, mode: Option<Mode>, cx: &mut Context<Self>) {
        let Some(run) = self.runs.iter_mut().find(|run| run.id == id) else { return };
        run.restart = Some(mode.unwrap_or(run.mode));
        self.stop_execution(id, cx);
    }

    /// Shows where a run is: its terminal's tab, or the debugger.
    pub fn reveal(&self, id: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = self.runs.iter().find(|run| run.id == id) else { return };
        let Some(workspace) = self.workspace.upgrade() else { return };
        let Some(terminal) = run.terminal() else {
            if run.session().is_some() {
                window.dispatch_action(Box::new(zed_actions::debug_panel::ToggleFocus), cx);
            }
            return;
        };
        workspace.update(cx, |workspace, cx| reveal_terminal(workspace, &terminal, window, cx));
    }
}

/// Shows the tab of `terminal`, in the Terminal panel or the editor area.
pub fn reveal_terminal(workspace: &mut Workspace, terminal: &Entity<Terminal>, window: &mut Window, cx: &mut Context<Workspace>) {
    let panel = workspace.panel::<TerminalPanel>(cx);
    let in_panel: Vec<Entity<workspace::Pane>> = panel.as_ref().map(|panel| panel.read(cx).panes().into_iter().cloned().collect()).unwrap_or_default();
    let panes = workspace.panes().iter().cloned().map(|pane| (pane, false)).chain(in_panel.into_iter().map(|pane| (pane, true)));
    for (pane, docked) in panes.collect::<Vec<_>>() {
        let index = pane.read(cx).items().position(|item| item.downcast::<TerminalView>().is_some_and(|view| view.read(cx).terminal() == terminal));
        let Some(index) = index else { continue };
        if docked {
            workspace.focus_panel::<TerminalPanel>(window, cx);
        }
        pane.update(cx, |pane, cx| pane.activate_item(index, true, true, window, cx));
        return;
    }
}


/// A run's environment: ready, or waiting for its secrets from the keychain.
enum Preparing {
    Ready(anyhow::Result<Prepared>),
    Reading(Task<anyhow::Result<Prepared>>),
}

/// An Aspire app host being debugged. It runs in a terminal like any run, pointed at an
/// IDE endpoint (see `aspire`): its orchestrator then asks Forge for each of the app's
/// projects instead of starting them, and Forge starts each one under the debugger.
struct AspireDebug {
    /// The app host's run.
    run: RunId,
    endpoint: aspire::Endpoint,
    /// The app host's launch profile: projects with one of the same name use it.
    profile: Option<String>,
    /// Debug sessions asked for and not started yet, by label, with their run session.
    pending: HashMap<SharedString, String>,
    /// Run session → its debug session, and how much of its output DCP has seen.
    sessions: HashMap<String, (SessionId, OutputToken)>,
    _requests: Task<()>,
    _observers: Vec<Subscription>,
}

impl AspireDebug {
    /// The app host ended: so do its projects.
    fn end(self, project: &Entity<Project>, cx: &mut App) {
        project.read(cx).dap_store().update(cx, |store, cx| {
            for (session, _) in self.sessions.values() {
                store.shutdown_session(*session, cx).detach_and_log_err(cx);
            }
        });
    }
}

impl RunController {
    /// Stops the run in a terminal with Ctrl+C, as you would by hand, so it can shut down
    /// cleanly: an Aspire app host stops its orchestrator and resources, which a killed
    /// one leaves running. What hasn't ended after `STOP_GRACE`, or on a second Stop, is
    /// killed.
    fn kill_terminal(&mut self, id: RunId, cx: &mut Context<Self>) {
        let Some(run) = self.runs.iter_mut().find(|run| run.id == id) else { return };
        let terminal = run.terminal();
        let again = std::mem::replace(&mut run.stopping, true);
        // Not in a terminal yet: it is killed as soon as it gets one.
        let Some(terminal) = terminal else { return };
        if again {
            terminal.update(cx, |terminal, _| terminal.kill_active_task());
            return;
        }
        terminal.update(cx, |terminal, _| terminal.input(b"\x03".as_slice()));
        let terminal = terminal.downgrade();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(STOP_GRACE).await;
            // Only if this very run is still stopping.
            let still = this.read_with(cx, |this, _| this.runs.iter().any(|run| run.id == id && run.stopping)).unwrap_or(false);
            if still {
                terminal.update(cx, |terminal, _| terminal.kill_active_task()).ok();
            }
        })
        .detach();
    }

    /// Runs the app host with Forge as its IDE endpoint, so its projects get debugged.
    fn debug_aspire(&mut self, launch: Launch, prepared: Prepared, window: &mut Window, cx: &mut Context<Self>) {
        let target = launch.target.clone();
        if self.aspire.is_some() || self.execution_of(&target.id()).is_some() {
            return;
        }
        let (endpoint, mut requests) = match aspire::Endpoint::start() {
            Ok(started) => started,
            Err(error) => {
                log::error!("could not debug {}: {error:#}", target.name);
                return;
            }
        };
        let mut template = target.task_with(&ActiveBuild::get(cx));
        prepared.apply(&mut template, target.kind);
        template.label = format!("Debug {}", target.name);
        template.env.extend(endpoint.env());
        let profile = target.entry.clone().or_else(|| forge_languages::launch_settings::profile(&target.manifest, None).map(|p| p.name));
        let requests = cx.spawn_in(window, async move |this, cx| {
            while let Some(request) = requests.next().await {
                if this.update_in(cx, |this, window, cx| this.aspire_request(request, window, cx)).is_err() {
                    break;
                }
            }
        });
        let Some(run) = self.run_template(template, launch, window, cx) else { return };
        self.aspire = Some(AspireDebug { run, endpoint, profile, pending: HashMap::default(), sessions: HashMap::default(), _requests: requests, _observers: Vec::new() });
    }


    fn aspire_request(&mut self, request: aspire::Request, window: &mut Window, cx: &mut Context<Self>) {
        let Some(aspire) = self.aspire.as_mut() else { return };
        match request {
            aspire::Request::Start(session) => {
                let id = session.id.clone();
                let template = aspire_project_task(&session, aspire.profile.as_deref(), &ActiveBuild::get(cx));
                let name = session.project.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let label: SharedString = format!("{name} · Aspire {id}").into();
                aspire.pending.insert(label.clone(), id.clone());
                let scenario = self.project.read(cx).dap_store().update(cx, |store, cx| {
                    store.debug_scenario_for_build_task(template, DebugAdapterName(Kind::Aspire.debug_adapter().into()), label.clone(), cx)
                });
                let context = self.debug_context(session.project.parent().map(Path::to_path_buf), cx);
                let worktree_id = self.project.read(cx).visible_worktrees(cx).next().map(|t| t.read(cx).id());
                let workspace = self.workspace.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let context = context.await;
                    let started = match scenario.await {
                        Some(scenario) => workspace.update_in(cx, |workspace, window, cx| {
                            workspace.start_debug_session(scenario, context.into(), None, worktree_id, window, cx);
                        }),
                        None => Err(anyhow::anyhow!("Forge does not know how to debug {name}")),
                    };
                    if started.is_ok() {
                        // It reaches the debugger after building; give up on it if it never does.
                        cx.background_executor().timer(ASPIRE_START_TIMEOUT).await;
                    }
                    this.update(cx, |this, _| {
                        let Some(aspire) = this.aspire.as_mut() else { return };
                        if aspire.pending.remove(&label).is_some() {
                            let message = match started {
                                Ok(()) => format!("{name} did not start in the debugger"),
                                Err(error) => format!("{error:#}"),
                            };
                            aspire.endpoint.notify(&id, Notification::Error { message });
                            aspire.endpoint.notify(&id, Notification::Terminated { exit_code: None });
                        }
                    })
                    .ok();
                })
                .detach();
            }
            aspire::Request::Stop(id) => {
                if let Some((session, _)) = aspire.sessions.get(&id) {
                    let session = *session;
                    self.project.read(cx).dap_store().update(cx, |store, cx| store.shutdown_session(session, cx).detach_and_log_err(cx));
                } else {
                    aspire.pending.retain(|_, pending| *pending != id);
                    aspire.endpoint.notify(&id, Notification::Terminated { exit_code: None });
                }
            }
        }
    }

    /// A debug session started: if it runs a project of the app host, tie the two.
    fn aspire_session_started(&mut self, id: SessionId, store: &Entity<DapStore>, cx: &mut Context<Self>) {
        let Some(aspire) = self.aspire.as_mut() else { return };
        let Some(session) = store.read(cx).session_by_id(id) else { return };
        let Some(run_id) = session.read(cx).label().and_then(|label| aspire.pending.remove(&label)) else { return };
        aspire.sessions.insert(run_id.clone(), (id, OutputToken::default()));
        let observed = run_id.clone();
        aspire._observers.push(cx.observe(&session, move |this, session, cx| this.forward_output(&observed, &session, cx)));
        self.forward_output(&run_id, &session, cx);
    }

    /// Sends DCP what a project wrote since last time, for the dashboard's logs.
    fn forward_output(&mut self, run_id: &str, session: &Entity<Session>, cx: &mut Context<Self>) {
        let Some(aspire) = self.aspire.as_mut() else { return };
        let Some((_, token)) = aspire.sessions.get_mut(run_id) else { return };
        let (events, latest) = session.read(cx).output(*token);
        for event in events {
            let stderr = match event.category {
                Some(dap::OutputEventCategory::Stdout) => false,
                Some(dap::OutputEventCategory::Stderr) => true,
                _ => continue, // the debugger's own messages
            };
            aspire.endpoint.notify(run_id, Notification::Output { stderr, text: event.output.trim_end_matches(['\r', '\n']).to_string() });
        }
        *token = latest;
    }

    fn aspire_session_ended(&mut self, id: SessionId) {
        let Some(aspire) = self.aspire.as_mut() else { return };
        let Some(run_id) = aspire.sessions.iter().find(|(_, (s, _))| *s == id).map(|(run, _)| run.clone()) else { return };
        aspire.sessions.remove(&run_id);
        aspire.endpoint.notify(&run_id, Notification::Terminated { exit_code: None });
    }
}

/// `dotnet run` for a project Aspire asked for, which the .NET debug locator turns into a
/// debug session. The base launch profile is the one asked for, or else the app host's
/// when the project has one of that name; the request's environment and arguments win.
pub(crate) fn aspire_project_task(session: &aspire::RunSession, apphost_profile: Option<&str>, build: &ActiveBuild) -> task::TaskTemplate {
    let file_based = session.project.extension().is_some_and(|e| e == "cs");
    let mut args = vec!["run".to_string(), if file_based { "--file" } else { "--project" }.into(), format!("\"{}\"", session.project.display())];
    args.extend(build.configuration_args());
    if let Some(framework) = build.framework_for(&forge_languages::target_frameworks(&session.project)) {
        args.extend(["--framework".into(), framework]);
    }
    let wanted = if session.disable_launch_profile { None } else { session.launch_profile.as_deref().or(apphost_profile) };
    match wanted.filter(|name| forge_languages::launch_settings::profile(&session.project, Some(name)).is_some()) {
        Some(profile) => args.extend(["--launch-profile".into(), format!("\"{profile}\"")]),
        None => args.push("--no-launch-profile".into()),
    }
    if let Some(program_args) = &session.args {
        args.push("--".into());
        args.extend(program_args.iter().cloned());
    }
    task::TaskTemplate {
        label: format!("dotnet run {}", session.project.display()),
        command: "dotnet".into(),
        args,
        env: session.env.iter().cloned().collect(),
        cwd: session.project.parent().map(|dir| dir.to_string_lossy().into_owned()),
        ..task::TaskTemplate::default()
    }
}

/// The dashboard link an Aspire app host prints when it starts: `Login to the dashboard at
/// https://localhost:17043/login?t=…`, or the `aspire run` CLI's `Dashboard: …`.
fn dashboard_url(output: &str) -> Option<String> {
    let url_after = |marker: &str| {
        let rest = &output[output.find(marker)? + marker.len()..];
        let url: String = rest.trim_start().chars().take_while(|c| !c.is_whitespace()).collect();
        url.starts_with("http").then_some(url)
    };
    url_after("Login to the dashboard at").or_else(|| url_after("Dashboard:"))
}

/// The address a program says it listens on, from its output: the first `http(s)://` link
/// to this machine (`Now listening on: http://localhost:5000`, Vite's `Local:
/// http://localhost:5173/`, `Listening on 0.0.0.0:8080` isn't one: no scheme).
fn listening_url(output: &str) -> Option<String> {
    let mut rest = output;
    while let Some(start) = rest.find("http") {
        let candidate = &rest[start..];
        rest = &candidate[4..];
        let Some(after) = candidate.strip_prefix("https://").or_else(|| candidate.strip_prefix("http://")) else { continue };
        let scheme = &candidate[..candidate.len() - after.len()];
        let address: String = after.chars().take_while(|c| !c.is_whitespace() && !"\"'<>()│|,;".contains(*c)).collect();
        let address = address.trim_end_matches(['.', ':']);
        let authority = address.split(['/', '?', '#']).next().unwrap_or_default();
        // `[::1]:5000`, or `host:5000`.
        let host = match authority.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default(),
            None => authority.split(':').next().unwrap_or_default(),
        };
        let shown = match host {
            "localhost" | "127.0.0.1" | "::1" => address.to_string(),
            // Every interface: this machine is one of them.
            "0.0.0.0" | "*" | "+" => address.replacen(host, "localhost", 1),
            "::" => address.replacen("[::]", "localhost", 1),
            _ => continue,
        };
        return Some(format!("{scheme}{shown}"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    #[test]
    fn finds_the_dashboard_link() {
        let output = "info: Aspire.Hosting.DistributedApplication[0]\n      Aspire version: 9.5.0\ninfo: Aspire.Hosting.DistributedApplication[0]\n      Login to the dashboard at https://localhost:17043/login?t=3f2a  \n";
        assert_eq!(dashboard_url(output).as_deref(), Some("https://localhost:17043/login?t=3f2a"));
        assert_eq!(dashboard_url("     🔗  Dashboard:  https://localhost:17043/login?t=ab\n").as_deref(), Some("https://localhost:17043/login?t=ab"));
        assert_eq!(dashboard_url("Building...\n"), None);
    }

    #[test]
    fn finds_the_address_a_program_listens_on() {
        let kestrel = "info: Microsoft.Hosting.Lifetime[14]\n      Now listening on: https://localhost:7043\n      Now listening on: http://localhost:5043\n";
        assert_eq!(listening_url(kestrel).as_deref(), Some("https://localhost:7043"));
        assert_eq!(listening_url("  ➜  Local:   http://localhost:5173/\n  ➜  Network: use --host to expose\n").as_deref(), Some("http://localhost:5173/"));
        assert_eq!(listening_url("Uvicorn running on http://127.0.0.1:8000 (Press CTRL+C to quit)").as_deref(), Some("http://127.0.0.1:8000"));
        assert_eq!(listening_url("Now listening on: http://0.0.0.0:8080.").as_deref(), Some("http://localhost:8080"));
        assert_eq!(listening_url("Now listening on: http://[::]:8080").as_deref(), Some("http://localhost:8080"));
        assert_eq!(listening_url("listening on http://[::1]:3000/app").as_deref(), Some("http://[::1]:3000/app"));
        assert_eq!(listening_url("Downloading https://crates.io/api/v1/crates then http://localhost:3000").as_deref(), Some("http://localhost:3000"), "other hosts don't count");
        assert_eq!(listening_url("Compiling demo v0.1.0\nthe http module, https://example.com\n"), None);
    }

    fn cargo(name: &str) -> RunTarget {
        RunTarget { kind: Kind::Cargo, name: name.into(), manifest: format!("/root/{name}/Cargo.toml").into(), dir: format!("/root/{name}").into(), frameworks: Vec::new(), program: None, entry: None }
    }

    async fn controller_with(targets: Vec<RunTarget>, cx: &mut TestAppContext) -> (Entity<Workspace>, Entity<RunController>, gpui::WindowHandle<workspace::MultiWorkspace>) {
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            init(cx);
        });
        params.fs.as_fake().insert_tree("/root", serde_json::json!({ "Cargo.toml": "[package]\nname = \"demo\"\n" })).await;
        let project = Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let controller = cx.update(|cx| RunController::for_workspace(&workspace, cx)).unwrap();
        cx.run_until_parked();
        controller.update(cx, |c, _| c.targets = targets);
        (workspace, controller, window)
    }

    /// The title bar's Run dispatches `Run` to the workspace, which is being updated while
    /// its handler runs: running a target must not update it again there.
    #[gpui::test]
    async fn run_from_the_title_bar(cx: &mut TestAppContext) {
        let (workspace, controller, window) = controller_with(vec![cargo("demo")], cx).await;
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        workspace.update_in(cx, |ws, window, cx| {
            window.focus(&gpui::Focusable::focus_handle(ws, cx), cx);
            window.dispatch_action(Box::new(Run), cx);
        });
        cx.run_until_parked();
        assert_eq!(controller.read_with(cx, |c, _| c.executions().len()), 1, "the target started");
    }

    /// A second target starts while the first one runs, and the same one doesn't start twice.
    #[gpui::test]
    async fn runs_several_targets_at_once(cx: &mut TestAppContext) {
        let (_workspace, controller, window) = controller_with(vec![cargo("api"), cargo("worker")], cx).await;
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| controller.update(cx, |c, cx| c.run(window, cx)));
        cx.run_until_parked();
        cx.update(|window, cx| {
            controller.update(cx, |c, cx| {
                assert!(!c.can_start(cx), "api runs already");
                c.run(window, cx);
                assert_eq!(c.executions().len(), 1, "not started twice");
                c.select(cargo("worker").id(), cx);
                assert!(c.can_start(cx));
                c.run(window, cx);
            })
        });
        cx.run_until_parked();
        controller.read_with(cx, |c, cx| {
            let names: Vec<&str> = c.executions().iter().map(|run| run.target.name.as_str()).collect();
            assert_eq!(names, ["api", "worker"]);
            assert_eq!(c.selected_executions().len(), 1);
            assert_eq!(c.state(cx), State::Running);
        });
    }

    /// A group starts its targets in order, each in its environment, and says which
    /// targets it can't find.
    #[gpui::test]
    async fn runs_a_group(cx: &mut TestAppContext) {
        let (_workspace, controller, window) = controller_with(vec![cargo("api"), cargo("worker"), cargo("tool")], cx).await;
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let member = |target: &str, environment: Option<&str>| environments::Member { target: target.into(), environment: environment.map(String::from), delay: Duration::ZERO, debug: false };
        let group = Group { name: "Backend".into(), environment: None, members: vec![member("worker", None), member("api", None)] };
        let broken = Group { name: "Broken".into(), environment: None, members: vec![member("api", None), member("gone", None)] };
        cx.update(|window, cx| {
            controller.update(cx, |c, cx| {
                c.groups = vec![group.clone(), broken.clone()];
                assert!(c.group_problem(&group).is_none());
                assert!(c.group_problem(&broken).is_some_and(|problem| problem.contains("gone")));
                c.select(group.id(), cx);
                assert!(c.selected().is_none() && c.selected_group() == Some(&group));
                c.run(window, cx);
            })
        });
        cx.run_until_parked();
        controller.read_with(cx, |c, cx| {
            let runs: Vec<(&str, Option<&str>)> = c.executions().iter().map(|run| (run.target.name.as_str(), run.group.as_deref())).collect();
            assert_eq!(runs, [("worker", Some("Backend")), ("api", Some("Backend"))], "in the group's order");
            assert_eq!(c.selected_executions().len(), 2);
            assert!(!c.can_start(cx), "every target of the group runs");
        });
    }
}
