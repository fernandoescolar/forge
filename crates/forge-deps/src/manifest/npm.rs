//! `package.json`: `dependencies`, `devDependencies`, `peerDependencies` and
//! `optionalDependencies`. Ranges keep their operator (`^`, `~`, `>=`); what isn't a plain
//! version (`workspace:*`, `file:`, git URLs, `latest`, `1.x`, `npm:` aliases) is left out.

use super::{CompletionSite, DepRef, line_at, split_operator};

const SECTIONS: &[&str] = &["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"];

/// A JSON string at `at` (its opening quote): its content range and the index after it.
fn string(bytes: &[u8], at: usize) -> Option<(std::ops::Range<usize>, usize)> {
    if bytes.get(at) != Some(&b'"') {
        return None;
    }
    let mut i = at + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some((at + 1..i, i + 1)),
            _ => i += 1,
        }
    }
    None
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// The index after the JSON value at `at`.
fn skip_value(bytes: &[u8], at: usize) -> Option<usize> {
    match bytes.get(at)? {
        b'"' => string(bytes, at).map(|(_, end)| end),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut i = at;
            while i < bytes.len() {
                match bytes[i] {
                    b'"' => {
                        i = string(bytes, i)?.1;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            None
        }
        _ => {
            let mut i = at;
            while i < bytes.len() && !matches!(bytes[i], b',' | b'}' | b']') && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            Some(i)
        }
    }
}

/// The members of the object at `at`: (key range, value start, value end).
fn members(bytes: &[u8], at: usize) -> Vec<(std::ops::Range<usize>, usize, usize)> {
    let mut members = Vec::new();
    if bytes.get(at) != Some(&b'{') {
        return members;
    }
    let mut i = skip_ws(bytes, at + 1);
    while let Some((key, after)) = string(bytes, i) {
        let colon = skip_ws(bytes, after);
        if bytes.get(colon) != Some(&b':') {
            break;
        }
        let value = skip_ws(bytes, colon + 1);
        let Some(end) = skip_value(bytes, value) else { break };
        members.push((key, value, end));
        i = skip_ws(bytes, end);
        if bytes.get(i) == Some(&b',') {
            i = skip_ws(bytes, i + 1);
        } else {
            break;
        }
    }
    members
}

pub fn references(text: &str) -> Vec<DepRef> {
    let bytes = text.as_bytes();
    let mut refs = Vec::new();
    let root = skip_ws(bytes, 0);
    for (key, value, _) in members(bytes, root) {
        let section = &text[key];
        if !SECTIONS.contains(&section) {
            continue;
        }
        for (name, spec_at, spec_end) in members(bytes, value) {
            let Some((spec, _)) = string(bytes, spec_at) else { continue };
            let Some((operator, version)) = split_operator(&text[spec.clone()]) else { continue };
            let start = spec.start + operator;
            refs.push(DepRef {
                name: text[name.clone()].to_string(),
                name_range: name,
                version: version.to_string(),
                version_range: start..start + version.len(),
                end: spec_end,
                section: section.to_string(),
            });
        }
    }
    refs
}

/// Whether `offset` is inside one of the dependency objects: the innermost `{` before it
/// that is still open follows `"…Dependencies":`.
fn in_section(text: &str, offset: usize) -> bool {
    let mut depth = 0i32;
    for (i, c) in text[..offset].char_indices().rev() {
        match c {
            '}' => depth += 1,
            '{' if depth > 0 => depth -= 1,
            '{' => {
                let before = text[..i].trim_end();
                let Some(before) = before.strip_suffix(':') else { return false };
                let before = before.trim_end().trim_end_matches('"');
                return SECTIONS.iter().any(|s| before.ends_with(s));
            }
            _ => {}
        }
    }
    false
}

pub fn completion_site(text: &str, offset: usize) -> Option<(CompletionSite, usize)> {
    if !in_section(text, offset) {
        return None;
    }
    let (line, line_start) = line_at(text, offset);
    let before = &line[..offset - line_start];
    let trimmed = before.trim_start();
    let indent = before.len() - trimmed.len();
    let rest = trimmed.strip_prefix('"')?;
    match rest.split_once('"') {
        // `"reac|`
        None => {
            let ok = rest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | '/'));
            ok.then(|| (CompletionSite::Name { query: rest.to_string() }, line_start + indent + 1))
        }
        // `"react": "^18.|`
        Some((name, after)) => {
            let value = after.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
            if value.contains('"') {
                return None;
            }
            let query = value.trim_start_matches(['^', '~', '=', '>', '<', ' ']);
            Some((CompletionSite::Version { name: name.to_string(), query: query.to_string() }, offset - query.len()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGE: &str = r#"{
  "name": "app",
  "scripts": { "dependencies": "not this" },
  "dependencies": {
    "react": "^18.2.0",
    "@scope/pkg": "~1.4.2",
    "local": "workspace:*",
    "any": "latest",
    "range": "1.x",
    "escaped\"name": "2.0.0"
  },
  "devDependencies": {"vitest": ">=1.6.0", "typescript": "5.4.5"}
}"#;

    #[test]
    fn finds_dependencies_with_versions() {
        let refs = references(PACKAGE);
        let found: Vec<(&str, &str, &str)> = refs.iter().map(|r| (r.name.as_str(), r.version.as_str(), r.section.as_str())).collect();
        assert_eq!(
            found,
            [
                ("react", "18.2.0", "dependencies"),
                ("@scope/pkg", "1.4.2", "dependencies"),
                ("escaped\\\"name", "2.0.0", "dependencies"),
                ("vitest", "1.6.0", "devDependencies"),
                ("typescript", "5.4.5", "devDependencies"),
            ]
        );
        for r in &refs {
            assert_eq!(&PACKAGE[r.version_range.clone()], r.version);
        }
        assert!(PACKAGE[..refs[0].end].ends_with("\"^18.2.0\""));
    }

    #[test]
    fn completes_inside_dependencies_only() {
        let text = "{\n  \"scripts\": {\n    \"te\n  },\n  \"dependencies\": {\n    \"rea\n    \"react\": \"^18.\n";
        let at = |needle: &str| text.find(needle).unwrap() + needle.len();
        assert_eq!(completion_site(text, at("\"te")), None);
        assert_eq!(completion_site(text, at("\"rea")).map(|s| s.0), Some(CompletionSite::Name { query: "rea".into() }));
        assert_eq!(completion_site(text, at("^18.")), Some((CompletionSite::Version { name: "react".into(), query: "18.".into() }, at("^18.") - 3)));
    }
}
