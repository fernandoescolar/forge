//! The registries' public APIs, over Zed's HTTP client, cached for a while:
//!
//! - crates.io: versions from its sparse index (`index.crates.io`, yanked ones left out),
//!   search from its API.
//! - npm: the abbreviated package document and the search API of `registry.npmjs.org`.
//! - Go: the module proxy's version list (`proxy.golang.org/<module>/@v/list`), or
//!   `@latest` for modules with only pseudo-versions. It has no search.
//! - PyPI: the JSON API (`pypi.org/pypi/<name>/json`). It has no search either.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use futures::AsyncReadExt as _;
use http_client::{AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy, Request};
use serde_json::Value;

use crate::manifest::Ecosystem;
use crate::version;

const TTL: Duration = Duration::from_secs(30 * 60);

/// A package a search found.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub name: String,
    pub version: String,
    pub description: String,
}

/// One client for every registry, shared app-wide.
#[derive(Clone)]
pub struct Registry {
    http: Arc<dyn HttpClient>,
    cache: Arc<Mutex<HashMap<String, (Instant, Arc<Vec<u8>>)>>>,
}

impl Registry {
    pub fn new(http: Arc<dyn HttpClient>) -> Self {
        Self { http, cache: Default::default() }
    }

    /// Forgets what was fetched, so the next lookups see new releases.
    pub fn invalidate(&self) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    async fn get(&self, url: &str, accept: &str) -> Result<Arc<Vec<u8>>> {
        if let Some((at, body)) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(url)
            && at.elapsed() < TTL
        {
            return Ok(body.clone());
        }
        let request = Request::get(url).follow_redirects(RedirectPolicy::FollowAll).header("Accept", accept).body(AsyncBody::default())?;
        let mut response = self.http.send(request).await.with_context(|| format!("requesting {url}"))?;
        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).await.with_context(|| format!("reading {url}"))?;
        if !response.status().is_success() {
            bail!("{url} answered {}", response.status());
        }
        let body = Arc::new(body);
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(url.to_string(), (Instant::now(), body.clone()));
        Ok(body)
    }

    async fn json(&self, url: &str, accept: &str) -> Result<Value> {
        let body = self.get(url, accept).await?;
        serde_json::from_slice(&body).with_context(|| format!("invalid JSON from {url}"))
    }

    /// Every version the registry has of `name`, in no particular order.
    pub async fn versions(&self, ecosystem: Ecosystem, name: &str) -> Result<Vec<String>> {
        match ecosystem {
            Ecosystem::Cargo => {
                let body = self.get(&crates_index_url(name), "text/plain").await?;
                let text = String::from_utf8_lossy(&body);
                Ok(text
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter(|entry| !entry.get("yanked").and_then(Value::as_bool).unwrap_or(false))
                    .filter_map(|entry| entry.get("vers").and_then(Value::as_str).map(str::to_string))
                    .collect())
            }
            Ecosystem::Npm => {
                let document = self.json(&format!("https://registry.npmjs.org/{}", name.replace('/', "%2F")), "application/vnd.npm.install-v1+json").await?;
                Ok(document.get("versions").and_then(Value::as_object).map(|versions| versions.keys().cloned().collect()).unwrap_or_default())
            }
            Ecosystem::Go => {
                let module = go_escape(name);
                let list = self.get(&format!("https://proxy.golang.org/{module}/@v/list"), "text/plain").await?;
                let versions: Vec<String> = String::from_utf8_lossy(&list).lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
                if !versions.is_empty() {
                    return Ok(versions);
                }
                let latest = self.json(&format!("https://proxy.golang.org/{module}/@latest"), "application/json").await?;
                Ok(latest.get("Version").and_then(Value::as_str).map(str::to_string).into_iter().collect())
            }
            Ecosystem::Python => {
                let document = self.json(&format!("https://pypi.org/pypi/{name}/json"), "application/json").await?;
                let releases = document.get("releases").and_then(Value::as_object);
                Ok(releases
                    .map(|releases| {
                        releases
                            .iter()
                            // A release whose every file was yanked is gone.
                            .filter(|(_, files)| !files.as_array().is_some_and(|files| !files.is_empty() && files.iter().all(|f| f.get("yanked").and_then(Value::as_bool).unwrap_or(false))))
                            .map(|(version, _)| version.clone())
                            .collect()
                    })
                    .unwrap_or_default())
            }
        }
    }

    /// The versions of `name` newest first, without prereleases unless asked.
    pub async fn sorted_versions(&self, ecosystem: Ecosystem, name: &str, prerelease: bool) -> Vec<String> {
        match self.versions(ecosystem, name).await {
            Ok(versions) => version::newest_first(versions, prerelease),
            Err(error) => {
                log::warn!("{name}: {error:#}");
                Vec::new()
            }
        }
    }

    /// The newest version of `name`, without prereleases unless asked.
    pub async fn latest(&self, ecosystem: Ecosystem, name: &str, prerelease: bool) -> Option<String> {
        self.sorted_versions(ecosystem, name, prerelease).await.into_iter().next()
    }

    /// Packages whose name matches `query`, for registries that search (crates.io, npm).
    pub async fn search(&self, ecosystem: Ecosystem, query: &str) -> Vec<Found> {
        let query: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
        let result = match ecosystem {
            Ecosystem::Cargo => self.json(&format!("https://crates.io/api/v1/crates?q={query}&per_page=20"), "application/json").await.map(|json| {
                json.get("crates")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|c| Found {
                        name: field(c, "name"),
                        version: Some(field(c, "max_stable_version")).filter(|v| !v.is_empty()).unwrap_or_else(|| field(c, "newest_version")),
                        description: field(c, "description"),
                    })
                    .collect()
            }),
            Ecosystem::Npm => self.json(&format!("https://registry.npmjs.org/-/v1/search?text={query}&size=20"), "application/json").await.map(|json| {
                json.get("objects")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|o| o.get("package"))
                    .map(|p| Found { name: field(p, "name"), version: field(p, "version"), description: field(p, "description") })
                    .collect()
            }),
            Ecosystem::Go | Ecosystem::Python => Ok(Vec::new()),
        };
        result.unwrap_or_else(|error| {
            log::warn!("searching {}: {error:#}", ecosystem.registry_name());
            Vec::new()
        })
    }
}

fn field(value: &Value, name: &str) -> String {
    value.get(name).and_then(Value::as_str).unwrap_or_default().trim().to_string()
}

/// A crate's file in the sparse index: `se/rd/serde`, `3/s/syn`, `2/cc`, `1/a`.
pub fn crates_index_url(name: &str) -> String {
    let name = name.to_ascii_lowercase();
    let path = match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", &name[..1]),
        _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
    };
    format!("https://index.crates.io/{path}")
}

/// The module proxy's case escaping: `github.com/BurntSushi/toml` → `github.com/!burnt!sushi/toml`.
pub fn go_escape(module: &str) -> String {
    let mut escaped = String::with_capacity(module.len());
    for c in module.chars() {
        if c.is_ascii_uppercase() {
            escaped.push('!');
            escaped.push(c.to_ascii_lowercase());
        } else {
            escaped.push(c);
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::{FakeHttpClient, Response};

    fn registry() -> Registry {
        let http = FakeHttpClient::create(|request| async move {
            let url = request.uri().to_string();
            let body = match url.as_str() {
                "https://index.crates.io/se/rd/serde" => "{\"name\":\"serde\",\"vers\":\"1.0.0\",\"yanked\":false}\n{\"name\":\"serde\",\"vers\":\"1.0.203\",\"yanked\":false}\n{\"name\":\"serde\",\"vers\":\"1.0.204\",\"yanked\":true}\n{\"name\":\"serde\",\"vers\":\"2.0.0-rc.1\",\"yanked\":false}\n",
                "https://registry.npmjs.org/@scope%2Fpkg" => r#"{"dist-tags":{"latest":"1.4.0"},"versions":{"1.3.0":{},"1.4.0":{},"2.0.0-beta.1":{}}}"#,
                "https://proxy.golang.org/github.com/!burnt!sushi/toml/@v/list" => "v1.3.2\nv1.4.0\n",
                "https://pypi.org/pypi/requests/json" => r#"{"info":{"version":"2.32.3"},"releases":{"2.31.0":[{"yanked":false}],"2.32.0":[{"yanked":true}],"2.32.3":[{"yanked":false}]}}"#,
                "https://crates.io/api/v1/crates?q=ser&per_page=20" => r#"{"crates":[{"name":"serde","max_stable_version":"1.0.203","newest_version":"2.0.0-rc.1","description":"A framework "}]}"#,
                _ => return Ok(Response::builder().status(404).body(AsyncBody::default()).unwrap()),
            };
            Ok(Response::builder().status(200).body(AsyncBody::from(body.to_string())).unwrap())
        });
        Registry::new(http)
    }

    #[test]
    fn looks_versions_up_in_each_registry() {
        let registry = registry();
        futures::executor::block_on(async {
            assert_eq!(registry.latest(Ecosystem::Cargo, "serde", false).await.as_deref(), Some("1.0.203"));
            assert_eq!(registry.latest(Ecosystem::Cargo, "serde", true).await.as_deref(), Some("2.0.0-rc.1"));
            assert_eq!(registry.latest(Ecosystem::Npm, "@scope/pkg", false).await.as_deref(), Some("1.4.0"));
            assert_eq!(registry.latest(Ecosystem::Go, "github.com/BurntSushi/toml", false).await.as_deref(), Some("v1.4.0"));
            assert_eq!(registry.sorted_versions(Ecosystem::Python, "requests", false).await, ["2.32.3", "2.31.0"]);
            assert_eq!(registry.latest(Ecosystem::Python, "missing", false).await, None);
            assert_eq!(registry.search(Ecosystem::Cargo, "ser").await, [Found { name: "serde".into(), version: "1.0.203".into(), description: "A framework".into() }]);
            assert!(registry.search(Ecosystem::Go, "x").await.is_empty());
        });
    }

    #[test]
    fn index_paths() {
        assert_eq!(crates_index_url("a"), "https://index.crates.io/1/a");
        assert_eq!(crates_index_url("cc"), "https://index.crates.io/2/cc");
        assert_eq!(crates_index_url("Syn"), "https://index.crates.io/3/s/syn");
    }
}
