//! `<config>/agents.json`: the ACP agents threads can talk to, which one new threads use,
//! and how their writes are reviewed.

use anyhow::{Context as _, Result};
use ide_api::AgentSpec;
use serde::{Deserialize, Serialize};

const DEFAULT_AGENTS: &str = include_str!("../assets/agents.json");

fn yes() -> bool {
    true
}

/// Where Forge looks for a project's standing instructions for agents, relative to its root:
/// every one that exists is sent (see `rules`), and agents' notes go to the first that does.
pub fn default_instructions_files() -> Vec<String> {
    vec![".forge/AGENTS.md".into(), "AGENTS.md".into()]
}

/// The files listing what agents don't get (see `agent_ignore`): a name with a folder in it is
/// the project's, relative to its root; a bare name counts in every folder, like `.gitignore`.
pub fn default_agent_ignore_files() -> Vec<String> {
    vec![".forge/agentignore".into(), ".agentignore".into()]
}

/// An MCP server offered to every agent session (ACP `McpServer`): a local one Forge's
/// agent starts (`command`), or a remote one it connects to (`url`, over Streamable HTTP or
/// SSE). A remote server that needs signing in asks for it in the thread (OAuth in the
/// browser).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Environment variables as an object: `{ "TOKEN": "…" }`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    /// A remote server's address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// A remote server's transport: "http" (the default) or "sse".
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// HTTP headers for a remote server, as an object: `{ "Authorization": "Bearer …" }`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub headers: std::collections::BTreeMap<String, String>,
}

fn name_values(map: &std::collections::BTreeMap<String, String>) -> Vec<serde_json::Value> {
    map.iter().map(|(k, v)| serde_json::json!({ "name": k, "value": v })).collect()
}

impl McpServerConfig {
    /// The server as ACP describes it, or why it can't be offered.
    pub fn to_acp(&self) -> Result<serde_json::Value, String> {
        match (&self.url, self.command.is_empty()) {
            (Some(url), true) => {
                let transport = self.transport.as_deref().unwrap_or("http");
                if transport != "http" && transport != "sse" {
                    return Err(format!("MCP server \"{}\": \"type\" must be \"http\" or \"sse\", not \"{transport}\"", self.name));
                }
                Ok(serde_json::json!({ "type": transport, "name": self.name, "url": url, "headers": name_values(&self.headers) }))
            }
            (None, false) => Ok(serde_json::json!({ "name": self.name, "command": self.command, "args": self.args, "env": name_values(&self.env) })),
            (Some(_), false) => Err(format!("MCP server \"{}\" has both a \"command\" and a \"url\"", self.name)),
            (None, true) => Err(format!("MCP server \"{}\" needs a \"command\" or a \"url\"", self.name)),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AgentsConfig {
    pub agents: Vec<AgentSpec>,
    /// The agent new threads start with (an `id` from `agents`); the first one if unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_agent: Option<String>,
    /// Show every file write as a diff and wait for approval (unless the same diff was
    /// already approved in a permission request).
    #[serde(default = "yes")]
    pub review_writes: bool,
    /// After a turn that changed files, check them for errors and warnings and offer to
    /// send them back to the agent.
    #[serde(default = "yes")]
    pub verify_changes: bool,
    /// MCP servers passed to agents in `session/new` / `session/load`.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// What agents may do without asking.
    #[serde(default)]
    pub permissions: crate::permissions::Permissions,
    /// The project's instructions files, relative to its root, in order (see `rules`).
    #[serde(default = "default_instructions_files")]
    pub instructions_files: Vec<String>,
    /// The files listing what agents don't get (see `default_agent_ignore_files`).
    #[serde(default = "default_agent_ignore_files")]
    pub agent_ignore_files: Vec<String>,
    /// How long an agent waits for one of Forge's tools to answer (an `ask_user` question,
    /// a review, a test run), in seconds; unset: until it answers (see
    /// `agent_setup::set_tool_timeout`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_timeout_seconds: Option<u64>,
}

impl AgentsConfig {
    /// Index in `agents` of the agent new threads use.
    pub fn default_index(&self) -> usize {
        self.default_agent.as_ref().and_then(|id| self.agents.iter().position(|a| &a.id == id)).unwrap_or(0)
    }
}

/// Where the user's agents file lives.
pub fn path() -> std::path::PathBuf {
    paths::config_dir().join("agents.json")
}

/// Agents Forge adds in development builds (the mock agents); never written to the file.
pub(crate) fn is_builtin_dev_agent(agent: &AgentSpec) -> bool {
    agent.args.iter().any(|a| a.ends_with("mock-acp-agent.py")) && (agent.id == "mock" || agent.id == "mock-auth")
}

/// The file as Forge writes it: the same explanations as the default file, then the values.
pub fn to_file_text(config: &AgentsConfig) -> String {
    let mut saved = config.clone();
    saved.agents.retain(|a| !is_builtin_dev_agent(a));
    let body = serde_json::to_string_pretty(&serde_json::json!({
        "default_agent": saved.default_agent,
        "review_writes": saved.review_writes,
        "verify_changes": saved.verify_changes,
        "permissions": saved.permissions,
        "instructions_files": saved.instructions_files,
        "agent_ignore_files": saved.agent_ignore_files,
        "mcp_servers": saved.mcp_servers,
        "tool_timeout_seconds": saved.tool_timeout_seconds,
        "agents": saved.agents,
    }))
    .unwrap_or_default();
    format!(
        "// ACP agents threads can talk to. Each runs as a subprocess speaking the Agent Client\n\
         // Protocol over stdio and handles its own authentication and models.\n\
         // \"env\" is a list of [name, value] pairs; \"cwd\" defaults to the project root.\n\
         // \"default_agent\": the id new threads start with. \"review_writes\": show every write as\n\
         // a diff and wait for approval. \"verify_changes\": after the agent changes files, check\n\
         // them for errors and warnings. \"permissions\": what agents may do without asking\n\
         // (\"mode\": ask, allow_edits, allow_workspace or super_user; \"allow_commands\": command\n\
         // prefixes that never ask; \"files_outside_workspace\"). \"mcp_servers\": MCP servers\n\
         // every agent session gets: {{name, command, args, env}} for a local one, {{name, url,\n\
         // type (http or sse), headers}} for a remote one (it asks to sign in when it needs to).\n\
         // \"instructions_files\": the project's instructions for agents, relative to its root (every one found is sent; agents' notes go to the first found).\n\
         // \"agent_ignore_files\": files listing what agents don't get, in .gitignore's syntax (a\n\
         // name with a folder is relative to the root; a bare name counts in every folder).\n\
         // \"tool_timeout_seconds\": how long agents wait for Forge's tools (a question to you, a\n\
         // review); null: until you answer.\n\
         // Forge > Settings > Agents edits this file too.\n{body}\n"
    )
}

/// Writes `config` to the user's agents file.
pub fn save(config: &AgentsConfig) -> Result<()> {
    std::fs::create_dir_all(paths::config_dir())?;
    std::fs::write(path(), to_file_text(config))?;
    Ok(())
}

/// Reads the user's agents file, creating it from the defaults on first run.
pub fn load() -> Result<AgentsConfig> {
    let path = path();
    if !path.exists() {
        std::fs::create_dir_all(paths::config_dir())?;
        std::fs::write(&path, DEFAULT_AGENTS)?;
    }
    let mut text = std::fs::read_to_string(&path)?;
    // Old pins are upgraded in the file too, so it says what runs.
    if let Some(upgraded) = upgrade_pins(&text) {
        if let Err(error) = std::fs::write(&path, &upgraded) {
            log::warn!("couldn't update the agents' versions in {}: {error}", path.display());
        }
        text = upgraded;
    }
    let mut config = parse(&text).with_context(|| format!("invalid {}", path.display()))?;
    let agents = &mut config.agents;
    // The mock agent ships with the source tree; offer it in development builds.
    if cfg!(debug_assertions) && !agents.iter().any(|a| a.id == "mock") {
        let mock = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py");
        if mock.exists() {
            let args = vec![mock.to_string_lossy().into_owned()];
            agents.push(AgentSpec { id: "mock".into(), command: "python3".into(), args: args.clone(), env: vec![], cwd: None });
            // Same mock, but it requires signing in (exercises the in-panel login flow).
            let marker = std::env::temp_dir().join("forge-mock-auth").to_string_lossy().into_owned();
            agents.push(AgentSpec {
                id: "mock-auth".into(),
                command: "python3".into(),
                args,
                env: vec![("MOCK_REQUIRE_AUTH".into(), "1".into()), ("MOCK_AUTH_MARKER".into(), marker)],
                cwd: None,
            });
        }
    }
    Ok(config)
}

pub fn parse(text: &str) -> Result<AgentsConfig> {
    let upgraded = upgrade_pins(text);
    let mut config: AgentsConfig = serde_json_lenient::from_str(upgraded.as_deref().unwrap_or(text))?;
    migrate(&mut config.agents);
    crate::agent_ignore::set_files(config.agent_ignore_files.clone());
    Ok(config)
}

/// npm packages that were renamed upstream; old names stop receiving fixes.
const RENAMED_PACKAGES: &[(&str, &str)] = &[
    ("@zed-industries/claude-code-acp", "@agentclientprotocol/claude-agent-acp"),
    ("@zed-industries/codex-acp", "@agentclientprotocol/codex-acp"),
];

/// Versions of npx agents that Forge pinned in its agents file before. A user's file that
/// still names one follows Forge to the version it pins now; a version picked by hand (or
/// none, to follow the latest) is left alone. Add the old pin here when bumping one.
const SUPERSEDED_PINS: &[(&str, &[&str])] = &[("@agentclientprotocol/claude-agent-acp", &["0.95.0"])];

/// The version Forge pins `package` to now, from the agents file it ships.
fn current_pin(package: &str) -> Option<&'static str> {
    let start = DEFAULT_AGENTS.find(&format!("\"{package}@"))? + package.len() + 2;
    let len = DEFAULT_AGENTS[start..].find('"')?;
    Some(&DEFAULT_AGENTS[start..start + len])
}

/// `text` (an agents file) with Forge's superseded pins moved to its current ones, if it
/// has any. Done on the text, so the user's comments and layout stay as they were.
fn upgrade_pins(text: &str) -> Option<String> {
    let mut upgraded = text.to_string();
    for (package, old_versions) in SUPERSEDED_PINS {
        let Some(current) = current_pin(package) else { continue };
        for old in old_versions.iter().filter(|old| **old != current) {
            let from = format!("\"{package}@{old}\"");
            if upgraded.contains(&from) {
                log::info!("agents.json: {package} {old} → {current} (the version this Forge was tested with)");
                upgraded = upgraded.replace(&from, &format!("\"{package}@{current}\""));
            }
        }
    }
    (upgraded != text).then_some(upgraded)
}

fn migrate(agents: &mut [AgentSpec]) {
    for agent in agents {
        for arg in &mut agent.args {
            if let Some((old, new)) = RENAMED_PACKAGES.iter().find(|(old, _)| arg == old || arg.starts_with(&format!("{old}@"))) {
                // At the version Forge pins the new package to, when it pins one.
                *arg = current_pin(new).map_or_else(|| (*new).to_string(), |version| format!("{new}@{version}"));
                log::warn!("agent {}: {old} was renamed to {new}; using {arg} (update agents.json)", agent.id);
            }
        }
    }
}

/// Lets `npx -y <package>` run the package's install scripts under npm 12's install-script
/// policy. npm 12 skips the `postinstall` of packages it was not told to trust, silently,
/// and `npx -y` then runs a half-installed package: `opencode-ai` ("postinstall script was
/// not run") and `@zed-industries/codex-acp` set up their binaries that way. Trusting just
/// the package named in the args keeps the policy for its dependencies. npm 9 to 11 accept
/// the flag and ignore it, so no version check is needed. Explicit `--allow-scripts`,
/// `--ignore-scripts` or `--dangerously-allow-all-scripts` in the args are left alone.
pub fn allow_npx_install_scripts(spec: &mut AgentSpec) {
    let is_npx = std::path::Path::new(&spec.command).file_name().and_then(|f| f.to_str()).is_some_and(|f| matches!(f, "npx" | "npx.cmd" | "npx.exe"));
    if !is_npx || !spec.args.iter().any(|a| a == "-y" || a == "--yes") {
        return;
    }
    if spec.args.iter().any(|a| a.starts_with("--allow-scripts") || a.starts_with("--ignore-scripts") || a.starts_with("--dangerously-allow-all-scripts")) {
        return;
    }
    // The package is `-p`'s value, else the first argument that is not a flag; what follows
    // that argument are the package's own arguments, so the flag goes right before it.
    let mut package = None;
    let mut command_at = None;
    let mut i = 0;
    while i < spec.args.len() {
        let arg = spec.args[i].as_str();
        if let Some(value) = arg.strip_prefix("--package=") {
            package = Some(value.to_string());
        } else if matches!(arg, "-p" | "--package") {
            package = spec.args.get(i + 1).cloned();
            i += 1;
        } else if matches!(arg, "-c" | "--call") {
            i += 1;
        } else if !arg.starts_with('-') {
            command_at = Some(i);
            package = package.or_else(|| Some(arg.to_string()));
            break;
        }
        i += 1;
    }
    if let (Some(package), Some(at)) = (package, command_at) {
        spec.args.insert(at, format!("--allow-scripts={}", npm_package_name(&package)));
    }
}

/// `@scope/name@1.2.3` → `@scope/name`; `name@latest` → `name`.
fn npm_package_name(spec: &str) -> &str {
    match spec.get(1..).and_then(|rest| rest.find('@')) {
        Some(at) => &spec[..at + 1],
        None => spec,
    }
}

#[cfg(test)]
mod tests {
    use ide_api::AgentSpec;

    fn npx(args: &[&str]) -> AgentSpec {
        AgentSpec { id: "a".into(), command: "npx".into(), args: args.iter().map(|a| a.to_string()).collect(), env: vec![], cwd: None }
    }

    #[test]
    fn npx_agents_get_their_install_scripts_allowed() {
        let allowed = |args: &[&str]| {
            let mut spec = npx(args);
            super::allow_npx_install_scripts(&mut spec);
            spec.args
        };
        assert_eq!(allowed(&["-y", "opencode-ai", "acp"]), ["-y", "--allow-scripts=opencode-ai", "opencode-ai", "acp"]);
        assert_eq!(allowed(&["-y", "@zed-industries/codex-acp@0.9.1"]), ["-y", "--allow-scripts=@zed-industries/codex-acp", "@zed-industries/codex-acp@0.9.1"]);
        assert_eq!(allowed(&["-y", "@github/copilot", "--acp", "--stdio"]), ["-y", "--allow-scripts=@github/copilot", "@github/copilot", "--acp", "--stdio"]);
        assert_eq!(allowed(&["--yes", "opencode-ai@latest", "acp"]), ["--yes", "--allow-scripts=opencode-ai", "opencode-ai@latest", "acp"]);
        assert_eq!(allowed(&["-y", "-p", "opencode-ai@2", "opencode", "acp"]), ["-y", "-p", "opencode-ai@2", "--allow-scripts=opencode-ai", "opencode", "acp"]);
        assert_eq!(allowed(&["-y", "--package=opencode-ai", "opencode", "acp"]), ["-y", "--package=opencode-ai", "--allow-scripts=opencode-ai", "opencode", "acp"]);
        // Nothing to trust, or the user decided already.
        assert_eq!(allowed(&["opencode-ai", "acp"]), ["opencode-ai", "acp"], "without -y, npx asks before installing");
        assert_eq!(allowed(&["-y"]), ["-y"]);
        assert_eq!(allowed(&["-y", "--allow-scripts=x", "opencode-ai"]), ["-y", "--allow-scripts=x", "opencode-ai"]);
        assert_eq!(allowed(&["-y", "--ignore-scripts", "opencode-ai"]), ["-y", "--ignore-scripts", "opencode-ai"]);
        // Other commands are left alone; a path to npx counts.
        let mut gemini = AgentSpec { command: "gemini".into(), ..npx(&["-y", "x"]) };
        super::allow_npx_install_scripts(&mut gemini);
        assert_eq!(gemini.args, ["-y", "x"]);
        let mut path = AgentSpec { command: "/usr/local/bin/npx".into(), ..npx(&["-y", "x"]) };
        super::allow_npx_install_scripts(&mut path);
        assert_eq!(path.args, ["-y", "--allow-scripts=x", "x"]);
    }

    #[test]
    fn renamed_packages_are_migrated() {
        // At the version Forge pins the new package to.
        let config = super::parse(r#"{"agents": [{"id": "claude", "command": "npx", "args": ["-y", "@zed-industries/claude-code-acp@0.16.2"]}]}"#).unwrap();
        let claude = super::current_pin("@agentclientprotocol/claude-agent-acp").unwrap();
        assert_eq!(config.agents[0].args, vec!["-y".to_string(), format!("@agentclientprotocol/claude-agent-acp@{claude}")]);
        let config = super::parse(r#"{"agents": [{"id": "codex", "command": "npx", "args": ["-y", "@zed-industries/codex-acp"]}]}"#).unwrap();
        let codex = super::current_pin("@agentclientprotocol/codex-acp").unwrap();
        assert_eq!(config.agents[0].args, vec!["-y".to_string(), format!("@agentclientprotocol/codex-acp@{codex}")]);
    }

    #[test]
    fn forges_old_pins_follow_its_current_ones() {
        let current = super::current_pin("@agentclientprotocol/claude-agent-acp").unwrap();
        let old = "// mine\n{\"agents\": [{\"id\": \"claude\", \"command\": \"npx\", \"args\": [\"-y\", \"@agentclientprotocol/claude-agent-acp@0.95.0\"]}]}";
        let upgraded = super::upgrade_pins(old).unwrap();
        assert!(upgraded.starts_with("// mine\n"), "keeps the user's comments");
        assert_eq!(super::parse(old).unwrap().agents[0].args, vec!["-y".to_string(), format!("@agentclientprotocol/claude-agent-acp@{current}")]);
        // A version the user picked, or none (the latest), stays.
        assert_eq!(super::upgrade_pins(r#"{"args": ["@agentclientprotocol/claude-agent-acp@0.90.1"]}"#), None);
        assert_eq!(super::upgrade_pins(r#"{"args": ["@agentclientprotocol/claude-agent-acp"]}"#), None);
        // The shipped file is up to date, and no superseded pin is the current one.
        assert_eq!(super::upgrade_pins(super::DEFAULT_AGENTS), None);
        for (package, old_versions) in super::SUPERSEDED_PINS {
            let current = super::current_pin(package).expect("a superseded package is still pinned");
            assert!(!old_versions.contains(&current), "{package}");
        }
    }

    #[test]
    fn default_agent_round_trips_through_the_file() {
        let mut config = super::parse(super::DEFAULT_AGENTS).unwrap();
        assert_eq!(config.default_index(), 0, "first agent when unset");
        config.default_agent = Some("codex".into());
        config.review_writes = false;
        config.agents.push(ide_api::AgentSpec { id: "mock".into(), command: "python3".into(), args: vec!["/x/tools/mock-acp-agent.py".into()], env: vec![], cwd: None });
        let text = super::to_file_text(&config);
        assert!(text.starts_with("// ACP agents"), "keeps the explanations");
        let back = super::parse(&text).unwrap();
        assert_eq!(back.default_agent.as_deref(), Some("codex"));
        assert_eq!(back.agents[back.default_index()].id, "codex");
        assert!(!back.review_writes);
        assert!(!back.agents.iter().any(|a| a.id == "mock"), "development agents are not written");
    }

    #[test]
    fn default_agents_parse() {
        let config = super::parse(super::DEFAULT_AGENTS).unwrap();
        let ids: Vec<&str> = config.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["claude", "gemini", "codex", "copilot", "antigravity", "opencode", "hermes"]);
        // The shipped file needs no migration (it would warn on every launch).
        assert!(!super::RENAMED_PACKAGES.iter().any(|(old, _)| super::DEFAULT_AGENTS.contains(old)));
        assert!(config.review_writes);
        assert!(!super::parse(r#"{"agents": [], "review_writes": false}"#).unwrap().review_writes);
        let with_mcp = super::parse(r#"{"agents": [], "mcp_servers": [{"name": "gh", "command": "gh-mcp", "env": {"TOKEN": "t"}}]}"#).unwrap();
        assert_eq!(
            with_mcp.mcp_servers[0].to_acp(),
            Ok(serde_json::json!({"name": "gh", "command": "gh-mcp", "args": [], "env": [{"name": "TOKEN", "value": "t"}]}))
        );
    }

    #[test]
    fn remote_mcp_servers() {
        let config = super::parse(
            r#"{"agents": [], "mcp_servers": [
                {"name": "linear", "url": "https://mcp.linear.app/mcp"},
                {"name": "old", "type": "sse", "url": "https://x.dev/sse", "headers": {"Authorization": "Bearer t"}},
                {"name": "ws", "type": "ws", "url": "wss://x.dev"},
                {"name": "both", "command": "x", "url": "https://x.dev"},
                {"name": "none"}
            ]}"#,
        )
        .unwrap();
        let acp: Vec<_> = config.mcp_servers.iter().map(super::McpServerConfig::to_acp).collect();
        assert_eq!(acp[0], Ok(serde_json::json!({"type": "http", "name": "linear", "url": "https://mcp.linear.app/mcp", "headers": []})));
        assert_eq!(acp[1], Ok(serde_json::json!({"type": "sse", "name": "old", "url": "https://x.dev/sse", "headers": [{"name": "Authorization", "value": "Bearer t"}]})));
        assert!(acp[2..].iter().all(Result::is_err));
        // Saved back as written.
        assert_eq!(serde_json::to_value(&config.mcp_servers[0]).unwrap(), serde_json::json!({"name": "linear", "url": "https://mcp.linear.app/mcp"}));
    }
}
