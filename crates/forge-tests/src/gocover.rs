//! Reads the coverage profiles `go test -coverprofile` writes:
//!
//! ```text
//! mode: set
//! example.com/calc/ops.go:5.24,7.2 1 1
//! ```
//!
//! Each line is a block (`file:startLine.startCol,endLine.endCol statements count`), named
//! by its package's import path. A source line is covered when a block on it ran; it is
//! partly covered when blocks on it both ran and didn't (`if x {` whose body never ran, `}
//! else {` whose branch didn't), which the editors mark like a branch not taken.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use crate::cobertura::{Coverage, LineCoverage};

/// Parses a profile of the module `module` (its `go.mod` path), whose folder is `dir`.
/// Blocks of packages outside the module are left out.
pub fn parse(profile: &str, module: &str, dir: &Path) -> Coverage {
    // Per file and line: the most hits of a block on it, the blocks that ran and all its blocks.
    let mut lines: HashMap<PathBuf, BTreeMap<u32, (u64, u32, u32)>> = HashMap::new();
    // The same block appears once per test binary that covers it (`-coverpkg`): hits add up.
    let mut blocks: HashMap<(String, u32, u32, u32, u32), u64> = HashMap::new();
    for line in profile.lines().skip_while(|line| line.starts_with("mode:")) {
        let Some((block, count)) = parse_line(line) else { continue };
        *blocks.entry(block).or_default() += count;
    }
    for ((file, start, _, end, _), count) in blocks {
        let Some(path) = resolve(&file, module, dir) else { continue };
        let file_lines = lines.entry(path).or_default();
        for number in start..=end {
            let entry = file_lines.entry(number).or_default();
            entry.0 = entry.0.max(count);
            entry.1 += u32::from(count > 0);
            entry.2 += 1;
        }
    }
    let files = lines
        .into_iter()
        .map(|(file, lines)| {
            let lines = lines
                .into_iter()
                .map(|(number, (hits, ran, total))| {
                    let branches = (hits > 0 && ran < total).then_some((ran, total));
                    (number, LineCoverage { hits, branches })
                })
                .collect();
            (file, lines)
        })
        .collect();
    Coverage { files }
}

/// `pkg/file.go:5.24,7.2 1 1` → ((file, 5, 24, 7, 2), 1).
fn parse_line(line: &str) -> Option<((String, u32, u32, u32, u32), u64)> {
    let mut parts = line.trim().rsplitn(3, ' ');
    let count = parts.next()?.parse().ok()?;
    let _statements = parts.next()?;
    let location = parts.next()?;
    let (file, range) = location.rsplit_once(':')?;
    let (start, end) = range.split_once(',')?;
    let point = |text: &str| -> Option<(u32, u32)> {
        let (line, column) = text.split_once('.')?;
        Some((line.parse().ok()?, column.parse().ok()?))
    };
    let ((start_line, start_col), (end_line, end_col)) = (point(start)?, point(end)?);
    Some(((file.to_string(), start_line, start_col, end_line, end_col), count))
}

/// The file an import-path name stands for, inside the module's folder.
fn resolve(name: &str, module: &str, dir: &Path) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    let relative = name.strip_prefix(module)?.trim_start_matches('/');
    Some(dir.join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cobertura::LineState;

    const PROFILE: &str = "mode: set
example.com/calc/ops.go:3.24,4.12 1 1
example.com/calc/ops.go:4.12,6.3 1 0
example.com/calc/ops.go:7.2,7.10 1 1
example.com/calc/sub/more.go:3.14,5.2 2 0
other.com/dep/x.go:1.1,2.2 1 1
";

    #[test]
    fn reads_blocks_as_lines() {
        let coverage = parse(PROFILE, "example.com/calc", Path::new("/src/calc"));
        let ops = &coverage.files[Path::new("/src/calc/ops.go")];
        assert_eq!(ops[&3].state(), LineState::Covered);
        // The `if` ran, its body didn't.
        assert_eq!(ops[&4].state(), LineState::Partial);
        assert_eq!(ops[&5].state(), LineState::Uncovered);
        assert_eq!(ops[&7].state(), LineState::Covered);
        let more = &coverage.files[Path::new("/src/calc/sub/more.go")];
        assert_eq!(more.len(), 3);
        assert!(more.values().all(|line| line.state() == LineState::Uncovered));
        // Packages outside the module are left out.
        assert_eq!(coverage.files.len(), 2);
    }

    #[test]
    fn adds_up_repeated_blocks() {
        let profile = "mode: count\nexample.com/m/a.go:1.1,1.9 1 0\nexample.com/m/a.go:1.1,1.9 1 2\n";
        let coverage = parse(profile, "example.com/m", Path::new("/m"));
        assert_eq!(coverage.files[Path::new("/m/a.go")][&1], LineCoverage { hits: 2, branches: None });
    }
}
