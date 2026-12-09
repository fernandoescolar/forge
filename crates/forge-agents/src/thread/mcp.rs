//! The MCP servers of a thread, for its context panel: the ones `agents.json` lists and
//! Forge's own, each with where it stands (given to the agent, turned off for this thread,
//! not taken by this agent, or badly configured). A server turned off or on, added or
//! changed reaches the agent when it starts again: `restart_agent` does that on the same
//! session.
//!
//! ACP only lets a client say which servers a session gets: whether the agent connected to
//! each, and the tools it found there, the agent keeps to itself.

use gpui::{Context, Window};
use serde_json::Value;

use super::{Status, Thread, mcp_supported};
use crate::config::McpServerConfig;

#[derive(Clone, Debug, PartialEq)]
pub enum McpState {
    /// Listed; the agent gets it when it starts.
    Waiting,
    /// The running agent got it.
    Given,
    /// Turned on or changed since the agent started: it gets it when it starts again.
    Pending,
    /// Turned off for this thread.
    Off,
    /// It asks the user to sign in (a card in the conversation waits).
    SignIn,
    /// The user turned its sign-in down: the agent has it, without access.
    NotSignedIn,
    /// The agent doesn't take servers over this transport ("HTTP", "SSE").
    Unsupported(String),
    /// It can't be offered, and why.
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct McpServerInfo {
    pub name: String,
    /// Its command line, or its address.
    pub detail: String,
    pub state: McpState,
    /// Forge's own server (its tools for agents): always there, not in `agents.json`.
    pub builtin: bool,
    /// The calls the agent made to it in this conversation.
    pub calls: usize,
}

/// What a server added from the panel is, from what the user typed: an address
/// (`https://…`, over SSE when it ends in `/sse`) or a command line.
pub fn server_from_input(name: &str, target: &str) -> Result<McpServerConfig, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("Type a command, or the server's address (https://…).".into());
    }
    let remote = target.starts_with("http://") || target.starts_with("https://");
    let mut server = McpServerConfig { name: name.trim().to_string(), command: String::new(), args: vec![], env: Default::default(), url: None, transport: None, headers: Default::default() };
    if remote {
        if target.contains(char::is_whitespace) {
            return Err("An address can't have spaces.".into());
        }
        server.transport = target.trim_end_matches('/').ends_with("/sse").then(|| "sse".to_string());
        server.url = Some(target.to_string());
    } else {
        let mut words = shell_words(target)?.into_iter();
        server.command = words.next().ok_or("Type a command.")?;
        server.args = words.collect();
    }
    if server.name.is_empty() {
        // Named after its host, or the last word that isn't an option (`npx -y @x/server-git`).
        let from = if remote {
            super::url_host(target).to_string()
        } else {
            std::iter::once(&server.command).chain(&server.args).rev().find(|w| !w.starts_with('-')).cloned().unwrap_or_default()
        };
        server.name = from.rsplit(['/', '\\']).next().unwrap_or(&from).trim_start_matches('@').to_string();
    }
    if server.name.is_empty() {
        return Err("Give the server a name.".into());
    }
    Ok(server)
}

/// `line` split as a shell would: spaces separate, quotes keep them.
fn shell_words(line: &str) -> Result<Vec<String>, String> {
    let (mut words, mut word, mut quote, mut started) = (Vec::new(), String::new(), None, false);
    for c in line.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => (quote, started) = (Some(c), true),
            (None, c) if c.is_whitespace() => {
                if started || !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, c) => word.push(c),
        }
    }
    if quote.is_some() {
        return Err("A quote isn't closed.".into());
    }
    if started || !word.is_empty() {
        words.push(word);
    }
    Ok(words)
}

fn detail(server: &McpServerConfig) -> String {
    match &server.url {
        Some(url) => url.clone(),
        None => std::iter::once(server.command.as_str()).chain(server.args.iter().map(String::as_str)).collect::<Vec<_>>().join(" "),
    }
}

impl Thread {
    /// The servers to give the agent (ACP JSON), and what is wrong with the ones that
    /// can't be offered. The ones turned off for this thread are in neither.
    pub(super) fn mcp_offer(&self) -> (Vec<Value>, Vec<String>) {
        let (mut servers, mut problems) = (Vec::new(), Vec::new());
        for server in self.mcp_configs.iter().filter(|s| !self.mcp_off.contains(&s.name)) {
            match server.to_acp() {
                Ok(value) => servers.push(value),
                Err(problem) => problems.push(problem),
            }
        }
        (servers, problems)
    }

    /// The offer, without the remote servers the running agent doesn't take.
    fn mcp_taken(&self) -> Vec<Value> {
        let mut servers = self.mcp_offer().0;
        if let Some(init) = &self.mcp_agent {
            servers.retain(|s| mcp_supported(s, init));
        }
        servers
    }

    /// A page the agent asks the user to open (`title`: "Authenticate with MCP server x"),
    /// request `request_id`: the sign-in of the server it names, if it is one of ours.
    pub(super) fn mcp_asked_sign_in(&mut self, title: &str, request_id: &str) {
        let named = |name: &str| title.match_indices(name).any(|(at, _)| title[..at].trim_end().ends_with("server") && !title[at + name.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '-' || c == '_'));
        if let Some(server) = self.mcp_configs.iter().find(|s| named(&s.name)) {
            self.mcp_sign_in.insert(server.name.clone(), Some(request_id.to_string()));
        }
    }

    /// The sign-in request `request_id` is over: `done`, or turned down.
    pub(super) fn mcp_sign_in_closed(&mut self, request_id: &str, done: bool) {
        let Some(name) = self.mcp_sign_in.iter().find(|(_, r)| r.as_deref() == Some(request_id)).map(|(name, _)| name.clone()) else { return };
        if done {
            self.mcp_sign_in.remove(&name);
        } else {
            self.mcp_sign_in.insert(name, None);
        }
    }

    /// Notes what the agent that just started was given (`init`: its `initialize` answer).
    pub(super) fn mcp_started(&mut self, init: &Value) {
        self.mcp_agent = Some(init.clone());
        self.mcp_given = Some(self.mcp_taken());
    }

    /// Counts the tool call `u` (once) as a call to the MCP server it uses, if it uses
    /// one of `servers` (Forge's first). Calls to Forge's own server are counted where it
    /// answers them.
    pub(super) fn count_mcp_call(&mut self, u: &Value, servers: &[String]) {
        let Some(id) = u.get("toolCallId").and_then(Value::as_str) else { return };
        if self.mcp_counted.contains(id) {
            return;
        }
        if let Some(server) = super::tool_display::tool_server(u, servers.get(1..).unwrap_or_default()) {
            self.mcp_counted.insert(id.to_string());
            *self.mcp_calls.entry(server).or_default() += 1;
        }
    }

    /// The names of the MCP servers the agent may have, Forge's first.
    pub(crate) fn mcp_server_names(&self) -> Vec<String> {
        std::iter::once(crate::forge_mcp::SERVER_NAME.to_string()).chain(self.mcp_configs.iter().map(|s| s.name.clone())).collect()
    }

    /// Forge's server and the configured ones, with where each stands.
    pub fn mcp_overview(&self) -> Vec<McpServerInfo> {
        let running = self.connected.is_some();
        let given = self.mcp_given.as_deref().filter(|_| running);
        let mut servers = Vec::new();
        if self.forge_mcp.is_some() {
            let state = match (running, self.forge_tools) {
                (false, _) => McpState::Waiting,
                (true, true) => McpState::Given,
                (true, false) => McpState::Unsupported("HTTP".into()),
            };
            let calls = self.mcp_calls.get(crate::forge_mcp::SERVER_NAME).copied().unwrap_or(0);
            servers.push(McpServerInfo { name: "Forge".into(), detail: "Forge's own tools: the code, its problems, git and the debugger".into(), state, builtin: true, calls });
        }
        for server in &self.mcp_configs {
            let state = if self.mcp_off.contains(&server.name) {
                McpState::Off
            } else {
                match (server.to_acp(), given, self.mcp_agent.as_ref().filter(|_| running)) {
                    (Err(problem), _, _) => McpState::Invalid(problem),
                    (Ok(value), _, Some(init)) if !mcp_supported(&value, init) => McpState::Unsupported(value["type"].as_str().unwrap_or_default().to_uppercase()),
                    // (Agents ask while they start, before the session is ready.)
                    (Ok(_), _, _) if self.mcp_sign_in.get(&server.name).is_some_and(Option::is_some) => McpState::SignIn,
                    (Ok(value), Some(given), _) if given.contains(&value) => match self.mcp_sign_in.contains_key(&server.name) {
                        true => McpState::NotSignedIn,
                        false => McpState::Given,
                    },
                    (Ok(_), Some(_), _) => McpState::Pending,
                    (Ok(_), None, _) => McpState::Waiting,
                }
            };
            let calls = self.mcp_calls.get(&server.name).copied().unwrap_or(0);
            servers.push(McpServerInfo { name: server.name.clone(), detail: detail(server), state, builtin: false, calls });
        }
        servers
    }

    /// Whether the running agent's servers are no longer the ones this thread should have
    /// (one turned off or on, added, removed or changed): starting it again applies them.
    pub fn mcp_stale(&self) -> bool {
        self.connected.is_some() && self.mcp_given.as_ref().is_some_and(|given| *given != self.mcp_taken())
    }

    /// Turns the server `name` on or off for this thread.
    pub fn set_mcp_enabled(&mut self, name: &str, on: bool, cx: &mut Context<Self>) {
        if on {
            self.mcp_off.remove(name);
        } else {
            self.mcp_off.insert(name.to_string());
        }
        self.persist(cx);
        self.changed(cx);
    }

    /// The servers `agents.json` lists changed.
    pub(crate) fn set_mcp_configs(&mut self, servers: Vec<McpServerConfig>, cx: &mut Context<Self>) {
        if self.mcp_configs != servers {
            self.mcp_configs = servers;
            self.changed(cx);
        }
    }

    pub fn can_restart_agent(&self) -> bool {
        self.connected.is_some() && self.status == Status::Ready
    }

    /// Starts the agent again on the same session (with the thread's MCP servers as they
    /// are now), keeping the conversation.
    pub fn restart_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_restart_agent() {
            return;
        }
        let Some((agent_id, session_id)) = self.connected.take() else { return };
        self.persist(cx);
        self.resume = Some(self.record(agent_id, session_id, vec![]));
        // `connect` stops the running process first; its exit isn't the thread's end.
        self.restart_keeping_transcript = true;
        self.expect_exit = true;
        self.status = Status::Disconnected;
        self.system("Restarting the agent on this session…", ui::Color::Muted);
        self.connect(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_server_from_what_was_typed() {
        let remote = server_from_input("", "https://mcp.linear.app/mcp").unwrap();
        assert_eq!((remote.name.as_str(), remote.url.as_deref(), remote.transport.as_deref()), ("mcp.linear.app", Some("https://mcp.linear.app/mcp"), None));
        assert_eq!(server_from_input("docs", "https://example.com/sse").unwrap().transport.as_deref(), Some("sse"));
        let local = server_from_input("", "npx -y @modelcontextprotocol/server-git --repo \"my repo\"").unwrap();
        assert_eq!(local.command, "npx");
        assert_eq!(local.args, ["-y", "@modelcontextprotocol/server-git", "--repo", "my repo"]);
        assert_eq!(server_from_input("git", "uvx mcp-server-git").unwrap().name, "git");
        assert_eq!(server_from_input("", "npx -y @modelcontextprotocol/server-git").unwrap().name, "server-git");
        assert!(server_from_input("x", "  ").is_err());
        assert!(server_from_input("x", "run 'this").is_err());
        assert!(server_from_input("x", "https://a b").is_err());
        assert!(local.to_acp().is_ok() && remote.to_acp().is_ok());
    }
}
