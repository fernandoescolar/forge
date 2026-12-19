# Zed integration

Forge uses the [Zed](https://zed.dev) editor's crates as libraries: GPUI, the workspace, editor, project, terminal, language and git stacks. This page explains how Zed is pinned, the few patches Forge carries and why, and how to move to a new Zed release. For the rest of Forge's structure see [ARCHITECTURE.md](ARCHITECTURE.md).

## Pinning

`vendor/zed` is a git submodule (shallow) pinned to a Zed release tag. The pinned commit is whatever the superproject records: `git submodule status` shows it. Forge's crates depend on Zed crates by path (`../../vendor/zed/crates/<name>`), except the ones Zed keeps in its own `zed-industries/gpui` repository (`gpui`, `gpui_platform`, `http_client`): those are git dependencies in Forge's `[workspace.dependencies]`, at the rev `vendor/zed/Cargo.toml` names.

```bash
git submodule update --init --depth 1   # fetch the pinned Zed after cloning Forge
scripts/apply-zed-patches.sh            # then apply Forge's patches to it
```

## Patches

Forge prefers working through Zed's public APIs. When that isn't possible, the change goes into `vendor/zed` and is saved as a patch in `patches/zed/NNNN-<crate>-<what>.patch`, so it survives fresh clones and Zed upgrades:

```bash
# after editing files under vendor/zed
git -C vendor/zed diff -- crates/<crate> > patches/zed/NNNN-<crate>-<what>.patch
```

When an earlier patch already changed the same file, that diff would include its hunks too. Diff a copy of the file from before your edit against the edited one instead, so the new patch applies on top of the earlier ones (`scripts/apply-zed-patches.sh` applies them in order).

Keep each patch small and generic (a hook, not Forge logic), one concern per file:

| Patch | Why |
| --- | --- |
| `0002-editor-run-indicator-status.patch` | `editor::RunIndicatorStatus`: a global hook giving the gutter's run buttons a status (passed, failed, running) when the editor has none of its own; `forge-tests` reports the last test results. Makes `editor::RunnableTaskStatus` public. |
| `0003-workspace-edge-items.patch` | `Workspace::set_edge_item`: views drawn along the left and right edges of the workspace, outside the docks (Forge's panel button strips). |
| `0005-editor-diagnostic-popover-action.patch` | `editor::DiagnosticPopoverAction`: an extra button in the diagnostic popover, under Copy ("Ask the agent to fix this"). |
| `0006-project-config-folder.patch` | Project settings, tasks and debug scenarios live in `.forge/` instead of `.zed/` (`paths::local_settings_folder_name` and the paths built from it, plus the two places in the debugger and the trust prompts that spell the folder out). |
| `0007-workspace-dock-panel-groups.patch` | `Dock::set_panel_groups`: panels shown together in one dock (activating one shows its group, split along the dock with draggable dividers, `Dock::set_panel_weights` for their shares; all of them get `set_active`). Forge's `PanelGroups` decides the groups. |
| `0008-theme-selector-alphabetical.patch` | The theme selector lists themes alphabetically instead of dark ones first. |
| `0009-editor-run-indicator-click.patch` | `RunIndicatorClick`: the application can handle a click on a run indicator itself (forge-http sends the `.http` request on that line instead of running a task). |
| `0010-git-ui-external-conflict-agent.patch` | `ExternalConflictAgent`: with it set, the conflict buttons' *Resolve with Agent* and the status bar's merge conflict indicator show although Zed's AI is disabled; Forge's threads answer their actions. |
| `0011-git-ui-commit-context-menu-extension.patch` | `git_ui::CommitContextMenuExtension`: a global hook that adds entries to the commit context menu (History graph, Git panel); Forge adds *Cherry-pick onto …*, *Revert Commit* and *Interactive Rebase from Here…*. |
| `0012-editor-code-action-providers.patch` | `Editor::push_code_action_provider`: more sources of code actions next to the language servers' in the ⌘. menu (forge-dotnet's *Move usings to GlobalUsings.cs*). |
| `0013-editor-code-lens-references-at-position.patch` | A code lens whose references command names a position but no locations (Roslyn's `roslyn.client.peekReferences`, mapped to `ClientCommand::ShowLocations`) finds the references there instead of doing nothing: the "N references" lens. |
| `0014-debugger-ui-console-elsewhere.patch` | `DebugPanel::set_console_elsewhere` and `DebugPanel::active_console`: the sessions' consoles leave the Debug panel's panes so that Forge shows the active one in its Debug Console panel (`forge-native/src/debug_console.rs`). |
| `0015-remote-server-identity-and-hooks.patch` | Remote development with Forge's own server instead of Zed's: `paths::set_remote_server_names` (the folder and binary names on hosts, `~/.forge_server/forge-remote-server-…`, and the cargo package development builds compile, so Forge's and Zed's servers never replace or clean up each other), `remote_server::set_package_version` (the server reports Forge's version), `remote_server::set_languages_init` (Forge's languages, language servers and debug adapters registered on the server after Zed's) and `remote_connection::set_remote_server_releases` (where the server is downloaded from: Forge's GitHub releases, see `forge-update/src/remote_server.rs`). |
| `0016-optional-zed-extensions.patch` | An `extensions` feature (on by default) on `recent_projects` (installing the extensions a dev container asks for) and on `remote_server` (syncing and installing the client's extensions on the host). Forge turns both off: it has no Zed extension store (`ExtensionStore::global` would panic), and without them neither Forge nor its remote server links `extension_host` and its WASI runtime. |
| `0017-project-explicit-range-line-ending-resync.patch` | When a buffer's line endings change, servers with incremental sync get the whole document as an edit with an explicit range. Without a range, Roslyn fails on a null reference and its process ends. |
| `0018-lsp-exit-status.patch` | `LanguageServer::exit_status`: how the server's process ended. Zed doesn't notice a server that dies, so `forge-dotnet` polls this to start Roslyn again. |
| `0019-lsp-reach-servers-on-host.patch` | `LspStore::notify_language_server` and `LspStore::language_server_exit_status`, which reach a server on this machine or, through two new proto messages, on a remote project's host, where `language_server_for_id` returns nothing; `LanguageServer::notify_raw`, for notifications without a type; and `LspAdapter::register_server_handlers`, for a server's own requests, which run where it does. `solution/open`, Roslyn's restores and its restarts use them, here and on a host. The messages are numbered from 9001, apart from Zed's, which grow from `// current max` in `zed.proto`. |
| `0020-editor-context-menu-extension.patch` | `editor::EditorContextMenuExtension`: a global hook that adds entries to the end of the editor's context menu; Forge adds *Restart Language Servers*. |
| `0021-editor-block-height-fractional-scale.patch` | Rounding a block's height to whole lines ignores up to one device pixel of excess, so with a fractional scale factor (1.25 on Linux) a one-line block such as the "N references" lens doesn't grow to two lines. |
| `0022-workspace-status-bar-remove-items.patch` | `StatusBar::remove_items_of_type`: Forge takes Zed's `PanelButtons` out of the status bar and draws its own panel button strips (`forge-native/src/docks/registry.rs`). |
| `0023-workspace-message-notification-observer.patch` | `MessageNotificationObserver`: a global hook told the text of every message notification as it is created; Forge logs them for View › Notifications (`forge-native/src/notification_center.rs`). |
| `0024-workspace-save-error-handler.patch` | `SaveErrorHandler`: a global hook given the error of a failed Save (with the item and the workspace) before Zed shows it, which can take it over; Forge offers to save a file it may not write as an administrator (`forge-native/src/elevated_save.rs`). |
| `0025-managed-resources-app-name.patch` | `managed_resources::set_app_name`: the application's name in the Node and npm permission prompt's tooltips and in the error when permission is denied, instead of "Zed". Forge and its remote server set "Forge". |
| `0026-workspace-window-chrome-colors.patch` | `workspace::WindowChromeColorsHook`: a global hook asked for a window's title bar (active and inactive) and frame colours when it is drawn, instead of the theme's; `PlatformTitleBar` and the client-side decorations' border use them. Forge colours each window by project or by window (`forge-native/src/window_colors.rs`). |

Things Forge does without patches, so they don't come back as patches:

- **Restoring the last window:** `"on_last_window_closed": "quit_app"` in Forge's defaults; Zed then keeps the last window in the session.
- **Children that wait for their own children** (`dotnet test`, `dotnet restore`): `forge_process::spawn_unblocked` starts them from a thread with an empty signal mask. GPUI's executor threads block SIGCHLD, and neither std nor `util::command` reset the mask.

Without the patches applied, the build fails on the missing APIs (e.g. `editor::RunIndicatorStatus`).

## Upgrading Zed

1. Run `scripts/vendor-zed.sh <new tag>` (it fetches and checks out the tag inside the submodule, then re-applies `patches/zed`). If a patch no longer applies, the script says how to rebase it.
2. Refresh the integration workspace from `vendor/zed/Cargo.toml`: the `[patch.*]` sections, the `[profile.dev*]` sections and the `zed-industries/gpui` rev of `gpui`, `gpui_platform` and `http_client`. Start from Zed's `Cargo.lock` (`cp vendor/zed/Cargo.lock .`) and let cargo add Forge's own dependencies.
3. Run `cargo build -p forge-native` and fix API drift. It concentrates in:
   - `crates/forge-native/src/main.rs`: the bootstrap, a slim copy of `vendor/zed/crates/zed/src/main.rs`;
   - `crates/forge-agents/src/{threads,thread,terminals,project_fs}.rs`: items, `ui` components, terminal and project APIs;
   - `crates/forge-extension-host/src/{panel,api}.rs`: `ui` components; editor selections, highlights and buffer events;
   - `crates/forge-http` and `crates/forge-github`: editor blocks and the HTTP client;
   - `crates/forge-run` and `crates/forge-tests`: tasks, the DAP store and debug locators.
4. Set `rust-toolchain.toml` to the channel in `vendor/zed/rust-toolchain.toml`: CI and releases build with it.
5. Run the tests, then commit the submodule pointer together with `Cargo.toml`, `Cargo.lock` and `rust-toolchain.toml`.


## Notes

- **Shaders:** builds use `gpui_platform/runtime_shaders` by default, so Xcode isn't needed. `FORGE_PRECOMPILED_SHADERS=1 scripts/bundle-macos.sh` turns it off for releases (the release workflow does, on runners with Xcode).
- **Run indicators:** two hooks share the gutter's run buttons: `RunIndicatorStatus` (forge-tests sets it) and `RunIndicatorClick` (forge-http sets it, passing clicks on other files' buttons to whoever set it before).
- **`--printenv`:** Zed captures the login-shell environment by re-running its own executable with `--printenv`. Forge's `main` must keep answering that flag.
- **Separate state:** Forge calls `paths::set_custom_data_dir` with `~/Library/Application Support/Forge` (on Linux, `$XDG_DATA_HOME/forge`, usually `~/.local/share/forge`), so it never shares settings or databases with an installed Zed.
- **License:** Zed's crates are GPL-3.0, so Forge is GPL-3.0-or-later.
