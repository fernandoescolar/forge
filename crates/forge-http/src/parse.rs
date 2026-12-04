//! `.http` files, as Visual Studio and VS Code's REST Client write them:
//!
//! ```http
//! @host = http://localhost:5000
//!
//! # @name login
//! POST {{host}}/login
//! Content-Type: application/json
//!
//! { "user": "ana" }
//!
//! ###
//! GET {{host}}/me
//! Authorization: Bearer {{login.response.body.$.token}}
//! ```
//!
//! Requests are separated by `###` lines. A request is its request line (`METHOD URL`,
//! or just a URL for GET), header lines up to a blank line, then the body. Lines starting
//! with `#` or `//` are comments; `# @name x` names the request so later ones can use its
//! response (or what it sent), `# @prompt x` asks for `{{x}}` before sending, and
//! `# @no-redirect` and `# @no-cookie-jar` turn those off. `@name = value` lines define
//! variables for the whole file. A body line `< path` (or `<@ path`, with its variables
//! replaced) is that file's contents.

use std::collections::HashMap;

const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE", "CONNECT", "GRPC", "WEBSOCKET"];

/// What a request line's method asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Http,
    /// `GRPC host:port/package.Service/Method`, with a JSON message as its body.
    Grpc,
    /// `WEBSOCKET ws://…`, with its messages as the body, between `===` lines.
    WebSocket,
}

impl Kind {
    pub fn of(method: &str) -> Kind {
        match method {
            "GRPC" => Kind::Grpc,
            "WEBSOCKET" => Kind::WebSocket,
            _ => Kind::Http,
        }
    }
}

/// A message a WebSocket request sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WsMessage {
    pub text: String,
    /// Messages from the server to wait for before sending it (`=== wait-for-server`, once
    /// per line).
    pub wait_for_server: usize,
}

/// A WebSocket request's messages: its body split at `===` lines. Each
/// `=== wait-for-server` line makes the next message wait for one more from the server.
pub fn websocket_messages(body: &str) -> Vec<WsMessage> {
    let mut messages = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut waits = 0;
    let flush = |current: &mut Vec<&str>, waits: &mut usize, messages: &mut Vec<WsMessage>| {
        let text = current.join("\n").trim().to_string();
        current.clear();
        if !text.is_empty() {
            messages.push(WsMessage { text, wait_for_server: std::mem::take(waits) });
        }
    };
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("===") {
            flush(&mut current, &mut waits, &mut messages);
            if rest.trim() == "wait-for-server" {
                waits += 1;
            }
        } else {
            current.push(line);
        }
    }
    flush(&mut current, &mut waits, &mut messages);
    messages
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RequestSpec {
    /// From `# @name`.
    pub name: Option<String>,
    pub method: String,
    /// With `{{variables}}` still in it, as are headers and body.
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// Lines `< path` and `<@ path` stand for files' contents (see `lib::resolve`).
    pub body: Option<String>,
    /// Zero-based row of the request line.
    pub row: u32,
    /// From `# @no-redirect`: a redirect is the response, not followed.
    pub no_redirect: bool,
    /// From `# @no-cookie-jar`: cookies from earlier responses aren't sent, nor this one's kept.
    pub no_cookie_jar: bool,
    /// From `# @prompt name description`: values asked for before sending.
    pub prompts: Vec<Prompt>,
    /// From `# @proto path`: the `.proto` file of a gRPC request's service, for servers
    /// without reflection (relative to the `.http` file).
    pub proto: Option<String>,
    /// From `# @import-path path`: where the `.proto` file's imports are.
    pub import_paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Prompt {
    pub name: String,
    pub description: Option<String>,
}

/// The file's `@variables`, in order (later ones may use earlier ones).
pub fn file_variables(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix('@')?;
            let (name, value) = rest.split_once('=')?;
            let name = name.trim();
            (!name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '.')).then(|| (name.to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Every request in the file.
pub fn requests(text: &str) -> Vec<RequestSpec> {
    blocks(text).into_iter().filter_map(|(start, lines)| parse_block(start, &lines)).collect()
}

/// The request in the block that holds `row` (zero-based), if it has one.
pub fn request_at(text: &str, row: u32) -> Option<RequestSpec> {
    let blocks = blocks(text);
    let (start, lines) = blocks.iter().rev().find(|(start, _)| *start <= row)?;
    parse_block(*start, lines)
}

fn is_separator(line: &str) -> bool {
    line.trim_start().starts_with("###")
}

/// The file split at `###` lines: each block's first row and its lines.
fn blocks(text: &str) -> Vec<(u32, Vec<&str>)> {
    let mut blocks = vec![(0u32, Vec::new())];
    for (row, line) in text.lines().enumerate() {
        if is_separator(line) {
            blocks.push((row as u32 + 1, Vec::new()));
        } else {
            blocks.last_mut().unwrap().1.push(line);
        }
    }
    blocks
}

fn comment(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    trimmed.strip_prefix('#').or_else(|| trimmed.strip_prefix("//"))
}

fn parse_block(start: u32, lines: &[&str]) -> Option<RequestSpec> {
    let mut name = None;
    let (mut no_redirect, mut no_cookie_jar, mut prompts) = (false, false, Vec::new());
    let (mut proto, mut import_paths) = (None, Vec::new());
    let mut index = 0;
    // Before the request line: blank lines, comments, metadata and variables.
    let (method, url, row) = loop {
        let line = lines.get(index)?;
        index += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('@') {
            continue;
        }
        if let Some(text) = comment(line) {
            let text = text.trim();
            if let Some(n) = text.strip_prefix("@name") {
                name = Some(n.trim().trim_start_matches('=').trim().to_string()).filter(|n| !n.is_empty());
            } else if let Some(prompt) = text.strip_prefix("@prompt ") {
                let (name, description) = prompt.trim().split_once(char::is_whitespace).map(|(n, d)| (n, Some(d.trim().to_string()))).unwrap_or((prompt.trim(), None));
                if !name.is_empty() {
                    prompts.push(Prompt { name: name.to_string(), description });
                }
            } else if let Some(path) = text.strip_prefix("@proto ") {
                proto = Some(path.trim().to_string()).filter(|p| !p.is_empty());
            } else if let Some(path) = text.strip_prefix("@import-path ") {
                import_paths.push(path.trim().to_string());
            } else if text == "@no-redirect" {
                no_redirect = true;
            } else if text == "@no-cookie-jar" {
                no_cookie_jar = true;
            }
            continue;
        }
        // `METHOD URL HTTP/1.1`; the URL may hold spaces inside `{{…}}`.
        let (first, rest) = trimmed.split_once(char::is_whitespace).unwrap_or((trimmed, ""));
        let (method, url) = if METHODS.contains(&first.to_ascii_uppercase().as_str()) {
            (first.to_ascii_uppercase(), rest.trim())
        } else {
            ("GET".to_string(), trimmed)
        };
        let url = match url.rsplit_once(char::is_whitespace) {
            Some((url, version)) if version.starts_with("HTTP/") => url.trim_end(),
            _ => url,
        };
        if url.is_empty() {
            return None;
        }
        let url = url.to_string();
        break (method, url, start + index as u32 - 1);
    };
    let mut url = url;
    // Query continuation lines (`?a=1`, `&b=2`), then headers up to a blank line.
    let mut headers = Vec::new();
    while let Some(line) = lines.get(index) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            index += 1;
            break;
        }
        index += 1;
        if comment(line).is_some() {
            continue;
        }
        if trimmed.starts_with('?') || trimmed.starts_with('&') {
            url.push_str(trimmed);
        } else if let Some((key, value)) = trimmed.split_once(':') {
            headers.push((key.trim().to_string(), value.trim().to_string()));
        }
    }
    let body = lines[index.min(lines.len())..].join("\n").trim_end().to_string();
    let body = (!body.trim().is_empty()).then_some(body);
    Some(RequestSpec { name, method, url, headers, body, row, no_redirect, no_cookie_jar, prompts, proto, import_paths })
}

/// What `{{…}}` can refer to besides the file's variables.
pub trait Resolver {
    /// `{{$guid}}`, `{{$timestamp}}`, `{{$processEnv NAME}}`, … (without the `$`).
    fn dynamic(&self, name: &str, args: &[&str]) -> Option<String>;
    /// `{{login.response.body.$.token}}`, `{{login.response.headers.Location}}`.
    fn response(&self, request: &str, path: &str) -> Option<String>;
    /// `{{login.request.body.$.user}}`, `{{login.request.headers.X-Id}}`: what it sent.
    fn request(&self, request: &str, path: &str) -> Option<String>;
}

/// Replaces every `{{…}}` in `text`. Variables are the environment's, then the file's
/// (which win, and may use each other). Returns the names it could not resolve.
pub fn substitute(text: &str, variables: &HashMap<String, String>, resolver: &dyn Resolver) -> Result<String, Vec<String>> {
    let mut missing = Vec::new();
    let out = substitute_depth(text, variables, resolver, &mut missing, 0);
    if missing.is_empty() { Ok(out) } else { Err(missing) }
}

fn substitute_depth(text: &str, variables: &HashMap<String, String>, resolver: &dyn Resolver, missing: &mut Vec<String>, depth: usize) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        let Some(close) = after.find("}}") else {
            out.push_str(&rest[open..]);
            return out;
        };
        let expr = after[..close].trim();
        let value = if let Some(dynamic) = expr.strip_prefix('$') {
            let words = arguments(dynamic);
            let (name, args) = words.split_first().map(|(n, a)| (n.as_str(), a)).unwrap_or(("", &[]));
            resolver.dynamic(name, &args.iter().map(String::as_str).collect::<Vec<_>>())
        } else if let Some((request, path)) = expr.split_once(".response.") {
            resolver.response(request, path)
        } else if let Some((request, path)) = expr.split_once(".request.") {
            resolver.request(request, path)
        } else {
            variables.get(expr).map(|v| if depth < 8 { substitute_depth(v, variables, resolver, missing, depth + 1) } else { v.clone() })
        };
        match value {
            Some(value) => out.push_str(&value),
            None => {
                if !missing.iter().any(|m| m == expr) {
                    missing.push(expr.to_string());
                }
            }
        }
        rest = &after[close + 2..];
    }
    out.push_str(rest);
    out
}

/// `$datetime "DD MMM YYYY" -1 d` as words: quotes (double or single) keep spaces in one.
fn arguments(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut chars = text.trim().chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '"' || c == '\'' {
            chars.next();
            words.push(chars.by_ref().take_while(|&d| d != c).collect());
        } else {
            let mut word = String::new();
            while let Some(&d) = chars.peek().filter(|d| !d.is_whitespace()) {
                word.push(d);
                chars.next();
            }
            words.push(word);
        }
    }
    words
}

/// Follows `$.a.b[0]` (JSONPath, the simple part) into `json`; strings come out unquoted.
pub fn json_path(json: &serde_json::Value, path: &str) -> Option<String> {
    let path = path.trim().strip_prefix('$')?;
    let mut value = json;
    for segment in path.split('.').filter(|s| !s.is_empty()) {
        let (key, indexes) = match segment.find('[') {
            Some(i) => (&segment[..i], &segment[i..]),
            None => (segment, ""),
        };
        if !key.is_empty() {
            value = value.get(key)?;
        }
        for index in indexes.split('[').filter(|s| !s.is_empty()) {
            value = value.get(index.trim_end_matches(']').parse::<usize>().ok()?)?;
        }
    }
    Some(match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_grpc_and_websocket_requests() {
        let text = "# @name hello\n# @proto ../protos/greet.proto\n# @import-path ../protos\nGRPC localhost:5001/greet.Greeter/SayHello\nauthorization: Bearer {{token}}\n\n{\"name\": \"Ada\"}\n###\nWEBSOCKET ws://localhost:8080/ws\n\n===\n{\"type\": \"hello\"}\n=== wait-for-server\n=== wait-for-server\nping\n";
        let requests = requests(text);
        assert_eq!(requests[0].method, "GRPC");
        assert_eq!(Kind::of(&requests[0].method), Kind::Grpc);
        assert_eq!(requests[0].url, "localhost:5001/greet.Greeter/SayHello");
        assert_eq!(requests[0].proto.as_deref(), Some("../protos/greet.proto"));
        assert_eq!(requests[0].import_paths, ["../protos"]);
        assert_eq!(requests[0].body.as_deref(), Some("{\"name\": \"Ada\"}"));
        assert_eq!(Kind::of(&requests[1].method), Kind::WebSocket);
        let messages = websocket_messages(requests[1].body.as_deref().unwrap());
        assert_eq!(messages, [WsMessage { text: "{\"type\": \"hello\"}".into(), wait_for_server: 0 }, WsMessage { text: "ping".into(), wait_for_server: 2 }]);
    }

    const FILE: &str = "@host = http://localhost:5000
@api = {{host}}/api

# @name login
POST {{host}}/login
Content-Type: application/json

{
  \"user\": \"ana\"
}

###

// The profile
GET {{api}}/me
    ?expand=all
    &limit=5
Authorization: Bearer {{login.response.body.$.token}}

###
https://example.com HTTP/1.1
###
# nothing here
";

    #[test]
    fn splits_requests() {
        let all = requests(FILE);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].name.as_deref(), Some("login"));
        assert_eq!((all[0].method.as_str(), all[0].url.as_str(), all[0].row), ("POST", "{{host}}/login", 4));
        assert_eq!(all[0].headers, [("Content-Type".to_string(), "application/json".to_string())]);
        assert_eq!(all[0].body.as_deref(), Some("{\n  \"user\": \"ana\"\n}"));
        assert_eq!(all[1].url, "{{api}}/me?expand=all&limit=5");
        assert_eq!(all[1].body, None);
        assert_eq!((all[2].method.as_str(), all[2].url.as_str()), ("GET", "https://example.com"));
    }

    #[test]
    fn finds_the_request_at_the_cursor() {
        assert_eq!(request_at(FILE, 0).map(|r| r.row), Some(4), "variables before the first request belong to its block");
        assert_eq!(request_at(FILE, 8).map(|r| r.row), Some(4));
        assert_eq!(request_at(FILE, 12).map(|r| r.method), Some("GET".into()));
        assert_eq!(request_at(FILE, 23), None, "a block with no request");
        assert_eq!(file_variables(FILE), [("host".to_string(), "http://localhost:5000".to_string()), ("api".to_string(), "{{host}}/api".to_string())]);
    }

    #[test]
    fn reads_a_body_from_a_file() {
        let request = request_at("POST http://x\n\n< ./payload.json\n", 0).unwrap();
        assert_eq!(request.body.as_deref(), Some("< ./payload.json"));
    }

    struct Fake;
    impl Resolver for Fake {
        fn dynamic(&self, name: &str, args: &[&str]) -> Option<String> {
            (name == "processEnv").then(|| format!("env:{}", args.join(",")))
        }
        fn response(&self, request: &str, path: &str) -> Option<String> {
            (request == "login").then(|| format!("{request}/{path}"))
        }
        fn request(&self, request: &str, path: &str) -> Option<String> {
            (request == "login").then(|| format!("sent {request}/{path}"))
        }
    }

    #[test]
    fn substitutes_variables() {
        let vars: HashMap<String, String> = file_variables(FILE).into_iter().collect();
        assert_eq!(substitute("{{api}}/x", &vars, &Fake).unwrap(), "http://localhost:5000/api/x");
        assert_eq!(substitute("{{ $processEnv HOME }}", &vars, &Fake).unwrap(), "env:HOME");
        assert_eq!(substitute("{{login.response.body.$.token}}", &vars, &Fake).unwrap(), "login/body.$.token");
        assert_eq!(substitute("{{login.request.headers.X-Id}}", &vars, &Fake).unwrap(), "sent login/headers.X-Id");
        assert_eq!(substitute("{{nope}} {{other.response.body}} {{nope}}", &vars, &Fake), Err(vec!["nope".to_string(), "other.response.body".to_string()]));
    }

    #[test]
    fn reads_metadata_and_quoted_arguments() {
        let request = request_at("# @no-redirect\n// @no-cookie-jar\n# @prompt user Your user name\n# @prompt otp\nGET http://x\n", 0).unwrap();
        assert!(request.no_redirect && request.no_cookie_jar);
        assert_eq!(request.prompts, [Prompt { name: "user".into(), description: Some("Your user name".into()) }, Prompt { name: "otp".into(), description: None }]);
        assert_eq!(arguments(r#"datetime "DD MMM YYYY" -1 d"#), ["datetime", "DD MMM YYYY", "-1", "d"]);
        assert_eq!(arguments("datetime 'HH:mm'"), ["datetime", "HH:mm"]);
    }

    #[test]
    fn follows_json_paths() {
        let json = serde_json::json!({ "token": "t1", "items": [{ "id": 7 }] });
        assert_eq!(json_path(&json, "$.token").as_deref(), Some("t1"));
        assert_eq!(json_path(&json, "$.items[0].id").as_deref(), Some("7"));
        assert_eq!(json_path(&json, "$.missing"), None);
    }
}
