//! When something goes wrong: a crash report written when Forge panics (kept on this
//! machine, in `crashes/` of Forge's data folder), offered the next time Forge starts, and
//! Help › Create Diagnostics Report…, a text file with what helps to find out why (versions,
//! toolchains, language servers, settings, recent log, the last crash), with paths and
//! secrets left out. Forge sends none of it anywhere: it opens it for you to read and share
//! if you choose to.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use db::kvp::KeyValueStore;
use gpui::{App, AppContext as _, Context, Window, actions};
use util::ResultExt as _;
use workspace::notifications::{NotificationId, simple_message_notification::MessageNotification};
use workspace::{OpenOptions, Toast, Workspace};

actions!(
    forge,
    [
        /// Writes a report with Forge's versions, toolchains, settings and recent log (paths and secrets left out) and opens it, to attach to an issue.
        CreateDiagnosticsReport,
        /// Reveals the folder where Forge keeps its crash reports.
        OpenCrashReports
    ]
);

/// Log lines a crash report and a diagnostics report carry.
const CRASH_LOG_LINES: usize = 200;
const REPORT_LOG_LINES: usize = 500;
const SEEN_KEY: &str = "forge-crash-reported";

pub fn crashes_dir() -> PathBuf {
    paths::data_dir().join("crashes")
}

fn reports_dir() -> PathBuf {
    paths::data_dir().join("diagnostics")
}

/// Writes a crash report when Forge panics, then lets the panic go on as before. Call once,
/// early in `main`, after the data folder is set.
pub fn install_panic_hook() {
    let dir = crashes_dir();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".into());
        let location = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())).unwrap_or_default();
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let backtrace = std::backtrace::Backtrace::force_capture().to_string();
        // The log's lock may be the one held by the code that panicked: don't wait for it.
        let log = forge_output::app_log::try_recent(CRASH_LOG_LINES).unwrap_or_default();
        let report = crash_report(&message, &location, &thread, &backtrace, &log);
        if std::fs::create_dir_all(&dir).is_ok() {
            let name = format!("crash-{}.txt", chrono::Local::now().format("%Y%m%d-%H%M%S"));
            let _ = std::fs::write(dir.join(name), report);
        }
        previous(info);
    }));
}

fn crash_report(message: &str, location: &str, thread: &str, backtrace: &str, log: &[String]) -> String {
    format!(
        "Forge {version} crashed\n\nWhen:     {when}\nSystem:   {os} {arch}\nThread:   {thread}\nWhere:    {location}\nMessage:  {message}\n\nBacktrace:\n{backtrace}\n\nLast {n} log lines:\n{log}\n",
        version = env!("CARGO_PKG_VERSION"),
        when = chrono::Local::now().to_rfc3339(),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        n = log.len(),
        log = log.join("\n"),
    )
}

/// The first line that says what went wrong: `Message:` of a crash report.
fn crash_summary(report: &str) -> Option<String> {
    report.lines().find_map(|l| l.strip_prefix("Message:")).map(|m| m.trim().chars().take(160).collect())
}

/// Crash reports, newest first.
fn crash_reports() -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(crashes_dir()) else { return Vec::new() };
    let mut reports: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "txt")).collect();
    // Named by time, so by name is by time.
    reports.sort();
    reports.reverse();
    reports
}

pub fn init(cx: &mut App) {
    static OFFERED: AtomicBool = AtomicBool::new(false);
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        workspace.register_action(|workspace, _: &CreateDiagnosticsReport, window, cx| create_report(workspace, window, cx));
        workspace.register_action(|_, _: &OpenCrashReports, _, cx| {
            let dir = crashes_dir();
            let _ = std::fs::create_dir_all(&dir);
            cx.reveal_path(&dir);
        });
        // The first window tells about a crash since last time, once.
        if window.is_some() && !OFFERED.swap(true, Ordering::SeqCst) {
            offer_crash_report(workspace, cx);
        }
    })
    .detach();
}

/// Tells about the newest crash report not told about yet (from an earlier run).
fn offer_crash_report(_: &mut Workspace, cx: &mut Context<Workspace>) {
    let kvp = KeyValueStore::global(cx);
    cx.spawn(async move |workspace, cx| {
        let found = cx
            .background_spawn(async move {
                let newest = crash_reports().into_iter().next()?;
                let name = newest.file_name()?.to_string_lossy().into_owned();
                let seen = kvp.read_kvp(SEEN_KEY).ok().flatten();
                if seen.as_deref() == Some(name.as_str()) {
                    return None;
                }
                kvp.write_kvp(SEEN_KEY.into(), name).await.log_err();
                let summary = std::fs::read_to_string(&newest).ok().and_then(|r| crash_summary(&r)).unwrap_or_default();
                Some((newest, summary))
            })
            .await;
        let Some((report, summary)) = found else { return };
        workspace
            .update(cx, |workspace, cx| {
                struct CrashReported;
                workspace.show_notification(NotificationId::unique::<CrashReported>(), cx, move |cx| {
                    let report = report.clone();
                    cx.new(move |cx| {
                        let message = if summary.is_empty() {
                            "Forge stopped because of an internal error last time. The crash report stays on this machine: nothing was sent.".to_string()
                        } else {
                            format!("Forge stopped because of an internal error last time: “{summary}”. The crash report stays on this machine: nothing was sent.")
                        };
                        MessageNotification::new(message, cx)
                            .with_title("Forge closed unexpectedly")
                            .show_suppress_button(false)
                            .primary_message("Create Diagnostics Report")
                            .primary_on_click(|window, cx| window.dispatch_action(Box::new(CreateDiagnosticsReport), cx))
                            .secondary_message("Open Crash Report")
                            .secondary_on_click(move |window, cx| {
                                let path = report.clone();
                                if let Some(workspace) = window.root::<workspace::MultiWorkspace>().flatten().map(|mw| mw.read(cx).workspace().clone()) {
                                    workspace.update(cx, |ws, cx| ws.open_abs_path(path, OpenOptions::default(), window, cx).detach());
                                }
                            })
                    })
                });
            })
            .ok();
    })
    .detach();
}

/// What a report says about the project open in the window.
struct ProjectInfo {
    folders: usize,
    remote: bool,
    language_servers: Vec<String>,
    run_targets: Vec<String>,
    environment: Option<String>,
}

fn create_report(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let project = workspace.project().read(cx);
    let mut language_servers: Vec<String> = project.language_server_statuses(cx).map(|(_, status)| status.name.to_string()).collect();
    language_servers.sort();
    language_servers.dedup();
    let controller = forge_run::RunController::for_workspace(&cx.entity(), cx);
    let (run_targets, environment) = controller
        .map(|c| {
            let c = c.read(cx);
            let mut kinds: Vec<String> = c.targets().iter().map(|t| t.kind.label().to_string()).collect();
            kinds.dedup();
            (kinds, c.environment())
        })
        .unwrap_or_default();
    let info = ProjectInfo { folders: project.visible_worktrees(cx).count(), remote: forge_ui::is_remote(project), language_servers, run_targets, environment };
    let log = forge_output::app_log::lines_since(0).0;
    cx.spawn_in(window, async move |workspace, cx| {
        let written = cx
            .background_spawn(async move {
                let text = build_report(&info, &toolchains(), &log);
                let dir = reports_dir();
                std::fs::create_dir_all(&dir)?;
                let path = dir.join(format!("forge-diagnostics-{}.md", chrono::Local::now().format("%Y%m%d-%H%M%S")));
                std::fs::write(&path, text)?;
                anyhow::Ok(path)
            })
            .await;
        workspace
            .update_in(cx, |workspace, window, cx| match written {
                Ok(path) => {
                    workspace.open_abs_path(path.clone(), OpenOptions::default(), window, cx).detach();
                    struct ReportWritten;
                    let message = format!("Saved in {}. Read it before you share it: paths and secrets are left out, but it's yours to check.", path.display());
                    workspace.show_toast(Toast::new(NotificationId::unique::<ReportWritten>(), message), cx);
                }
                Err(error) => workspace.show_error(error.context("Couldn't write the diagnostics report"), cx),
            })
            .ok();
    })
    .detach();
}

/// The versions of the tools Forge runs, each asked with a time limit.
fn toolchains() -> Vec<(String, String)> {
    let tools: &[(&str, &[&str])] = &[
        ("git", &["--version"]),
        ("dotnet", &["--version"]),
        ("cargo", &["--version"]),
        ("rustc", &["--version"]),
        ("go", &["version"]),
        ("node", &["--version"]),
        ("python3", &["--version"]),
        ("gh", &["--version"]),
        ("docker", &["--version"]),
    ];
    let handles: Vec<_> = tools
        .iter()
        .map(|(tool, args)| {
            let (tool, args) = (tool.to_string(), args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn({
                let tool = tool.clone();
                move || {
                    let program = forge_process::resolve(&tool, None);
                    let version = forge_process::std_command(program).args(&args).output().ok().filter(|o| o.status.success()).map(|o| {
                        let text = if o.stdout.is_empty() { o.stderr } else { o.stdout };
                        String::from_utf8_lossy(&text).lines().next().unwrap_or_default().trim().to_string()
                    });
                    let _ = tx.send(version);
                }
            });
            (tool, rx)
        })
        .collect();
    handles
        .into_iter()
        .map(|(tool, rx)| {
            let version = match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Some(version)) => version,
                Ok(None) => "not found".into(),
                Err(_) => "didn't answer in 5 s".into(),
            };
            (tool, version)
        })
        .collect()
}

fn build_report(info: &ProjectInfo, tools: &[(String, String)], log: &[String]) -> String {
    use std::fmt::Write as _;
    let home = std::env::home_dir();
    let home = home.as_deref();
    let mut out = String::new();
    let _ = writeln!(out, "# Forge diagnostics report\n");
    let _ = writeln!(out, "Written {} on this machine. Nothing was sent anywhere; paths under your home folder show as `~` and secret-looking values as `<redacted>`.\n", chrono::Local::now().to_rfc3339());
    let _ = writeln!(out, "## Forge\n");
    let _ = writeln!(out, "- Version: {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "- System: {} {} ({})", std::env::consts::OS, std::env::consts::ARCH, os_details());
    if let Some(session) = std::env::var_os("XDG_SESSION_TYPE") {
        let _ = writeln!(out, "- Session: {}", session.to_string_lossy());
    }
    let _ = writeln!(out, "- Data folder: {}", redact(&paths::data_dir().display().to_string(), home));
    let _ = writeln!(out, "\n## Project\n");
    let _ = writeln!(out, "- Folders: {}{}", info.folders, if info.remote { " (remote)" } else { "" });
    let _ = writeln!(out, "- Run targets: {}", if info.run_targets.is_empty() { "none".into() } else { info.run_targets.join(", ") });
    let _ = writeln!(out, "- Run environment: {}", info.environment.as_deref().unwrap_or("none"));
    let _ = writeln!(out, "- Language servers: {}", if info.language_servers.is_empty() { "none".into() } else { info.language_servers.join(", ") });
    let _ = writeln!(out, "\n## Toolchains\n");
    for (tool, version) in tools {
        let _ = writeln!(out, "- {tool}: {}", redact(version, home));
    }
    let _ = writeln!(out, "\n## Settings\n");
    match std::fs::read_to_string(paths::settings_file()) {
        Ok(text) => {
            let _ = writeln!(out, "```jsonc\n{}\n```", redact(&text, home).trim_end());
        }
        Err(_) => {
            let _ = writeln!(out, "(none: the defaults)");
        }
    }
    let crashes = crash_reports();
    let _ = writeln!(out, "\n## Crashes\n");
    if crashes.is_empty() {
        let _ = writeln!(out, "None recorded.");
    } else {
        for crash in crashes.iter().take(10) {
            let summary = std::fs::read_to_string(crash).ok().and_then(|r| crash_summary(&r)).unwrap_or_default();
            let name = crash.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let _ = writeln!(out, "- {name}: {}", redact(&summary, home));
        }
        if let Some(text) = crashes.first().and_then(|c| std::fs::read_to_string(c).ok()) {
            let _ = writeln!(out, "\nThe latest:\n\n```\n{}\n```", redact(&text, home).trim_end());
        }
    }
    let recent = &log[log.len().saturating_sub(REPORT_LOG_LINES)..];
    let _ = writeln!(out, "\n## Log (last {} lines)\n", recent.len());
    let _ = writeln!(out, "```\n{}\n```", redact(&recent.join("\n"), home));
    out
}

fn os_details() -> String {
    if cfg!(target_os = "linux") {
        let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
        if let Some(name) = release.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")) {
            return name.trim_matches('"').to_string();
        }
    }
    "details unknown".into()
}

/// `text` with the home folder as `~`, and what looks like a secret replaced: values of
/// keys named like one (token, secret, password, api key…), bearer tokens, and the shapes
/// of well-known tokens (GitHub, OpenAI and Anthropic keys, AWS key ids, JWTs).
pub fn redact(text: &str, home: Option<&Path>) -> String {
    let mut text = text.to_string();
    if let Some(home) = home.map(|h| h.to_string_lossy().into_owned()).filter(|h| h.len() > 1) {
        text = text.replace(&home, "~");
    }
    let secret_key = |key: &str| {
        let key = key.to_ascii_lowercase().replace(['-', '_', ' '], "");
        ["token", "secret", "password", "passwd", "apikey", "accesskey", "privatekey", "credential", "connectionstring", "authorization"].iter().any(|s| key.contains(s))
    };
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let mut line = line.to_string();
        // "key": "value" (JSON) and key=value / key: value.
        for separator in ["\":", "=", ": "] {
            if let Some(at) = line.find(separator) {
                let key = line[..at].trim().trim_matches(['"', '\'', '-', ' ']).rsplit([' ', '.', '"']).next().unwrap_or_default().to_string();
                if !key.is_empty() && secret_key(&key) {
                    let value = line[at + separator.len()..].trim();
                    if !value.is_empty() && value != "{" && value != "[" && value != "null," && value != "null" {
                        let trailing = if value.ends_with(',') { "," } else { "" };
                        let quote = if value.starts_with('"') { "\"" } else { "" };
                        let space = if separator == "=" { "" } else { " " };
                        line = format!("{}{}{space}{quote}<redacted>{quote}{trailing}", &line[..at], separator.trim_end());
                    }
                    break;
                }
            }
        }
        lines.push(line);
    }
    let mut text = lines.join("\n");
    for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "sk-ant-", "sk-", "xoxb-", "xoxp-", "AKIA", "Bearer ", "bearer ", "eyJ"] {
        let mut out = String::new();
        let mut rest = text.as_str();
        while let Some(at) = rest.find(prefix) {
            let token_end = rest[at + prefix.len()..].find(|c: char| !(c.is_ascii_alphanumeric() || "-_.=/+".contains(c))).map(|e| at + prefix.len() + e).unwrap_or(rest.len());
            let body = &rest[at + prefix.len()..token_end];
            // Short ones are words ("sk-learn"), not keys.
            if body.len() >= 16 {
                out.push_str(&rest[..at]);
                out.push_str(prefix);
                out.push_str("<redacted>");
            } else {
                out.push_str(&rest[..token_end]);
            }
            rest = &rest[token_end..];
        }
        out.push_str(rest);
        text = out;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_paths_and_secrets() {
        let home = Path::new("/home/ana");
        let text = r#"{
  "github_token": "ghp_abcdefghijklmnopqrstuvwxyz0123",
  "theme": "One Dark",
  "agent": { "api_key": "sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaa", "model": "x" },
  "password": null
}
opened /home/ana/src/shop
Authorization: Bearer abcdefghijklmnopqrstuvwxyz
DB_PASSWORD=hunter2hunter2
using sk-learn and a token ghs_0123456789abcdef0123 in a log line"#;
        let redacted = redact(text, Some(home));
        assert!(!redacted.contains("ghp_abcdef"), "{redacted}");
        assert!(redacted.contains("\"github_token\": \"<redacted>\","), "{redacted}");
        assert!(redacted.contains("\"theme\": \"One Dark\""), "other settings stay");
        assert!(!redacted.contains("api03-aaaa"), "{redacted}");
        assert!(redacted.contains("opened ~/src/shop"));
        assert!(!redacted.contains("abcdefghijklmnopqrstuvwxyz"), "{redacted}");
        assert!(redacted.contains("DB_PASSWORD=<redacted>"), "{redacted}");
        assert!(redacted.contains("sk-learn"), "short look-alikes stay");
        assert!(redacted.contains("ghs_<redacted>"), "{redacted}");
        assert!(redacted.contains("\"password\": null"), "nothing to hide");
    }

    #[test]
    fn crash_reports_say_what_happened() {
        let report = crash_report("index out of bounds", "src/x.rs:1:2", "main", "0: frame", &["12:00:00 INFO  started".into()]);
        assert_eq!(crash_summary(&report).as_deref(), Some("index out of bounds"));
        assert!(report.contains("Where:    src/x.rs:1:2"));
        assert!(report.contains("12:00:00 INFO  started"));
    }

    #[test]
    fn the_report_has_its_sections() {
        let info = ProjectInfo { folders: 1, remote: false, language_servers: vec!["rust-analyzer".into()], run_targets: vec!["Rust".into()], environment: Some("dev".into()) };
        let report = build_report(&info, &[("git".into(), "git version 2.45".into())], &["a line".into()]);
        for section in ["## Forge", "## Project", "## Toolchains", "## Settings", "## Crashes", "## Log (last 1 lines)", "- Run environment: dev", "- git: git version 2.45", "rust-analyzer"] {
            assert!(report.contains(section), "{section} in\n{report}");
        }
    }
}
