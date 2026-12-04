//! Version numbers as the registries write them, compared leniently enough for all of them:
//! semver (crates.io, npm, Go's `v1.2.3`) and PEP 440 (PyPI: `2.0`, `1.0rc1`, `2024.1.post1`).

use std::cmp::Ordering;

/// A version: its numeric release (`1.2.3`) and what follows it (`-beta.1`, `rc1`), without
/// build metadata (`+…`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub release: Vec<u64>,
    pub suffix: String,
}

impl Version {
    /// `v1.2.3-beta+build` → release `[1, 2, 3]`, suffix `-beta`. `None` without a leading number.
    pub fn parse(text: &str) -> Option<Version> {
        let text = text.trim().trim_start_matches(['v', 'V']);
        let text = text.split('+').next().unwrap_or(text);
        let mut release = Vec::new();
        let mut rest = text;
        loop {
            let digits = rest.chars().take_while(char::is_ascii_digit).count();
            if digits == 0 {
                break;
            }
            release.push(rest[..digits].parse().ok()?);
            rest = &rest[digits..];
            match rest.strip_prefix('.') {
                Some(after) if after.starts_with(|c: char| c.is_ascii_digit()) => rest = after,
                _ => break,
            }
        }
        if release.is_empty() {
            return None;
        }
        Some(Version { release, suffix: rest.to_string() })
    }

    /// A version before a release: `-beta.1`, `rc1`, `a2`, `.dev3`. Post releases
    /// (`.post1`) and Go's `+incompatible` are releases.
    pub fn is_prerelease(&self) -> bool {
        let suffix = self.suffix.trim_start_matches(['.', '-', '_']).to_ascii_lowercase();
        !suffix.is_empty() && !suffix.starts_with("post")
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let len = self.release.len().max(other.release.len());
        for i in 0..len {
            let (a, b) = (self.release.get(i).copied().unwrap_or(0), other.release.get(i).copied().unwrap_or(0));
            match a.cmp(&b) {
                Ordering::Equal => {}
                order => return order,
            }
        }
        match (self.is_prerelease(), other.is_prerelease()) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            _ => compare_suffix(&self.suffix, &other.suffix),
        }
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// `beta.2` < `beta.10`: runs of digits compare as numbers.
fn compare_suffix(a: &str, b: &str) -> Ordering {
    let pieces = |text: &str| -> Vec<(bool, String)> {
        let mut pieces: Vec<(bool, String)> = Vec::new();
        for c in text.chars() {
            let digit = c.is_ascii_digit();
            match pieces.last_mut() {
                Some((was_digit, piece)) if *was_digit == digit => piece.push(c),
                _ => pieces.push((digit, c.to_string())),
            }
        }
        pieces
    };
    let (a, b) = (pieces(a), pieces(b));
    for (x, y) in a.iter().zip(&b) {
        let order = match (x.0, y.0) {
            (true, true) => x.1.parse::<u64>().unwrap_or(0).cmp(&y.1.parse::<u64>().unwrap_or(0)),
            _ => x.1.to_ascii_lowercase().cmp(&y.1.to_ascii_lowercase()),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    a.len().cmp(&b.len())
}

/// Whether `candidate` is newer than `current`; false when either isn't a version.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (Version::parse(candidate), Version::parse(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => false,
    }
}

/// `versions` newest first, without the ones that aren't versions and, unless asked,
/// without prereleases (a prerelease `current` asks for them).
pub fn newest_first(versions: impl IntoIterator<Item = String>, prerelease: bool) -> Vec<String> {
    let mut parsed: Vec<(Version, String)> = versions.into_iter().filter_map(|v| Some((Version::parse(&v)?, v))).filter(|(v, _)| prerelease || !v.is_prerelease()).collect();
    parsed.sort_by(|a, b| b.0.cmp(&a.0));
    parsed.dedup_by(|a, b| a.1 == b.1);
    parsed.into_iter().map(|(_, v)| v).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_across_ecosystems() {
        assert!(is_newer("1.10.0", "1.9.3"));
        assert!(is_newer("v0.21.0", "v0.20.1"));
        assert!(is_newer("2.0", "1.9.9"));
        assert!(!is_newer("1.0.0", "1.0"));
        assert!(is_newer("1.0.0", "1.0.0-rc.1"));
        assert!(is_newer("1.0.0-beta.10", "1.0.0-beta.2"));
        assert!(is_newer("2.1.0", "2.1.0rc1"));
        assert!(is_newer("2024.1.post1", "2024.1"));
        assert!(!is_newer("latest", "1.0"));
    }

    #[test]
    fn prereleases() {
        assert!(Version::parse("1.0.0-alpha").unwrap().is_prerelease());
        assert!(Version::parse("3.0.0a2").unwrap().is_prerelease());
        assert!(Version::parse("1.0.dev3").unwrap().is_prerelease());
        assert!(!Version::parse("1.0.post2").unwrap().is_prerelease());
        assert!(!Version::parse("v2.0.0+incompatible").unwrap().is_prerelease());
        assert_eq!(newest_first(["1.0.0".into(), "2.0.0-rc.1".into(), "1.5.0".into(), "x".into()], false), ["1.5.0", "1.0.0"]);
    }
}
