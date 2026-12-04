//! The extension registry: a static `index.json`, kept in a GitHub repository
//! (`fernandoescolar/forge-extensions` unless Forge was built with `FORGE_EXTENSIONS_INDEX`,
//! or the `extensions.registry` setting names another), that lists each extension with its
//! versions and, for each version, its packages: where to download them, their SHA-256 and
//! the platforms whose sidecars they bring.
//!
//! ```json
//! { "version": 1, "extensions": [ { "id": "db-explorer", "displayName": "Database Explorer",
//!     "description": "…", "author": "…", "repository": "https://github.com/…",
//!     "versions": [ { "version": "1.2.0", "engine": "^0.2.0",
//!       "packages": [ { "platforms": ["linux-x64"], "url": "https://…/db-explorer-1.2.0.forgeext",
//!                       "sha256": "…", "size": 1234 } ] } ] } ] }
//! ```
//!
//! A package without `platforms` works everywhere (it has no sidecars). Nothing here needs
//! GPUI: installing is [`crate::install::install_from_registry`].

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use futures::AsyncReadExt as _;
use http_client::{AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy, Request};
use serde::{Deserialize, Serialize};

use crate::package::PackageInfo;

/// The index Forge reads when the `extensions.registry` setting doesn't name another.
pub const DEFAULT_INDEX: &str = match option_env!("FORGE_EXTENSIONS_INDEX") {
    Some(url) => url,
    None => "https://raw.githubusercontent.com/fernandoescolar/forge-extensions/main/index.json",
};

/// The `index.json` format this Forge reads.
pub const INDEX_FORMAT: u32 = 1;

/// The file in an installed extension's folder that says where it came from.
pub const SOURCE_FILE: &str = ".forge-source.json";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Index {
    pub version: u32,
    #[serde(default)]
    pub extensions: Vec<Entry>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub readme: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub versions: Vec<Version>,
}

impl Entry {
    pub fn name(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.id)
    }

    /// Whether `query` (lower case) is in its id, name, description, author or categories.
    pub fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || [Some(self.id.as_str()), self.display_name.as_deref(), self.description.as_deref(), self.author.as_deref()].into_iter().flatten().chain(self.categories.iter().map(String::as_str)).any(|s| s.to_lowercase().contains(query))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Version {
    pub version: String,
    /// The extension API versions it works with (its `engines.forge`).
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub published: Option<String>,
    #[serde(default)]
    pub packages: Vec<Package>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Package {
    /// The platforms its sidecars are built for; `None`: it works everywhere.
    #[serde(default)]
    pub platforms: Option<Vec<String>>,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: Option<u64>,
}

impl Package {
    pub fn supports(&self, platform: &str) -> bool {
        self.platforms.as_ref().is_none_or(|p| p.iter().any(|p| p == platform))
    }

    /// It brings native programs (sidecars).
    pub fn has_sidecars(&self) -> bool {
        self.platforms.is_some()
    }
}

/// A version of an extension and its package for this machine.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub id: String,
    pub version: Version,
    pub package: Package,
}

pub fn parse_index(text: &str) -> Result<Index> {
    let index: Index = serde_json::from_str(text).context("the extension registry's index is not valid")?;
    if index.version > INDEX_FORMAT {
        bail!("the extension registry uses a newer index format ({}); update Forge to read it", index.version);
    }
    Ok(index)
}

/// Orders versions as semver does; ones that aren't semver after those that are, by text.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let parse = |v: &str| semver::Version::parse(v.trim().trim_start_matches('v')).ok();
    match (parse(a), parse(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => a.cmp(b),
    }
}

fn is_prerelease(version: &str) -> bool {
    semver::Version::parse(version.trim_start_matches('v')).is_ok_and(|v| !v.pre.is_empty())
}

/// The versions of `entry` this Forge (extension API `api`) can install on `platform`,
/// newest first; pre-releases only with `prerelease`.
pub fn installable(entry: &Entry, api: &str, platform: &str, prerelease: bool) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = entry
        .versions
        .iter()
        .filter(|v| prerelease || !is_prerelease(&v.version))
        .filter(|v| v.engine.as_deref().is_none_or(|range| crate::compat::check(range, api).is_ok()))
        .filter_map(|v| v.packages.iter().find(|p| p.supports(platform)).map(|p| Candidate { id: entry.id.clone(), version: v.clone(), package: p.clone() }))
        .collect();
    found.sort_by(|a, b| compare_versions(&b.version.version, &a.version.version));
    found
}

/// The version of `entry` to install: the newest this Forge can run on this platform. When
/// there is none, says why.
pub fn best(entry: &Entry, api: &str, platform: &str, prerelease: bool) -> Result<Candidate, String> {
    if let Some(candidate) = installable(entry, api, platform, prerelease).into_iter().next() {
        return Ok(candidate);
    }
    let newest = entry.versions.iter().filter(|v| prerelease || !is_prerelease(&v.version)).max_by(|a, b| compare_versions(&a.version, &b.version));
    Err(match newest {
        None => "no version is published".into(),
        Some(v) if !v.packages.iter().any(|p| p.supports(platform)) => format!("not available for {platform}"),
        Some(v) => match v.engine.as_deref().map(|range| crate::compat::check(range, api)) {
            Some(Err(e)) => format!("{e:#}"),
            _ => "no version works with this Forge".into(),
        },
    })
}

/// The update to offer for `entry` when version `installed` is installed: a newer version
/// this Forge can run. Pre-releases only for an installed pre-release.
pub fn update(entry: &Entry, installed: Option<&str>, api: &str, platform: &str) -> Option<Candidate> {
    let prerelease = installed.is_some_and(is_prerelease);
    let candidate = best(entry, api, platform, prerelease).ok()?;
    match installed {
        Some(installed) => (compare_versions(&candidate.version.version, installed) == Ordering::Greater).then_some(candidate),
        None => None,
    }
}

/// Checks a download against what the index says of it.
pub fn verify(data: &[u8], package: &Package) -> Result<()> {
    if let Some(size) = package.size {
        anyhow::ensure!(data.len() as u64 == size, "the download has {} bytes, and the registry says {size}", data.len());
    }
    let digest = sha256_hex(data);
    anyhow::ensure!(digest.eq_ignore_ascii_case(package.sha256.trim()), "the download's SHA-256 is {digest}, and the registry says {}", package.sha256);
    Ok(())
}

/// Checks an unpacked package is the extension and version the registry offered.
pub fn check_unpacked(info: &PackageInfo, candidate: &Candidate) -> Result<()> {
    anyhow::ensure!(info.name == candidate.id, "the package holds `{}`, not `{}`", info.name, candidate.id);
    anyhow::ensure!(
        info.version.as_deref() == Some(candidate.version.version.as_str()),
        "the package is version {}, not {}",
        info.version.as_deref().unwrap_or("(none)"),
        candidate.version.version
    );
    Ok(())
}

pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// The index to read: the `extensions.registry` setting, else [`DEFAULT_INDEX`].
pub fn index_url() -> String {
    let stored = forge_ui::settings_registry::SettingsFile::Config(crate::host::SETTINGS_FILE.into()).read();
    stored.get("extensions.registry").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_INDEX).to_string()
}

/// Where the last index read is kept, to show while offline and to ask only for changes.
pub fn cache_path() -> PathBuf {
    paths::data_dir().join("extensions").join(".registry-cache.json")
}

#[derive(Deserialize, Serialize)]
struct Cached {
    url: String,
    etag: Option<String>,
    body: String,
}

/// An index, and whether it is a saved copy because the registry couldn't be reached.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub index: Arc<Index>,
    pub offline: Option<String>,
}

/// Reads the index at `url` (or a local path), asking only for changes since the copy in
/// `cache`, and falls back to that copy when the registry can't be reached.
pub async fn fetch_index(client: &Arc<dyn HttpClient>, url: &str, cache: &Path) -> Result<Fetched> {
    let cached: Option<Cached> = std::fs::read_to_string(cache).ok().and_then(|t| serde_json::from_str(&t).ok()).filter(|c: &Cached| c.url == url);
    if !is_remote(url) {
        let text = std::fs::read_to_string(local_path(url)).with_context(|| format!("cannot read {url}"))?;
        return Ok(Fetched { index: Arc::new(parse_index(&text)?), offline: None });
    }
    let result = async {
        let mut request = Request::get(url).follow_redirects(RedirectPolicy::FollowAll).header("Accept", "application/json");
        if let Some(etag) = cached.as_ref().and_then(|c| c.etag.as_deref()) {
            request = request.header("If-None-Match", etag);
        }
        let mut response = client.send(request.body(AsyncBody::default())?).await.with_context(|| format!("requesting {url}"))?;
        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).await.with_context(|| format!("reading {url}"))?;
        if response.status().as_u16() == 304 {
            return Ok(None);
        }
        if !response.status().is_success() {
            bail!("{url} answered {}", response.status());
        }
        let etag = response.headers().get("etag").and_then(|v| v.to_str().ok()).map(str::to_string);
        Ok(Some((String::from_utf8(body).context("the index is not UTF-8")?, etag)))
    }
    .await;
    match result {
        Ok(None) => {
            let cached = cached.context("the registry said nothing changed, and there is no saved index")?;
            Ok(Fetched { index: Arc::new(parse_index(&cached.body)?), offline: None })
        }
        Ok(Some((body, etag))) => {
            let index = parse_index(&body)?;
            if let Some(parent) = cache.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            if let Ok(json) = serde_json::to_string(&Cached { url: url.to_string(), etag, body }) {
                std::fs::write(cache, json).ok();
            }
            Ok(Fetched { index: Arc::new(index), offline: None })
        }
        Err(e) => match cached {
            Some(cached) => Ok(Fetched { index: Arc::new(parse_index(&cached.body)?), offline: Some(format!("{e:#}")) }),
            None => Err(e),
        },
    }
}

/// Downloads `package` (a URL or a local path) and checks it against the index.
pub async fn download(client: &Arc<dyn HttpClient>, package: &Package) -> Result<Vec<u8>> {
    let data = if is_remote(&package.url) {
        let request = Request::get(package.url.as_str()).follow_redirects(RedirectPolicy::FollowAll).body(AsyncBody::default())?;
        let mut response = client.send(request).await.with_context(|| format!("downloading {}", package.url))?;
        let mut data = Vec::new();
        response.body_mut().read_to_end(&mut data).await.with_context(|| format!("downloading {}", package.url))?;
        if !response.status().is_success() {
            bail!("{} answered {}", package.url, response.status());
        }
        data
    } else {
        std::fs::read(local_path(&package.url)).with_context(|| format!("cannot read {}", package.url))?
    };
    verify(&data, package)?;
    Ok(data)
}

/// Reads `url` as text (a README).
pub async fn fetch_text(client: &Arc<dyn HttpClient>, url: &str) -> Result<String> {
    if !is_remote(url) {
        return std::fs::read_to_string(local_path(url)).with_context(|| format!("cannot read {url}"));
    }
    let request = Request::get(url).follow_redirects(RedirectPolicy::FollowAll).body(AsyncBody::default())?;
    let mut response = client.send(request).await.with_context(|| format!("requesting {url}"))?;
    let mut body = String::new();
    response.body_mut().read_to_string(&mut body).await.with_context(|| format!("reading {url}"))?;
    if !response.status().is_success() {
        bail!("{url} answered {}", response.status());
    }
    Ok(body)
}

fn is_remote(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

fn local_path(url: &str) -> PathBuf {
    PathBuf::from(url.strip_prefix("file://").unwrap_or(url))
}

/// Where an installed extension came from.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    pub source: SourceKind,
    /// The index it was installed from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Seconds since the Unix epoch.
    pub installed_at: u64,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Registry,
    Package,
    Folder,
}

impl Source {
    pub fn new(source: SourceKind) -> Self {
        let installed_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        Self { source, registry: None, version: None, sha256: None, installed_at }
    }
}

pub fn read_source(extension_dir: &Path) -> Option<Source> {
    serde_json::from_str(&std::fs::read_to_string(extension_dir.join(SOURCE_FILE)).ok()?).ok()
}

pub fn write_source(extension_dir: &Path, source: &Source) -> Result<()> {
    let json = serde_json::to_string_pretty(source)?;
    std::fs::write(extension_dir.join(SOURCE_FILE), json).with_context(|| format!("cannot write {}", extension_dir.join(SOURCE_FILE).display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::{FakeHttpClient, Response};

    const INDEX: &str = r#"{ "version": 1, "extensions": [
        { "id": "db", "displayName": "Databases", "description": "SQL things", "author": "ana", "categories": ["data"],
          "versions": [
            { "version": "1.0.0", "engine": "^0.2.0", "packages": [ { "platforms": ["linux-x64", "darwin-arm64"], "url": "https://x/db-1.0.0.forgeext", "sha256": "aa" } ] },
            { "version": "1.1.0", "engine": "^0.2.0", "packages": [ { "platforms": ["darwin-arm64"], "url": "https://x/db-1.1.0-mac.forgeext", "sha256": "bb" },
                                                                   { "platforms": ["linux-x64"], "url": "https://x/db-1.1.0-linux.forgeext", "sha256": "cc" } ] },
            { "version": "2.0.0-beta.1", "engine": "^0.2.0", "packages": [ { "url": "https://x/db-2.0.0-beta.1.forgeext", "sha256": "dd" } ] },
            { "version": "3.0.0", "engine": "^0.3.0", "packages": [ { "url": "https://x/db-3.0.0.forgeext", "sha256": "ee" } ] }
          ] },
        { "id": "mac-only", "versions": [ { "version": "1.0.0", "packages": [ { "platforms": ["darwin-arm64"], "url": "https://x/m.forgeext", "sha256": "ff" } ] } ] },
        { "id": "future", "versions": [ { "version": "1.0.0", "engine": "^1.0.0", "packages": [ { "url": "https://x/f.forgeext", "sha256": "00" } ] } ] }
    ] }"#;

    #[test]
    fn picks_the_newest_version_this_forge_runs_here() {
        let index = parse_index(INDEX).unwrap();
        let db = &index.extensions[0];
        let best_db = best(db, "0.2.0", "linux-x64", false).unwrap();
        assert_eq!((best_db.version.version.as_str(), best_db.package.url.as_str()), ("1.1.0", "https://x/db-1.1.0-linux.forgeext"));
        assert_eq!(best(db, "0.2.0", "linux-x64", true).unwrap().version.version, "2.0.0-beta.1");
        assert_eq!(best(db, "0.3.1", "linux-x64", false).unwrap().version.version, "3.0.0");
        assert_eq!(installable(db, "0.2.0", "linux-x64", false).iter().map(|c| c.version.version.as_str()).collect::<Vec<_>>(), ["1.1.0", "1.0.0"]);
        assert_eq!(best(&index.extensions[1], "0.2.0", "linux-x64", false).unwrap_err(), "not available for linux-x64");
        assert!(best(&index.extensions[2], "0.2.0", "linux-x64", false).unwrap_err().contains("^1.0.0"));
        assert!(db.matches("sql") && db.matches("ana") && db.matches("data") && !db.matches("redis"));
        assert!(parse_index(r#"{"version":2}"#).unwrap_err().to_string().contains("newer index format"));
    }

    #[test]
    fn offers_updates_to_newer_versions_only() {
        let index = parse_index(INDEX).unwrap();
        let db = &index.extensions[0];
        assert_eq!(update(db, Some("1.0.0"), "0.2.0", "linux-x64").map(|c| c.version.version), Some("1.1.0".into()));
        assert_eq!(update(db, Some("1.1.0"), "0.2.0", "linux-x64"), None);
        assert_eq!(update(db, Some("1.2.0"), "0.2.0", "linux-x64"), None, "a newer local copy isn't downgraded");
        assert_eq!(update(db, Some("2.0.0-alpha.1"), "0.2.0", "linux-x64").map(|c| c.version.version), Some("2.0.0-beta.1".into()), "pre-releases for pre-releases");
        assert_eq!(compare_versions("1.10.0", "1.9.0"), Ordering::Greater);
    }

    #[test]
    fn checks_downloads_and_packages() {
        let package = Package { platforms: None, url: "x".into(), sha256: sha256_hex(b"zip"), size: Some(3) };
        assert!(verify(b"zip", &package).is_ok());
        assert!(verify(b"zap", &package).unwrap_err().to_string().contains("SHA-256"));
        assert!(verify(b"zipp", &package).unwrap_err().to_string().contains("bytes"));

        let candidate = Candidate { id: "db".into(), version: Version { version: "1.0.0".into(), engine: None, published: None, packages: vec![] }, package };
        let info = |name: &str, version: &str| PackageInfo { name: name.into(), version: Some(version.into()), sidecars: vec![], platforms: vec![] };
        assert!(check_unpacked(&info("db", "1.0.0"), &candidate).is_ok());
        assert!(check_unpacked(&info("evil", "1.0.0"), &candidate).is_err());
        assert!(check_unpacked(&info("db", "0.9.0"), &candidate).is_err());
    }

    #[test]
    fn fetches_the_index_and_keeps_a_copy_for_offline_use() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache.json");
        let (requests, online) = (Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new())), Arc::new(std::sync::atomic::AtomicBool::new(true)));
        let client = {
            let (requests, online) = (requests.clone(), online.clone());
            FakeHttpClient::create(move |request| {
                let (requests, online) = (requests.clone(), online.clone());
                async move {
                    let etag = request.headers().get("if-none-match").map(|v| v.to_str().unwrap().to_string());
                    requests.lock().unwrap().push(etag.clone());
                    if !online.load(std::sync::atomic::Ordering::SeqCst) {
                        anyhow::bail!("offline");
                    }
                    if etag.as_deref() == Some("\"v1\"") {
                        return Ok(Response::builder().status(304).body(AsyncBody::default()).unwrap());
                    }
                    Ok(Response::builder().status(200).header("ETag", "\"v1\"").body(AsyncBody::from(INDEX.to_string())).unwrap())
                }
            })
        };
        futures::executor::block_on(async {
            let first = fetch_index(&client, "https://r/index.json", &cache).await.unwrap();
            assert_eq!(first.index.extensions.len(), 3);
            let second = fetch_index(&client, "https://r/index.json", &cache).await.unwrap();
            assert_eq!((second.index.extensions.len(), second.offline), (3, None));
            online.store(false, std::sync::atomic::Ordering::SeqCst);
            let offline = fetch_index(&client, "https://r/index.json", &cache).await.unwrap();
            assert!(offline.offline.is_some_and(|e| e.contains("offline")));
            assert!(fetch_index(&client, "https://other/index.json", &cache).await.is_err(), "another registry's copy isn't used");
        });
        assert_eq!(requests.lock().unwrap()[..2], [None, Some("\"v1\"".to_string())]);
    }

    #[test]
    fn remembers_where_an_extension_came_from() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_source(tmp.path()), None);
        let mut source = Source::new(SourceKind::Registry);
        source.version = Some("1.0.0".into());
        write_source(tmp.path(), &source).unwrap();
        assert_eq!(read_source(tmp.path()), Some(source));
    }
}
