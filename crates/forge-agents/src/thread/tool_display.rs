//! How a tool call shows in the thread: its title, command line, location, terminal and
//! output, read from ACP `tool_call` / `tool_call_update`.

use super::AgentLocation;
use serde_json::Value;
use std::path::PathBuf;

/// The last of a tool call's `locations`; lines are zero-based, as Zed reads them.
pub(super) fn tool_location(u: &Value) -> Option<AgentLocation> {
    let location = u.get("locations")?.as_array()?.last()?;
    Some(AgentLocation {
        path: PathBuf::from(location.get("path")?.as_str()?),
        line: location.get("line").and_then(Value::as_u64).map(|l| l as u32),
        kind: u.get("kind").and_then(Value::as_str).map(str::to_string),
    })
}

/// A tool call's title, and for a command, its command line when the title is the agent's
/// description of it (Claude Code's `rawInput.description`). Command lines lose the
/// `cd <folder> &&` agents put first, and say `.` for the thread's folder.
pub(super) fn tool_title(u: &Value, root: &std::path::Path, servers: &[String]) -> (Option<String>, Option<String>) {
    let title = u.get("title").and_then(Value::as_str).map(str::to_string);
    let input = u.get("rawInput");
    // Forge's own tools: their title, and what they were asked.
    let name = u.pointer("/_meta/claudeCode/toolName").or_else(|| u.get("name")).and_then(Value::as_str).or(title.as_deref());
    let forge_name = name.and_then(|n| mcp_tool(n, &[crate::forge_mcp::SERVER_NAME.to_string()])).map(|(_, tool)| format!("mcp__{}__{tool}", crate::forge_mcp::SERVER_NAME));
    if let Some(forge_title) = forge_name.as_deref().and_then(crate::forge_mcp::tool_title) {
        return (Some(forge_title), input.and_then(crate::forge_mcp::tool_summary));
    }
    let command = input.and_then(|i| i.get("command")).and_then(Value::as_str).map(str::to_string).or_else(|| (u.get("kind").and_then(Value::as_str) == Some("execute")).then(|| title.clone()).flatten().filter(|t| !is_tool_name(t)));
    let Some(command) = command.filter(|c| !c.trim().is_empty()) else { return (title.map(|t| readable_title(&t, u, root, servers)), None) };
    let command = tidy_command(&command, root);
    match input.and_then(|i| i.get("description")).and_then(Value::as_str).map(str::trim).filter(|d| !d.is_empty()) {
        Some(description) => (Some(description.to_string()), Some(command)),
        None => (Some(command), None),
    }
}

/// Whether `title` is a tool's name rather than words (`read`, `forge_read_file`,
/// `pinger-ping`, `ToolSearch`).
fn is_tool_name(title: &str) -> bool {
    !title.is_empty() && !title.contains(char::is_whitespace) && title.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == ':')
}

/// The MCP server and tool a tool's name stands for, if it names one of `servers`:
/// `mcp__server__tool` (Claude Code), `server_tool` (OpenCode), `server-tool` (Copilot),
/// `server: tool`.
fn mcp_tool<'a>(name: &'a str, servers: &[String]) -> Option<(String, &'a str)> {
    if let Some(rest) = name.strip_prefix("mcp__") {
        let (server, tool) = rest.split_once("__")?;
        return Some((server.to_string(), tool));
    }
    servers.iter().find_map(|server| {
        let rest = name.strip_prefix(server.as_str())?;
        let tool = rest.strip_prefix('_').or_else(|| rest.strip_prefix('-')).or_else(|| rest.strip_prefix(": "))?;
        (!tool.is_empty()).then(|| (server.clone(), tool))
    })
}

/// The MCP server (one of `servers`) a new tool call uses, if it uses one: by its tool's
/// name, or the code that calls it (OpenCode's code mode).
pub(crate) fn tool_server(u: &Value, servers: &[String]) -> Option<String> {
    let names = [u.pointer("/_meta/claudeCode/toolName"), u.get("name"), u.get("title")];
    if let Some(server) = names.into_iter().flatten().filter_map(Value::as_str).find_map(|n| mcp_tool(n, servers).map(|(server, _)| server)) {
        return servers.contains(&server).then_some(server);
    }
    let code = u.pointer("/rawInput/code").and_then(Value::as_str)?;
    servers.iter().find(|s| code.contains(&format!("tools.{s}."))).cloned()
}

/// `name` as words: `tool_search_tool` → "Tool search tool", `ToolSearch` → "Tool search".
fn humanize(name: &str) -> String {
    let mut words = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if c == '_' || c == '-' {
            words.push(' ');
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower {
            words.push(' ');
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        words.extend(c.to_lowercase());
    }
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = words.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// The file a tool call works on, from the project's root when it is in it.
fn tool_file(u: &Value, root: &std::path::Path) -> Option<String> {
    let input = u.get("rawInput");
    let path = u
        .get("locations")
        .and_then(Value::as_array)
        .and_then(|l| l.first())
        .and_then(|l| l.get("path"))
        .or_else(|| ["path", "filePath", "file_path", "file"].iter().find_map(|k| input?.get(*k)))
        .and_then(Value::as_str)?;
    let path = std::path::Path::new(path);
    if path == root {
        return None;
    }
    Some(path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned())
}

/// The agent's `title` for a tool call, as the user reads it: a tool's name becomes what
/// it does ("Read src/a.rs", "ping (pinger)"), and a file the agent names by its whole
/// path (or cut short, as Copilot does: "Viewing ...proj/a.txt") is named from the
/// project's root. Titles in words are the agent's own.
fn readable_title(title: &str, u: &Value, root: &std::path::Path, servers: &[String]) -> String {
    let kind = u.get("kind").and_then(Value::as_str).unwrap_or_default();
    let verb = match kind {
        "read" => Some("Read"),
        "edit" => Some("Edit"),
        "delete" => Some("Delete"),
        "move" => Some("Move"),
        _ => None,
    };
    let root_text = root.to_string_lossy();
    let names_a_path = title.contains("...") || (root_text.len() > 1 && title.contains(root_text.as_ref()));
    if let Some(verb) = verb.filter(|_| is_tool_name(title) || names_a_path) {
        return match tool_file(u, root) {
            Some(file) => format!("{verb} {file}"),
            None => verb.to_string(),
        };
    }
    // OpenCode's code mode: the MCP tools its code calls (`tools.pinger.ping(…)`).
    if let Some(code) = u.pointer("/rawInput/code").and_then(Value::as_str).filter(|_| is_tool_name(title)) {
        let mut calls: Vec<String> = Vec::new();
        for (at, _) in code.match_indices("tools.") {
            let rest = &code[at + 6..];
            let mut parts = rest.splitn(3, |c: char| !(c.is_alphanumeric() || c == '_' || c == '-'));
            if let (Some(server), Some(tool)) = (parts.next(), parts.next())
                && !server.is_empty()
                && !tool.is_empty()
                && rest[server.len()..].starts_with('.')
            {
                let call = format!("{tool} ({server})");
                if !calls.contains(&call) {
                    calls.push(call);
                }
            }
        }
        return if calls.is_empty() { "Run code".into() } else { calls.join(", ") };
    }
    if !is_tool_name(title) {
        return title.to_string();
    }
    if let Some((server, tool)) = mcp_tool(title, servers) {
        return format!("{tool} ({server})");
    }
    match kind {
        "execute" => "Run a command".into(),
        "search" => "Search".into(),
        "fetch" => "Fetch".into(),
        _ => humanize(title),
    }
}

/// `command` as the user reads it: see [`tool_title`].
fn tidy_command(command: &str, root: &std::path::Path) -> String {
    // A command Forge's hook ran through its tools: what it ran, not Forge's command line.
    if let Some(described) = crate::shell_translate::describe(command).or_else(|| crate::lean::describe(command)) {
        return described;
    }
    let mut rest = command.trim();
    // `cd <dir> && …` / `cd <dir>; …`, maybe more than one.
    while let Some(after_cd) = rest.strip_prefix("cd ") {
        let cut = [after_cd.find("&&").map(|i| (i, 2)), after_cd.find(';').map(|i| (i, 1))].into_iter().flatten().min_by_key(|(i, _)| *i);
        let Some((i, len)) = cut else { break };
        rest = after_cd[i + len..].trim_start();
    }
    let root = root.to_string_lossy();
    if root.len() <= 1 {
        return rest.to_string();
    }
    rest.replace(&format!("{root}/"), "").replace(root.as_ref(), ".")
}

/// The terminal a tool call embeds (`{"type": "terminal", "terminalId"}` content).
pub(super) fn tool_terminal(u: &Value) -> Option<String> {
    u.get("content")?.as_array()?.iter().find_map(|c| (c.get("type")?.as_str()? == "terminal").then(|| c.get("terminalId")?.as_str().map(str::to_string)).flatten())
}

/// Lines of a tool call's text shown at most (the last ones: a command's ending matters).
const DETAIL_LINES: usize = 200;

/// What a tool call's content says: the diff target, or its first text block (a command's
/// output, often in a code fence, shown without it).
pub(super) fn tool_detail(u: &Value) -> Option<String> {
    let content = u.get("content")?.as_array()?;
    content.iter().find_map(|c| match c.get("type").and_then(Value::as_str)? {
        "diff" => Some(format!("edit {}", c.get("path")?.as_str()?)),
        "content" => {
            let text = unfence(c.pointer("/content/text")?.as_str()?);
            let lines: Vec<&str> = text.lines().collect();
            let shown = match lines.len().checked_sub(DETAIL_LINES) {
                Some(cut) if cut > 0 => format!("… {cut} more lines\n{}", lines[cut..].join("\n")),
                _ => text.to_string(),
            };
            (!shown.trim().is_empty()).then_some(shown)
        }
        _ => None,
    })
}

/// `text` without the code fence around it (```` ```console ```` … ```` ``` ````), if it has one.
fn unfence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else { return text };
    let Some(body_start) = rest.find('\n') else { return "" };
    let body = &rest[body_start + 1..];
    body.trim_end().strip_suffix("```").unwrap_or(body).trim_end_matches('\n')
}

#[cfg(test)]
mod detail_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn titles_commands_by_their_description() {
        let root = std::path::Path::new("/work/app");
        let call = json!({ "kind": "execute", "title": "cd /work/app && git status", "rawInput": { "command": "cd /work/app && git status", "description": "Show working tree status" } });
        assert_eq!(tool_title(&call, root, &[]), (Some("Show working tree status".into()), Some("git status".into())));
        let bare = json!({ "kind": "execute", "title": "cd \"/work/app\"; ls /work/app/src /tmp" });
        assert_eq!(tool_title(&bare, root, &[]), (Some("ls src /tmp".into()), None));
        let read = json!({ "kind": "read", "title": "Read main.rs" });
        assert_eq!(tool_title(&read, root, &[]), (Some("Read main.rs".into()), None));
        let forge = json!({ "kind": "other", "title": "mcp__forge__find_references", "rawInput": { "path": "src/a.rs", "line": 12, "symbol": "parse" } });
        assert_eq!(tool_title(&forge, root, &[]), (Some("Find references".into()), Some("src/a.rs:12 parse".into())));
        assert_eq!(tidy_command("cd sub", root), "cd sub", "a lone cd stays");
        assert_eq!(tidy_command("cd /work/app && cd src && cargo test", root), "cargo test");
        let exe = std::path::Path::new("/Apps/Forge/forge");
        let ran = |name: &'static str, args: Value| crate::shell_translate::exec_command(exe, "http://127.0.0.1:1/mcp/t", &(name, args));
        assert_eq!(tidy_command(&ran("read_file", json!({ "path": "src/a.rs", "lines": 2000 })), root), "Read a file src/a.rs");
        assert_eq!(tidy_command(&ran("run_command", json!({ "command": "cargo build", "tail": 20 })), root), "cargo build");
    }

    #[test]
    fn titles_tools_by_what_they_do() {
        let root = std::path::Path::new("/work/app");
        let servers = vec!["pinger".to_string()];
        let title = |u: Value| tool_title(&u, root, &servers).0.unwrap();
        // OpenCode: tools' names, the file once it says.
        assert_eq!(title(json!({ "title": "read", "kind": "read", "rawInput": {} })), "Read");
        assert_eq!(title(json!({ "title": "read", "kind": "read", "locations": [{ "path": "/work/app/src/a.rs" }] })), "Read src/a.rs");
        assert_eq!(title(json!({ "title": "edit", "kind": "edit", "rawInput": { "filePath": "/work/app/a.txt" } })), "Edit a.txt");
        assert_eq!(title(json!({ "title": "shell", "kind": "execute", "rawInput": { "cwd": "/work/app" }, "locations": [{ "path": "/work/app" }] })), "Run a command");
        assert_eq!(title(json!({ "title": "wc -l a.txt", "kind": "execute", "rawInput": { "command": "wc -l a.txt" } })), "wc -l a.txt");
        assert_eq!(title(json!({ "title": "execute", "kind": "other", "rawInput": { "code": "const p = await tools.pinger.ping();\nreturn p;" } })), "ping (pinger)");
        assert_eq!(title(json!({ "title": "execute", "kind": "other", "rawInput": {} })), "Execute");
        assert_eq!(title(json!({ "title": "pinger_ping", "kind": "other" })), "ping (pinger)");
        // Forge's tools, as each agent names them.
        assert_eq!(title(json!({ "title": "forge_read_file", "kind": "other", "rawInput": { "path": "a.txt" } })), "Read a file");
        assert_eq!(title(json!({ "title": "forge-read_file", "kind": "other" })), "Read a file");
        // Copilot: MCP tools, and paths cut short.
        assert_eq!(title(json!({ "title": "pinger-ping", "kind": "other" })), "ping (pinger)");
        assert_eq!(title(json!({ "title": "Viewing ...752-987e/work/app/a.txt", "kind": "read", "locations": [{ "path": "/work/app/a.txt" }] })), "Read a.txt");
        assert_eq!(title(json!({ "title": "Editing /work/app/src/b.rs", "kind": "edit", "locations": [{ "path": "/work/app/src/b.rs" }] })), "Edit src/b.rs");
        assert_eq!(title(json!({ "title": "tool_search_tool", "kind": "search" })), "Search");
        // Claude Code: words stay; a name is made words.
        assert_eq!(title(json!({ "title": "Read a.txt", "kind": "read", "locations": [{ "path": "/work/app/a.txt" }] })), "Read a.txt");
        assert_eq!(title(json!({ "title": "ToolSearch", "kind": "other" })), "Tool search");
        assert_eq!(title(json!({ "title": "pinger: ping", "kind": "other" })), "pinger: ping");
        assert_eq!(title(json!({ "title": "mcp__pinger__ping", "kind": "other" })), "ping (pinger)");
        assert_eq!(humanize("tool_search_tool"), "Tool search tool");
        let server = |u: Value| tool_server(&u, &servers);
        assert_eq!(server(json!({ "title": "pinger-ping" })).as_deref(), Some("pinger"));
        assert_eq!(server(json!({ "title": "execute", "rawInput": { "code": "await tools.pinger.ping()" } })).as_deref(), Some("pinger"));
        assert_eq!(server(json!({ "title": "mcp__pinger__ping" })).as_deref(), Some("pinger"));
        assert_eq!(server(json!({ "title": "mcp__other__x" })), None, "not a server of the thread's");
        assert_eq!(server(json!({ "title": "read" })), None);
    }

    fn text(t: &str) -> Value {
        json!({ "content": [{ "type": "content", "content": { "type": "text", "text": t } }] })
    }

    #[test]
    fn shows_command_output_without_its_fence() {
        assert_eq!(tool_detail(&text("```console\nline 1\nline 2\n```")).as_deref(), Some("line 1\nline 2"));
        assert_eq!(tool_detail(&text("```\nok\n```\n")).as_deref(), Some("ok"));
        assert_eq!(tool_detail(&text("plain\ntext")).as_deref(), Some("plain\ntext"));
        assert_eq!(tool_detail(&text("```console\n```")), None, "nothing to show");
        let long: String = (1..=250).map(|i| format!("{i}\n")).collect();
        let shown = tool_detail(&text(&format!("```console\n{long}```"))).unwrap();
        assert!(shown.starts_with("… 50 more lines\n51\n") && shown.ends_with("\n250"), "{shown}");
        assert_eq!(tool_detail(&json!({ "content": [{ "type": "diff", "path": "/a.rs" }] })).as_deref(), Some("edit /a.rs"));
    }
}
