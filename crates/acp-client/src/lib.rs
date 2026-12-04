//! Runtime for external ACP (Agent Client Protocol) agents speaking newline-delimited
//! JSON-RPC over stdio. Forge acts as the ACP *client*: it serves file reads/writes from
//! the workspace (including unsaved buffers), runs terminals for the agent through a
//! [`TerminalHost`], and relays permission requests to the UI.

use async_trait::async_trait;
use dashmap::DashMap;
use ide_api::*;
use jsonrpc::{Framing, Handler, Peer, RpcError};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Child,
    sync::{Mutex, oneshot},
};
use tracing::{info, warn};
use uuid::Uuid;

pub const PROTOCOL_VERSION: u32 = 1;

/// The `_meta` key of a permission request that is a URL elicitation: `{url, elicitationId}`.
pub const ELICITATION_META: &str = "forgeElicitation";
/// The option of such a request that opens the URL.
pub const ELICITATION_ACCEPT: &str = "accept";
/// Prompts may legitimately run for a long time (the agent is doing real work).
const PROMPT_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Agents can take a while to answer `initialize` and `session/new` the first time: `npx`
/// downloads the adapter before it speaks.
const SETUP_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long a stopped agent gets to exit on its own before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// Pending permission requests by (agent, request): the session they belong to, and the
/// answer's way back.
/// Requests waiting for the user, by (agent, request id): their session, and where the
/// answer goes (a `PermissionOutcome` or a `CreateElicitationResponse` as JSON; dropped
/// when cancelled).
type PermissionWaiters = DashMap<(String, String), (Option<String>, oneshot::Sender<Value>)>;

struct AgentProcess {
    peer: Arc<Peer>,
    child: Mutex<Child>,
    /// Its process id, which is also its process group's: what it starts (`npx` runs the
    /// agent as a grandchild, agents run MCP servers) goes when it does.
    pid: Option<u32>,
}



struct AcpHandler {
    agent_id: String,
    events: EventBus,
    workspace: Arc<dyn WorkspaceEngine>,
    terminals: Option<Arc<dyn TerminalHost>>,
    permissions: Arc<PermissionWaiters>,
}

impl AcpHandler {
    fn terminals(&self) -> Result<&Arc<dyn TerminalHost>, RpcError> {
        self.terminals.as_ref().ok_or_else(|| RpcError::method_not_found("terminal/*"))
    }

    fn terminal_id(params: &Value) -> Result<String, RpcError> {
        params.get("terminalId").and_then(Value::as_str).map(str::to_string).ok_or_else(|| RpcError::invalid_params("missing `terminalId`"))
    }

    async fn create_terminal(&self, params: Value) -> Result<Value, RpcError> {
        let command = params.get("command").and_then(Value::as_str).ok_or_else(|| RpcError::invalid_params("missing `command`"))?.to_string();
        let strings = |v: Option<&Value>| -> Vec<String> { v.and_then(Value::as_array).map(|xs| xs.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default() };
        let env = params
            .get("env")
            .and_then(Value::as_array)
            .map(|xs| xs.iter().filter_map(|e| Some((e.get("name")?.as_str()?.to_string(), e.get("value")?.as_str()?.to_string()))).collect())
            .unwrap_or_default();
        let request = TerminalRequest {
            command,
            args: strings(params.get("args")),
            env,
            cwd: params.get("cwd").and_then(Value::as_str).map(PathBuf::from).or_else(|| Some(self.workspace.root().to_path_buf())),
            output_byte_limit: params.get("outputByteLimit").and_then(Value::as_u64).map(|n| n as usize),
        };
        let terminal_id = self.terminals()?.create(request).await?;
        let _ = self.events.send(IdeEvent::Agent(AgentEvent::TerminalCreated { agent_id: self.agent_id.clone(), terminal_id: terminal_id.clone() }));
        Ok(json!({ "terminalId": terminal_id }))
    }

    async fn terminal_output(&self, params: Value) -> Result<Value, RpcError> {
        let out = self.terminals()?.output(&Self::terminal_id(&params)?).await?;
        let mut result = json!({ "output": out.output, "truncated": out.truncated });
        if let Some(exit) = out.exit {
            result["exitStatus"] = json!(exit);
        }
        Ok(result)
    }
    fn path_param(params: &Value) -> Result<PathBuf, RpcError> {
        params.get("path").and_then(Value::as_str).map(PathBuf::from).ok_or_else(|| RpcError::invalid_params("missing `path`"))
    }

    async fn read_text_file(&self, params: Value) -> Result<Value, RpcError> {
        let text = self.workspace.read_file(&Self::path_param(&params)?).await?;
        // ACP lines are 1-based.
        let line = params.get("line").and_then(Value::as_u64).map(|l| l.max(1) as usize);
        let limit = params.get("limit").and_then(Value::as_u64).map(|l| l as usize);
        let content = if line.is_some() || limit.is_some() {
            let lines = text.split_inclusive('\n').skip(line.unwrap_or(1) - 1);
            match limit {
                Some(n) => lines.take(n).collect(),
                None => lines.collect(),
            }
        } else {
            text
        };
        Ok(json!({ "content": content }))
    }

    async fn write_text_file(&self, params: Value) -> Result<Value, RpcError> {
        let content = params.get("content").and_then(Value::as_str).ok_or_else(|| RpcError::invalid_params("missing `content`"))?;
        self.workspace.write_file(&Self::path_param(&params)?, content.to_string()).await?;
        Ok(Value::Null)
    }

    async fn request_permission(&self, params: Value) -> Result<Value, RpcError> {
        Ok(json!({ "outcome": self.ask_permission(params).await }))
    }

    async fn ask_permission(&self, params: Value) -> PermissionOutcome {
        let answer = self.ask(params, |agent_id, request_id, params| AgentEvent::PermissionRequested { agent_id, request_id, params }).await;
        answer.and_then(|a| serde_json::from_value(a).ok()).unwrap_or(PermissionOutcome::Cancelled)
    }

    /// An elicitation (ACP `elicitation/create`). A form (the agent's questions, or an MCP
    /// server's) is an `ElicitationRequested` event the host answers with the form's
    /// content. A URL (an MCP server's OAuth sign-in) is asked as a permission request whose
    /// `_meta` carries [`ELICITATION_META`] (`url`, `elicitationId`), where "accept" means
    /// the user opened the URL; the agent says when it's done with `elicitation/complete`.
    async fn create_elicitation(&self, params: Value) -> Result<Value, RpcError> {
        let mode = params.get("mode").and_then(Value::as_str).unwrap_or("form");
        if mode == "form" && params.get("requestedSchema").is_some() {
            let answer = self.ask(params, |agent_id, request_id, params| AgentEvent::ElicitationRequested { agent_id, request_id, params }).await;
            return Ok(answer.unwrap_or_else(|| json!({ "action": "cancel" })));
        }
        let (Some("url"), Some(url)) = (Some(mode), params.get("url").and_then(Value::as_str)) else {
            return Ok(json!({ "action": "decline" }));
        };
        let message = params.get("message").and_then(Value::as_str).unwrap_or("The agent asks you to open a page");
        let ask = json!({
            "sessionId": params.get("sessionId"),
            "toolCall": { "toolCallId": params.get("toolCallId"), "title": message },
            "options": [
                { "optionId": ELICITATION_ACCEPT, "name": "Open in the browser", "kind": "allow_once" },
                { "optionId": "decline", "name": "Not now", "kind": "reject_once" },
            ],
            "_meta": { (ELICITATION_META): { "url": url, "elicitationId": params.get("elicitationId") } },
        });
        let action = match self.ask_permission(ask).await {
            PermissionOutcome::Selected { option_id } if option_id == ELICITATION_ACCEPT => "accept",
            PermissionOutcome::Selected { .. } => "decline",
            PermissionOutcome::Cancelled => "cancel",
        };
        Ok(json!({ "action": action }))
    }

    /// Asks the user (the event `event` makes) and waits for the answer; `None` when
    /// cancelled or unanswered.
    async fn ask(&self, params: Value, event: impl FnOnce(String, String, Value) -> AgentEvent) -> Option<Value> {
        let request_id = Uuid::new_v4().to_string();
        let key = (self.agent_id.clone(), request_id.clone());
        let (tx, rx) = oneshot::channel();
        let session = params.get("sessionId").and_then(Value::as_str).map(str::to_string);
        self.permissions.insert(key.clone(), (session, tx));
        let _ = self.events.send(IdeEvent::Agent(event(self.agent_id.clone(), request_id.clone(), params)));
        match tokio::time::timeout(PERMISSION_TIMEOUT, rx).await {
            Ok(Ok(answer)) => Some(answer),
            // Cancelled with the turn (`cancel` said so already), or the agent stopped.
            Ok(Err(_)) => None,
            Err(_) => {
                self.permissions.remove(&key);
                let reason = format!("No answer in {} minutes", PERMISSION_TIMEOUT.as_secs() / 60);
                let _ = self.events.send(IdeEvent::Agent(AgentEvent::PermissionClosed { agent_id: self.agent_id.clone(), request_id, reason }));
                None
            }
        }
    }
}

#[async_trait]
impl Handler for AcpHandler {
    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "fs/read_text_file" => self.read_text_file(params).await,
            "fs/write_text_file" => self.write_text_file(params).await,
            "session/request_permission" => self.request_permission(params).await,
            "elicitation/create" => self.create_elicitation(params).await,
            "terminal/create" => self.create_terminal(params).await,
            "terminal/output" => self.terminal_output(params).await,
            "terminal/wait_for_exit" => Ok(json!(self.terminals()?.wait_for_exit(&Self::terminal_id(&params)?).await?)),
            "terminal/kill" => {
                self.terminals()?.kill(&Self::terminal_id(&params)?).await?;
                Ok(json!({}))
            }
            "terminal/release" => {
                self.terminals()?.release(&Self::terminal_id(&params)?).await?;
                Ok(json!({}))
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }

    async fn notification(&self, method: &str, params: Value) {
        let _ = self.events.send(IdeEvent::Agent(AgentEvent::Notification { agent_id: self.agent_id.clone(), method: method.to_string(), params }));
    }
}

pub struct AcpRuntime {
    events: EventBus,
    workspace: Arc<dyn WorkspaceEngine>,
    terminals: Option<Arc<dyn TerminalHost>>,
    /// The host can run an agent's login command in an interactive terminal.
    terminal_auth: bool,
    display_terminals: bool,
    /// `_meta` sent with `session/new` and `session/load` (agent-specific options).
    session_meta: std::sync::Mutex<Option<Value>>,
    agents: Arc<DashMap<String, Arc<AgentProcess>>>,
    permissions: Arc<PermissionWaiters>,
}

impl AcpRuntime {
    pub fn new(events: EventBus, workspace: Arc<dyn WorkspaceEngine>) -> Self {
        Self { events, workspace, terminals: None, terminal_auth: false, display_terminals: false, session_meta: Default::default(), agents: Default::default(), permissions: Default::default() }
    }

    /// Lets agents run commands (`terminal/*`); advertised in `initialize` only when set.
    pub fn with_terminals(mut self, terminals: Arc<dyn TerminalHost>) -> Self {
        self.terminals = Some(terminals);
        self
    }

    /// Advertise interactive terminal login (`auth.terminal`, `_meta["terminal-auth"]`), so
    /// agents describe their login commands in `authMethods`.
    pub fn with_terminal_auth(mut self) -> Self {
        self.terminal_auth = true;
        self
    }

    /// Advertise that the host shows the output of commands agents run themselves
    /// (`_meta["terminal_output"]`): tool calls then carry `_meta.terminal_info`,
    /// `terminal_output` and `terminal_exit` instead of the output as text.
    pub fn with_display_terminals(mut self) -> Self {
        self.display_terminals = true;
        self
    }

    /// `_meta` for every `session/new` and `session/load`: options agents read there
    /// (Claude Code's adapter takes `claudeCode.options`); others ignore it.
    pub fn with_session_meta(self, meta: Value) -> Self {
        self.set_session_meta(meta);
        self
    }

    /// Replaces the session `_meta`, for the sessions started from now on (an agent on a
    /// remote project's host gets the paths and URL it has there).
    pub fn set_session_meta(&self, meta: Value) {
        *self.session_meta.lock().unwrap() = Some(meta);
    }

    /// `params` with the session `_meta`, when there is one.
    fn with_meta(&self, mut params: Value) -> Value {
        if let Some(meta) = &*self.session_meta.lock().unwrap() {
            params["_meta"] = meta.clone();
        }
        params
    }

    fn agent(&self, agent_id: &str) -> IdeResult<Arc<AgentProcess>> {
        self.agents.get(agent_id).map(|a| a.clone()).ok_or_else(|| IdeError::NotFound(format!("agent {agent_id} is not running")))
    }

    pub async fn shutdown(&self) {
        let ids: Vec<_> = self.agents.iter().map(|a| a.key().clone()).collect();
        for id in ids {
            let _ = self.stop(&id).await;
        }
    }

    /// Stops every agent and what it started, without waiting: for when the thread that
    /// owns them goes away.
    pub fn kill_all(&self) {
        for agent in self.agents.iter() {
            agent.terminate(agent.key());
        }
    }

    /// Runs the agent `agent_id` speaking ACP on `stdin` and `stdout`: the one [`AgentService::start`]
    /// starts here, or one started elsewhere (on a remote project's host, through `child`).
    /// Stopping it stops `child`'s process group.
    pub fn attach<W, R, E>(&self, agent_id: &str, child: Child, stdin: W, stdout: R, stderr: Option<E>) -> IdeResult<()>
    where
        W: tokio::io::AsyncWrite + Send + Unpin + 'static,
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
        E: tokio::io::AsyncRead + Send + Unpin + 'static,
    {
        if self.agents.contains_key(agent_id) {
            return Err(IdeError::InvalidInput(format!("agent {agent_id} already started")));
        }
        if let Some(stderr) = stderr {
            let (events, agent_id) = (self.events.clone(), agent_id.to_string());
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let _ = events.send(IdeEvent::Agent(AgentEvent::Stderr { agent_id: agent_id.clone(), line }));
                }
            });
        }

        let handler = Arc::new(AcpHandler { agent_id: agent_id.to_string(), events: self.events.clone(), workspace: self.workspace.clone(), terminals: self.terminals.clone(), permissions: self.permissions.clone() });
        let (peer, reader) = Peer::start(stdout, stdin, Framing::Newline, handler, Duration::from_secs(120));
        let pid = child.id();
        let process = Arc::new(AgentProcess { peer, child: Mutex::new(child), pid });
        self.agents.insert(agent_id.to_string(), process.clone());
        info!(agent = %agent_id, "agent started");
        let _ = self.events.send(IdeEvent::Agent(AgentEvent::Started { agent_id: agent_id.to_string() }));

        // Reap the process once its stdout closes, whether it crashed or was stopped.
        let (agents, permissions, events, agent_id) = (self.agents.clone(), self.permissions.clone(), self.events.clone(), agent_id.to_string());
        tokio::spawn(async move {
            let _ = reader.await;
            let code = {
                let mut child = process.child.lock().await;
                match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
                    Ok(Ok(status)) => status.code(),
                    _ => {
                        let _ = child.kill().await;
                        None
                    }
                }
            };
            agents.remove_if(&agent_id, |_, p| Arc::ptr_eq(p, &process));
            permissions.retain(|(a, _), _| a != &agent_id);
            info!(agent = %agent_id, ?code, "agent exited");
            let _ = events.send(IdeEvent::Agent(AgentEvent::Exited { agent_id, code }));
        });
        Ok(())
    }
}

impl AgentProcess {
    fn terminate(&self, agent_id: &str) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            return forge_process::Group(pid).terminate();
        }
        match self.child.try_lock() {
            Ok(mut child) => {
                if let Err(e) = child.start_kill() {
                    warn!(agent = %agent_id, "kill failed: {e}");
                }
            }
            Err(_) => warn!(agent = %agent_id, "kill skipped: the process is being reaped"),
        }
    }
}

impl Drop for AcpRuntime {
    fn drop(&mut self) {
        self.kill_all();
    }
}

#[async_trait]
impl AgentService for AcpRuntime {
    async fn start(&self, spec: AgentSpec) -> IdeResult<()> {
        if self.agents.contains_key(&spec.id) {
            return Err(IdeError::InvalidInput(format!("agent {} already started", spec.id)));
        }
        // In its own process group, so stopping it stops what it started too.
        let mut cmd = tokio::process::Command::from(forge_process::command(&spec.command, &spec.env));
        cmd.args(&spec.args)
            .current_dir(spec.cwd.as_deref().unwrap_or(self.workspace.root()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| IdeError::Unavailable(format!("failed to start agent {} ({}): {e}", spec.id, spec.command)))?;
        let stdin = child.stdin.take().ok_or_else(|| IdeError::Internal("agent stdin unavailable".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| IdeError::Internal("agent stdout unavailable".into()))?;
        let stderr = child.stderr.take();
        self.attach(&spec.id, child, stdin, stdout, stderr)
    }

    async fn stop(&self, agent_id: &str) -> IdeResult<()> {
        let agent = self.agent(agent_id)?;
        // Closing its stdin lets the agent end its sessions and exit; then its process
        // group goes (what it started, and the agent itself if it didn't exit).
        agent.peer.close_writer().await;
        {
            let mut child = agent.child.lock().await;
            tokio::time::timeout(STOP_GRACE, child.wait()).await.ok();
        }
        agent.terminate(agent_id);
        Ok(())
    }

    fn running(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.agents.iter().map(|a| a.key().clone()).collect();
        ids.sort();
        ids
    }

    async fn rpc(&self, agent_id: &str, method: &str, params: Value) -> IdeResult<Value> {
        self.agent(agent_id)?.peer.request(method, params).await
    }

    async fn initialize(&self, agent_id: &str, protocol_version: u32) -> IdeResult<Value> {
        self.agent(agent_id)?.peer.request_with_timeout(
            "initialize",
            json!({
                "protocolVersion": protocol_version,
                "clientCapabilities": {
                    "fs": {"readTextFile": true, "writeTextFile": true},
                    "terminal": self.terminals.is_some(),
                    "auth": {"terminal": self.terminal_auth},
                    // Plans by id, updated and dropped one at a time.
                    "plan": {},
                    // Questions as forms, and pages to open (an MCP server's sign-in).
                    "elicitation": {"url": {}, "form": {}},
                    // Context compaction as its own update (instead of a tool call),
                    // notices (instead of a bold line in the answer), and where each
                    // message starts (`cursor_update`), to fork the session from there.
                    "session": {"compaction": {}, "notices": {}, "cursors": {}},
                    "_meta": {"terminal-auth": self.terminal_auth, "terminal_output": self.display_terminals, "terminal_output_delta": self.display_terminals},
                },
                "clientInfo": {"name": "Forge IDE", "version": env!("CARGO_PKG_VERSION")},
            }),
            SETUP_TIMEOUT,
        )
        .await
    }

    async fn new_session(&self, agent_id: &str, cwd: &Path, mcp_servers: &[Value]) -> IdeResult<Value> {
        self.agent(agent_id)?.peer.request_with_timeout("session/new", self.with_meta(json!({"cwd": cwd.to_string_lossy(), "mcpServers": mcp_servers})), SETUP_TIMEOUT).await
    }

    async fn load_session(&self, agent_id: &str, session_id: &str, cwd: &Path, mcp_servers: &[Value]) -> IdeResult<Value> {
        self.agent(agent_id)?
            .peer
            .request_with_timeout("session/load", self.with_meta(json!({"sessionId": session_id, "cwd": cwd.to_string_lossy(), "mcpServers": mcp_servers})), PROMPT_TIMEOUT)
            .await
    }

    async fn prompt(&self, agent_id: &str, session_id: &str, text: &str) -> IdeResult<Value> {
        self.prompt_content(agent_id, session_id, vec![json!({"type": "text", "text": text})]).await
    }

    async fn prompt_content(&self, agent_id: &str, session_id: &str, content: Vec<Value>) -> IdeResult<Value> {
        self.agent(agent_id)?.peer.request_with_timeout("session/prompt", json!({"sessionId": session_id, "prompt": content}), PROMPT_TIMEOUT).await
    }

    async fn cancel(&self, agent_id: &str, session_id: &str) -> IdeResult<()> {
        // Per ACP, pending permission requests must resolve as cancelled when the turn is
        // cancelled: this session's (requests without a session are the agent's only one).
        let keys: Vec<_> = self
            .permissions
            .iter()
            .filter(|e| e.key().0 == agent_id && e.value().0.as_deref().is_none_or(|s| s == session_id))
            .map(|e| e.key().clone())
            .collect();
        for key in keys {
            if let Some(((agent_id, request_id), (_, tx))) = self.permissions.remove(&key) {
                drop(tx);
                let _ = self.events.send(IdeEvent::Agent(AgentEvent::PermissionClosed { agent_id, request_id, reason: "Cancelled".into() }));
            }
        }
        self.agent(agent_id)?.peer.notify("session/cancel", json!({"sessionId": session_id})).await
    }

    async fn respond_permission(&self, agent_id: &str, request_id: &str, outcome: PermissionOutcome) -> IdeResult<()> {
        let (_, (_, tx)) = self
            .permissions
            .remove(&(agent_id.to_string(), request_id.to_string()))
            .ok_or_else(|| IdeError::NotFound(format!("permission request {request_id}")))?;
        let outcome = serde_json::to_value(outcome).map_err(|e| IdeError::InvalidInput(e.to_string()))?;
        tx.send(outcome).map_err(|_| IdeError::Unavailable("agent is no longer waiting for this permission".into()))
    }

    async fn respond_elicitation(&self, agent_id: &str, request_id: &str, response: Value) -> IdeResult<()> {
        let (_, (_, tx)) = self
            .permissions
            .remove(&(agent_id.to_string(), request_id.to_string()))
            .ok_or_else(|| IdeError::NotFound(format!("elicitation {request_id}")))?;
        tx.send(response).map_err(|_| IdeError::Unavailable("agent is no longer waiting for this form".into()))
    }

    async fn resume_session(&self, agent_id: &str, session_id: &str, cwd: &Path, mcp_servers: &[Value]) -> IdeResult<Value> {
        self.agent(agent_id)?
            .peer
            .request_with_timeout("session/resume", self.with_meta(json!({"sessionId": session_id, "cwd": cwd.to_string_lossy(), "mcpServers": mcp_servers})), SETUP_TIMEOUT)
            .await
    }

    async fn fork_session(&self, agent_id: &str, session_id: &str, cursor: Option<&str>, cwd: &Path, mcp_servers: &[Value]) -> IdeResult<Value> {
        let mut params = json!({"sessionId": session_id, "cwd": cwd.to_string_lossy(), "mcpServers": mcp_servers});
        if let Some(cursor) = cursor {
            params["cursorId"] = json!(cursor);
        }
        self.agent(agent_id)?.peer.request_with_timeout("session/fork", self.with_meta(params), SETUP_TIMEOUT).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::process::Command;
    use std::collections::HashMap;
    use tokio::sync::mpsc::UnboundedReceiver as Receiver;

    /// Files on disk under a temp root, plus "open buffers" that shadow them, like an editor.
    struct TestWorkspace {
        root: PathBuf,
        buffers: std::sync::Mutex<HashMap<PathBuf, String>>,
    }

    impl TestWorkspace {
        fn abs(&self, path: &Path) -> IdeResult<PathBuf> {
            let p = if path.is_absolute() { path.to_path_buf() } else { self.root.join(path) };
            if p.starts_with(&self.root) { Ok(p) } else { Err(IdeError::InvalidInput("outside workspace".into())) }
        }
    }

    #[async_trait]
    impl WorkspaceEngine for TestWorkspace {
        fn root(&self) -> &Path {
            &self.root
        }
        async fn read_file(&self, path: &Path) -> IdeResult<String> {
            let p = self.abs(path)?;
            if let Some(text) = self.buffers.lock().unwrap().get(&p) {
                return Ok(text.clone());
            }
            Ok(std::fs::read_to_string(p)?)
        }
        async fn write_file(&self, path: &Path, text: String) -> IdeResult<()> {
            let p = self.abs(path)?;
            std::fs::write(&p, &text)?;
            self.buffers.lock().unwrap().entry(p).and_modify(|b| *b = text);
            Ok(())
        }
    }

    /// Runs terminal commands as plain processes and captures their output.
    #[derive(Default)]
    struct ProcessTerminals {
        done: tokio::sync::Mutex<HashMap<String, (String, Option<i32>)>>,
        requests: std::sync::Mutex<Vec<TerminalRequest>>,
    }

    #[async_trait]
    impl TerminalHost for ProcessTerminals {
        async fn create(&self, request: TerminalRequest) -> IdeResult<String> {
            let out = Command::new(&request.command).args(&request.args).current_dir(request.cwd.clone().unwrap()).output().await?;
            let id = format!("term-{}", self.requests.lock().unwrap().len());
            let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
            self.done.lock().await.insert(id.clone(), (text, out.status.code()));
            self.requests.lock().unwrap().push(request);
            Ok(id)
        }
        async fn output(&self, id: &str) -> IdeResult<TerminalOutput> {
            let done = self.done.lock().await;
            let (text, code) = done.get(id).ok_or_else(|| IdeError::NotFound(id.into()))?;
            Ok(TerminalOutput { output: text.clone(), truncated: false, exit: Some(TerminalExit { exit_code: code.map(|c| c as u32), signal: None }) })
        }
        async fn wait_for_exit(&self, id: &str) -> IdeResult<TerminalExit> {
            Ok(self.output(id).await?.exit.unwrap())
        }
        async fn kill(&self, _: &str) -> IdeResult<()> {
            Ok(())
        }
        async fn release(&self, id: &str) -> IdeResult<()> {
            self.done.lock().await.remove(id);
            Ok(())
        }
    }

    fn mock_agent() -> AgentSpec {
        AgentSpec {
            id: "mock".into(),
            command: "python3".into(),
            args: vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py").to_string_lossy().into_owned()],
            env: vec![],
            cwd: None,
        }
    }

    async fn next_agent_event(rx: &mut Receiver<IdeEvent>, pred: impl Fn(&AgentEvent) -> bool) -> AgentEvent {
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("timed out").unwrap();
            let IdeEvent::Agent(a) = ev;
            if pred(&a) {
                return a;
            }
        }
    }

    struct Setup {
        dir: tempfile::TempDir,
        acp: Arc<AcpRuntime>,
        ws: Arc<TestWorkspace>,
        terminals: Arc<ProcessTerminals>,
        rx: Receiver<IdeEvent>,
        session: String,
        init: Value,
    }

    async fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "line one\nline two\n").unwrap();
        let (events, rx) = tokio::sync::mpsc::unbounded_channel();
        let ws = Arc::new(TestWorkspace { root: dir.path().canonicalize().unwrap(), buffers: Default::default() });
        let terminals = Arc::new(ProcessTerminals::default());
        let acp = Arc::new(AcpRuntime::new(events, ws.clone()).with_terminals(terminals.clone()));
        acp.start(mock_agent()).await.unwrap();
        let init = acp.initialize("mock", PROTOCOL_VERSION).await.unwrap();
        let session = acp.new_session("mock", ws.root(), &[]).await.unwrap()["sessionId"].as_str().unwrap().to_string();
        Setup { dir, acp, ws, terminals, rx, session, init }
    }

    #[tokio::test]
    async fn prompt_streams_session_updates() {
        let Setup { dir: _dir, acp, mut rx, session, init, .. } = setup().await;
        assert_eq!(init["protocolVersion"], 1);
        let result = acp.prompt("mock", &session, "hello").await.unwrap();
        assert_eq!(result["stopReason"], "end_turn");
        // The agent's message (its command list comes first, as Claude's does).
        let ev = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { params, .. } if params["update"]["sessionUpdate"] == "agent_message_chunk")).await;
        let AgentEvent::Notification { method, params, .. } = ev else { unreachable!() };
        assert_eq!(method, "session/update");
        assert_eq!(params["update"]["content"]["text"], "Echo: hello");
        acp.stop("mock").await.unwrap();
        next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Exited { .. })).await;
        assert!(acp.running().is_empty());
    }

    #[tokio::test]
    async fn agent_reads_unsaved_buffer_through_workspace() {
        let Setup { dir: _dir, acp, ws, mut rx, session, .. } = setup().await;
        ws.buffers.lock().unwrap().insert(ws.root.join("notes.txt"), "unsaved edit\n".into());
        acp.prompt("mock", &session, "read notes.txt").await.unwrap();
        let ev = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { params, .. } if params.to_string().contains("Read:"))).await;
        assert!(format!("{ev:?}").contains("unsaved edit"), "{ev:?}");
    }

    #[tokio::test]
    async fn write_requires_permission() {
        let Setup { dir, acp, mut rx, session, .. } = setup().await;
        for (choice, expect_written) in [("reject", false), ("allow", true)] {
            let pending = tokio::spawn({
                let (acp, session) = (acp.clone(), session.clone());
                async move { acp.prompt("mock", &session, "write out.txt hi").await }
            });
            let AgentEvent::PermissionRequested { request_id, params, .. } = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::PermissionRequested { .. })).await else { unreachable!() };
            assert_eq!(params["options"][0]["optionId"], "allow");
            acp.respond_permission("mock", &request_id, PermissionOutcome::Selected { option_id: choice.into() }).await.unwrap();
            pending.await.unwrap().unwrap();
            assert_eq!(dir.path().join("out.txt").exists(), expect_written, "{choice}");
        }
        assert_eq!(std::fs::read_to_string(dir.path().join("out.txt")).unwrap(), "hi");
    }

    #[tokio::test]
    async fn url_elicitations_are_asked_as_permissions() {
        let Setup { dir: _dir, acp, mut rx, session, init, .. } = setup().await;
        assert_eq!(init["echoClientCapabilities"]["elicitation"], json!({"url": {}, "form": {}}));
        for (choice, action) in [(Some("decline"), "decline"), (Some(ELICITATION_ACCEPT), "accept"), (None, "cancel")] {
            let pending = tokio::spawn({
                let (acp, session) = (acp.clone(), session.clone());
                async move { acp.prompt("mock", &session, "sign in https://auth.example/login").await }
            });
            let AgentEvent::PermissionRequested { request_id, params, .. } = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::PermissionRequested { .. })).await else { unreachable!() };
            assert_eq!(params["toolCall"]["title"], "Authenticate with MCP server mock");
            assert_eq!(params["_meta"][ELICITATION_META]["url"], "https://auth.example/login");
            let outcome = match choice {
                Some(id) => PermissionOutcome::Selected { option_id: id.into() },
                None => PermissionOutcome::Cancelled,
            };
            acp.respond_permission("mock", &request_id, outcome).await.unwrap();
            // Done once the user opened it (the agent sends this before its reply).
            if action == "accept" {
                let AgentEvent::Notification { params, .. } = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { method, .. } if method == "elicitation/complete")).await else { unreachable!() };
                assert!(params["elicitationId"].is_string());
            }
            let reply = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { params, .. } if params.to_string().contains("Elicitation:"))).await;
            assert!(format!("{reply:?}").contains(&format!("Elicitation: {action}")), "{reply:?}");
            pending.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn forms_are_answered_with_their_content() {
        let Setup { dir: _dir, acp, mut rx, session, .. } = setup().await;
        for answer in [Some(json!({"action": "accept", "content": {"question_0": "Postgres"}})), None] {
            let pending = tokio::spawn({
                let (acp, session) = (acp.clone(), session.clone());
                async move { acp.prompt("mock", &session, "ask").await }
            });
            let AgentEvent::ElicitationRequested { request_id, params, .. } = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::ElicitationRequested { .. })).await else { unreachable!() };
            assert_eq!(params["message"], "Which database?");
            assert_eq!(params["requestedSchema"]["properties"]["question_0"]["oneOf"][0]["const"], "Postgres");
            let expected = match answer {
                Some(answer) => {
                    acp.respond_elicitation("mock", &request_id, answer.clone()).await.unwrap();
                    answer
                }
                // Stopping the turn cancels it, like a permission request.
                None => {
                    acp.cancel("mock", &session).await.unwrap();
                    let AgentEvent::PermissionClosed { request_id: closed, .. } = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::PermissionClosed { .. })).await else { unreachable!() };
                    assert_eq!(closed, request_id);
                    json!({"action": "cancel"})
                }
            };
            let reply = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { params, .. } if params.to_string().contains("Answer:"))).await;
            let AgentEvent::Notification { params, .. } = reply else { unreachable!() };
            let text = params["update"]["content"]["text"].as_str().unwrap().trim_start_matches("Answer: ").to_string();
            assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), expected);
            pending.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn sessions_resume_and_fork_in_another_process() {
        let Setup { dir: _dir, acp, ws, session, .. } = setup().await;
        acp.prompt("mock", &session, "one").await.unwrap();
        acp.prompt("mock", &session, "two").await.unwrap();
        // Another process of the agent (another thread) finds the session where it is kept.
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        let other = AcpRuntime::new(events, ws.clone());
        other.start(mock_agent()).await.unwrap();
        other.initialize("mock", PROTOCOL_VERSION).await.unwrap();
        other.resume_session("mock", &session, ws.root(), &[]).await.unwrap();
        let forked = other.fork_session("mock", &session, Some("before:1"), ws.root(), &[]).await.unwrap();
        let forked = forked["sessionId"].as_str().unwrap().to_string();
        assert_ne!(forked, session);
        let listed = other.rpc("mock", "session/list", json!({"cwd": ws.root().to_string_lossy()})).await.unwrap();
        let fork = listed["sessions"].as_array().unwrap().iter().find(|s| s["sessionId"] == forked.as_str()).cloned().unwrap();
        assert_eq!(fork["title"], "one", "the fork has the conversation before the second message");
        assert!(other.resume_session("mock", "nope", ws.root(), &[]).await.is_err());
    }

    #[tokio::test]
    async fn cancel_resolves_pending_permission() {
        let Setup { dir: _dir, acp, mut rx, session, .. } = setup().await;
        let pending = tokio::spawn({
            let (acp, session) = (acp.clone(), session.clone());
            async move { acp.prompt("mock", &session, "write out.txt hi").await }
        });
        let AgentEvent::PermissionRequested { request_id, .. } = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::PermissionRequested { .. })).await else { unreachable!() };
        // Another session's cancel leaves it waiting.
        acp.cancel("mock", "another-session").await.unwrap();
        assert_eq!(acp.permissions.len(), 1);
        acp.cancel("mock", &session).await.unwrap();
        let AgentEvent::PermissionClosed { request_id: closed, reason, .. } = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::PermissionClosed { .. })).await else { unreachable!() };
        assert_eq!((closed, reason.as_str()), (request_id, "Cancelled"));
        assert_eq!(pending.await.unwrap().unwrap()["stopReason"], "cancelled");
    }

    #[tokio::test]
    async fn stop_lets_the_agent_exit_on_its_own() {
        let Setup { dir: _dir, acp, mut rx, .. } = setup().await;
        acp.stop("mock").await.unwrap();
        // It saw its input end and exited cleanly, instead of being killed.
        let AgentEvent::Exited { code, .. } = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Exited { .. })).await else { unreachable!() };
        assert_eq!(code, Some(0));
    }

    #[tokio::test]
    async fn agent_runs_commands_in_host_terminals() {
        // Keep `dir` alive: dropping the TempDir deletes the agent's working directory.
        let Setup { dir: _dir, acp, ws, terminals, mut rx, session, init } = setup().await;
        assert_eq!(init["echoClientCapabilities"]["terminal"], true, "capability advertised");
        let pending = tokio::spawn({
            let (acp, session) = (acp.clone(), session.clone());
            async move { acp.prompt("mock", &session, "run echo forged; exit 3").await }
        });
        let AgentEvent::PermissionRequested { request_id, .. } = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::PermissionRequested { .. })).await else { unreachable!() };
        acp.respond_permission("mock", &request_id, PermissionOutcome::Selected { option_id: "allow".into() }).await.unwrap();
        let AgentEvent::TerminalCreated { terminal_id, .. } = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::TerminalCreated { .. })).await else { unreachable!() };
        assert_eq!(terminal_id, "term-0");
        pending.await.unwrap().unwrap();
        let reply = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { params, .. } if params.to_string().contains("Exit code"))).await;
        let text = format!("{reply:?}");
        assert!(text.contains("forged") && text.contains("Exit code 3"), "{text}");
        let req = terminals.requests.lock().unwrap()[0].clone();
        assert_eq!((req.command.as_str(), req.cwd.as_deref()), ("sh", Some(ws.root())));
        assert!(terminals.done.lock().await.is_empty(), "released");
    }

    #[tokio::test]
    async fn terminal_methods_are_refused_without_a_host() {
        let dir = tempfile::tempdir().unwrap();
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ws = Arc::new(TestWorkspace { root: dir.path().to_path_buf(), buffers: Default::default() });
        let acp = AcpRuntime::new(events, ws);
        acp.start(mock_agent()).await.unwrap();
        let init = acp.initialize("mock", PROTOCOL_VERSION).await.unwrap();
        assert_eq!(init["echoClientCapabilities"]["terminal"], false);
    }

    /// GUI launches don't inherit the login shell's PATH; the host passes the project's shell
    /// environment in `AgentSpec::env`, and the agent binary must be resolved with it. On
    /// Windows the agent is a `.cmd` script, as `npx` is.
    #[tokio::test]
    async fn agent_command_is_resolved_with_the_spec_path() {
        let bin = tempfile::tempdir().unwrap();
        let mock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/mock-acp-agent.py");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // Written here, then copied by `cp`: a file this process held open for
            // writing can be inherited by a child another test forks at that moment,
            // and running it then fails with ETXTBSY ("Text file busy").
            let script = bin.path().join("forge-test-agent.sh");
            std::fs::write(&script, format!("#!/bin/sh\nexec python3 '{}' \"$@\"\n", mock.display())).unwrap();
            let shim = bin.path().join("forge-test-agent");
            assert!(std::process::Command::new("cp").arg(&script).arg(&shim).status().unwrap().success());
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        std::fs::write(bin.path().join("forge-test-agent.cmd"), format!("@python \"{}\" %*\r\n", mock.display())).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ws = Arc::new(TestWorkspace { root: dir.path().to_path_buf(), buffers: Default::default() });
        let acp = AcpRuntime::new(events, ws);
        let system_path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&system_path))).unwrap();
        let spec = AgentSpec { id: "shim".into(), command: "forge-test-agent".into(), args: vec![], env: vec![("PATH".into(), path.to_string_lossy().into_owned())], cwd: None };
        acp.start(spec).await.unwrap();
        assert_eq!(acp.initialize("shim", PROTOCOL_VERSION).await.unwrap()["protocolVersion"], 1);
    }

    /// An agent started through a wrapper (`npx` runs it as a grandchild) goes with
    /// everything it started: on `stop`, and when the runtime is dropped.
    #[tokio::test]
    async fn stopping_an_agent_stops_what_it_started() {
        let alive = |pid: &str| std::process::Command::new("kill").args(["-0", pid]).status().unwrap().success();
        async fn start(acp: &AcpRuntime, dir: &Path, id: &str) -> String {
            let pidfile = dir.join(format!("{id}.pid"));
            // The grandchild holds stdout open, as an `npx`-launched agent does.
            let script = format!("sleep 300 & echo $! > '{}'; wait", pidfile.display());
            let spec = AgentSpec { id: id.into(), command: "sh".into(), args: vec!["-c".into(), script], env: vec![], cwd: None };
            {
                acp.start(spec).await.unwrap();
                for _ in 0..100 {
                    if let Ok(pid) = std::fs::read_to_string(&pidfile) {
                        if !pid.trim().is_empty() {
                            return pid.trim().to_string();
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                panic!("the grandchild didn't start");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ws = Arc::new(TestWorkspace { root: dir.path().to_path_buf(), buffers: Default::default() });
        let acp = AcpRuntime::new(events, ws);

        let grandchild = start(&acp, dir.path(), "a").await;
        assert!(alive(&grandchild));
        acp.stop("a").await.unwrap();
        next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Exited { .. })).await;
        // It got the signal with the agent; it may take a moment to be gone (and reaped).
        let deadline = std::time::Instant::now() + forge_process::GRACE + Duration::from_secs(2);
        while alive(&grandchild) {
            assert!(std::time::Instant::now() < deadline, "the grandchild went with the agent");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let grandchild = start(&acp, dir.path(), "b").await;
        drop(acp);
        let deadline = std::time::Instant::now() + forge_process::GRACE + Duration::from_secs(2);
        while alive(&grandchild) {
            assert!(std::time::Instant::now() < deadline, "dropping the runtime stops its agents");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn prompt_content_sends_resource_links() {
        let Setup { dir: _dir, acp, mut rx, session, .. } = setup().await;
        let blocks = vec![json!({"type": "text", "text": "hi"}), json!({"type": "resource_link", "uri": "file:///p/a.rs", "name": "a.rs"})];
        acp.prompt_content("mock", &session, blocks).await.unwrap();
        let ev = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { params, .. } if params.to_string().contains("Context:"))).await;
        assert!(format!("{ev:?}").contains("a.rs"));
    }

    #[tokio::test]
    async fn load_session_replays_history() {
        let Setup { dir: _dir, acp, ws, mut rx, session, init, .. } = setup().await;
        assert_eq!(init["agentCapabilities"]["loadSession"], true);
        acp.prompt("mock", &session, "remember me").await.unwrap();
        next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { params, .. } if params.to_string().contains("Echo: remember me"))).await;

        acp.load_session("mock", &session, ws.root(), &[]).await.unwrap();
        let user = next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { params, .. } if params["update"]["sessionUpdate"] == "user_message_chunk")).await;
        assert!(format!("{user:?}").contains("remember me"));
        next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { params, .. } if params["update"]["sessionUpdate"] == "agent_message_chunk")).await;
        assert!(acp.load_session("mock", "nope", ws.root(), &[]).await.is_err());
    }

    #[tokio::test]
    async fn mcp_servers_are_passed_to_new_sessions() {
        let Setup { dir: _dir, acp, ws, .. } = setup().await;
        let servers = vec![json!({"name": "fs", "command": "mcp-fs", "args": ["--root", "/p"], "env": [{"name": "TOKEN", "value": "x"}]})];
        let session = acp.new_session("mock", ws.root(), &servers).await.unwrap();
        assert_eq!(session["echoMcpServers"], json!(servers));
    }

    #[tokio::test]
    async fn session_meta_is_passed_to_new_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let meta = json!({"claudeCode": {"options": {"disallowedTools": ["Bash(sed:*)"]}}});
        for with_meta in [false, true] {
            let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
            let ws = Arc::new(TestWorkspace { root: dir.path().to_path_buf(), buffers: Default::default() });
            let acp = AcpRuntime::new(events, ws);
            let acp = if with_meta { acp.with_session_meta(meta.clone()) } else { acp };
            acp.start(mock_agent()).await.unwrap();
            acp.initialize("mock", PROTOCOL_VERSION).await.unwrap();
            let session = acp.new_session("mock", dir.path(), &[]).await.unwrap();
            assert_eq!(session["echoMeta"], if with_meta { meta.clone() } else { Value::Null });
        }
    }

    #[tokio::test]
    async fn terminal_auth_is_advertised_only_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        for enabled in [false, true] {
            let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
            let ws = Arc::new(TestWorkspace { root: dir.path().to_path_buf(), buffers: Default::default() });
            let acp = AcpRuntime::new(events, ws);
            let acp = if enabled { acp.with_terminal_auth().with_display_terminals() } else { acp };
            acp.start(mock_agent()).await.unwrap();
            let caps = acp.initialize("mock", PROTOCOL_VERSION).await.unwrap()["echoClientCapabilities"].clone();
            assert_eq!(caps["auth"]["terminal"], enabled);
            assert_eq!(caps["_meta"]["terminal-auth"], enabled);
            assert_eq!(caps["_meta"]["terminal_output"], enabled);
        }
    }

    #[tokio::test]
    async fn agents_that_need_login_offer_terminal_auth() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("auth-marker");
        let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ws = Arc::new(TestWorkspace { root: dir.path().to_path_buf(), buffers: Default::default() });
        let acp = AcpRuntime::new(events, ws.clone()).with_terminal_auth();
        let mut spec = mock_agent();
        spec.env = vec![("MOCK_REQUIRE_AUTH".into(), "1".into()), ("MOCK_AUTH_MARKER".into(), marker.to_string_lossy().into_owned())];
        acp.start(spec).await.unwrap();

        let init = acp.initialize("mock", PROTOCOL_VERSION).await.unwrap();
        assert_eq!(init["authMethods"][0]["id"], "mock-login");
        assert!(init["authMethods"][0]["_meta"]["terminal-auth"]["args"][1] == "--login");

        let session = acp.new_session("mock", ws.root(), &[]).await.unwrap()["sessionId"].as_str().unwrap().to_string();
        next_agent_event(&mut rx, |e| matches!(e, AgentEvent::Notification { method, .. } if method == "_auth/status_update")).await;
        let err = acp.prompt("mock", &session, "hi").await.unwrap_err().to_string();
        assert!(err.contains("Authentication required"), "{err}");

        acp.rpc("mock", "authenticate", json!({"methodId": "mock-login"})).await.unwrap();
        assert!(marker.exists());
        assert_eq!(acp.prompt("mock", &session, "hi").await.unwrap()["stopReason"], "end_turn");
    }
}
