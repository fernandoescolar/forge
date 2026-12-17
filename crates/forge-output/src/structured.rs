//! Reading log lines: their level, structured ones (JSON from Serilog, zap, pino, bunyan,
//! tracing, Microsoft.Extensions.Logging; logfmt) turned into one readable line, and the
//! source locations stack traces and compiler messages point at.

use std::fmt::Write as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    pub const ALL: [Level; 5] = [Level::Trace, Level::Debug, Level::Info, Level::Warn, Level::Error];

    pub fn label(self) -> &'static str {
        match self {
            Level::Trace => "TRACE",
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }

    /// The level a word (or abbreviation) names, as loggers write them.
    pub fn from_word(word: &str) -> Option<Level> {
        Some(match word.to_ascii_lowercase().as_str() {
            "trace" | "trce" | "trc" | "verbose" | "vrb" | "verb" | "finest" | "finer" => Level::Trace,
            "debug" | "dbug" | "dbg" | "debg" | "fine" => Level::Debug,
            "info" | "information" | "inf" | "notice" | "informational" => Level::Info,
            "warn" | "warning" | "wrn" | "warnings" => Level::Warn,
            "error" | "err" | "eror" | "fail" | "failure" | "crit" | "critical" | "fatal" | "ftl" | "panic" | "severe" | "alert" | "emerg" | "emergency" => Level::Error,
            _ => return None,
        })
    }

    /// pino and bunyan's numbers.
    fn from_number(n: i64) -> Option<Level> {
        Some(match n {
            ..=10 => Level::Trace,
            11..=20 => Level::Debug,
            21..=30 => Level::Info,
            31..=40 => Level::Warn,
            _ => Level::Error,
        })
    }
}

/// A log line as kept: its text (as written) and level (its own, or the record's it
/// continues, like a stack trace's lines).
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub level: Option<Level>,
    pub text: String,
}

/// Reads lines one after another, so a line without a level of its own that continues a
/// record (indented, or a stack frame) gets the record's.
#[derive(Default)]
pub struct Reader {
    last: Option<Level>,
}

impl Reader {
    pub fn read(&mut self, text: String) -> Line {
        let own = level_of(&text);
        let continues = own.is_none() && is_continuation(&text);
        let level = if continues { self.last } else { own };
        if !continues {
            self.last = own;
        }
        Line { level, text }
    }
}

fn is_continuation(text: &str) -> bool {
    text.starts_with([' ', '\t'])
        || text.trim().is_empty()
        || ["at ", "Caused by", "---", "Traceback", "goroutine ", "stack backtrace", "File \""].iter().any(|p| text.trim_start().starts_with(p))
}

/// The level of a line: a JSON or logfmt record's field, else a level word among its first
/// few words (`INFO`, `[ERR]`, `fail:`, `WARNING:root:`…), else a klog/glog prefix (`E0612`).
pub fn level_of(text: &str) -> Option<Level> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{')
        && let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        return json_level(&map);
    }
    if let Some(level) = logfmt_field(trimmed, &["level", "lvl", "severity"]).and_then(|l| Level::from_word(&l)) {
        return Some(level);
    }
    for word in trimmed.split(|c: char| c.is_whitespace() || "[]():|<>,=".contains(c)).filter(|w| !w.is_empty()).take(4) {
        if let Some(level) = Level::from_word(word) {
            return Some(level);
        }
    }
    // klog/glog: E0612 12:00:00.000000 …
    let mut chars = trimmed.chars();
    if let (Some(letter), Some(digit)) = (chars.next(), chars.next())
        && digit.is_ascii_digit()
        && trimmed.split_whitespace().next().is_some_and(|w| w.len() == 5 && w[1..].chars().all(|c| c.is_ascii_digit()))
    {
        return match letter {
            'I' => Some(Level::Info),
            'W' => Some(Level::Warn),
            'E' | 'F' => Some(Level::Error),
            _ => None,
        };
    }
    None
}

type Map = serde_json::Map<String, serde_json::Value>;

const LEVEL_KEYS: &[&str] = &["level", "@l", "lvl", "severity", "Level", "LogLevel", "levelname", "log.level", "Severity", "loglevel"];
const MESSAGE_KEYS: &[&str] = &["msg", "message", "@m", "Message", "RenderedMessage", "@message", "text"];
const TIME_KEYS: &[&str] = &["time", "ts", "timestamp", "@t", "Timestamp", "@timestamp", "t", "datetime", "asctime"];
const ERROR_KEYS: &[&str] = &["@x", "exception", "Exception", "error", "err", "stack", "stacktrace", "stack_trace", "exc_info"];
const CATEGORY_KEYS: &[&str] = &["logger", "Category", "SourceContext", "target", "name", "caller", "logger_name"];
/// Fields that say nothing useful in the one-line form.
const NOISE_KEYS: &[&str] = &["@mt", "@i", "@r", "v", "pid", "hostname", "EventId", "State", "Scopes", "fields", "span", "spans", "threadName", "thread_name", "process"];

fn json_level(map: &Map) -> Option<Level> {
    // Serilog's compact JSON leaves @l out for Information.
    if map.contains_key("@t") && !map.contains_key("@l") {
        return Some(Level::Info);
    }
    let value = LEVEL_KEYS.iter().find_map(|k| map.get(*k)).or_else(|| map.get("log").and_then(|l| l.get("level")))?;
    match value {
        serde_json::Value::String(s) => Level::from_word(s),
        serde_json::Value::Number(n) => n.as_i64().and_then(Level::from_number),
        _ => None,
    }
}

/// `key=value` or `key="quoted value"` in a logfmt line.
fn logfmt_field(text: &str, keys: &[&str]) -> Option<String> {
    logfmt(text).into_iter().find(|(k, _)| keys.contains(&k.as_str())).map(|(_, v)| v)
}

fn logfmt(text: &str) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let word_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let Some(eq) = rest[..word_end].find('=') else {
            // A bare word (a timestamp before the fields): skipped.
            rest = rest[word_end..].trim_start();
            continue;
        };
        let key = &rest[..eq];
        if key.is_empty() {
            rest = rest[word_end..].trim_start();
            continue;
        }
        let after = &rest[eq + 1..];
        let (value, next) = if let Some(quoted) = after.strip_prefix('"') {
            let mut end = None;
            let mut escaped = false;
            for (i, c) in quoted.char_indices() {
                match c {
                    '\\' if !escaped => escaped = true,
                    '"' if !escaped => {
                        end = Some(i);
                        break;
                    }
                    _ => escaped = false,
                }
            }
            let end = end.unwrap_or(quoted.len());
            (quoted[..end].replace("\\\"", "\""), quoted.get(end + 1..).unwrap_or(""))
        } else {
            let end = after.find(char::is_whitespace).unwrap_or(after.len());
            (after[..end].to_string(), &after[end..])
        };
        fields.push((key.to_string(), value));
        rest = next.trim_start();
    }
    fields
}

fn value_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `HH:MM:SS` (or the time as written) from a timestamp field.
fn short_time(value: &serde_json::Value) -> Option<String> {
    let text = value_text(value);
    if let Some(t) = text.find('T').filter(|_| text.len() >= 19) {
        return text.get(t + 1..t + 9).map(str::to_string);
    }
    // Epoch seconds or milliseconds.
    if let Some(n) = value.as_f64() {
        let secs = if n > 1e12 { n / 1000. } else { n };
        let dt = chrono::DateTime::from_timestamp(secs as i64, 0)?;
        return Some(dt.with_timezone(&chrono::Local).format("%H:%M:%S").to_string());
    }
    Some(text)
}

/// Serilog's message template filled in from the record's properties.
fn render_template(template: &str, map: &Map) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = rest[start + 1..start + end].trim_start_matches(['@', '$']);
        let name = name.split([':', ',']).next().unwrap_or(name);
        match map.get(name) {
            Some(value) => out.push_str(&value_text(value)),
            None => out.push_str(&rest[start..start + end + 1]),
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

/// A structured line as one readable one: `12:00:01 ERROR [category] message  key=value …`,
/// with an exception's text on the lines after. Lines that aren't structured come back as
/// they are (`None`).
pub fn pretty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        let serde_json::Value::Object(mut map) = serde_json::from_str::<serde_json::Value>(trimmed).ok()? else { return None };
        // tracing's JSON nests the message and fields.
        if let Some(serde_json::Value::Object(fields)) = map.remove("fields") {
            for (k, v) in fields {
                map.entry(k).or_insert(v);
            }
        }
        // Microsoft.Extensions.Logging's JSON console keeps properties under State.
        if let Some(serde_json::Value::Object(state)) = map.get("State").cloned() {
            for (k, v) in state {
                if k != "{OriginalFormat}" {
                    map.entry(k).or_insert(v);
                }
            }
        }
        let level = json_level(&map);
        let message = MESSAGE_KEYS
            .iter()
            .find_map(|k| map.get(*k).map(value_text))
            .or_else(|| map.get("@mt").map(|t| render_template(&value_text(t), &map)))
            .unwrap_or_default();
        let time = TIME_KEYS.iter().find_map(|k| map.get(*k)).and_then(short_time);
        let category = CATEGORY_KEYS.iter().find_map(|k| map.get(*k).map(value_text));
        let error = ERROR_KEYS.iter().find_map(|k| map.get(*k).map(value_text));
        let used: Vec<&str> = [LEVEL_KEYS, MESSAGE_KEYS, TIME_KEYS, ERROR_KEYS, CATEGORY_KEYS, NOISE_KEYS].concat();
        let template_names: Vec<String> = map.get("@mt").map(|t| template_fields(&value_text(t))).unwrap_or_default();
        let extra: Vec<(String, String)> = map
            .iter()
            .filter(|(k, _)| !used.contains(&k.as_str()) && !template_names.contains(k) && !k.starts_with('{'))
            .map(|(k, v)| (k.clone(), value_text(v)))
            .collect();
        return Some(compose(time, level, category, &message, &extra, error));
    }
    let fields = logfmt(trimmed);
    if fields.len() >= 2 && fields.iter().any(|(k, _)| ["msg", "message", "level", "lvl"].contains(&k.as_str())) {
        let get = |keys: &[&str]| fields.iter().find(|(k, _)| keys.contains(&k.as_str())).map(|(_, v)| v.clone());
        let level = get(&["level", "lvl", "severity"]).and_then(|l| Level::from_word(&l));
        let time = get(&["time", "ts", "t", "timestamp"]).map(|t| short_time(&serde_json::Value::String(t)).unwrap_or_default());
        let message = get(&["msg", "message"]).unwrap_or_default();
        let category = get(&["logger", "module", "component", "caller"]);
        let error = get(&["err", "error"]);
        let skip = ["level", "lvl", "severity", "time", "ts", "t", "timestamp", "msg", "message", "logger", "module", "component", "caller", "err", "error"];
        let extra: Vec<(String, String)> = fields.iter().filter(|(k, _)| !skip.contains(&k.as_str())).cloned().collect();
        return Some(compose(time, level, category, &message, &extra, error));
    }
    None
}

fn template_fields(template: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let Some(end) = rest[start..].find('}') else { break };
        let name = rest[start + 1..start + end].trim_start_matches(['@', '$']);
        names.push(name.split([':', ',']).next().unwrap_or(name).to_string());
        rest = &rest[start + end + 1..];
    }
    names
}

fn compose(time: Option<String>, level: Option<Level>, category: Option<String>, message: &str, extra: &[(String, String)], error: Option<String>) -> String {
    let mut out = String::new();
    if let Some(time) = time {
        let _ = write!(out, "{time} ");
    }
    let _ = write!(out, "{:<5} ", level.map(Level::label).unwrap_or("LOG"));
    if let Some(category) = category.filter(|c| !c.is_empty()) {
        let _ = write!(out, "[{category}] ");
    }
    out.push_str(message.trim_end());
    if !extra.is_empty() {
        out.push_str("  ");
        let fields: Vec<String> = extra.iter().map(|(k, v)| if v.contains(char::is_whitespace) { format!("{k}=\"{v}\"") } else { format!("{k}={v}") }).collect();
        out.push_str(&fields.join(" "));
    }
    if let Some(error) = error.filter(|e| !e.is_empty() && e != "null") {
        for line in error.lines() {
            out.push_str("\n    ");
            out.push_str(line);
        }
    }
    out
}

/// A place in a source file a line points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub path: String,
    /// 1-based.
    pub line: u32,
    pub column: Option<u32>,
}

/// The source location in a log line: .NET's `in /src/File.cs:line 42`, Python's `File
/// "x.py", line 12`, and `path:line[:column]` (Rust, Go, Node, compilers), `path(line,col)`
/// (MSBuild).
pub fn location_in(text: &str) -> Option<Location> {
    let number = |s: &str| s.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u32>().ok();
    // .NET stack frames.
    if let Some(at) = text.find(":line ") {
        let line = number(&text[at + 6..])?;
        let before = &text[..at];
        let start = before.rfind(" in ").map(|i| i + 4)?;
        return Some(Location { path: before[start..].trim().to_string(), line, column: None });
    }
    // Python tracebacks.
    if let Some(start) = text.find("File \"") {
        let rest = &text[start + 6..];
        let end = rest.find('"')?;
        let line = rest[end..].find("line ").and_then(|i| number(&rest[end + i + 5..]))?;
        return Some(Location { path: rest[..end].to_string(), line, column: None });
    }
    // path(line,col): MSBuild and the C# compiler.
    for (i, _) in text.match_indices('(') {
        let path = path_before(&text[..i]);
        if !looks_like_path(path) {
            continue;
        }
        let inside = &text[i + 1..];
        let Some(line) = number(inside) else { continue };
        let column = inside.split_once(',').and_then(|(_, c)| number(c));
        if inside.trim_start_matches(|c: char| c.is_ascii_digit() || c == ',').starts_with(')') {
            return Some(Location { path: path.to_string(), line, column });
        }
    }
    // path:line[:column]
    for (i, _) in text.match_indices(':') {
        let path = path_before(&text[..i]);
        if !looks_like_path(path) {
            continue;
        }
        let rest = &text[i + 1..];
        let Some(line) = number(rest) else { continue };
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let column = rest[digits..].strip_prefix(':').and_then(number);
        return Some(Location { path: path.to_string(), line, column });
    }
    None
}

/// The path that ends right before `end`: back to whitespace, a quote or an opening bracket
/// (a Windows drive's colon belongs to it).
fn path_before(text: &str) -> &str {
    let start = text.rfind(|c: char| c.is_whitespace() || "\"'(<[`".contains(c)).map(|i| i + 1).unwrap_or(0);
    let mut path = &text[start..];
    if let Some(stripped) = path.strip_prefix("file://") {
        path = stripped;
    }
    path
}

fn looks_like_path(path: &str) -> bool {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let Some((stem, extension)) = file.rsplit_once('.') else { return false };
    !stem.is_empty() && (1..=6).contains(&extension.len()) && extension.chars().all(|c| c.is_ascii_alphanumeric()) && !path.contains("://")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_levels() {
        let cases = [
            ("12:00:01 INFO  forge: started", Some(Level::Info)),
            ("[12:00:01 ERR] Unhandled exception", Some(Level::Error)),
            ("fail: Microsoft.AspNetCore.Server[13]", Some(Level::Error)),
            ("warn: Program[0]", Some(Level::Warn)),
            ("dbug: Something", Some(Level::Debug)),
            ("WARNING:root:disk almost full", Some(Level::Warn)),
            ("2024-01-01T12:00:00Z level=debug msg=\"hello there\"", Some(Level::Debug)),
            (r#"{"level":"warn","ts":1700000000.5,"msg":"slow"}"#, Some(Level::Warn)),
            (r#"{"level":50,"time":1700000000000,"msg":"boom"}"#, Some(Level::Error)),
            (r#"{"@t":"2024-01-01T12:00:00Z","@mt":"Hello {Name}","Name":"x"}"#, Some(Level::Info)),
            ("E0612 12:00:00.000000    1 main.go:10] failed", Some(Level::Error)),
            ("Compiling forge v0.1", None),
        ];
        for (line, level) in cases {
            assert_eq!(level_of(line), level, "{line}");
        }
    }

    #[test]
    fn stack_traces_keep_their_records_level() {
        let mut reader = Reader::default();
        let levels: Vec<_> = ["fail: App[0]", "      Something broke", "   at App.Run() in /src/App.cs:line 12", "info: App[1]", "plain line"]
            .into_iter()
            .map(|l| reader.read(l.to_string()).level)
            .collect();
        assert_eq!(levels, [Some(Level::Error), Some(Level::Error), Some(Level::Error), Some(Level::Info), None]);
    }

    #[test]
    fn makes_structured_lines_readable() {
        assert_eq!(
            pretty(r#"{"@t":"2024-05-01T10:11:12.345Z","@mt":"Order {OrderId} shipped to {City}","@l":"Warning","OrderId":42,"City":"Madrid","SourceContext":"Shop.Orders","RequestId":"abc"}"#).unwrap(),
            "10:11:12 WARN  [Shop.Orders] Order 42 shipped to Madrid  RequestId=abc"
        );
        assert_eq!(
            pretty(r#"{"timestamp":"2024-05-01T10:11:12Z","level":"ERROR","fields":{"message":"request failed","status":500},"target":"api::handler"}"#).unwrap(),
            "10:11:12 ERROR [api::handler] request failed  status=500"
        );
        assert_eq!(
            pretty(r#"{"Timestamp":"2024-05-01T10:11:12Z","EventId":0,"LogLevel":"Error","Category":"App","Message":"Boom","Exception":"System.Exception: Boom\n   at App.Main() in /src/Program.cs:line 3"}"#).unwrap(),
            "10:11:12 ERROR [App] Boom\n    System.Exception: Boom\n       at App.Main() in /src/Program.cs:line 3"
        );
        assert_eq!(pretty(r#"time=2024-05-01T10:11:12Z level=info msg="server up" port=8080 addr=":8080""#).unwrap(), "10:11:12 INFO  server up  port=8080 addr=:8080");
        assert_eq!(pretty("plain text line"), None);
        assert_eq!(pretty("a=1"), None, "one field isn't a log record");
    }

    #[test]
    fn finds_source_locations() {
        let at = |text: &str| location_in(text).map(|l| (l.path, l.line, l.column));
        assert_eq!(at("   at Shop.Api.Run() in /src/Shop/Api.cs:line 42"), Some(("/src/Shop/Api.cs".into(), 42, None)));
        assert_eq!(at("  File \"/app/main.py\", line 12, in <module>"), Some(("/app/main.py".into(), 12, None)));
        assert_eq!(at("thread 'main' panicked at src/main.rs:10:5:"), Some(("src/main.rs".into(), 10, Some(5))));
        assert_eq!(at("    at handler (/app/server.js:88:13)"), Some(("/app/server.js".into(), 88, Some(13))));
        assert_eq!(at("Program.cs(12,5): error CS1002: ; expected"), Some(("Program.cs".into(), 12, Some(5))));
        assert_eq!(at(r"C:\src\App\Program.cs(3,1): warning"), Some((r"C:\src\App\Program.cs".into(), 3, Some(1))));
        assert_eq!(at("listening on http://localhost:8080"), None);
        assert_eq!(at("12:00:01 INFO  started"), None);
    }
}
