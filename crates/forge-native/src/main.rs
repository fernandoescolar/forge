//! Forge native shell: a GPUI application built on Zed's workspace, editor and terminal.
//!
//! This is deliberately a *slim* subset of Zed's own `main`: no collaboration, Zed AI,
//! telemetry or extension marketplace (Forge updates itself from its own releases:
//! `forge_update`). Forge-specific surfaces (ACP agent
//! panel, React extension host) are added as workspace panels.

// Release builds on Windows are GUI programs: no console window opens with them.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app_menu_bar;
mod branding;
mod config_files;
mod docks;
mod elevated_save;
mod external_changes;
mod local_history;
mod menus;
mod notification_center;
mod search_bars;
mod settings_view;
// Used on Linux and Windows; built on macOS too so its tests run there.
#[cfg(any(unix, windows))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod single_instance;
mod debug_console;
mod diagnostics;
mod open_editors;
mod search_everywhere;
mod todo_panel;
mod prompts;
mod remote;
mod previews;
mod problems;
mod statusbar;
mod theme;
mod titlebar;
mod user_keymap;
mod welcome;
mod window_colors;
mod windows;

use ::theme::ActiveTheme as _;
use anyhow::Context as _;
use assets::Assets;
use client::{Client, UserStore};
use db::kvp::KeyValueStore;
use fs::{Fs, RealFs};
use gpui::TaskExt as _;
use gpui::{App, AppContext as _, Application, QuitMode, UpdateGlobal as _, actions};
use gpui_tokio::Tokio;
use language::LanguageRegistry;
use project_panel::ProjectPanel;
use reqwest_client::ReqwestClient;
use session::{AppSession, Session};
use settings::{KeybindSource, KeymapFile, SettingsStore};
use std::{path::PathBuf, sync::Arc};
use terminal_view::terminal_panel::TerminalPanel;
use util::ResultExt as _;
use workspace::{AppState, OpenOptions, Workspace, WorkspaceStore};

actions!(forge, [Quit]);

/// Asks a Forge for a new window, as `forge --new-window` and among the paths passed on to
/// the Forge that runs (which it can't be mistaken for: a path has no leading `--` here).
const NEW_WINDOW_ARG: &str = "--new-window";

/// Adds the usual install folders Forge's `PATH` lacks (and `DOTNET_ROOT`), see
/// [`forge_toolchain::catalog::startup_env`].
fn adopt_usual_places() {
    let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from) else { return };
    for (name, value) in forge_toolchain::catalog::startup_env(std::env::var_os("PATH").as_deref(), std::env::var_os("DOTNET_ROOT").as_deref(), &home, &forge_toolchain::catalog::usual_places(&home)) {
        log::info!("{name}={}", value.to_string_lossy());
        unsafe { std::env::set_var(name, value) };
    }
}

fn main() {
    // Zed captures the login-shell environment by re-running the current executable with
    // `--printenv` from inside that shell; answer like Zed does instead of opening a window.
    if std::env::args().nth(1).as_deref() == Some("--printenv") {
        util::shell_env::print_env();
        return;
    }
    // Claude Code's hook for the commands its agents run (see `forge_agents::shell_guard`),
    // and the commands it rewrites them into (see `forge_agents::shell_translate`).
    // The password helper that `git` and `sudo` run (Zed's askpass): it hands the prompt to
    // the running Forge, which asks in a dialog, and prints the answer.
    if let Some(socket) = std::env::args().nth(1).as_deref().and_then(|arg| arg.strip_prefix("--askpass=")) {
        askpass::main(socket);
        return;
    }
    if std::env::args().nth(1).as_deref() == Some(forge_agents::shell_guard::HOOK_ARG) {
        forge_agents::shell_guard::run_hook(std::env::args().nth(2).as_deref());
        return;
    }
    if std::env::args().nth(1).as_deref() == Some(forge_agents::shell_translate::EXEC_ARG) {
        let args: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(forge_agents::shell_translate::run_exec(&args));
    }
    if std::env::args().nth(1).as_deref() == Some(forge_agents::lean::SHELL_ARG) {
        let args: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(forge_agents::lean::run_shell(&args));
    }

    // Same filtering and stderr output as before; the Output panel also gets a copy.
    forge_output::app_log::install(env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,zbus=warn,tracing::span=warn")));

    // Tools where their installers put them (`~/.dotnet`, `~/.cargo/bin`…), for everything
    // Forge runs, before the user logs in again (see `forge_toolchain::catalog::startup_env`).
    adopt_usual_places();

    // Keep Forge's settings, database and caches apart from an installed Zed.
    let data_dir = forge_remote_server::data_dir();
    paths::set_custom_data_dir(&data_dir.to_string_lossy());
    // A panic leaves a crash report in the data folder, offered at the next start.
    diagnostics::install_panic_hook();
    // Forge's own server on remote hosts, apart from Zed's.
    forge_remote_server::use_forge_names();
    // The prompts and errors about Node and npm permissions name Forge.
    managed_resources::set_app_name("Forge");

    let paths = startup_paths(std::env::args().skip(1));
    let (open_tx, mut open_rx) = futures::channel::mpsc::unbounded::<Vec<PathBuf>>();

    // Linux and Windows: a Forge that is already running opens the paths instead (`forge .`
    // from a terminal); else this one listens for later ones.
    #[cfg(any(target_os = "linux", windows))]
    match single_instance::claim(&single_instance::endpoint(&data_dir), &paths) {
        Ok(single_instance::Instance::Forwarded) => return,
        Ok(single_instance::Instance::First(listener)) => {
            let open_tx = open_tx.clone();
            single_instance::serve(listener, move |paths| {
                open_tx.unbounded_send(paths).ok();
            });
        }
        Err(e) => log::warn!("couldn't make sure only one Forge runs: {e}"),
    }

    let app = Application::with_platform(gpui_platform::current_platform(false)).with_assets(branding::ForgeAssets);
    let app_db = db::AppDatabase::new();
    let session = app
        .background_executor()
        .spawn(Session::new(uuid::Uuid::new_v4().to_string(), KeyValueStore::from_app_db(&app_db)));
    // Opened from Finder or the Dock, Forge gets launchd's minimal PATH, without `dotnet`,
    // `node` and the rest; take the login shell's environment like Zed does.
    let shell_env_loaded = if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        app.background_executor().spawn(async {
            #[cfg(unix)]
            util::load_login_shell_environment().await.log_err();
            // The login shell may have put its own PATH in place: add them again.
            adopt_usual_places();
        })
    } else {
        gpui::Task::ready(())
    };
    let fs: Arc<dyn Fs> = RealFs::new(None, app.background_executor());
    // Files/folders dropped on the Dock icon or opened with "Open With → Forge".
    app.on_open_urls(move |urls| {
        let paths: Vec<PathBuf> = urls.iter().filter_map(|u| url::Url::parse(u).ok()?.to_file_path().ok()).collect();
        if !paths.is_empty() {
            let _ = open_tx.unbounded_send(paths);
        }
    });

    app.run(move |cx| {
        cx.set_global(app_db);
        menu::init();
        zed_actions::init();
        release_channel::init(semver(env!("CARGO_PKG_VERSION")), cx);
        // Who system notifications come from.
        cx.set_app_identity("dev.forge.ide", "Forge");
        gpui_tokio::init(cx);
        // Zed's bundled Lilex and IBM Plex: where text falls back to when the configured
        // font (Hack Nerd Font Mono) isn't installed, instead of a proportional system font.
        Assets.load_fonts(cx).log_err();
        settings::init(cx);
        apply_forge_defaults(cx);
        config_files::ensure();
        watch_settings(fs.clone(), cx);

        let http = {
            let _guard = Tokio::handle(cx).enter();
            ReqwestClient::user_agent(&format!("Forge/{} ({})", env!("CARGO_PKG_VERSION"), std::env::consts::OS))
                .expect("could not start HTTP client")
        };
        cx.set_http_client(Arc::new(http));
        <dyn Fs>::set_global(fs.clone(), cx);

        let client = Client::production(cx);
        let mut languages = LanguageRegistry::new(cx.background_executor().clone());
        languages.set_language_server_download_dir(paths::languages_dir().clone());
        let languages = Arc::new(languages);
        // Node and npm wait for the login shell's environment.
        cx.set_global(managed_resources::ShellEnvironmentLoaded(futures::FutureExt::shared(shell_env_loaded)));
        let managed_resources = AppState::create_managed_resources(fs.clone(), cx);
        languages::init(languages.clone(), fs.clone(), managed_resources.clone(), cx);
        forge_languages::init(languages.clone(), cx);
        let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
        let workspace_store = cx.new(|cx| WorkspaceStore::new(client.clone(), cx));
        Client::set_global(client.clone(), cx);
        project::Project::init(&client, cx);
        client::init(&client, cx);

        let session = cx.foreground_executor().block_on(session);
        let app_state = Arc::new(AppState {
            languages,
            client,
            user_store,
            workspace_store,
            fs: fs.clone(),
            build_window_options,
            managed_resources,
            session: cx.new(|cx| AppSession::new(session, cx)),
        });
        AppState::set_global(app_state.clone(), cx);

        theme_settings::init(::theme::LoadThemes::All(Box::new(Assets)), cx);
        theme::init(fs.clone(), cx);
        theme::connect_syntax_highlighting(app_state.languages.clone(), cx);
        editor::init(cx);
        // An empty model registry: Zed's git panel looks it up (commit messages), but
        // Forge adds no models — its agents come through ACP.
        language_model::init(cx);
        workspace::init(app_state.clone(), cx);
        command_palette::init(cx);
        go_to_line::init(cx);
        file_finder::init(cx);
        search::init(cx);
        search_bars::init(cx);
        problems::init(cx);
        project_panel::init(cx);
        terminal_view::init(cx);
        dap_adapters::init(cx);
        debugger_ui::init(cx);
        theme_selector::init(cx);
        diagnostics::init(cx);
        outline::init(cx);
        tab_switcher::init(cx);
        markdown_preview::init(cx);
        svg_preview::init(cx);
        tabular_data_preview::init(cx);
        call_hierarchy::init(cx);
        project_bookmarks::init(cx);
        keymap_editor::init(cx);
        previews::init(cx);
        image_viewer::init(cx);
        forge_extension_host::init(cx);
        forge_agents::init(cx);
        forge_tests::init(cx);
        forge_run::init(cx);
        forge_http::init(cx);
        forge_toolchain::init(cx);
        forge_github::init(cx);
        forge_update::init(cx);
        remote::init(cx);
        forge_output::init(cx);
        forge_git::init(cx);
        forge_dotnet::init(cx);
        forge_deps::init(cx);
        prompts::init(cx);
        menus::init(cx);
        windows::init(cx);
        open_editors::init(cx);
        todo_panel::init(cx);
        search_everywhere::init(cx);
        debug_console::init(cx);
        docks::init(cx);
        docks::init_modes(cx);
        window_colors::init(cx);
        notification_center::init(cx);
        local_history::init(cx);
        settings_view::init(cx);
        external_changes::init(cx);
        elevated_save::init(cx);
        diagnostics::init(cx);
        titlebar::init(cx);
        // Extension panels and commands appear in the menus: set them again when they change.
        if let Some(host) = forge_extension_host::ExtensionHost::global(cx) {
            let mut signature = menus::extension_menus_signature(cx);
            cx.observe(&host, move |_, cx| {
                let now = menus::extension_menus_signature(cx);
                if now != signature {
                    signature = now;
                    menus::refresh(cx);
                }
            })
            .detach();
        }

        load_keymap(cx);
        // After the key bindings: macOS writes the shortcuts into its menu items.
        cx.set_menus(menus::app_menus(cx));
        menus::track_state(cx);
        user_keymap::init(fs.clone(), cx);
        cx.set_quit_mode(QuitMode::LastWindowClosed);
        add_panels_to_new_workspaces(cx);

        // The windows of the last session come back as they were (projects, tabs, docks),
        // however Forge is started. Then the folders or files it was started with open, in a
        // window of their own (or the restored window that already shows them). With nothing
        // to restore or open, an empty window on the welcome page (⌘O opens a folder).
        {
            let app_state = app_state.clone();
            cx.spawn(async move |cx| {
                let restored = restore_last_session(&app_state, cx).await;
                // Nothing runs yet: a new window asked for is just Forge starting.
                let paths: Vec<PathBuf> = paths.into_iter().filter(|p| p.as_os_str() != NEW_WINDOW_ARG).collect();
                if !paths.is_empty() {
                    open_startup_paths(paths, app_state.clone(), cx).await.context("failed to open the initial window").log_err();
                } else if !restored {
                    let open = cx.update(|cx| {
                        workspace::open_new(OpenOptions::default(), app_state.clone(), cx, |ws, window, cx| welcome::show(ws, window, cx))
                    });
                    open.await.context("failed to open the initial window").log_err();
                }
            })
            .detach();
        }
        cx.spawn(async move |cx| {
            use futures::StreamExt as _;
            while let Some(paths) = open_rx.next().await {
                // Another `forge` without paths: just come to the front.
                if paths.is_empty() {
                    cx.update(|cx| cx.activate(true));
                    continue;
                }
                // `forge --new-window`: the desktop's and the Jump List's New Window.
                if paths.iter().any(|p| p.as_os_str() == NEW_WINDOW_ARG) {
                    cx.update(|cx| cx.dispatch_action(&workspace::NewWindow));
                }
                let paths: Vec<PathBuf> = paths.into_iter().filter(|p| p.as_os_str() != NEW_WINDOW_ARG).collect();
                if paths.is_empty() {
                    continue;
                }
                open_startup_paths(paths.clone(), app_state.clone(), cx).await.with_context(|| format!("failed to open {paths:?}")).log_err();
            }
        })
        .detach();
        cx.activate(true);
    });
}

/// Opens what Forge was started with, or what another `forge` passed on: local folders and
/// files in a window of their own, `ssh://` addresses on their hosts (see `remote`).
async fn open_startup_paths(paths: Vec<PathBuf>, app_state: Arc<AppState>, cx: &mut gpui::AsyncApp) -> anyhow::Result<()> {
    let mut local = Vec::new();
    let mut remote = Vec::new();
    for path in paths {
        match remote::ssh_target(&path) {
            Some(target) => remote.push(target?),
            None => local.push(path),
        }
    }
    if !local.is_empty() {
        cx.update(|cx| workspace::open_paths(&local, app_state.clone(), own_window(), cx)).await?;
    }
    if !remote.is_empty() {
        remote::open_ssh_targets(remote, app_state, cx).await?;
    }
    Ok(())
}

/// Opening folders or files from outside (the command line, the Dock, Open With): in a window
/// of their own, or the one that already shows them; never added to another window's sidebar.
pub(crate) fn own_window() -> OpenOptions {
    OpenOptions { add_dirs_to_sidebar: false, ..OpenOptions::default() }
}

/// Reopens the windows that were open when Forge last ended (quit, or the last window
/// closed), each with its tabs, splits and docks; `restore_on_startup` in settings.json
/// chooses that, only the last project ("last_workspace") or nothing ("empty_tab"). Returns
/// whether any window opened.
async fn restore_last_session(app_state: &Arc<AppState>, cx: &mut gpui::AsyncApp) -> bool {
    use settings::Settings as _;
    use workspace::{RestoreOnStartupBehavior, WorkspaceSettings};
    let (behavior, db, last_session) = cx.update(|cx| {
        let session = app_state.session.read(cx);
        (
            WorkspaceSettings::get_global(cx).restore_on_startup,
            workspace::WorkspaceDb::global(cx),
            session.last_session_id().map(|id| (id.to_string(), session.last_session_window_stack())) as Option<(String, Option<Vec<gpui::WindowId>>)>,
        )
    });
    let locations = match (behavior, last_session) {
        (RestoreOnStartupBehavior::LastSession, Some((id, window_stack))) => {
            let ordered = window_stack.is_some();
            let mut locations = workspace::last_session_workspace_locations(&db, &id, window_stack, app_state.fs.as_ref()).await.unwrap_or_default();
            // Front-to-back: open the frontmost window last, so it ends up in front.
            if ordered {
                locations.reverse();
            }
            locations
        }
        (RestoreOnStartupBehavior::EmptyTab | RestoreOnStartupBehavior::Launchpad, _) => Vec::new(),
        _ => workspace::last_opened_workspace_location(&db, app_state.fs.as_ref())
            .await
            .map(|(workspace_id, location, paths)| vec![workspace::SessionWorkspace { workspace_id, location, paths, window_id: None }])
            .unwrap_or_default(),
    };
    let locations: Vec<_> = locations.into_iter().filter(|l| matches!(l.location, workspace::SerializedWorkspaceLocation::Local)).collect();
    if locations.is_empty() {
        return false;
    }
    let multi_workspaces = cx.update(|cx| workspace::read_serialized_multi_workspaces(locations, cx));
    let mut restored = false;
    for multi_workspace in multi_workspaces {
        match workspace::restore_multiworkspace(multi_workspace, app_state.clone(), cx).await {
            Ok(_) => restored = true,
            Err(error) => log::error!("failed to restore a window: {error:#}"),
        }
    }
    restored
}

/// `forge [PATH...]`: folders become worktrees, files open in editors. With no paths (a
/// Finder or Dock launch, or `forge` alone in a terminal) nothing opens beyond the windows
/// of the last session; `forge .` opens the current directory. macOS may add a `-psn_…`
/// argument to GUI launches; it is ignored.
fn startup_paths(args: impl Iterator<Item = String>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut args = args.filter(|a| !a.starts_with("-psn_"));
    while let Some(arg) = args.next() {
        // The Jump List's only task, New Window, which Windows starts with this.
        if arg == "--dock-action" {
            args.next();
            paths.push(PathBuf::from(NEW_WINDOW_ARG));
        } else if arg == NEW_WINDOW_ARG {
            paths.push(PathBuf::from(arg));
        } else {
            let path = PathBuf::from(arg);
            paths.push(if remote::ssh_target(&path).is_some() { path } else { path.canonicalize().or_else(|_| std::path::absolute(&path)).unwrap_or(path) });
        }
    }
    paths
}

fn semver(v: &str) -> semver::Version {
    v.parse().expect("CARGO_PKG_VERSION is semver")
}

/// Layers `assets/forge-defaults.json` over Zed's defaults, so Forge ships its own look and
/// opinions while users still override everything in their settings.json.
fn apply_forge_defaults(cx: &mut App) {
    let result = default_settings_value().and_then(|defaults| SettingsStore::update_global(cx, |store, cx| store.set_default_settings(&defaults.to_string(), cx)));
    result.context("failed to apply Forge default settings").log_err();
}

/// The built-in defaults with Forge's on top: what a setting is when settings.json
/// doesn't set it.
pub fn default_settings_value() -> anyhow::Result<serde_json::Value> {
    fn merge(base: &mut serde_json::Value, overlay: &serde_json::Value) {
        match (base, overlay) {
            (serde_json::Value::Object(b), serde_json::Value::Object(o)) => {
                for (k, v) in o {
                    merge(b.entry(k.clone()).or_insert(serde_json::Value::Null), v);
                }
            }
            (b, o) => *b = o.clone(),
        }
    }
    let mut defaults: serde_json::Value = serde_json_lenient::from_str(&settings::default_settings())?;
    let forge: serde_json::Value = serde_json_lenient::from_str(include_str!("../assets/forge-defaults.json"))?;
    merge(&mut defaults, &forge);
    Ok(defaults)
}

fn watch_settings(fs: Arc<dyn Fs>, cx: &mut App) {
    SettingsStore::update_global(cx, move |store, cx| {
        store.watch_settings_files(fs, cx, |_, result, _| {
            if let settings::ParseStatus::Failed { error } = result.parse_status {
                log::error!("settings error: {error}");
            }
        });
    });
}

/// Zed's keymap names window commands of its `zed` crate, which Forge doesn't have (the ones
/// that couldn't load would leave ⌘H, ⌘M or F11 doing nothing): Forge's own, in their place.
fn default_keymap() -> String {
    const OWN_ACTIONS: &[(&str, &str)] = &[
        ("\"zed::Hide\"", "\"forge::Hide\""),
        ("\"zed::HideOthers\"", "\"forge::HideOthers\""),
        ("\"zed::Minimize\"", "\"forge::Minimize\""),
        ("\"zed::ToggleFullScreen\"", "\"forge::ToggleFullScreen\""),
        ("\"zed::OpenSettingsFile\"", "\"forge::OpenSettingsFile\""),
    ];
    OWN_ACTIONS.iter().fold(settings::default_keymap().into_owned(), |keymap, (zed, forge)| keymap.replace(zed, forge))
}

fn load_keymap(cx: &mut App) {
    let default = match KeymapFile::load(&default_keymap(), cx) {
        settings::KeymapFileLoadResult::Success { key_bindings } => key_bindings,
        settings::KeymapFileLoadResult::SomeFailedToLoad { key_bindings, error_message } => {
            log::debug!("bindings of commands Forge doesn't have: {error_message}");
            key_bindings
        }
        settings::KeymapFileLoadResult::JsonParseFailure { error } => {
            log::error!("the default keymap doesn't parse: {error:#}");
            Vec::new()
        }
    };
    let mut bindings = default;
    for b in &mut bindings {
        b.set_meta(KeybindSource::Default.meta());
    }
    cx.bind_keys(bindings);
    bind_forge_keys(cx);
}

/// Forge's bindings, over Zed's defaults (of two bindings for the same place, the later wins).
fn bind_forge_keys(cx: &mut App) {
    cx.bind_keys([forge_ui::key_binding("secondary-q", Quit, None, cx), forge_ui::key_binding("secondary-,", settings_view::OpenSettings, None, cx)]);
    // Build the solution from anywhere (the Solution Explorer's binds its selection).
    cx.bind_keys([forge_ui::key_binding("secondary-shift-b", forge_dotnet::explorer::Build, Some("Workspace"), cx)]);
    if cfg!(not(target_os = "macos")) {
        app_menu_bar::bind_keys(cx);
    }
    // ⌘↩ shows the code actions (Zed: ⌘., kept too), instead of Zed's "new line below".
    cx.bind_keys([forge_ui::key_binding("secondary-enter", editor::actions::ToggleCodeActions::default(), Some("Editor && mode == full"), cx)]);
    forge_agents::bind_keys(cx);
    // ⌘. / ⌘↩ in a project file (no language server there): the package's other versions.
    for extension in ["csproj", "fsproj", "vbproj", "props", "targets", "proj"] {
        let context = format!("Editor && extension == {extension}");
        cx.bind_keys([
            forge_ui::key_binding("secondary-.", forge_dotnet::project_files::ChangePackageVersion, Some(&context), cx),
            forge_ui::key_binding("secondary-enter", forge_dotnet::project_files::ChangePackageVersion, Some(&context), cx),
        ]);
    }
    // After the code actions: in a .http file ⌘↩ sends the request.
    forge_http::bind_keys(cx);
    // Enter on a line of the Output panel opens the place it points at.
    forge_output::panel::bind_keys(cx);
    // Bookmarks, as in Visual Studio (Zed's keymap has none; its ⌘K ⌘P and ⌘K ⌘W are taken).
    {
        use editor::actions as ed;
        cx.bind_keys([
            forge_ui::key_binding("secondary-k secondary-k", ed::ToggleBookmark, Some("Editor && mode == full"), cx),
            forge_ui::key_binding("secondary-k secondary-n", ed::GoToNextBookmark, Some("Editor && mode == full"), cx),
            forge_ui::key_binding("secondary-k secondary-shift-n", ed::GoToPreviousBookmark, Some("Editor && mode == full"), cx),
            forge_ui::key_binding("secondary-k secondary-shift-k", project_bookmarks::ToggleProjectBookmarks, Some("Workspace"), cx),
        ]);
    }
    menus::bind_zoom_keys(cx);
    // Search Everywhere on ⌘T, as Go to All in Visual Studio and Rider (Zed's ⌘T, project
    // symbols, is part of it).
    cx.bind_keys([forge_ui::key_binding("secondary-t", search_everywhere::SearchEverywhere, Some("Workspace"), cx)]);
    // Focus mode, after VS Code's Zen Mode (Zed has ⌘K Z for soft wrap).
    cx.bind_keys([forge_ui::key_binding("secondary-k f", docks::ToggleFocusMode, Some("Workspace"), cx)]);
}

/// Mirrors Zed's `initialize_panels`, restricted to the panels Forge ships.
pub(crate) fn add_panels_to_new_workspaces(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else { return };
        // Forge shows its own welcome page instead of Zed's.
        workspace.active_pane().update(cx, |pane, _| pane.set_should_display_welcome_page(false));
        cx.spawn_in(window, async move |workspace, cx| {
            let project_panel = ProjectPanel::load(workspace.clone(), cx.clone()).await?;
            let terminal_panel = TerminalPanel::load(workspace.clone(), cx.clone()).await?;
            let debug_panel = debugger_ui::debugger_panel::DebugPanel::load(workspace.clone(), &mut cx.clone()).await?;
            let git_panel = git_ui::git_panel::GitPanel::load(workspace.clone(), cx.clone()).await?;
            workspace.update_in(cx, |workspace, window, cx| {
                use std::{rc::Rc, sync::Arc};
                workspace.add_panel(project_panel.clone(), window, cx);
                workspace.add_panel(terminal_panel.clone(), window, cx);
                workspace.add_panel(debug_panel.clone(), window, cx);
                let debug_console = cx.new(|cx| debug_console::DebugConsolePanel::new(workspace, debug_panel.clone(), window, cx));
                workspace.add_panel(debug_console.clone(), window, cx);
                let solution_explorer = cx.new(|cx| forge_dotnet::SolutionExplorer::new(workspace, window, cx));
                workspace.add_panel(solution_explorer.clone(), window, cx);
                menus::track_solution(&solution_explorer.read(cx).model().clone(), window, cx);
                let threads_panel = cx.new(|cx| forge_agents::ThreadsPanel::new(workspace, window, cx));
                workspace.add_panel(threads_panel.clone(), window, cx);
                let test_panel = cx.new(|cx| forge_tests::TestPanel::new(workspace, window, cx));
                workspace.add_panel(test_panel.clone(), window, cx);
                let output_panel = cx.new(|cx| forge_output::OutputPanel::new(workspace, window, cx));
                workspace.add_panel(output_panel.clone(), window, cx);
                workspace.add_panel(git_panel.clone(), window, cx);
                let history_panel = cx.new(|cx| forge_git::HistoryPanel::new(workspace, window, cx));
                workspace.add_panel(history_panel.clone(), window, cx);
                let open_editors = cx.new(|cx| open_editors::OpenEditorsPanel::new(workspace, window, cx));
                workspace.add_panel(open_editors.clone(), window, cx);
                let todo_panel = cx.new(|cx| todo_panel::TodoPanel::new(workspace, window, cx));
                workspace.add_panel(todo_panel.clone(), window, cx);
                let running_panel = cx.new(|cx| forge_run::RunningPanel::new(workspace, window, cx));
                workspace.add_panel(running_panel.clone(), window, cx);
                let mut entries = vec![
                    docks::DockEntry { handle: Arc::new(project_panel), title: Rc::new(|_| "Project".into()) },
                    docks::DockEntry { handle: Arc::new(open_editors), title: Rc::new(|_| "Open Editors".into()) },
                    docks::DockEntry { handle: Arc::new(solution_explorer), title: Rc::new(|_| "Solution".into()) },
                    docks::DockEntry { handle: Arc::new(terminal_panel), title: Rc::new(|_| "Terminal".into()) },
                    docks::DockEntry { handle: Arc::new(debug_panel), title: Rc::new(|_| "Debug".into()) },
                    docks::DockEntry { handle: Arc::new(debug_console), title: Rc::new(|_| "Debug Console".into()) },
                    docks::DockEntry { handle: Arc::new(threads_panel), title: Rc::new(|_| "Threads".into()) },
                    docks::DockEntry { handle: Arc::new(test_panel), title: Rc::new(|_| "Tests".into()) },
                    docks::DockEntry { handle: Arc::new(running_panel), title: Rc::new(|_| "Running".into()) },
                    docks::DockEntry { handle: Arc::new(output_panel), title: Rc::new(|_| "Output".into()) },
                    docks::DockEntry { handle: Arc::new(todo_panel), title: Rc::new(|_| "TODO".into()) },
                    docks::DockEntry { handle: Arc::new(git_panel), title: Rc::new(|_| "Git".into()) },
                    docks::DockEntry { handle: Arc::new(history_panel), title: Rc::new(|_| "History".into()) },
                ];
                let host = forge_extension_host::ExtensionHost::global(cx);
                if let Some(host) = host.clone() {
                    entries.extend(forge_extension_host::panel::add_panels(host, workspace, window, cx));
                }
                docks::install(workspace, entries, host, window, cx);
                windows::apply_pending_layout(workspace, window, cx);
                statusbar::install(workspace, window, cx);
                let empty = workspace.visible_worktrees(cx).next().is_none() && workspace.active_pane().read(cx).items_len() == 0;
                if empty {
                    welcome::show(workspace, window, cx);
                }
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    })
    .detach();
}

fn build_window_options(display_uuid: Option<uuid::Uuid>, cx: &mut App) -> gpui::WindowOptions {
    use gpui::{TitlebarOptions, point, px};
    let display = display_uuid.and_then(|uuid| cx.displays().into_iter().find(|d| d.uuid().ok() == Some(uuid)));
    gpui::WindowOptions {
        titlebar: Some(TitlebarOptions { title: Some("Forge".into()), appears_transparent: true, traffic_light_position: Some(point(px(9.0), px(9.0))) }),
        focus: false,
        show: false,
        display_id: display.map(|d| d.id()),
        window_background: cx.theme().window_background_appearance(),
        app_id: Some("dev.forge.ide".into()),
        #[cfg(target_os = "linux")]
        icon: app_icon(),
        // Forge draws the title bar, and on Linux the window's frame and buttons too, unless
        // `window_decorations` (or FORGE_WINDOW_DECORATIONS) says "server".
        window_decorations: Some(window_decorations(cx)),
        window_min_size: Some(gpui::Size { width: px(360.0), height: px(240.0) }),
        ..Default::default()
    }
}

fn window_decorations(cx: &App) -> gpui::WindowDecorations {
    use settings::Settings as _;
    match std::env::var("FORGE_WINDOW_DECORATIONS").as_deref() {
        Ok("server") => gpui::WindowDecorations::Server,
        Ok("client") => gpui::WindowDecorations::Client,
        _ => match workspace::WorkspaceSettings::get_global(cx).window_decorations {
            settings::WindowDecorations::Server => gpui::WindowDecorations::Server,
            settings::WindowDecorations::Client => gpui::WindowDecorations::Client,
        },
    }
}

#[cfg(target_os = "linux")]
fn app_icon() -> Option<Arc<image::RgbaImage>> {
    static ICON: std::sync::LazyLock<Option<Arc<image::RgbaImage>>> = std::sync::LazyLock::new(|| {
        image::load_from_memory_with_format(include_bytes!("../assets/images/app_icon.png"), image::ImageFormat::Png).map(|i| Arc::new(i.into_rgba8())).log_err()
    });
    ICON.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ⌘↩: code actions in editors, but sending the request in .http files and changing
    /// the package version in project files; ⌘. still shows code actions.
    /// Zed's keymap binds window commands of a crate Forge doesn't have: they must still work.
    #[gpui::test]
    fn window_shortcuts_reach_forges_commands(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            settings::init(cx);
            load_keymap(cx);
        });
        let action_for = |keys: &str, context: &str, cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                let context: Vec<gpui::KeyContext> = context.split('/').map(|c| gpui::KeyContext::parse(c).unwrap()).collect();
                let keymap = cx.key_bindings();
                let keymap = keymap.borrow();
                let (bindings, _) = keymap.bindings_for_input(&[gpui::Keystroke::parse_with_os(keys, cx.platform_info().os).unwrap()], &context);
                bindings.first().map(|b| b.action().name().to_string())
            })
        };
        assert_eq!(action_for("secondary-q", "", cx).as_deref(), Some("forge::Quit"));
        // Zoom takes code and interface together.
        assert_eq!(action_for("secondary-=", "Workspace", cx).as_deref(), Some("forge::ZoomIn"));
        assert_eq!(action_for("secondary--", "Workspace", cx).as_deref(), Some("forge::ZoomOut"));
        assert_eq!(action_for("secondary-0", "Workspace", cx).as_deref(), Some("forge::ResetAllZoom"));
        assert_eq!(action_for("secondary-t", "Workspace", cx).as_deref(), Some("forge::SearchEverywhere"));
        assert_eq!(action_for("secondary-shift-b", "Workspace", cx).as_deref(), Some("dotnet::Build"));
        if cfg!(target_os = "macos") {
            assert_eq!(action_for("cmd-h", "", cx).as_deref(), Some("forge::Hide"));
            assert_eq!(action_for("alt-cmd-h", "", cx).as_deref(), Some("forge::HideOthers"));
            assert_eq!(action_for("cmd-m", "", cx).as_deref(), Some("forge::Minimize"));
            assert_eq!(action_for("ctrl-cmd-f", "Workspace", cx).as_deref(), Some("forge::ToggleFullScreen"));
        } else {
            assert_eq!(action_for("f11", "Workspace", cx).as_deref(), Some("forge::ToggleFullScreen"));
            assert_eq!(action_for("f10", "Workspace", cx).as_deref(), Some("app_menu::OpenApplicationMenu"));
            assert_eq!(action_for("alt-e", "Workspace/Pane/Editor", cx).as_deref(), Some("app_menu::OpenApplicationMenu"));
            assert_eq!(action_for("alt-a", "Workspace", cx).as_deref(), Some("app_menu::OpenApplicationMenu"));
            // A terminal's programs keep Alt+letter, and the search bars theirs.
            assert_ne!(action_for("alt-e", "Workspace/Pane/Terminal", cx).as_deref(), Some("app_menu::OpenApplicationMenu"));
            assert_eq!(action_for("alt-r", "Workspace/Pane", cx).as_deref(), Some("search::ToggleRegex"));
        }
    }

    #[gpui::test]
    fn cmd_enter_opens_the_code_actions(cx: &mut gpui::TestAppContext) {
        let action_for = |keys: &str, context: &str, cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                let keymap = cx.key_bindings();
                let keymap = keymap.borrow();
                let stack = [gpui::KeyContext::parse("Workspace").unwrap(), gpui::KeyContext::parse(context).unwrap()];
                let input: Vec<gpui::Keystroke> = keys.split(' ').map(|k| gpui::Keystroke::parse_with_os(k, cx.platform_info().os).unwrap()).collect();
                let (bindings, _) = keymap.bindings_for_input(&input, &stack);
                bindings.first().map(|b| b.action().name().to_string())
            })
        };
        cx.update(|cx| {
            settings::init(cx);
            // Zed's default keymap, as the app loads it, then Forge's.
            // This platform's (`secondary` is ⌘ on macOS, Ctrl elsewhere).
            let default = settings::KeymapFile::load(&settings::default_keymap(), cx);
            // Like the app, it skips bindings to actions of Zed crates Forge doesn't ship.
            let (settings::KeymapFileLoadResult::Success { key_bindings } | settings::KeymapFileLoadResult::SomeFailedToLoad { key_bindings, .. }) = default else { panic!("the default keymap parses") };
            cx.bind_keys(key_bindings);
            bind_forge_keys(cx);
        });
        assert_eq!(action_for("secondary-enter", "Editor mode=full extension=cs", cx).as_deref(), Some("editor::ToggleCodeActions"));
        assert_eq!(action_for("secondary-.", "Editor mode=full extension=cs", cx).as_deref(), Some("editor::ToggleCodeActions"));
        assert_eq!(action_for("secondary-enter", "Editor mode=full extension=http", cx).as_deref(), Some("http::SendRequest"));
        assert_eq!(action_for("secondary-enter", "Editor mode=full extension=csproj", cx).as_deref(), Some("dotnet::ChangePackageVersion"));
        assert_ne!(action_for("secondary-enter", "Editor mode=single_line", cx).as_deref(), Some("editor::ToggleCodeActions"), "not in single-line inputs");
        assert_eq!(action_for("secondary-k secondary-k", "Editor mode=full extension=cs", cx).as_deref(), Some("editor::ToggleBookmark"));
        assert_eq!(action_for("secondary-k secondary-n", "Editor mode=full extension=cs", cx).as_deref(), Some("editor::GoToNextBookmark"));
        assert_eq!(action_for("secondary-k f", "Editor mode=full extension=cs", cx).as_deref(), Some("forge::ToggleFocusMode"));
        assert_eq!(action_for("ctrl-tab", "Pane", cx).as_deref(), Some("tab_switcher::Toggle"));
    }

    #[test]
    fn new_window_is_asked_with_an_argument_or_from_the_jump_list() {
        let asked = |args: &[&str]| startup_paths(args.iter().map(|a| a.to_string()));
        assert_eq!(asked(&["--new-window"]), [PathBuf::from(NEW_WINDOW_ARG)]);
        assert_eq!(asked(&["--dock-action", "0"]), [PathBuf::from(NEW_WINDOW_ARG)]);
    }

    #[test]
    fn startup_paths_only_open_what_is_asked() {
        let args = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>().into_iter();
        assert_eq!(startup_paths(args(&[])), Vec::<PathBuf>::new(), "no paths: just the last session");
        assert_eq!(startup_paths(args(&["-psn_0_12345"])), Vec::<PathBuf>::new(), "Finder launch");
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(startup_paths(args(&["."])), vec![cwd], "`forge .`: the current directory");
        assert_eq!(startup_paths(args(&["/nonexistent/x"])), vec![PathBuf::from("/nonexistent/x")]);
    }
}
