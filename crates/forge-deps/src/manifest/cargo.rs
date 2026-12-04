//! `Cargo.toml`: the `[dependencies]` tables (dev, build, workspace and per-target ones)
//! with `name = "1.2"`, `name = { version = "1.2", … }` and `[dependencies.name]` tables.
//! Dependencies without a version (`path`, `git`, `workspace = true`) are left out.

use super::{CompletionSite, DepRef, line_at, lines_with_offsets, split_operator};

/// What a `[…]` header opens.
#[derive(Clone, Debug, PartialEq)]
enum Table {
    /// A table of dependencies (`dependencies`, `dev-dependencies`…).
    Dependencies(String),
    /// One dependency's own table (`[dependencies.serde]`): its section and name.
    Dependency(String, String),
    Other,
}

fn table(header: &str) -> Table {
    let inner = header.trim().trim_start_matches('[').trim_end_matches(']').trim();
    let parts: Vec<&str> = split_dotted(inner);
    let Some(position) = parts.iter().rposition(|p| p.ends_with("dependencies")) else { return Table::Other };
    let section = parts[position].to_string();
    match &parts[position + 1..] {
        [] => Table::Dependencies(section),
        [name] => Table::Dependency(section, name.trim_matches(['"', '\'']).to_string()),
        _ => Table::Other,
    }
}

/// `target.'cfg(unix)'.dependencies` → its parts, quotes kept whole.
fn split_dotted(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quote: Option<char> = None;
    for (i, c) in text.char_indices() {
        match c {
            '"' | '\'' if quote == Some(c) => quote = None,
            '"' | '\'' if quote.is_none() => quote = Some(c),
            '.' if quote.is_none() => {
                parts.push(text[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(text[start..].trim());
    parts
}

/// A key at the start of `line` (`serde`, `"serde"`): it and its byte range in the line.
fn key(line: &str) -> Option<(String, std::ops::Range<usize>)> {
    let start = line.len() - line.trim_start().len();
    let rest = &line[start..];
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        return Some((quoted[..end].to_string(), start + 1..start + 1 + end));
    }
    let len = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).count();
    (len > 0).then(|| (rest[..len].to_string(), start..start + len))
}

/// Where a key ends, its closing quote included.
fn after_key(line: &str, key: &std::ops::Range<usize>) -> usize {
    key.end + usize::from(line[key.end..].starts_with('"'))
}

/// The string value of `name = "…"` inside `text` (an inline table or a line): its content
/// range in `text`.
fn string_value(text: &str, name: &str) -> Option<std::ops::Range<usize>> {
    let mut search = 0;
    while let Some(found) = text[search..].find(name) {
        let at = search + found;
        search = at + name.len();
        let before_ok = at == 0 || !text.as_bytes()[at - 1].is_ascii_alphanumeric() && text.as_bytes()[at - 1] != b'-' && text.as_bytes()[at - 1] != b'_';
        let after = text[search..].trim_start();
        if !before_ok || !after.starts_with('=') {
            continue;
        }
        let value = after[1..].trim_start();
        let value_at = text.len() - value.len();
        let quote = value.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let end = value[1..].find(quote)?;
        return Some(value_at + 1..value_at + 1 + end);
    }
    None
}

/// The value part of `key = value` on a line (after the `=`), with where it starts.
fn value_of(line: &str, key_end: usize) -> Option<(&str, usize)> {
    let rest = &line[key_end..];
    let eq = rest.find('=')?;
    if !rest[..eq].trim().is_empty() {
        return None;
    }
    let value = &rest[eq + 1..];
    let trimmed = value.trim_start();
    Some((trimmed, key_end + eq + 1 + (value.len() - trimmed.len())))
}

pub fn references(text: &str) -> Vec<DepRef> {
    let mut refs = Vec::new();
    let mut current = Table::Other;
    // A `[dependencies.name]` table being read: its version and package lines.
    let mut pending: Option<(String, String, usize, Option<(String, std::ops::Range<usize>)>, Option<String>)> = None;
    let flush = |pending: &mut Option<(String, String, usize, Option<(String, std::ops::Range<usize>)>, Option<String>)>, refs: &mut Vec<DepRef>| {
        if let Some((section, name, name_at, Some((version, range)), package)) = pending.take() {
            let end = range.end + 1;
            let name_range = name_at..name_at + name.len();
            refs.push(DepRef { name: package.unwrap_or(name), name_range, version, version_range: range, end, section });
        }
    };
    for (start, line) in lines_with_offsets(text) {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            flush(&mut pending, &mut refs);
            current = table(trimmed.split('#').next().unwrap_or(trimmed));
            if let Table::Dependency(section, name) = &current {
                let name_at = start + line.find(name.as_str()).unwrap_or(0);
                pending = Some((section.clone(), name.clone(), name_at, None, None));
            }
            continue;
        }
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        match &current {
            Table::Dependencies(section) => {
                let Some((name, key_range)) = key(line) else { continue };
                let Some((value, value_at)) = value_of(line, after_key(line, &key_range)) else { continue };
                let (version_range, package) = if value.starts_with(['"', '\'']) {
                    let quote = value.chars().next().unwrap_or('"');
                    let Some(end) = value[1..].find(quote) else { continue };
                    (value_at + 1..value_at + 1 + end, None)
                } else if value.starts_with('{') {
                    let table_end = value.find('}').map_or(value.len(), |i| i + 1);
                    let inline = &value[..table_end];
                    let Some(range) = string_value(inline, "version") else { continue };
                    let package = string_value(inline, "package").map(|r| inline[r].to_string());
                    (value_at + range.start..value_at + range.end, package)
                } else {
                    continue;
                };
                let spec = &line[version_range.clone()];
                let Some((operator, version)) = split_operator(spec) else { continue };
                let version_range = start + version_range.start + operator..start + version_range.start + operator + version.len();
                let end = start + line.split('#').next().unwrap_or(line).trim_end().len();
                refs.push(DepRef {
                    name: package.unwrap_or(name),
                    name_range: start + key_range.start..start + key_range.end,
                    version: version.to_string(),
                    version_range,
                    end,
                    section: section.clone(),
                });
            }
            Table::Dependency(..) => {
                let Some((key_name, key_range)) = key(line) else { continue };
                let Some(pending) = pending.as_mut() else { continue };
                let Some((value, value_at)) = value_of(line, after_key(line, &key_range)) else { continue };
                let Some(quote) = value.chars().next().filter(|c| *c == '"' || *c == '\'') else { continue };
                let Some(end) = value[1..].find(quote) else { continue };
                let content = &value[1..1 + end];
                match key_name.as_str() {
                    "version" => {
                        if let Some((operator, version)) = split_operator(content) {
                            let at = start + value_at + 1 + operator;
                            pending.3 = Some((version.to_string(), at..at + version.len()));
                        }
                    }
                    "package" => pending.4 = Some(content.to_string()),
                    _ => {}
                }
            }
            Table::Other => {}
        }
    }
    flush(&mut pending, &mut refs);
    refs
}

/// Inside a dependencies table: a key being typed (a crate name) or a version string.
pub fn completion_site(text: &str, offset: usize) -> Option<(CompletionSite, usize)> {
    let (line, line_start) = line_at(text, offset);
    let column = offset - line_start;
    // The table the line is in: the last header above it.
    let header = text[..line_start].lines().rev().map(str::trim_start).find(|l| l.starts_with('['))?;
    let Table::Dependencies(_) = table(header.split('#').next().unwrap_or(header)) else { return None };
    let before = &line[..column];
    if !before.contains('=') {
        let start = before.len() - before.trim_start().len();
        let query = before[start..].trim_matches('"').to_string();
        if query.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
            return Some((CompletionSite::Name { query }, line_start + start + usize::from(before[start..].starts_with('"'))));
        }
        return None;
    }
    let (name, key_range) = key(line)?;
    // In `name = "…|` or in `version = "…|` of an inline table: an open string before the cursor.
    let quotes = before.matches('"').count();
    if quotes % 2 == 0 {
        return None;
    }
    let open = before.rfind('"')?;
    let ahead = before[key_range.end..open].trim_end();
    let is_version = ahead.ends_with('=') && (ahead[..ahead.len() - 1].trim().is_empty() || ahead[..ahead.len() - 1].trim_end().ends_with("version"));
    if !is_version {
        return None;
    }
    let query = before[open + 1..].trim_start_matches(['^', '~', '=', '>', '<', ' ']);
    let value_start = line_start + column - query.len();
    let package = string_value(line, "package").map(|r| line[r].to_string());
    Some((CompletionSite::Version { name: package.unwrap_or(name), query: query.to_string() }, value_start))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"[package]
name = "app"
version = "0.1.0"

[dependencies]
serde = { version = "1.0.190", features = ["derive"] }
anyhow = "1.0"   # errors
tokio = "^1.32"
local = { path = "../local" }
shared.workspace = true
json = { package = "serde_json", version = "1.0.100" }

[target.'cfg(unix)'.dev-dependencies]
libc = "0.2.150"

[dependencies.regex]
version = "1.9"
default-features = false

[workspace.dependencies]
"quoted-name" = "2.0.0"
"#;

    #[test]
    fn finds_every_form() {
        let refs = references(MANIFEST);
        let found: Vec<(&str, &str, &str)> = refs.iter().map(|r| (r.name.as_str(), r.version.as_str(), r.section.as_str())).collect();
        assert_eq!(
            found,
            [
                ("serde", "1.0.190", "dependencies"),
                ("anyhow", "1.0", "dependencies"),
                ("tokio", "1.32", "dependencies"),
                ("serde_json", "1.0.100", "dependencies"),
                ("libc", "0.2.150", "dev-dependencies"),
                ("regex", "1.9", "dependencies"),
                ("quoted-name", "2.0.0", "dependencies"),
            ]
        );
        for r in &refs {
            assert_eq!(&MANIFEST[r.version_range.clone()], r.version);
        }
        assert_eq!(&MANIFEST[refs[1].name_range.clone()], "anyhow");
        assert_eq!(&MANIFEST[refs[3].name_range.clone()], "json");
        // The hint goes before the comment.
        assert!(MANIFEST[..refs[1].end].ends_with("\"1.0\""));
    }

    #[test]
    fn completes_names_and_versions() {
        let text = "[dependencies]\nser\nanyhow = \"1.\"\nx = { version = \"0.\n";
        let at = |needle: &str| text.find(needle).unwrap() + needle.len();
        assert_eq!(completion_site(text, at("ser")), Some((CompletionSite::Name { query: "ser".into() }, text.find("ser").unwrap())));
        assert_eq!(completion_site(text, at("\"1.")).map(|s| s.0), Some(CompletionSite::Version { name: "anyhow".into(), query: "1.".into() }));
        assert_eq!(completion_site(text, at("\"0.")).map(|s| s.0), Some(CompletionSite::Version { name: "x".into(), query: "0.".into() }));
        assert_eq!(completion_site("[package]\nnam", 14), None);
    }
}
