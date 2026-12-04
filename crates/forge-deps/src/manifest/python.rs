//! Python: `requirements*.txt` lines and `pyproject.toml`'s `[project] dependencies`,
//! `[project.optional-dependencies]` and `[tool.poetry.*dependencies]`. Only requirements
//! pinned or floored to one version (`==2.31.0`, `>=2.0`, `~=1.4`, Poetry's `^1.2`) have a
//! version to compare; ranges with several bounds are left out.

use super::{CompletionSite, DepRef, line_at, lines_with_offsets, split_operator};

/// A PEP 508 requirement (`requests[socks]>=2.31 ; python_version > "3.8"`) at `at` in the
/// text: its name and the version of its only bound, with their ranges.
fn requirement(spec: &str, at: usize, section: &str) -> Option<DepRef> {
    let spec_code = spec.split(';').next().unwrap_or(spec);
    let name_len = spec_code.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).count();
    if name_len == 0 {
        return None;
    }
    let name = &spec_code[..name_len];
    let mut rest_at = name_len;
    let rest = &spec_code[name_len..];
    // Extras.
    let rest = if let Some(after) = rest.trim_start().strip_prefix('[') {
        let close = after.find(']')?;
        let skipped = rest.len() - after.len() + close + 1;
        rest_at += skipped;
        &rest[skipped..]
    } else {
        rest
    };
    let bound = rest.trim();
    if bound.is_empty() || bound.contains(',') {
        return None;
    }
    if !(bound.starts_with("==") || bound.starts_with(">=") || bound.starts_with("~=")) {
        return None;
    }
    let (operator, version) = split_operator(bound)?;
    let bound_at = rest_at + (rest.len() - rest.trim_start().len());
    let version_at = at + bound_at + operator;
    Some(DepRef {
        name: name.to_string(),
        name_range: at..at + name_len,
        version: version.to_string(),
        version_range: version_at..version_at + version.len(),
        end: at + spec_code.trim_end().len(),
        section: section.to_string(),
    })
}

pub fn requirements(text: &str) -> Vec<DepRef> {
    lines_with_offsets(text)
        .filter_map(|(start, line)| {
            let code = line.split(" #").next().unwrap_or(line);
            let indent = code.len() - code.trim_start().len();
            let code = code.trim_start();
            if code.is_empty() || code.starts_with(['#', '-']) || code.contains("://") {
                return None;
            }
            requirement(code, start + indent, "requirements")
        })
        .collect()
}

/// The table a `[…]` header opens.
fn header(line: &str) -> Option<String> {
    let trimmed = line.trim();
    trimmed.starts_with('[').then(|| trimmed.trim_start_matches('[').trim_end_matches(']').trim().to_string())
}

pub fn pyproject(text: &str) -> Vec<DepRef> {
    let mut refs = Vec::new();
    let mut table = String::new();
    // Inside `dependencies = [` (or an optional group's array) until its `]`.
    let mut in_array: Option<String> = None;
    for (start, line) in lines_with_offsets(text) {
        if in_array.is_none()
            && let Some(name) = header(line)
        {
            table = name;
            continue;
        }
        let poetry = table.starts_with("tool.poetry") && table.ends_with("dependencies");
        if poetry {
            // `requests = "^2.31"` or `requests = { version = "^2.31", … }`.
            let key_len = line.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).count();
            let key = &line[..key_len];
            if key_len == 0 || key == "python" {
                continue;
            }
            let Some(eq) = line[key_len..].find('=') else { continue };
            let value_part = &line[key_len + eq + 1..];
            let quote_at = match value_part.find("version") {
                Some(v) if value_part.trim_start().starts_with('{') => value_part[v..].find('"').map(|q| v + q),
                _ => value_part.find('"').filter(|q| value_part[..*q].trim().is_empty()),
            };
            let Some(quote_at) = quote_at else { continue };
            let content_at = key_len + eq + 1 + quote_at + 1;
            let Some(len) = line[content_at..].find('"') else { continue };
            let Some((operator, version)) = split_operator(&line[content_at..content_at + len]) else { continue };
            let version_at = start + content_at + operator;
            refs.push(DepRef {
                name: key.to_string(),
                name_range: start..start + key_len,
                version: version.to_string(),
                version_range: version_at..version_at + version.len(),
                end: start + line.trim_end().len(),
                section: table.clone(),
            });
            continue;
        }
        let pep621 = table == "project" || table == "project.optional-dependencies" || table == "dependency-groups";
        if !pep621 {
            continue;
        }
        let mut search_from = 0;
        if in_array.is_none() {
            let trimmed = line.trim_start();
            let key_len = trimmed.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).count();
            let key = &trimmed[..key_len];
            let opens = trimmed[key_len..].trim_start().strip_prefix('=').is_some_and(|v| v.trim_start().starts_with('['));
            let wanted = if table == "project" { key == "dependencies" } else { key_len > 0 };
            if !(opens && wanted) {
                continue;
            }
            in_array = Some(if table == "project" { "dependencies".to_string() } else { key.to_string() });
            search_from = line.find('[').map_or(0, |i| i + 1);
        }
        let section = in_array.clone().unwrap_or_default();
        // Each string on the line is a requirement.
        let mut i = search_from;
        let bytes = line.as_bytes();
        while i < bytes.len() {
            match bytes[i] {
                b'"' | b'\'' => {
                    let quote = bytes[i];
                    let Some(len) = line[i + 1..].find(quote as char) else { break };
                    if let Some(r) = requirement(&line[i + 1..i + 1 + len], start + i + 1, &section) {
                        refs.push(r);
                    }
                    i += len + 2;
                }
                b']' => {
                    in_array = None;
                    break;
                }
                b'#' => break,
                _ => i += 1,
            }
        }
    }
    refs
}

/// A requirement being typed in a requirements file: its name, or the version after `==`.
pub fn requirements_completion_site(text: &str, offset: usize) -> Option<(CompletionSite, usize)> {
    let (line, line_start) = line_at(text, offset);
    let before = &line[..offset - line_start];
    if before.trim_start().starts_with(['#', '-']) {
        return None;
    }
    if let Some(op) = before.find(['=', '>', '~']) {
        let name: String = before[..op].trim().chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect();
        let query = before[op..].trim_start_matches(['=', '>', '~', ' ']);
        return (!name.is_empty()).then(|| (CompletionSite::Version { name, query: query.to_string() }, offset - query.len()));
    }
    let start = before.len() - before.trim_start().len();
    let query = &before[start..];
    query.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).then(|| (CompletionSite::Name { query: query.to_string() }, line_start + start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_requirements_files() {
        let text = "# tools\nrequests[socks]==2.31.0 ; python_version > \"3.8\"\nflask>=3.0\nnumpy\n-r base.txt\ndjango>=4,<5\nattrs ~= 23.1  # pinned\n";
        let refs = requirements(text);
        let found: Vec<(&str, &str)> = refs.iter().map(|r| (r.name.as_str(), r.version.as_str())).collect();
        assert_eq!(found, [("requests", "2.31.0"), ("flask", "3.0"), ("attrs", "23.1")]);
        for r in &refs {
            assert_eq!(&text[r.version_range.clone()], r.version);
        }
    }

    #[test]
    fn reads_pyproject_tables() {
        let text = r#"[project]
name = "app"
dependencies = [
    "httpx>=0.27",
    "pydantic==2.7.1", "rich",
]

[project.optional-dependencies]
dev = ["pytest>=8.2"]

[tool.poetry.group.dev.dependencies]
python = "^3.11"
black = "^24.4.2"
ruff = { version = "0.4.4", optional = true }
"#;
        let refs = pyproject(text);
        let found: Vec<(&str, &str, &str)> = refs.iter().map(|r| (r.name.as_str(), r.version.as_str(), r.section.as_str())).collect();
        assert_eq!(
            found,
            [
                ("httpx", "0.27", "dependencies"),
                ("pydantic", "2.7.1", "dependencies"),
                ("pytest", "8.2", "dev"),
                ("black", "24.4.2", "tool.poetry.group.dev.dependencies"),
                ("ruff", "0.4.4", "tool.poetry.group.dev.dependencies"),
            ]
        );
        for r in &refs {
            assert_eq!(&text[r.version_range.clone()], r.version);
        }
    }

    #[test]
    fn completes_requirements() {
        assert_eq!(requirements_completion_site("flask\nreq", 9).map(|s| s.0), Some(CompletionSite::Name { query: "req".into() }));
        assert_eq!(requirements_completion_site("requests==2.3", 13), Some((CompletionSite::Version { name: "requests".into(), query: "2.3".into() }, 10)));
    }
}
