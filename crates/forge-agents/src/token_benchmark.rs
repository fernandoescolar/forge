//! Opt-in experiment: `cargo test -p forge-agents token_benchmark -- --ignored --nocapture`.
//! Requires OpenCode and access to its free models. Uses an empty temporary project and
//! Forge's core MCP tools, not tools registered by other crates or extensions. The
//! baseline is what Forge sends OpenCode: its guide in the instructions file `agent_setup`
//! writes, and [`crate::forge_mcp::first_message_instructions`] with the first message.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use acp_client::{AcpRuntime, PROTOCOL_VERSION};
use async_trait::async_trait;
use futures::StreamExt as _;
use ide_api::{AgentService, AgentSpec, IdeError, IdeResult, WorkspaceEngine};
use serde_json::{Value, json};

const MODEL: &str = "opencode/nemotron-3.5-super-vl-free";
const PROMPT: &str = "Without using tools or reading files, answer briefly: a queue starts empty. \
Enqueue A, B and C, dequeue twice, enqueue D and dequeue once. What came out and what remains?";

struct EmptyWorkspace(PathBuf);

#[async_trait]
impl WorkspaceEngine for EmptyWorkspace {
    fn root(&self) -> &Path {
        &self.0
    }

    async fn read_file(&self, _: &Path) -> IdeResult<String> {
        Err(IdeError::Unavailable("The benchmark does not permit file reads".into()))
    }

    async fn write_file(&self, _: &Path, _: String) -> IdeResult<()> {
        Err(IdeError::Unavailable("The benchmark does not permit file writes".into()))
    }
}

#[derive(Clone, Copy, Debug)]
struct Case {
    /// The whole guide with the first message too, as Forge sent it before (twice, then).
    guide_in_first_message: bool,
    code_mode: bool,
}

#[derive(Debug)]
struct Usage {
    input: u64,
    output: u64,
    cache_read: Option<u64>,
}

async fn measure(case: Case, root: &Path) -> anyhow::Result<Usage> {
    let (registration, mut requests) = crate::forge_mcp::register(&tokio::runtime::Handle::current(), root.to_path_buf())
        .ok_or_else(|| anyhow::anyhow!("could not start Forge's MCP server"))?;
    let called = Arc::new(AtomicBool::new(false));
    let called_by_agent = called.clone();
    let requests_task = tokio::spawn(async move {
        while let Some(request) = requests.next().await {
            called_by_agent.store(true, Ordering::SeqCst);
            let _ = request.reply.send(Err("The benchmark does not permit tool calls".into()));
        }
    });

    let setup = tempfile::tempdir()?;
    let mut spec = AgentSpec {
        id: "opencode".into(),
        command: "opencode".into(),
        args: vec!["acp".into()],
        env: vec![],
        cwd: Some(root.to_path_buf()),
    };
    crate::agent_setup::prepare(&mut spec, &std::env::current_exe()?, setup.path(), Some(registration.url()));
    let plugin = setup.path().join("opencode/plugins/forge-guard/index.js");
    if case.code_mode {
        let text = std::fs::read_to_string(&plugin)?;
        anyhow::ensure!(text.contains("server.codemode = false"), "OpenCode plugin no longer sets Code Mode");
        std::fs::write(&plugin, text.replace("server.codemode = false", "server.codemode = true"))?;
    }
    let (_, config) = spec.env.iter_mut().find(|(name, _)| name == "OPENCODE_CONFIG_CONTENT")
        .ok_or_else(|| anyhow::anyhow!("OpenCode setup did not provide its configuration"))?;
    let mut value: Value = serde_json::from_str(config)?;
    value["model"] = json!(MODEL);
    *config = value.to_string();

    let (events, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let runtime = AcpRuntime::new(events, Arc::new(EmptyWorkspace(root.to_path_buf())));
    runtime.start(spec).await?;
    let result = async {
        let init = runtime.initialize("opencode", PROTOCOL_VERSION).await?;
        anyhow::ensure!(init.pointer("/agentCapabilities/mcpCapabilities/http").and_then(Value::as_bool) == Some(true),
            "OpenCode does not support HTTP MCP servers");
        let session = runtime.new_session("opencode", root, &[registration.acp_server()]).await?;
        let session_id = session["sessionId"].as_str().ok_or_else(|| anyhow::anyhow!("OpenCode returned no session ID"))?;
        let model = session["configOptions"].as_array().and_then(|options| options.iter().find(|option| option["category"] == "model"))
            .ok_or_else(|| anyhow::anyhow!("OpenCode did not report its model setting"))?;
        let model_id = model["id"].as_str().ok_or_else(|| anyhow::anyhow!("OpenCode returned no model setting ID"))?;
        let configured = runtime.rpc("opencode", "session/set_config_option",
            json!({ "sessionId": session_id, "configId": model_id, "value": MODEL })).await?;
        let selected = configured["configOptions"].as_array().and_then(|options| options.iter().find(|option| option["id"] == model_id))
            .and_then(|option| option["currentValue"].as_str());
        anyhow::ensure!(selected == Some(MODEL), "OpenCode did not select {MODEL}: {selected:?}");

        tokio::time::timeout(Duration::from_secs(30), async {
            while !registration.listed().load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.map_err(|_| anyhow::anyhow!("OpenCode did not list Forge's MCP tools"))?;
        let guide = if case.guide_in_first_message {
            Some(crate::forge_mcp::instructions(root))
        } else {
            crate::forge_mcp::first_message_instructions(root, &crate::agent_setup::AgentKind::OpenCode, true)
        };
        let mut blocks = vec![json!({ "type": "text", "text": PROMPT })];
        blocks.extend(guide.map(|text| json!({ "type": "text", "text": text })));
        let result = tokio::time::timeout(Duration::from_secs(120), runtime.prompt_content("opencode", session_id, blocks)).await.map_err(|_| anyhow::anyhow!("OpenCode did not finish the prompt within 120 seconds"))??;
        anyhow::ensure!(result["stopReason"] == "end_turn", "unexpected stop reason: {result}");
        anyhow::ensure!(!called.load(Ordering::SeqCst), "the agent called a Forge tool");
        while let Ok(event) = event_rx.try_recv() {
            if let ide_api::IdeEvent::Agent(ide_api::AgentEvent::Notification { params, .. }) = event {
                anyhow::ensure!(params["update"]["sessionUpdate"] != "tool_call", "the agent used a tool");
            }
        }
        let usage = &result["usage"];
        Ok(Usage {
            input: usage["inputTokens"].as_u64().ok_or_else(|| anyhow::anyhow!("OpenCode returned no input token count: {result}"))?,
            output: usage["outputTokens"].as_u64().ok_or_else(|| anyhow::anyhow!("OpenCode returned no output token count: {result}"))?,
            cache_read: usage["cachedReadTokens"].as_u64(),
        })
    }.await;
    runtime.shutdown().await;
    drop(registration);
    requests_task.abort();
    result
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls a live OpenCode model"]
async fn compare_opencode_context_overhead() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let cases = [
        Case { guide_in_first_message: false, code_mode: false },
        Case { guide_in_first_message: true, code_mode: false },
        Case { guide_in_first_message: false, code_mode: true },
        Case { guide_in_first_message: true, code_mode: true },
    ];
    let mut inputs = Vec::new();
    for case in cases {
        let usage = measure(case, root.path()).await?;
        println!("{case:?}: {} input, {} output, {:?} cache read", usage.input, usage.output, usage.cache_read);
        inputs.push(i128::from(usage.input));
    }
    println!("Input differences from what Forge sends: guide twice={:+}, code mode={:+}, both={:+}",
        inputs[1] - inputs[0], inputs[2] - inputs[0], inputs[3] - inputs[0]);
    Ok(())
}
