//! `go.mod`: `require path v1.2.3` lines and `require ( … )` blocks, indirect ones too.

use super::{DepRef, lines_with_offsets};

pub fn references(text: &str) -> Vec<DepRef> {
    let mut refs = Vec::new();
    let mut in_block = false;
    for (start, line) in lines_with_offsets(text) {
        let code = line.split("//").next().unwrap_or(line);
        let trimmed = code.trim();
        let entry = if in_block {
            if trimmed.starts_with(')') {
                in_block = false;
                continue;
            }
            trimmed
        } else if let Some(rest) = trimmed.strip_prefix("require") {
            let rest = rest.trim_start();
            if rest.starts_with('(') {
                in_block = true;
                continue;
            }
            rest
        } else {
            continue;
        };
        let mut words = entry.split_whitespace();
        let (Some(path), Some(version)) = (words.next(), words.next()) else { continue };
        if !version.starts_with('v') || crate::version::Version::parse(version).is_none() {
            continue;
        }
        let name_at = start + line.find(path).unwrap_or(0);
        let version_at = name_at + path.len() + line[name_at - start + path.len()..].find(version).unwrap_or(0);
        refs.push(DepRef {
            name: path.to_string(),
            name_range: name_at..name_at + path.len(),
            version: version.to_string(),
            version_range: version_at..version_at + version.len(),
            end: version_at + version.len(),
            section: "require".into(),
        });
    }
    refs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_requirements() {
        let text = "module example.com/app\n\ngo 1.22\n\nrequire github.com/spf13/cobra v1.8.0\n\nrequire (\n\tgolang.org/x/sync v0.6.0\n\tgithub.com/x/y v2.0.0+incompatible // indirect\n)\n\nreplace a => ../a\n";
        let refs = references(text);
        let found: Vec<(&str, &str)> = refs.iter().map(|r| (r.name.as_str(), r.version.as_str())).collect();
        assert_eq!(found, [("github.com/spf13/cobra", "v1.8.0"), ("golang.org/x/sync", "v0.6.0"), ("github.com/x/y", "v2.0.0+incompatible")]);
        for r in &refs {
            assert_eq!(&text[r.version_range.clone()], r.version);
            assert_eq!(&text[r.name_range.clone()], r.name);
        }
    }
}
