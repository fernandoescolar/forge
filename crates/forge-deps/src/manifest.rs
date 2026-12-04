//! Where the dependencies are in a manifest's text: `Cargo.toml`, `package.json`, `go.mod`,
//! `pyproject.toml` and `requirements*.txt`. Byte ranges, so the editor can mark a
//! version and replace it in place, keeping the rest of the file (and the version's
//! operator: `^1.2.3` stays a caret range) as it is.

use std::ops::Range;
use std::path::Path;

mod cargo;
mod go;
mod npm;
mod python;

/// Whose registry a manifest's dependencies come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Ecosystem {
    /// crates.io
    Cargo,
    /// The npm registry
    Npm,
    /// The Go module proxy
    Go,
    /// PyPI
    Python,
}

impl Ecosystem {
    /// The ecosystem of a manifest, by its file name.
    pub fn of(path: &Path) -> Option<Ecosystem> {
        let name = path.file_name()?.to_str()?;
        match name {
            "Cargo.toml" => Some(Ecosystem::Cargo),
            "package.json" => (!path.components().any(|c| c.as_os_str() == "node_modules")).then_some(Ecosystem::Npm),
            "go.mod" => Some(Ecosystem::Go),
            "pyproject.toml" => Some(Ecosystem::Python),
            _ if name.ends_with(".txt") && name.starts_with("requirements") => Some(Ecosystem::Python),
            _ => None,
        }
    }

    pub fn registry_name(self) -> &'static str {
        match self {
            Ecosystem::Cargo => "crates.io",
            Ecosystem::Npm => "npm",
            Ecosystem::Go => "the Go module proxy",
            Ecosystem::Python => "PyPI",
        }
    }
}

/// A dependency with a version, as written in the manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepRef {
    /// The name in the registry (a renamed Cargo dependency's `package`).
    pub name: String,
    pub name_range: Range<usize>,
    /// The version without its operator: `1.2.3` of `^1.2.3`, `v0.20.1` in go.mod.
    pub version: String,
    pub version_range: Range<usize>,
    /// Where a hint after it goes: the end of its line's dependency.
    pub end: usize,
    /// `dependencies`, `devDependencies`, `dev-dependencies`, `require`…
    pub section: String,
}

/// What the cursor is completing, with where the value starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletionSite {
    Name { query: String },
    Version { name: String, query: String },
}

/// The dependencies of `text` with a version Forge can compare.
pub fn references(ecosystem: Ecosystem, path: &Path, text: &str) -> Vec<DepRef> {
    match ecosystem {
        Ecosystem::Cargo => cargo::references(text),
        Ecosystem::Npm => npm::references(text),
        Ecosystem::Go => go::references(text),
        Ecosystem::Python if path.extension().is_some_and(|e| e == "txt") => python::requirements(text),
        Ecosystem::Python => python::pyproject(text),
    }
}

/// What the cursor at `offset` completes, and where that value starts.
pub fn completion_site(ecosystem: Ecosystem, path: &Path, text: &str, offset: usize) -> Option<(CompletionSite, usize)> {
    match ecosystem {
        Ecosystem::Cargo => cargo::completion_site(text, offset),
        Ecosystem::Npm => npm::completion_site(text, offset),
        Ecosystem::Go => None,
        Ecosystem::Python if path.extension().is_some_and(|e| e == "txt") => python::requirements_completion_site(text, offset),
        Ecosystem::Python => None,
    }
}

/// The text a dependency's version becomes when it moves to `version`: Go's need their
/// `v`, the others are written as the registry lists them.
pub fn written_version(ecosystem: Ecosystem, current: &str, version: &str) -> String {
    match ecosystem {
        Ecosystem::Go if !version.starts_with('v') => format!("v{version}"),
        _ if current.starts_with('v') && !version.starts_with('v') => format!("v{version}"),
        _ => version.to_string(),
    }
}

/// The line of `text` that holds `offset`, and where it starts.
pub(crate) fn line_at(text: &str, offset: usize) -> (&str, usize) {
    let offset = offset.min(text.len());
    let start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let end = text[offset..].find('\n').map_or(text.len(), |i| offset + i);
    (&text[start..end], start)
}

/// Lines of `text` with where each starts, without their line ending.
pub(crate) fn lines_with_offsets(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    text.split_inclusive('\n').map(move |line| {
        let start = offset;
        offset += line.len();
        (start, line.trim_end_matches(['\n', '\r']))
    })
}

/// A version written with an operator (`^1.2`, `~>1`, `>=2.0`, `==3.1.4`): the operator's
/// length and the version after it, when what follows is a plain version.
pub(crate) fn split_operator(spec: &str) -> Option<(usize, &str)> {
    let operator = spec.len() - spec.trim_start_matches(['^', '~', '=', '>', '<', '!', ' ']).len();
    let version = spec[operator..].trim_end();
    let plain = !version.is_empty()
        && version.starts_with(|c: char| c.is_ascii_digit() || c == 'v')
        && version.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
        && !version.contains(['x', 'X', '*']);
    (plain && crate::version::Version::parse(version).is_some()).then_some((operator, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecosystems_by_file_name() {
        assert_eq!(Ecosystem::of(Path::new("/p/Cargo.toml")), Some(Ecosystem::Cargo));
        assert_eq!(Ecosystem::of(Path::new("/p/package.json")), Some(Ecosystem::Npm));
        assert_eq!(Ecosystem::of(Path::new("/p/node_modules/x/package.json")), None);
        assert_eq!(Ecosystem::of(Path::new("/p/requirements-dev.txt")), Some(Ecosystem::Python));
        assert_eq!(Ecosystem::of(Path::new("/p/notes.txt")), None);
    }

    #[test]
    fn operators() {
        assert_eq!(split_operator("^1.2.3"), Some((1, "1.2.3")));
        assert_eq!(split_operator(">= 2.0"), Some((3, "2.0")));
        assert_eq!(split_operator("1.x"), None);
        assert_eq!(split_operator("workspace:*"), None);
        assert_eq!(split_operator(">=1.0,<2"), None);
        assert_eq!(written_version(Ecosystem::Go, "v1.2.0", "1.3.0"), "v1.3.0");
    }
}
