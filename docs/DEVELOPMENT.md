# Developing Forge

How to build, run, test and ship Forge itself. To write extensions instead, see [EXTENSIONS.md](EXTENSIONS.md); for how the pieces fit, [ARCHITECTURE.md](ARCHITECTURE.md).

## Build and run

You need Rust (stable), Node 20+ (to bundle the extension runtime), `cmake`, and Python 3 (only for the mock agent the tests use). Full Xcode is **not** needed for development: the `runtime-shaders` feature compiles Metal shaders at startup.

On Linux, GPUI also needs the development packages Zed builds against. On Debian and Ubuntu:

```bash
sudo apt install libasound2-dev libfontconfig-dev libgit2-dev libssl-dev libva-dev libvulkan1 \
  libwayland-dev libx11-xcb-dev libxkbcommon-x11-dev libzstd-dev libsqlite3-dev cmake clang lld
```

(`vendor/zed/script/linux` lists them for other distributions.) Forge draws with Vulkan, under Wayland or X11; `FORGE_WINDOW_DECORATIONS=server` asks the desktop to draw the window's frame instead of Forge.

Windows is in preview: Forge builds and is packaged for `x86_64-pc-windows-msvc` (CI checks it on every push), but its tests don't run there yet. On Windows, `scripts/bundle-windows.ps1` makes `dist\forge` and `dist\Forge-<version>-windows-x86_64.zip` (`forge\bin\forge.exe`, with the icon from `crates/forge-native/forge.rc`, and the bundled extensions in `forge\share\forge\extensions`); it needs Git for Windows' bash for the Database Explorer's sidecar. From macOS or Linux, [`cargo-xwin`](https://github.com/rust-cross/cargo-xwin) checks it builds: `cargo xwin check --workspace --tests --target x86_64-pc-windows-msvc`. On Windows the one-Forge-per-user check uses a named pipe (`\\.\pipe\forge-<user>`), and updates swap files in one by one (a running `forge.exe` can be renamed, not replaced), leaving `*.forge-old` files that the next start removes.

Zed is a **git submodule** at `vendor/zed`, pinned to a release tag (currently `v1.33.0`) and cloned shallowly:

```bash
git clone --recurse-submodules --shallow-submodules https://github.com/fernandoescolar/forge.git forge-ide
cd forge-ide
# in an existing checkout instead:
git submodule update --init --depth 1
scripts/apply-zed-patches.sh        # Forge's small changes to Zed (patches/zed) and the C# grammar

cargo run -p forge-native -- /path/to/project [files...]
```

The first build compiles a large part of Zed and takes a while; later builds are incremental. Debug builds also load the example extensions in this repository's `extensions/`, and offer two test agents in threads: `mock` (`tools/mock-acp-agent.py`) and `mock-auth`, which asks you to sign in first.

A debug build and an installed Forge.app share the same data folder and bundle id. Close one before you run the other.

## Where Forge keeps things

Forge keeps its state in `~/Library/Application Support/Forge` (on Linux, `$XDG_DATA_HOME/forge`, usually `~/.local/share/forge`), apart from an installed Zed:

| Path | What it holds |
| --- | --- |
| `config/settings.json` | User settings, created from Forge's template. Forge's defaults are in `crates/forge-native/assets/forge-defaults.json`. |
| `config/keymap.json` | Key bindings |
| `config/palettes/*.json` | Colour palettes, one theme each. Built-in ones that were never edited are updated with Forge (`theme.rs`, `PREVIOUS_BUILTINS`). |
| `config/agents.json` | The ACP agents threads talk to, MCP servers and agent permissions. Created from `crates/forge-agents/assets/agents.json` (Claude Code, Gemini, Codex, Copilot, Antigravity through `packages/agy-acp`, OpenCode, Hermes); `presets()` in `crates/forge-agents/src/settings.rs` lists the same agents for Settings › Agents |
| `config/AGENTS.md` | The user's instructions for agents, sent with the first message of every thread |
| `config/extensions.json` | Extension settings |
| `config/dotnet.json` | Solution Explorer and NuGet options (`configuration`, `properties`, `itemTypes`, `customCommands`, `nestFiles`, `globalUsingsFile`, `nuget.includePrerelease`…) |
| `agent-sessions/` | Saved agent conversations, per project |
| `themes/*.json` | Full Zed theme files, for those who prefer them to palettes |
| `extensions/` | Installed extensions |
| `remote_servers/` | Downloaded `forge-remote-server` releases, before they are copied to a host |

On a host Forge opens folders on, its server lives in `~/.forge_server/` and keeps its own state (logs, downloaded language servers) in the same data folder as above, on the host.

A project's own settings, tasks and debug scenarios live in its `.forge/` folder (patch `0006`), together with its instructions for agents (`.forge/AGENTS.md`), customized file templates (`.forge/templates/`) and the worktrees of threads that work in one (`.forge/worktrees/`, which git ignores).

## Repository layout

```text
crates/
  forge-native/          the app: Zed bootstrap, menus, title and status bars, settings tab, themes
  forge-remote-server/   the server Forge runs on hosts it opens folders on over SSH (Zed's, with Forge's languages)
  forge-host/            Forge's own work on a remote project's host: the calls, files, git and agents, and the server's side of them
  forge-ui/              pieces shared by Forge crates: panel drag & drop, pickers, settings registry
  forge-process/         starting programs: PATH lookup, process groups, unblocked signals, git
  forge-toolchain/       the tools a project needs: checking them, installing the missing ones
  forge-extension-host/  QuickJS runtime, UI trees, GPUI rendering, Extensions panel, extension API
  forge-agents/          agent threads (tab, anchored, follow, worktrees) + Zed-project file adapter
  forge-run/             run targets and the run / debug / hot reload controls
  forge-tests/           Tests panel: discovery, runners and debugging for every test kind
  forge-languages/       C# (Roslyn or OmniSharp, netcoredbg), MSBuild, .sln and .http languages; launch profiles
  forge-dotnet/          Solution Explorer, NuGet manager, project file editing, user secrets, EF
  dotnet-model/          .sln/.slnx, MSBuild evaluation and edits, NuGet V3 (no UI)
  forge-git/             Git: Zed's git UI, history graph, merge editor, git init, background fetch
  forge-github/          pull requests and review comments through `gh`
  forge-http/            .http files: requests, environments, responses
  forge-output/          Output panel and language server status
  forge-update/          self-update from GitHub releases
  acp-client, jsonrpc,   ACP runtime used by forge-agents (tokio, editor-agnostic)
  ide-api                contracts between the ACP runtime and its host
packages/forge-api/      @forge-ide/api: reconciler, components, runtime, the forge-ext tool
packages/agy-acp/        @forge-ide/agy-acp: an ACP adapter for Google Antigravity's agy CLI
extensions/              workspace-notes (example), db-explorer and containers (ship with Forge)
patches/zed/             Forge's changes to Zed, applied by scripts/apply-zed-patches.sh
patches/tree-sitter-c-sharp/  Forge's change to the C# grammar (file-based apps' `#:` lines)
scripts/                 patches, packaging (bundle-macos.sh, bundle-linux.sh, bundle-windows.ps1, bundle-remote-server.sh), the installers (install.sh, install.ps1), icon
tools/                   the mock ACP agent used by tests
.github/workflows/       CI and releases
vendor/zed/              Zed, as a git submodule pinned to a release tag
vendor/tree-sitter-c-sharp/  the C# grammar, patched and generated by scripts/patch-grammars.sh
```

## Tests

```bash
cargo test --workspace                     # every Forge crate (Zed's crates are not members)
(cd packages/forge-api && npm test)        # the extension runtime, in Node
(cd packages/agy-acp && npm test)          # the agy adapter, against a stand-in agy
```

Many tests drive real tools: git, python3 (the mock agent), go and cargo. Tests that need more (the .NET SDK, pytest, Jest or Vitest, a GitHub clone, a slow HTTP server) are `#[ignore]`d, and their comment names the environment variable that points them at a real project, for example:

```bash
FORGE_TESTS_PYTHON_DIR=/path/to/project cargo test -p forge-tests -- --ignored runs_a_real_project
```

`extensions/db-explorer/sidecar` is a separate Cargo project (the workspace excludes `extensions/`), with its own tests. The tree-sitter grammars Forge carries (`crates/forge-languages/grammars/*`) are regenerated with the command at the top of each `grammar.js`.

## Packaging and releases

```bash
scripts/bundle-macos.sh        # → dist/Forge.app and dist/Forge-<version>-macos-<arch>.zip
open dist/Forge.app

scripts/bundle-linux.sh        # on Linux → dist/forge/ and dist/Forge-<version>-linux-<arch>.tar.gz
dist/forge/bin/forge
```

```bash
scripts/bundle-remote-server.sh   # on Linux → dist/forge-remote-server-<version>-linux-<arch>.gz
```

The remote server is its own build (`cargo build -p forge-remote-server`, never together with the app, or it gets the app's features), linked against glibc like the app. Releases publish it next to the tarballs.

**Remote development while developing.** A debug Forge doesn't download the server: on connecting it builds `forge-remote-server` from this checkout and copies it to the host (Zed's `build_remote_server_from_source`). By default that is a static musl build (`rustup target add x86_64-unknown-linux-musl`, and a musl C compiler for the grammars); `ZED_BUILD_REMOTE_SERVER=nomusl` builds it against glibc instead, and `ZED_COPY_REMOTE_SERVER=target/debug/forge-remote-server` copies one you built (`cargo build -p forge-remote-server --features debug-embed`). Debug builds give the server only 5 seconds to start. Logs: the app's, with `RUST_LOG=info,remote=debug`, and the server's in `logs/server-<workspace>.log` of its data folder on the host. The server's Unix sockets live under that folder, so it needs a path short enough for them (about 60 characters). Forge's own calls to the host (`forge-host`) log each one with its time and size (`forge_host` target); `cargo test -p forge-remote-server` runs them against the built server, and a call can be made by hand by sending its parameters as one JSON line to `forge-remote-server forge-host <method>` (stdin must stay open until the answer: closing it cancels the call). An agent on the host is `forge-host agent` (`forge_host::agent`); `tests/agent.rs` runs one, and its ignored `runs_an_agent_over_ssh` does it over a real ssh (`FORGE_TEST_SSH="ssh me@host"`, `FORGE_TEST_SERVER` the server's path there, and this checkout at the same path on the host for the mock agent). The mock agent takes HTTP MCP servers with `MOCK_MCP=1` and answers `tools` with what it listed on them.

The Linux tarball holds `forge/bin/forge`, the bundled extensions in `forge/share/forge/extensions`, and a `.desktop` file and icon that `install.sh` installs. On Linux only one Forge runs per user: a second `forge` hands its paths to the first over `$XDG_RUNTIME_DIR/forge.sock` (`single_instance.rs`). Development builds use `forge-dev.sock`, so `cargo run` starts its own window next to an installed Forge (they share settings and data).

- **Shaders:** by default the release keeps `runtime-shaders`, so Metal shaders compile at launch. With full Xcode installed, `FORGE_PRECOMPILED_SHADERS=1 scripts/bundle-macos.sh` precompiles them.
- **Signing:** builds and releases signed ad hoc (no certificate) are each a different app to the keychain: after every build or update it asks again for each saved password (extensions' secrets, such as the Database Explorer's), even after *Always Allow*. `scripts/create-signing-identity.sh` creates Forge's own self-signed certificate, "Forge Signing", trusts it on this Mac and keeps it (with its key) in `~/.config/forge/signing`; `bundle-macos.sh` signs with it when it is in the keychain. With `--github` it also sets the repository's `MACOS_CERTIFICATE` and `MACOS_CERTIFICATE_PASSWORD` secrets, so releases are signed with the same certificate: local builds, releases and updates are then one app to the keychain, and *Always Allow* lasts. Back that folder up (a new certificate is a new app again). It doesn't satisfy Gatekeeper: the install script and the updater don't need it to, but a zip downloaded by hand opens with right-click › Open. For that, use a Developer ID instead: `FORGE_SIGN_IDENTITY="Developer ID Application: …"` (hardened runtime, `scripts/Forge.entitlements`), or as the release secrets. With `FORGE_NOTARY_PROFILE=<profile>` as well (created once with `xcrun notarytool store-credentials`), the script notarizes the app and staples the ticket.
- **CI:** `.github/workflows/ci.yml` runs every test on pushes and pull requests, on macOS and on Linux (and checks that Windows builds), with the Rust of `rust-toolchain.toml` (Zed's). The workflows' actions are pinned by commit (the tag in a comment next to each): update them by hand.
- **Releases:** pushing a tag `v<version>` runs `.github/workflows/release.yml`, which takes the version from the tag. It builds the app for Apple silicon and Intel with precompiled shaders, the Linux tarballs for x86_64 and aarch64 on Ubuntu 22.04 runners and the Windows zip for x86_64, signs and notarizes it when the `MACOS_CERTIFICATE`, `MACOS_CERTIFICATE_PASSWORD`, `APPLE_ID`, `APPLE_TEAM_ID` and `APPLE_APP_PASSWORD` secrets are set, and publishes the zips and tarballs, with their `SHA256SUMS`, as a GitHub release. Both architectures build on Apple silicon runners (Intel cross-compiled, `FORGE_TARGET=x86_64-apple-darwin scripts/bundle-macos.sh` does the same locally), without debug info. A tag can only reuse build caches saved on `main`, so pushes to `main` that change `Cargo.lock`, Zed or its patches run the same build without publishing, to keep that cache warm (Actions › Release › *Run workflow* does it by hand). With a warm cache a release compiles little more than Forge's own crates.
- **Updates:** Forge updates itself from the GitHub releases of `fernandoescolar/forge` (forks set `FORGE_UPDATE_REPOSITORY=owner/repo` when building). Release builds look for a newer release at startup and every six hours; any build looks on Forge › *Check for Updates…*. A newer `Forge-<version>-macos-<arch>.zip` (on Linux the tarball, on Windows the zip) is downloaded, checked and swapped in for the running app, and Forge offers to restart (`crates/forge-update`). The checks: the SHA-256 GitHub lists for the asset; on macOS, a validly signed app with Forge's bundle id, signed with the same certificate as the running one (unless that one is ad hoc); and, when Forge was built with `FORGE_UPDATE_PUBLIC_KEY`, the asset's Ed25519 signature (`<asset>.sig`), so a replaced asset or a stolen token can't push an update. `scripts/create-update-key.sh --github` creates that key pair and sets the `UPDATE_SIGNING_KEY` secret and `UPDATE_PUBLIC_KEY` variable the release workflow signs and builds with; keep `update-key.pem` safe (a new key means installed copies refuse updates until updated by hand). GitHub's "latest release" is what counts, so mark a release as a pre-release only if you don't want installed copies to move to it.
- **Cutting a release:** tag the commit and push the tag: `git tag v0.0.2 && git push origin v0.0.2`. The tag is the version (`v1.2.3`, or `v1.2.3-beta.1` for a beta): the release workflow writes it into `Cargo.toml` before building, so the app, its zip and the updater all carry it, and there is nothing to edit first. It builds both architectures and publishes the release; installed copies update within hours. A tag that isn't a version fails the workflow. The app's own version fields get the numeric part only (`0.0.1` for `0.0.1-beta`).
- **Launching:** from Finder or the Dock, Forge opens an empty window. Folders and files dropped on its icon, or opened with *Open With → Forge*, open as projects; `forge [paths…]` from a terminal opens those paths (`forge .` the current directory); `forge` alone just opens Forge, with the windows of the last session.
- **Icon:** `scripts/make-icon.py` renders it, with no dependencies.
- **Extensions in the registry:** the extensions in `extensions/` that have a `repository` (Containers and the Database Explorer, both shipped with Forge as well) are published to the extension registry (`fernandoescolar/forge-extensions`) by `.github/workflows/extensions.yml`, for a tag `ext-<name>-v<version>` whose version is the one in the extension's `package.json` (bump it first): `git tag ext-db-explorer-v0.2.0 && git push origin ext-db-explorer-v0.2.0`. It builds the extension's sidecar for every platform (when it has one), attaches the package to that tag's release (never marked as the latest release, which must stay Forge's for the updater) and opens the pull request on the registry's index. It needs the `EXTENSIONS_TOKEN` secret: a token of the registry's owner allowed to create releases here and push to and open pull requests on the registry (a fine-grained token with *Contents* and *Pull requests* read and write on both repositories). *Run workflow* by hand does a dry run by default. A newer version installed from the registry replaces the one Forge ships, until a Forge release ships a newer one.
- **npm packages:** `@forge-ide/api` (the extension API's types and `forge-ext`) and `@forge-ide/agy-acp` are published from `packages/` by `.github/workflows/npm-publish.yml`, for a tag `api-v<version>` or `agy-acp-v<version>` whose version is the one in the package's `package.json` (bump it first). These tags don't start with `v`, so they don't release Forge. The workflow authenticates with npm's Trusted Publishing (no token in the repository) and publishes with provenance. Setting it up, once per package: publish its first version by hand (`npm publish` in its folder, logged in to an account of the `forge-ide` organization), then on npmjs.com, in the package's *Settings › Trusted Publisher*, add GitHub Actions with this repository and `npm-publish.yml`. (Only the workflow's versions carry provenance: npm can't make it outside CI.) *Run workflow* by hand does a dry run by default.

## Zed

Forge uses Zed's crates by path from `vendor/zed`, with a few small patches in `patches/zed/`. [ZED_INTEGRATION.md](ZED_INTEGRATION.md) explains the patches and how to move to a new Zed release:

```bash
scripts/vendor-zed.sh v1.26.0      # fetch and check out the tag, re-apply the patches
# refresh [patch]/[profile] in Cargo.toml and Cargo.lock from vendor/zed, then build and test
git add vendor/zed Cargo.toml Cargo.lock && git commit -m "Update Zed to v1.26.0"
```

## Conventions

- **Changes to Zed are hooks, not features.** Prefer Zed's public API; when that isn't enough, add a small generic hook as a new patch in `patches/zed/` and keep the feature in a Forge crate.
- **Tests come with the change.** Behaviour visible to users gets a test that drives it (GPUI tests with a fake file system, the mock agent, or real tools behind `#[ignore]`).
- **Docs move with the code.** The user guide (`docs/GUIDE.md`, also shown in the app) and the extension guide (`docs/EXTENSIONS.md`) describe what Forge does now; `docs/ROADMAP.md` lists what is done and what is left.
