//! Run environments: what Run and Debug add to a target's process, from the project's
//! `.forge/run.json` (shared) and `.forge/run.user.json` (yours, over it):
//!
//! ```jsonc
//! {
//!   "default": "dev",
//!   "environments": {
//!     "dev":     { "envFile": ".env", "env": { "ASPNETCORE_ENVIRONMENT": "Development" } },
//!     "staging": { "envFile": [".env", ".env.staging"], "env": { "API_KEY": "${secret:STAGING_API_KEY}" } }
//!   },
//!   "targets": {
//!     "Api · https": { "env": { "LOG_LEVEL": "Debug" }, "args": ["--seed"] }
//!   }
//! }
//! ```
//!
//! The environment chosen in the title bar's run menu applies to every target; a target's
//! own entry (by its name in that menu) applies on top, in any environment, and may have
//! per-environment parts under `"environments"`. Values may use `${env:NAME}` (Forge's
//! environment) and `${secret:NAME}` (a secret kept in the system keychain, never in a file).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};
use serde::Deserialize;

use crate::targets::{Kind, RunTarget};

pub const FILE: &str = ".forge/run.json";
pub const USER_FILE: &str = ".forge/run.user.json";

/// What `Edit Run Environments…` creates when the project has none.
pub const TEMPLATE: &str = r#"{
  // Run environments: pick one in the title bar's run menu. Run and Debug add its
  // variables (and its .env files', relative to the project) to the target's process.
  // ${secret:NAME} is read from the system keychain (Run › Set Run Secret…), ${env:NAME}
  // from Forge's own environment. Your own overrides go in .forge/run.user.json.
  "default": "dev",
  "environments": {
    "dev": {
      "envFile": ".env",
      "env": {}
    }
  },
  // Per target, by its name in the run menu, in every environment (and per environment
  // under "environments"): variables, .env files and program arguments.
  "targets": {}
}
"#;

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Files {
    #[default]
    None,
    One(String),
    Many(Vec<String>),
}

impl Files {
    fn iter(&self) -> impl Iterator<Item = &String> {
        let slice: &[String] = match self {
            Files::None => &[],
            Files::One(one) => std::slice::from_ref(one),
            Files::Many(many) => many,
        };
        slice.iter()
    }
}

/// Variables, `.env` files and arguments.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Layer {
    pub env_file: Files,
    pub env: BTreeMap<String, String>,
    pub args: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct TargetLayer {
    #[serde(flatten)]
    pub layer: Layer,
    /// Per environment, over the target's own layer.
    pub environments: BTreeMap<String, Layer>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct RunFile {
    pub default: Option<String>,
    /// In file order (`preserve_order`), the order the run menu lists them in.
    pub environments: serde_json_lenient::Map<String, serde_json_lenient::Value>,
    pub targets: BTreeMap<String, TargetLayer>,
}

/// The project's run settings: the shared file, then the user's.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunConfig {
    pub root: PathBuf,
    files: Vec<RunFile>,
}

impl RunConfig {
    /// Reads `root`'s run files. Neither existing is fine (no environments); a file that
    /// doesn't parse is an error.
    pub fn load(root: &Path) -> Result<Self> {
        let mut files = Vec::new();
        for name in [FILE, USER_FILE] {
            let path = root.join(name);
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            if text.trim().is_empty() {
                continue;
            }
            files.push(serde_json_lenient::from_str::<RunFile>(&text).with_context(|| format!("{name} doesn't parse"))?);
        }
        Ok(Self { root: root.to_path_buf(), files })
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The environments, in file order (the shared file's first).
    pub fn environments(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for file in &self.files {
            for name in file.environments.keys() {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
        names
    }

    /// The environment used until one is chosen: the files' `default`.
    pub fn default_environment(&self) -> Option<String> {
        self.files.iter().rev().find_map(|f| f.default.clone()).filter(|d| self.environments().contains(d))
    }

    fn environment_layers(&self, name: &str) -> Result<Vec<Layer>> {
        self.files
            .iter()
            .filter_map(|f| f.environments.get(name))
            .map(|value| serde_json_lenient::from_value::<Layer>(value.clone()).with_context(|| format!("environment “{name}” doesn't parse")))
            .collect()
    }

    /// What the run of `target` gets in `environment`, before `${…}` are filled in.
    pub fn layers(&self, environment: Option<&str>, target: &RunTarget) -> Result<Vec<Layer>> {
        let mut layers = Vec::new();
        if let Some(name) = environment {
            let found = self.environment_layers(name)?;
            if found.is_empty() {
                return Err(anyhow!("There is no run environment “{name}” in {FILE} any more."));
            }
            layers.extend(found);
        }
        for file in &self.files {
            if let Some(own) = file.targets.get(&target.name) {
                layers.push(own.layer.clone());
                if let Some(per_env) = environment.and_then(|e| own.environments.get(e)) {
                    layers.push(per_env.clone());
                }
            }
        }
        Ok(layers)
    }

    /// The variables and arguments for `target` in `environment`, with `.env` files read
    /// and `${secret:…}` left to fill in (see [`Prepared::secrets`]).
    pub fn prepare(&self, environment: Option<&str>, target: &RunTarget) -> Result<Prepared> {
        let mut prepared = Prepared::default();
        for layer in self.layers(environment, target)? {
            for file in layer.env_file.iter() {
                let path = self.root.join(file);
                let text = std::fs::read_to_string(&path).with_context(|| format!("can't read {file} (in the run environment)"))?;
                for (name, value) in parse_dotenv(&text) {
                    prepared.set(name, value);
                }
            }
            for (name, value) in layer.env {
                prepared.set(name, value);
            }
            prepared.args.extend(layer.args);
        }
        Ok(prepared)
    }
}

/// A run's variables (in the order set, later ones replacing earlier) and arguments.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prepared {
    pub env: Vec<(String, String)>,
    pub args: Vec<String>,
}

impl Prepared {
    fn set(&mut self, name: String, value: String) {
        self.env.retain(|(n, _)| *n != name);
        self.env.push((name, value));
    }

    /// The secrets its values use, by name.
    pub fn secrets(&self) -> Vec<String> {
        let mut names = Vec::new();
        for text in self.env.iter().map(|(_, v)| v).chain(&self.args) {
            for (kind, name) in references(text) {
                if kind == "secret" && !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names
    }

    /// Fills in `${env:…}` (from `process_env`) and `${secret:…}` (from `secrets`); a secret
    /// that isn't set is an error that names it.
    pub fn resolve(mut self, secrets: &BTreeMap<String, String>, process_env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let fill = |text: &str| -> Result<String> {
            let mut out = String::new();
            let mut rest = text;
            while let Some(start) = rest.find("${") {
                out.push_str(&rest[..start]);
                let after = &rest[start + 2..];
                let Some(end) = after.find('}') else {
                    out.push_str(&rest[start..]);
                    rest = "";
                    break;
                };
                let inner = &after[..end];
                match inner.split_once(':') {
                    Some(("secret", name)) => out.push_str(secrets.get(name).ok_or_else(|| anyhow!("The run secret “{name}” isn't set on this machine: Run › Set Run Secret…"))?),
                    Some(("env", name)) => out.push_str(&process_env(name).unwrap_or_default()),
                    _ => out.push_str(&rest[start..start + 3 + end]),
                }
                rest = &after[end + 1..];
            }
            out.push_str(rest);
            Ok(out)
        };
        for (_, value) in &mut self.env {
            *value = fill(value)?;
        }
        for arg in &mut self.args {
            *arg = fill(arg)?;
        }
        Ok(self)
    }

    /// `template` with the variables added and the arguments passed to the program (after
    /// what separates them from the tool's own: `dotnet run … -- args`).
    pub fn apply(&self, template: &mut task::TaskTemplate, kind: Kind) {
        template.env.extend(self.env.iter().cloned());
        if self.args.is_empty() {
            return;
        }
        let separated = matches!(kind, Kind::DotnetApp | Kind::Aspire | Kind::Cargo | Kind::Node);
        if separated && !template.args.iter().any(|a| a == "--") {
            template.args.push("--".into());
        }
        template.args.extend(self.args.iter().map(|a| quote_arg(a)));
    }
}

/// Task arguments are joined into a shell command line: quote what the shell would split.
fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c)) {
        arg.to_string()
    } else {
        format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// The `${kind:name}` references in `text`.
fn references(text: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else { break };
        if let Some((kind, name)) = after[..end].split_once(':') {
            found.push((kind.to_string(), name.to_string()));
        }
        rest = &after[end + 1..];
    }
    found
}

/// The variables of a `.env` file: `NAME=value` lines (`export` allowed), values bare,
/// 'single-quoted' (as is) or "double-quoted" (with `\n`, `\"` escapes), `#` comments.
pub fn parse_dotenv(text: &str) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else { continue };
        let name = name.trim();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
            continue;
        }
        let value = value.trim_start();
        let value = if let Some(body) = value.strip_prefix('"') {
            // A double-quoted value may go on over several lines.
            let mut body = body.to_string();
            while !closes(&body) {
                match lines.next() {
                    Some(next) => {
                        body.push('\n');
                        body.push_str(next);
                    }
                    None => break,
                }
            }
            let end = closing_quote(&body).unwrap_or(body.len());
            unescape(&body[..end])
        } else if let Some(body) = value.strip_prefix('\'') {
            body.split('\'').next().unwrap_or_default().to_string()
        } else {
            // A bare value ends at a comment.
            value.split(" #").next().unwrap_or_default().trim_end().to_string()
        };
        vars.push((name.to_string(), value));
    }
    vars
}

fn closing_quote(body: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in body.char_indices() {
        match c {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => return Some(i),
            _ => escaped = false,
        }
    }
    None
}

fn closes(body: &str) -> bool {
    closing_quote(body).is_some()
}

fn unescape(body: &str) -> String {
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// The keychain entry of a run secret: per project, so two projects' `API_KEY` differ.
pub fn secret_url(root: &Path, name: &str) -> String {
    format!("forge-run-secret://{}/{name}", root.to_string_lossy().trim_start_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(kind: Kind, name: &str) -> RunTarget {
        RunTarget { kind, name: name.into(), manifest: "/p/x".into(), dir: "/p".into(), frameworks: Vec::new(), program: None, entry: None }
    }

    #[test]
    fn reads_dotenv_files() {
        let text = "# comment\nexport A=1\nB = two words # trailing\nC='single $x'\nD=\"line\\nnext \\\"q\\\"\"\nE=\"multi\nline\"\n bad line\nF=\n";
        assert_eq!(
            parse_dotenv(text),
            [
                ("A".to_string(), "1".to_string()),
                ("B".into(), "two words".into()),
                ("C".into(), "single $x".into()),
                ("D".into(), "line\nnext \"q\"".into()),
                ("E".into(), "multi\nline".into()),
                ("F".into(), String::new()),
            ]
        );
    }

    #[test]
    fn layers_environment_target_and_user_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".forge")).unwrap();
        std::fs::write(root.path().join(".env"), "A=from-dotenv\nB=from-dotenv\n").unwrap();
        std::fs::write(
            root.path().join(FILE),
            r#"{
              // comments are fine
              "default": "dev",
              "environments": {
                "staging": { "env": { "A": "staging", "KEY": "${secret:STAGING_KEY}" } },
                "dev": { "envFile": ".env", "env": { "B": "dev" } },
              },
              "targets": {
                "api": { "env": { "C": "api" }, "args": ["--seed", "two words"], "environments": { "staging": { "env": { "C": "api-staging" } } } }
              }
            }"#,
        )
        .unwrap();
        std::fs::write(root.path().join(USER_FILE), r#"{ "default": "staging", "environments": { "mine": {} } }"#).unwrap();
        let config = RunConfig::load(root.path()).unwrap();
        assert_eq!(config.environments(), ["staging", "dev", "mine"], "in file order");
        assert_eq!(config.default_environment().as_deref(), Some("staging"), "the user's default wins");

        let api = target(Kind::Cargo, "api");
        let dev = config.prepare(Some("dev"), &api).unwrap();
        assert_eq!(dev.env, [("A".to_string(), "from-dotenv".to_string()), ("B".into(), "dev".into()), ("C".into(), "api".into())]);
        assert!(dev.secrets().is_empty());

        let staging = config.prepare(Some("staging"), &api).unwrap();
        assert_eq!(staging.secrets(), ["STAGING_KEY"]);
        let missing = staging.clone().resolve(&BTreeMap::new(), |_| None).unwrap_err();
        assert!(missing.to_string().contains("STAGING_KEY"), "{missing}");
        let resolved = staging.resolve(&BTreeMap::from([("STAGING_KEY".to_string(), "s3cret".to_string())]), |_| None).unwrap();
        assert!(resolved.env.contains(&("KEY".into(), "s3cret".into())));
        assert!(resolved.env.contains(&("C".into(), "api-staging".into())), "the target's per-environment part");

        let mut task = api.task();
        resolved.apply(&mut task, Kind::Cargo);
        assert_eq!(task.args, ["run", "--package", "api", "--", "--seed", "\"two words\""]);
        assert_eq!(task.env.get("KEY").map(String::as_str), Some("s3cret"));

        let other = config.prepare(None, &target(Kind::Go, "other")).unwrap();
        assert_eq!(other, Prepared::default(), "nothing without an environment or an entry");
        assert!(config.prepare(Some("gone"), &api).is_err());
    }

    #[test]
    fn fills_in_references() {
        let prepared = Prepared { env: vec![("P".into(), "${env:HOME_X}/bin:${unknown}".into())], args: vec![] };
        let resolved = prepared.resolve(&BTreeMap::new(), |name| (name == "HOME_X").then(|| "/home/me".to_string())).unwrap();
        assert_eq!(resolved.env[0].1, "/home/me/bin:${unknown}");
        assert_eq!(secret_url(Path::new("/p/shop"), "KEY"), "forge-run-secret://p/shop/KEY");
    }

    #[test]
    fn no_files_no_environments() {
        let root = tempfile::tempdir().unwrap();
        let config = RunConfig::load(root.path()).unwrap();
        assert!(config.is_empty());
        assert!(config.environments().is_empty());
        std::fs::create_dir_all(root.path().join(".forge")).unwrap();
        std::fs::write(root.path().join(FILE), "{ nope").unwrap();
        assert!(RunConfig::load(root.path()).is_err());
    }
}
