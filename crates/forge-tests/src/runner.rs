//! Runs tests with each kind's tool (`dotnet test`, `go test`, `cargo test`, Jest,
//! Vitest or pytest) and collects per-test results.

use std::{path::Path, pin::pin, sync::atomic::{AtomicBool, Ordering}, time::Duration};

use anyhow::{Context as _, Result};
use forge_languages::active_build::ActiveBuild;
use smol::io::{AsyncRead, AsyncReadExt as _};
use std::process::Stdio;

use crate::cobertura::Coverage;
use crate::discovery::{Kind, TestProject};
use crate::trx::{self, CaseResult};

/// What to run within one test project.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Scope {
    Project,
    /// `Namespace.Class`
    Class(String),
    /// `Namespace.Class.Method` each
    Methods(Vec<String>),
    /// One data row of a .NET test: its method, and the `--filter` that selects the row
    /// (`cases::CaseRow::filter`).
    Case { method: String, filter: String },
}

impl Scope {
    /// The `dotnet test --filter` expression. No backslashes: MSBuild turns them into `/`.
    pub fn filter(&self) -> Option<String> {
        match self {
            Scope::Case { filter, .. } => Some(filter.clone()),
            Scope::Project => None,
            // The trailing dot keeps `FooTests` from also running `FooTestsExtra`.
            Scope::Class(class) => Some(format!("FullyQualifiedName~{class}.")),
            Scope::Methods(methods) => Some(
                methods
                    .iter()
                    .map(|method| format!("FullyQualifiedName={method}"))
                    .collect::<Vec<_>>()
                    .join("|"),
            ),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct RunOutput {
    pub results: Vec<CaseResult>,
    /// Everything `dotnet test` printed, for build errors and test output.
    pub log: String,
    pub success: bool,
    /// What the run covered, when coverage was asked for.
    pub coverage: Option<Coverage>,
}

/// How to run tests.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RunOptions {
    /// The configuration and framework (the title bar's), for .NET tests.
    pub build: ActiveBuild,
    /// Collect code coverage: with the collectors of `dotnet test`, `go test -coverprofile`,
    /// `cargo llvm-cov`, Jest's and Vitest's `--coverage` and `pytest-cov`.
    pub coverage: bool,
    /// A `.runsettings` file (`dotnet test --settings`).
    pub settings: Option<std::path::PathBuf>,
}

/// What the test command has printed so far, shared with the panel while it runs.
pub type LiveLog = std::sync::Arc<std::sync::Mutex<String>>;

/// The live output keeps its last this many bytes, about: it is only shown, and a long
/// build log would otherwise grow without end.
const LIVE_LIMIT: usize = 2 * 1024 * 1024;

/// Appends `text` to the live output, dropping its oldest part past `LIVE_LIMIT`.
fn push_live(live: &LiveLog, text: &str) {
    let mut log = live.lock().unwrap_or_else(|e| e.into_inner());
    log.push_str(text);
    if log.len() > LIVE_LIMIT {
        let mut cut = log.len() - LIVE_LIMIT / 2;
        while !log.is_char_boundary(cut) {
            cut += 1;
        }
        // Start on a whole line.
        let cut = log[cut..].find('\n').map_or(cut, |at| cut + at + 1);
        log.drain(..cut);
    }
}

/// Runs the tests in `scope` of `project`, with the tool for its kind. Dropping the
/// future kills the process.
/// `env` is the project's shell environment (so tools on the user's `PATH` are found when
/// Forge was started from the Dock).
pub async fn run(project: &TestProject, scope: &Scope, live: LiveLog, env: &Env, options: &RunOptions) -> Result<RunOutput> {
    match &project.kind {
        Kind::Dotnet => run_dotnet(&project.path, scope, live, env, options).await,
        Kind::Go => crate::go::run(project, scope, live, env, options.coverage).await,
        Kind::Rust { .. } => crate::rust::run(project, scope, live, env, options.coverage).await,
        Kind::Node(_) => crate::node::run(project, scope, live, env, options.coverage).await,
        Kind::Python => crate::python::run(project, scope, live, env, options.coverage).await,
    }
}

/// A run with coverage that couldn't collect it, because the tool that does isn't
/// installed: what is missing, and the command that installs it (run in the project's folder).
#[derive(Debug)]
pub struct MissingTool {
    pub tool: String,
    pub install: String,
}

impl std::fmt::Display for MissingTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Code coverage needs {}; install it with `{}`", self.tool, self.install)
    }
}

impl std::error::Error for MissingTool {}

/// The `MissingTool` an error says, when it is one. Over a remote host's connection errors
/// come back as text: those are read from their message.
pub fn missing_tool(error: &anyhow::Error) -> Option<MissingTool> {
    if let Some(missing) = error.downcast_ref::<MissingTool>() {
        return Some(MissingTool { tool: missing.tool.clone(), install: missing.install.clone() });
    }
    let text = format!("{error:#}");
    let rest = text.split("Code coverage needs ").nth(1)?;
    let (tool, rest) = rest.split_once("; install it with `")?;
    let (install, _) = rest.split_once('`')?;
    Some(MissingTool { tool: tool.to_string(), install: install.to_string() })
}

/// How to debug some tests: a task a debug locator turns into a session, or a session
/// ready to start.
pub enum DebugPlan {
    Build(task::TaskTemplate, &'static str),
    Scenario(task::DebugScenario),
}

/// How to debug `scope` of `project`, if Forge can.
pub fn debug_plan(project: &TestProject, scope: &Scope, build: &ActiveBuild) -> Option<DebugPlan> {
    match project.kind {
        Kind::Node(_) => crate::node::debug_scenario(project, scope).map(DebugPlan::Scenario),
        _ => debug_task(project, scope, build).map(|(task, adapter)| DebugPlan::Build(task, adapter)),
    }
}

/// The task the debugger builds on to debug `scope` of `project`, and the debug adapter for
/// it; `None` for Jest and Vitest, which get a ready session instead (`debug_plan`). Debug
/// locators turn these into sessions: Forge's for `dotnet test`, Zed's for `go test`,
/// `cargo test` and pytest.
pub fn debug_task(project: &TestProject, scope: &Scope, build: &ActiveBuild) -> Option<(task::TaskTemplate, &'static str)> {
    let quoted = |text: &str| format!("\"{text}\"");
    let (command, args, adapter) = match &project.kind {
        Kind::Dotnet => {
            let mut args = vec!["test".to_string(), quoted(&project.path.to_string_lossy())];
            args.extend(dotnet_build_args(&project.path, build));
            if let Some(filter) = scope.filter() {
                args.extend(["--filter".to_string(), quoted(&filter)]);
            }
            ("dotnet".to_string(), args, "netcoredbg")
        }
        Kind::Go => {
            let module = crate::go::module_path(&project.path)?;
            let args = std::iter::once("test".to_string()).chain(crate::go::args(scope, &module)).collect();
            ("go".to_string(), args, "Delve")
        }
        Kind::Rust { package } => ("cargo".to_string(), crate::rust::args(package, scope), "CodeLLDB"),
        Kind::Python => {
            let dir = project.dir().to_string_lossy().into_owned();
            let ids: Vec<String> = match scope {
                Scope::Project => vec![],
                Scope::Class(id) => vec![id.clone()],
                Scope::Methods(ids) => ids.clone(),
                Scope::Case { method, .. } => vec![method.clone()],
            };
            let relative = ids.iter().map(|id| id.strip_prefix(&dir).map(|r| r.trim_start_matches('/').to_string()).unwrap_or_else(|| id.clone()));
            let args = ["-m".to_string(), "pytest".to_string()].into_iter().chain(relative).collect();
            (crate::python::interpreter(project.dir(), None), args, "Debugpy")
        }
        Kind::Node(_) => return None,
    };
    let template = task::TaskTemplate {
        label: format!("Debug tests in {}", project.name),
        command,
        args,
        cwd: Some(project.dir().to_string_lossy().into_owned()),
        ..task::TaskTemplate::default()
    };
    Some((template, adapter))
}

/// Environment variables for the test command (empty: Forge's own).
pub type Env = std::collections::HashMap<String, String>;

/// A command for `program`, with `env` applied (its `PATH` finds `program`), in a
/// process group of its own: stopping a run stops the test hosts it started too.
pub fn command(program: &str, env: &Env) -> smol::process::Command {
    let env: Vec<(String, String)> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    smol::process::Command::from(forge_process::command(program, &env))
}

/// `-c`, the platform and `--framework` for `dotnet test` of `project`: the framework only
/// when the project targets the chosen one (otherwise every framework runs, as usual).
fn dotnet_build_args(project: &Path, build: &ActiveBuild) -> Vec<String> {
    let mut args = build.configuration_args();
    if let Some(framework) = build.chosen_framework_in(&forge_languages::target_frameworks(project)) {
        args.extend(["--framework".to_string(), framework]);
    }
    args
}

/// The coverage collector for `dotnet test --collect`: coverlet's when the project
/// references `coverlet.collector` (the test templates do), else Microsoft's, which comes
/// with `Microsoft.NET.Test.Sdk`. Both write Cobertura.
fn coverage_collector(project: &Path) -> &'static str {
    let text = std::fs::read_to_string(project).unwrap_or_default().to_ascii_lowercase();
    if text.contains("\"coverlet.collector\"") {
        "XPlat Code Coverage;Format=cobertura"
    } else {
        "Code Coverage;Format=cobertura"
    }
}

/// Whether `dotnet test` runs `project` on Microsoft.Testing.Platform rather than VSTest:
/// the nearest `global.json` above it says `"test": { "runner": "Microsoft.Testing.Platform" }`
/// (.NET 10). It takes other arguments then, and exits with 5 on VSTest's.
fn uses_testing_platform(project: &Path) -> bool {
    let Some(global) = project.ancestors().skip(1).map(|dir| dir.join("global.json")).find(|file| file.is_file()) else {
        return false;
    };
    let json: serde_json::Value = match std::fs::read_to_string(&global).map_err(anyhow::Error::from).and_then(|text| Ok(serde_json::from_str(&text)?)) {
        Ok(json) => json,
        Err(error) => {
            log::warn!("{}: {error:#}", global.display());
            return false;
        }
    };
    json.pointer("/test/runner").and_then(|runner| runner.as_str()).is_some_and(|runner| runner.eq_ignore_ascii_case("Microsoft.Testing.Platform"))
}

/// The Microsoft.Testing.Platform option that writes a TRX file: xUnit v3 has its own, the
/// others take `Microsoft.Testing.Extensions.TrxReport`'s.
fn testing_platform_trx_option(project: &Path) -> &'static str {
    let text = std::fs::read_to_string(project).unwrap_or_default().to_ascii_lowercase();
    if text.contains("\"xunit.v3") { "--report-xunit-trx" } else { "--report-trx" }
}

/// The `dotnet test` arguments for `options`, after the project.
fn dotnet_test_args(project: &Path, options: &RunOptions, testing_platform: bool) -> Vec<String> {
    let mut args = dotnet_build_args(project, &options.build);
    if let Some(settings) = &options.settings {
        args.extend(["--settings".to_string(), settings.to_string_lossy().into_owned()]);
    }
    if options.coverage {
        if testing_platform {
            // `Microsoft.Testing.Extensions.CodeCoverage`'s.
            args.extend(["--coverage", "--coverage-output-format", "cobertura"].map(String::from));
        } else {
            args.extend(["--collect".to_string(), coverage_collector(project).to_string()]);
        }
    }
    args
}

/// Builds and runs `dotnet test` for `scope`, reading the TRX files and coverage reports it
/// writes.
async fn run_dotnet(project: &Path, scope: &Scope, live: LiveLog, env: &Env, options: &RunOptions) -> Result<RunOutput> {
    let results_dir = tempfile::Builder::new().prefix("forge-tests-").tempdir()?;
    let testing_platform = uses_testing_platform(project);
    let mut command = command("dotnet", env);
    command.arg("test");
    if testing_platform {
        command
            .arg("--project")
            .arg(project)
            .args(dotnet_test_args(project, options, true))
            .args([testing_platform_trx_option(project), "--results-directory"])
            .arg(results_dir.path())
            // Plain output: the live progress is noise in a captured log.
            .args(["--no-ansi", "--no-progress"]);
    } else {
        command
            .arg(project)
            .args(dotnet_test_args(project, options, false))
            .args(["--logger", "trx", "--results-directory"])
            .arg(results_dir.path())
            // Plain output: the terminal logger's live view is noise in a captured log.
            .args(["--tl:off", "--nologo"]);
    }
    if let Some(filter) = scope.filter() {
        command.args(["--filter", &filter]);
    }
    if let Some(dir) = project.parent() {
        command.current_dir(dir);
    }
    let output = execute(command, live, None).await.context("failed to start `dotnet test`; is the .NET SDK installed?")?;
    let mut results = Vec::new();
    for entry in std::fs::read_dir(results_dir.path())?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".trx") {
            continue;
        }
        let xml = std::fs::read_to_string(entry.path())?;
        results.extend(trx::parse(&xml, trx::framework_from_file_name(&name).as_deref())?);
    }
    let coverage = options.coverage.then(|| {
        // The test project's own files aren't what the tests cover.
        let base = project.parent().unwrap_or(results_dir.path());
        read_coverage(results_dir.path(), base, |file| is_under(file, base))
    });
    Ok(RunOutput { results, log: output.log, success: output.success, coverage })
}

/// The coverage reports under `dir` (each collector writes into a folder of its own),
/// merged, with relative file names resolved against `base` and without the files `skip`
/// says (the tests' own).
pub(crate) fn read_coverage(dir: &Path, base: &Path, skip: impl Fn(&Path) -> bool) -> Coverage {
    let mut coverage = Coverage::default();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                pending.push(path);
            } else if name.ends_with(".cobertura.xml") || name == "cobertura-coverage.xml" {
                match std::fs::read_to_string(&path).map_err(anyhow::Error::from).and_then(|xml| crate::cobertura::parse(&xml, base)) {
                    Ok(report) => coverage.merge(report),
                    Err(error) => log::warn!("{}: {error:#}", path.display()),
                }
            }
        }
    }
    canonical_coverage(coverage, skip)
}

/// `coverage` with its files by their real path, as editors know them (`/private/tmp`, not
/// `/tmp`, on macOS), without the files `skip` says.
pub(crate) fn canonical_coverage(coverage: Coverage, skip: impl Fn(&Path) -> bool) -> Coverage {
    let mut canonical = Coverage::default();
    for (file, lines) in coverage.files {
        if skip(&file) {
            continue;
        }
        let file = file.canonicalize().unwrap_or(file);
        if !skip(&file) {
            canonical.merge(Coverage { files: [(file, lines)].into_iter().collect() });
        }
    }
    canonical
}

/// Whether `file` is under `dir`, compared as given and by real path.
pub(crate) fn is_under(file: &Path, dir: &Path) -> bool {
    file.starts_with(dir) || dir.canonicalize().is_ok_and(|real| file.starts_with(real))
}

/// What a test command printed and how it ended.
pub struct Executed {
    pub stdout: String,
    pub stderr: String,
    /// Both streams as shown while it ran.
    pub log: String,
    pub success: bool,
}

/// Runs `command`, copying its output into `live` as it comes (stdout lines through
/// `show`, when given: tools whose stdout is JSON show its readable part). Dropping the
/// future kills the process and what it started (its process group).
///
/// Processes start with no blocked signals (`forge_process`): `dotnet` hangs after its
/// last test otherwise. The run ends when the process exits, not when its output closes:
/// build servers that outlive it can keep the pipes open for minutes.
pub async fn execute(mut command: smol::process::Command, live: LiveLog, show: Option<fn(&str) -> Option<String>>) -> Result<Executed> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    live.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let mut child = forge_process::spawn_unblocked(move || command.spawn())?;
    // Cancelling (dropping this future) stops the test hosts too, not only `dotnet`.
    let mut group = forge_process::GroupGuard::new(Some(child.id()));
    let stdout_text = LiveLog::default();
    let stderr_text = LiveLog::default();
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let drained = AtomicBool::new(false);
    let drain = async {
        smol::future::zip(append(stdout, vec![stdout_text.clone()], live.clone(), show), append(stderr, vec![stderr_text.clone()], live.clone(), None)).await;
        drained.store(true, Ordering::Relaxed);
        smol::future::pending::<()>().await
    };
    let mut drain = pin!(drain);
    let exited = async {
        loop {
            if let Some(status) = child.try_status()? {
                return anyhow::Ok(status);
            }
            smol::Timer::after(Duration::from_millis(250)).await;
        }
    };
    let status = smol::future::or(exited, async {
        drain.as_mut().await;
        unreachable!()
    })
    .await?;
    // It ended on its own: build servers it left behind stay for the next build.
    group.disarm();
    // Give the pipes a moment to deliver what the process printed last.
    smol::future::or(drain.as_mut(), async {
        for _ in 0..20 {
            if drained.load(Ordering::Relaxed) {
                break;
            }
            smol::Timer::after(Duration::from_millis(25)).await;
        }
    })
    .await;
    let take = |log: &LiveLog| log.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Ok(Executed { stdout: take(&stdout_text), stderr: take(&stderr_text), log: take(&live), success: status.success() })
}

/// Appends everything `stream` yields to `raw` and, line by line through `show`, to
/// `live`; multi-byte characters split across reads stay intact.
async fn append(stream: Option<impl AsyncRead + Unpin>, raw: Vec<LiveLog>, live: LiveLog, show: Option<fn(&str) -> Option<String>>) {
    let Some(mut stream) = stream else { return };
    let mut buf = vec![0u8; 8192];
    let mut pending = Vec::new();
    let mut line = String::new();
    let push = |text: &str, line: &mut String| {
        for log in &raw {
            log.lock().unwrap_or_else(|e| e.into_inner()).push_str(text);
        }
        match show {
            None => push_live(&live, text),
            Some(show) => {
                line.push_str(text);
                while let Some(end) = line.find('\n') {
                    let full: String = line.drain(..=end).collect();
                    if let Some(shown) = show(full.trim_end_matches('\n')) {
                        push_live(&live, &shown);
                    }
                }
            }
        }
    };
    while let Ok(n) = stream.read(&mut buf).await {
        if n == 0 {
            break;
        }
        pending.extend_from_slice(&buf[..n]);
        let valid = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => pending.len(),
        };
        let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
        pending.drain(..valid);
        push(&text, &mut line);
    }
    if !pending.is_empty() {
        let text = String::from_utf8_lossy(&pending).into_owned();
        push(&text, &mut line);
    }
    if !line.is_empty() {
        push("\n", &mut line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_debug_tasks() {
        use crate::discovery::{Kind, TestProject};
        let project = |kind: Kind, path: &str| TestProject { name: "p".into(), path: path.into(), kind, classes: vec![] };
        let default = ActiveBuild::default();
        let (dotnet, adapter) = debug_task(&project(Kind::Dotnet, "/s/T.csproj"), &Scope::Methods(vec!["Ns.A.B".into()]), &default).unwrap();
        assert_eq!((dotnet.command.as_str(), adapter), ("dotnet", "netcoredbg"));
        assert_eq!(dotnet.args, ["test", "\"/s/T.csproj\"", "--filter", "\"FullyQualifiedName=Ns.A.B\""]);
        let release = ActiveBuild { configuration: Some("Release".into()), ..Default::default() };
        let (dotnet, _) = debug_task(&project(Kind::Dotnet, "/s/T.csproj"), &Scope::Project, &release).unwrap();
        assert_eq!(dotnet.args, ["test", "\"/s/T.csproj\"", "-c", "Release"]);
        let (rust, adapter) = debug_task(&project(Kind::Rust { package: "core".into() }, "/r/Cargo.toml"), &Scope::Project, &default).unwrap();
        assert_eq!((rust.command.as_str(), adapter, rust.args[0].as_str()), ("cargo", "CodeLLDB", "test"));
        let (python, adapter) = debug_task(&project(Kind::Python, "/nonexistent/py/pyproject.toml"), &Scope::Methods(vec!["/nonexistent/py/tests/test_a.py::test_b".into()]), &default).unwrap();
        assert_eq!((python.command.as_str(), adapter), ("python3", "Debugpy"));
        assert_eq!(python.args, ["-m", "pytest", "tests/test_a.py::test_b"]);
        assert_eq!(python.cwd.as_deref(), Some("/nonexistent/py"));
        assert!(debug_task(&project(Kind::Node(crate::discovery::NodeRunner::Jest), "/n/package.json"), &Scope::Project, &default).is_none(), "Node tests get a ready session instead");
    }

    #[test]
    fn reads_missing_tools_from_errors() {
        let error: anyhow::Error = MissingTool { tool: "pytest-cov".into(), install: "python3 -m pip install pytest-cov".into() }.into();
        let missing = missing_tool(&error).unwrap();
        assert_eq!((missing.tool.as_str(), missing.install.as_str()), ("pytest-cov", "python3 -m pip install pytest-cov"));
        // As a remote host sends it back: text.
        let remote = anyhow::anyhow!("{error}").context("tests.run failed");
        assert_eq!(missing_tool(&remote).unwrap().install, "python3 -m pip install pytest-cov");
        assert!(missing_tool(&anyhow::anyhow!("build failed")).is_none());
    }

    #[test]
    fn reads_coverage_reports_without_the_tests() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("deep")).unwrap();
        let report = r#"<coverage><sources><source>/src/app</source></sources><packages><package><classes>
<class filename="lib.js"><lines><line number="1" hits="1"/></lines></class>
<class filename="lib.test.js"><lines><line number="1" hits="1"/></lines></class>
</classes></package></packages></coverage>"#;
        std::fs::write(dir.path().join("deep/cobertura-coverage.xml"), report).unwrap();
        std::fs::write(dir.path().join("other.xml"), "<not-coverage/>").unwrap();
        let coverage = read_coverage(dir.path(), Path::new("/src/app"), |file| file.to_string_lossy().contains(".test."));
        assert_eq!(coverage.files.keys().collect::<Vec<_>>(), [Path::new("/src/app/lib.js")]);
    }

    #[test]
    fn coverage_and_runsettings_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let with_coverlet = dir.path().join("A.Tests.csproj");
        std::fs::write(&with_coverlet, r#"<Project><ItemGroup><PackageReference Include="coverlet.collector" Version="6.0.4" /></ItemGroup></Project>"#).unwrap();
        let without = dir.path().join("B.Tests.csproj");
        std::fs::write(&without, r#"<Project><ItemGroup><PackageReference Include="Microsoft.NET.Test.Sdk" Version="17.14.1" /></ItemGroup></Project>"#).unwrap();
        let options = RunOptions { coverage: true, settings: Some("/s/ci.runsettings".into()), ..Default::default() };
        assert_eq!(dotnet_test_args(&with_coverlet, &options, false), ["--settings", "/s/ci.runsettings", "--collect", "XPlat Code Coverage;Format=cobertura"]);
        assert_eq!(dotnet_test_args(&without, &options, false)[3], "Code Coverage;Format=cobertura");
        assert!(dotnet_test_args(&without, &RunOptions::default(), false).is_empty());
        assert_eq!(dotnet_test_args(&without, &options, true)[2..], ["--coverage", "--coverage-output-format", "cobertura"]);
    }

    #[test]
    fn detects_microsoft_testing_platform() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("tests/A.Tests/A.Tests.csproj");
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        std::fs::write(&project, r#"<Project><ItemGroup><PackageReference Include="xunit.v3" /></ItemGroup></Project>"#).unwrap();
        assert!(!uses_testing_platform(&project), "no global.json: VSTest");
        std::fs::write(dir.path().join("global.json"), r#"{ "sdk": { "version": "10.0.100" }, "test": { "runner": "Microsoft.Testing.Platform" } }"#).unwrap();
        assert!(uses_testing_platform(&project));
        assert_eq!(testing_platform_trx_option(&project), "--report-xunit-trx");
        // The nearest global.json decides.
        std::fs::write(dir.path().join("tests/global.json"), r#"{ "sdk": { "version": "10.0.100" } }"#).unwrap();
        assert!(!uses_testing_platform(&project));
    }

    #[test]
    fn builds_filters() {
        assert_eq!(Scope::Project.filter(), None);
        assert_eq!(Scope::Class("Ns.FooTests".into()).filter().as_deref(), Some("FullyQualifiedName~Ns.FooTests."));
        assert_eq!(
            Scope::Methods(vec!["Ns.A.B".into(), "Ns.A.C".into()]).filter().as_deref(),
            Some("FullyQualifiedName=Ns.A.B|FullyQualifiedName=Ns.A.C")
        );
    }

    /// Needs the .NET SDK and an xUnit project with the tests of `fixtures/demo_net10.0.trx`:
    /// `FORGE_TESTS_DOTNET_PROJECT=/path/Demo.Tests.csproj cargo test -p forge-tests -- --ignored`
    #[test]
    #[ignore]
    fn runs_a_real_project() {
        let Ok(project) = std::env::var("FORGE_TESTS_DOTNET_PROJECT") else {
            return;
        };
        let project = std::path::PathBuf::from(project);
        let all = futures::executor::block_on(run_dotnet(&project, &Scope::Project, Default::default(), &Env::default(), &RunOptions::default())).unwrap();
        let outcome = |name: &str| all.results.iter().find(|r| r.display_name.ends_with(name)).map(|r| r.outcome);
        assert_eq!(outcome(".Adds"), Some(crate::trx::Outcome::Passed));
        assert_eq!(outcome(".Fails"), Some(crate::trx::Outcome::Failed));
        assert_eq!(all.results.len(), 5, "{}", all.log);

        let one = futures::executor::block_on(run_dotnet(&project, &Scope::Methods(vec!["Demo.Tests.MathTests.Doubles".into()]), Default::default(), &Env::default(), &RunOptions::default())).unwrap();
        assert_eq!(one.results.len(), 2, "both theory rows, nothing else: {}", one.log);
    }

    /// Stopping a run stops the test host `dotnet test` started, not only `dotnet`:
    /// `FORGE_TESTS_DOTNET_SLOW=/path/Slow.Tests.csproj cargo test -p forge-tests -- --ignored`
    /// with a test that sleeps for minutes.
    #[test]
    #[ignore]
    fn stopping_a_run_stops_the_test_host() {
        let Ok(project) = std::env::var("FORGE_TESTS_DOTNET_SLOW") else {
            return;
        };
        let project = std::path::PathBuf::from(project);
        let host = format!("{}.runtimeconfig.json", project.file_stem().unwrap().to_string_lossy());
        let running = || std::process::Command::new("pgrep").args(["-f", &host]).output().is_ok_and(|o| o.status.success());
        let live = LiveLog::default();
        smol::block_on(smol::future::or(
            async {
                run_dotnet(&project, &Scope::Project, live.clone(), &Env::default(), &RunOptions::default()).await.ok();
                panic!("the slow test finished");
            },
            async {
                // Until the test host runs the test, then a moment more.
                while !live.lock().unwrap().contains("test files matched") {
                    smol::Timer::after(Duration::from_millis(100)).await;
                }
                smol::Timer::after(Duration::from_secs(2)).await;
                assert!(running(), "the test host runs while the test does");
            },
        ));
        std::thread::sleep(forge_process::GRACE + Duration::from_secs(1));
        assert!(!running(), "the test host went with the run");
    }
}
