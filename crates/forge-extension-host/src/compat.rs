//! Which extensions this Forge can run: an extension says which versions of the extension
//! API (`@forge-ide/api`) it works with in its `package.json`, as a semver range:
//! `"engines": { "forge": "^0.2.0" }`. One that doesn't say is assumed to work.

use anyhow::{Context as _, Result, bail};

/// The version of `@forge-ide/api` this Forge provides (packages/forge-api/package.json).
pub const API_VERSION: &str = env!("FORGE_API_VERSION");

/// Fails, saying why, when `range` (an `engines.forge` value) doesn't include `api`.
pub fn check(range: &str, api: &str) -> Result<()> {
    let wanted = semver::VersionReq::parse(range.trim()).with_context(|| format!("engines.forge `{range}` is not a version range"))?;
    let api_version = semver::Version::parse(api).with_context(|| format!("`{api}` is not a version"))?;
    if !wanted.matches(&api_version) {
        bail!("needs Forge extension API {range}, and this Forge has {api}");
    }
    Ok(())
}

/// Whether an extension declaring `engine` runs in this Forge (and why not).
pub fn compatible(engine: Option<&str>) -> Result<()> {
    match engine {
        Some(range) => check(range, API_VERSION),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_ranges_against_the_api_version() {
        assert!(check("^0.2.0", "0.2.5").is_ok());
        assert!(check(">=0.1, <0.4", "0.3.0").is_ok());
        let error = check("^0.3.0", "0.2.0").unwrap_err().to_string();
        assert!(error.contains("^0.3.0") && error.contains("0.2.0"), "{error}");
        assert!(check("^0.1.0", "0.2.0").is_err(), "^0.x stays within 0.x");
        assert!(check("not a range", "0.2.0").is_err());
        assert!(compatible(None).is_ok());
        assert!(compatible(Some(&format!("^{API_VERSION}"))).is_ok());
    }
}
