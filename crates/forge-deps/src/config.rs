//! `<config>/dependencies.json`: the settings of the dependency hints and completions, on
//! the Settings tab's Dependencies page.

use gpui::{App, Global};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, schemars::JsonSchema)]
#[serde(default, rename_all = "camelCase")]
pub struct DependenciesConfig {
    /// Show, after each dependency in a manifest, whether a newer version exists.
    pub version_hints: bool,
    /// Complete package names and versions in manifests.
    pub completions: bool,
    /// Offer prereleases (`2.0.0-rc.1`) as updates.
    pub include_prerelease: bool,
}

impl Default for DependenciesConfig {
    fn default() -> Self {
        Self { version_hints: true, completions: true, include_prerelease: false }
    }
}

impl Global for DependenciesConfig {}

const FILE: &str = "dependencies.json";

fn load() -> DependenciesConfig {
    let path = paths::config_dir().join(FILE);
    let Ok(text) = std::fs::read_to_string(&path) else { return DependenciesConfig::default() };
    serde_json::from_str(&text).unwrap_or_else(|error| {
        log::error!("invalid {}: {error}", path.display());
        DependenciesConfig::default()
    })
}

pub fn get(cx: &App) -> DependenciesConfig {
    cx.try_global::<DependenciesConfig>().cloned().unwrap_or_default()
}

pub fn init(cx: &mut App) {
    use forge_ui::settings_registry::{SettingChanged, SettingsFile, SettingsPage, SettingsRegistry};
    cx.set_global(load());
    let file = SettingsFile::Config(FILE.into());
    let page = SettingsPage {
        id: "dependencies".into(),
        title: "Dependencies".into(),
        file: file.clone(),
        schema: serde_json::to_value(schemars::schema_for!(DependenciesConfig)).unwrap_or_default(),
        keys: None,
        defaults: serde_json::to_value(DependenciesConfig::default()).unwrap_or_default(),
        order: 25,
        actions: vec![],
        project_keys: None,
    };
    let registry = SettingsRegistry::global(cx);
    registry.update(cx, |registry, cx| registry.register(page, cx));
    cx.subscribe(&registry, move |_, event: &SettingChanged, cx| {
        if event.file == file {
            cx.set_global(load());
        }
    })
    .detach();
}
