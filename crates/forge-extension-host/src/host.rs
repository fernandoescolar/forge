//! Owns the JS runtime and every extension panel's UI tree, and serves `@forge-ide/api` calls.

use crate::{
    RUNTIME_JS,
    layout::ExtensionLayout,
    js::{FromJs, JsHost, ToJs},
    tree::Tree,
};
use anyhow::{Context as _, Result, anyhow, bail};
use futures::{StreamExt as _, channel::mpsc};
use gpui::{AnyWindowHandle, App, AppContext as _, Context, Entity, EventEmitter, Global, Subscription, WeakEntity};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

#[derive(Debug, Clone)]
pub struct PanelInfo {
    pub id: String,
    pub title: String,
    pub icon: String,
    /// The panel's root fills it (the extension scrolls what needs it) instead of scrolling.
    pub fill: bool,
    /// The extension that registered it.
    pub extension: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CommandInfo {
    pub id: String,
    pub title: String,
    /// The extension that registered it.
    pub extension: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LoadedExtension {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    pub version: Option<String>,
    pub description: Option<String>,
    /// It declares settings (a page in the Settings tab, `ext:<id>`).
    pub has_settings: bool,
    /// The themes and icon themes it added.
    pub themes: crate::themes::Registered,
}

/// Where a loaded extension comes from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Origin {
    /// Shipped with Forge (inside Forge.app, or in `share/forge/extensions`).
    Bundled,
    /// Installed into Forge's extensions folder (it can be uninstalled).
    Installed,
    /// Loaded from a development folder (`FORGE_EXTENSIONS_PATH`, this repo in debug builds).
    Development,
}

impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Origin::Bundled => "Included with Forge",
            Origin::Installed => "Installed",
            Origin::Development => "Development",
        }
    }
}

/// An extension that was found but doesn't run.
#[derive(Debug, Clone)]
pub struct InactiveExtension {
    pub info: LoadedExtension,
    pub reason: Inactive,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Inactive {
    /// It needs another version of the extension API (the message says which).
    Incompatible(String),
    /// The user turned it off (`extensions.disabled`).
    Disabled,
}

impl Inactive {
    pub fn label(&self) -> String {
        match self {
            Inactive::Incompatible(why) => format!("Incompatible: {why}"),
            Inactive::Disabled => "Disabled: it doesn't run until you enable it.".into(),
        }
    }
}

pub enum HostEvent {
    /// Panels, commands or the layout changed (observers are notified too).
    Changed,
    /// Extension panel `panel`'s tree changed: only its surface redraws, so observers
    /// aren't notified (an extension refreshing a panel every second redrew them all).
    Committed { panel: String },
    /// Extension panel `panel` should be the visible tab of its slot.
    Reveal { panel: String },
    /// A newly registered panel got extension slot `slot` to itself: the slot goes to the
    /// side the extension asked for (once; after that it stays where the user puts it).
    Placed { slot: usize, position: workspace::dock::DockPosition },
}

pub struct ExtensionHost {
    pub(crate) js: JsHost,
    pub panels: Vec<PanelInfo>,
    pub trees: HashMap<String, Tree>,
    pub commands: Vec<CommandInfo>,
    pub extensions: Vec<LoadedExtension>,
    /// Extensions found but not running, and why.
    pub inactive: Vec<InactiveExtension>,
    /// The ids of the extensions the user turned off (`extensions.disabled`).
    disabled: Vec<String>,
    pub errors: Vec<String>,
    /// The workspace extension calls act on (the most recently focused one).
    pub(crate) workspace: Option<(WeakEntity<Workspace>, AnyWindowHandle)>,
    /// Workspace calls made before any workspace window exists (e.g. during activation).
    deferred: Vec<(String, Value, u64)>,
    /// Which extension slot (dock panel) shows which extension panel.
    pub layout: ExtensionLayout,
    /// Declared extension settings and their defaults, by key.
    setting_defaults: HashMap<String, Value>,
    /// Events some extension listens to (`api::ACTIVE_FILE_CHANGED`, …); others aren't sent.
    pub(crate) listened: HashSet<String>,
    pub(crate) active_file: Option<PathBuf>,
    pub(crate) workspace_subscription: Option<Subscription>,
    pub(crate) editor_subscription: Option<Subscription>,
    /// Extension storage loaded so far, by key-value store key.
    pub(crate) storage: HashMap<String, serde_json::Map<String, Value>>,
    /// Decorations by file and key, shown again in editors that open the file later.
    pub(crate) decorations: HashMap<PathBuf, HashMap<String, crate::api::Decoration>>,
    /// Programs started with `process.spawn`, by id.
    pub(crate) processes: HashMap<u64, crate::process::Process>,
    /// Agents' calls to extension tools waiting for their answer.
    pub(crate) agent_calls: crate::agent_tools::PendingCalls,
    pub(crate) next_process: u64,
    /// Read-only editors opened with `workspace.openText`, by the id they were opened with.
    pub(crate) text_views: HashMap<String, WeakEntity<editor::Editor>>,
}

/// Where extension settings are stored: one object, keyed by setting (`notes.sortBy`).
pub const SETTINGS_FILE: &str = "extensions.json";

/// The setting (in [`SETTINGS_FILE`]) that lists the extensions the user turned off.
pub const DISABLED_SETTING: &str = "extensions.disabled";

/// The ids of the extensions the user turned off.
pub fn disabled_extensions() -> Vec<String> {
    let stored = forge_ui::settings_registry::SettingsFile::Config(SETTINGS_FILE.into()).read();
    stored.get(DISABLED_SETTING).and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect()
}

const LAYOUT_KEY: &str = "forge-extension-layout";

struct GlobalHost(Entity<ExtensionHost>);
impl Global for GlobalHost {}

impl EventEmitter<HostEvent> for ExtensionHost {}

impl ExtensionHost {
    pub fn global(cx: &App) -> Option<Entity<ExtensionHost>> {
        cx.try_global::<GlobalHost>().map(|g| g.0.clone())
    }

    /// Starts the runtime and loads every extension found in `dirs` (each a folder of
    /// extensions, or an extension folder itself).
    pub fn init(dirs: Vec<PathBuf>, cx: &mut App) -> Result<Entity<Self>> {
        let (out_tx, mut out_rx) = mpsc::unbounded();
        let js = JsHost::spawn(RUNTIME_JS.to_string(), out_tx)?;
        let layout = db::kvp::KeyValueStore::global(cx).read_kvp(LAYOUT_KEY).ok().flatten().map(|j| ExtensionLayout::from_json(&j)).unwrap_or_default();
        let host = cx.new(|_| Self {
            js: js.clone(),
            panels: vec![],
            trees: HashMap::new(),
            commands: vec![],
            extensions: vec![],
            inactive: vec![],
            disabled: if cfg!(test) { vec![] } else { disabled_extensions() },
            errors: vec![],
            workspace: None,
            deferred: vec![],
            layout,
            setting_defaults: HashMap::new(),
            listened: HashSet::new(),
            active_file: None,
            workspace_subscription: None,
            editor_subscription: None,
            storage: HashMap::new(),
            decorations: HashMap::new(),
            processes: HashMap::new(),
            next_process: 1,
            agent_calls: Default::default(),
            text_views: HashMap::new(),
        });
        cx.set_global(GlobalHost(host.clone()));
        // Agents' calls to extensions' tools run on the JS thread.
        let agent_calls = host.read(cx).agent_calls.clone();
        forge_ui::agent_tools::agent_tools().set_runner(std::sync::Arc::new(crate::agent_tools::JsToolRunner { js: js.clone(), pending: agent_calls, next: 1.into() }));

        let weak = host.downgrade();
        cx.spawn(async move |cx| {
            while let Some(msg) = out_rx.next().await {
                if weak.update(cx, |host, cx| host.handle(msg, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        let registry = forge_ui::settings_registry::SettingsRegistry::global(cx);
        let js_for_settings = js.clone();
        cx.subscribe(&registry, move |_, event: &forge_ui::settings_registry::SettingChanged, _| {
            if event.file == forge_ui::settings_registry::SettingsFile::Config(SETTINGS_FILE.into()) {
                if let Some(key) = event.path.first() {
                    let json = event.value.clone().unwrap_or(Value::Null).to_string();
                    js_for_settings.send(ToJs::SettingChanged { key: key.clone(), json });
                }
            }
        })
        .detach();

        for ext in discover(&dirs) {
            host.update(cx, |h, cx| h.load(ext, cx));
        }
        Ok(host)
    }

    /// Registers an extension's settings and themes, then evaluates and activates it (an
    /// extension that only brings themes has no code).
    pub(crate) fn load(&mut self, mut ext: Discovered, cx: &mut Context<Self>) {
        self.inactive.retain(|i| i.info.id != ext.info.id);
        if let Err(e) = crate::compat::compatible(ext.engine.as_deref()) {
            log::warn!("not loading extension {}: {e:#}", ext.info.id);
            self.inactive.push(InactiveExtension { info: ext.info, reason: Inactive::Incompatible(format!("{e:#}")) });
            cx.emit(HostEvent::Changed);
            cx.notify();
            return;
        }
        if self.disabled.contains(&ext.info.id) {
            log::info!("extension {} is disabled", ext.info.id);
            self.inactive.push(InactiveExtension { info: ext.info, reason: Inactive::Disabled });
            cx.emit(HostEvent::Changed);
            cx.notify();
            return;
        }
        if let Some(schema) = &ext.settings {
            self.register_settings(&ext.info, schema, cx);
        }
        if !ext.themes.is_empty() || !ext.icon_themes.is_empty() {
            let (registered, errors) = crate::themes::register(&ext.info.path, &ext.themes, &ext.icon_themes, cx);
            ext.info.themes = registered;
            self.errors.extend(errors.into_iter().map(|e| format!("{}: {e}", ext.info.id)));
        }
        let Some(main) = &ext.main else {
            log::info!("loaded extension {} (themes only) from {}", ext.info.id, ext.info.path.display());
            self.extensions.push(ext.info);
            cx.emit(HostEvent::Changed);
            cx.notify();
            return;
        };
        match std::fs::read_to_string(main) {
            Ok(code) => {
                log::info!("loading extension {} from {}", ext.info.id, ext.info.path.display());
                self.js.send(ToJs::Load { id: ext.info.id.clone(), path: ext.info.path.to_string_lossy().into_owned(), code });
                self.extensions.push(ext.info);
            }
            Err(e) => {
                crate::themes::unregister(&ext.info.themes, cx);
                self.errors.push(format!("{}: cannot read {}: {e}", ext.info.id, main.display()));
            }
        }
        cx.emit(HostEvent::Changed);
        cx.notify();
    }

    /// The extension's page in the Settings tab.
    fn register_settings(&mut self, info: &LoadedExtension, schema: &Value, cx: &mut Context<Self>) {
        use forge_ui::settings_registry::{SettingsFile, SettingsPage, SettingsRegistry};
        let mut defaults = serde_json::Map::new();
        for (key, property) in schema.get("properties").and_then(Value::as_object).into_iter().flatten() {
            if let Some(default) = property.get("default") {
                defaults.insert(key.clone(), default.clone());
                self.setting_defaults.insert(key.clone(), default.clone());
            }
        }
        let page = SettingsPage {
            id: format!("ext:{}", info.id),
            title: schema.get("title").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| info.name.clone()),
            file: SettingsFile::Config(SETTINGS_FILE.into()),
            schema: schema.clone(),
            keys: None,
            defaults: Value::Object(defaults),
            order: 100,
            actions: vec![],
            project_keys: None,
        };
        let registry = SettingsRegistry::global(cx);
        registry.update(cx, |registry, cx| registry.register(page, cx));
    }

    /// A setting's value: the user's, else the declared default.
    fn setting(&self, key: &str) -> Value {
        let stored = forge_ui::settings_registry::SettingsFile::Config(SETTINGS_FILE.into()).read();
        stored.get(key).filter(|v| !v.is_null()).or_else(|| self.setting_defaults.get(key)).cloned().unwrap_or(Value::Null)
    }

    pub fn set_workspace(&mut self, workspace: WeakEntity<Workspace>, window: AnyWindowHandle, cx: &mut Context<Self>) {
        if let Some(entity) = workspace.upgrade() {
            self.watch_workspace(&entity, cx);
        }
        self.workspace = Some((workspace, window));
        // The caller is usually inside a workspace update; replay on the next tick so the
        // deferred calls can borrow the workspace.
        cx.spawn(async move |this, cx| {
            this.update(cx, |this, cx| {
                for (method, args, id) in std::mem::take(&mut this.deferred) {
                    this.call(method, args, id, cx);
                }
                this.active_item_changed(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn workspace(&self) -> Option<Entity<Workspace>> {
        self.workspace.as_ref().and_then(|(ws, _)| ws.upgrade())
    }

    pub fn dispatch(&self, node: u32, event: &str, payload: Value) {
        let payload = if payload.is_null() { String::new() } else { payload.to_string() };
        self.js.send(ToJs::Dispatch { node, event: event.to_string(), payload });
    }

    fn registered(&self) -> Vec<String> {
        self.panels.iter().map(|p| p.id.clone()).collect()
    }

    /// The panels shown in extension slot `slot`, in tab order.
    pub fn slot_panels(&self, slot: usize) -> Vec<PanelInfo> {
        let registered = self.registered();
        self.layout.tabs(slot, &registered).filter_map(|id| self.panels.iter().find(|p| &p.id == id).cloned()).collect()
    }

    pub fn slot_of(&self, panel: &str) -> Option<usize> {
        self.layout.slot_of(panel)
    }

    /// Moves an extension panel into `slot` (as a tab, before `index` or at the end).
    pub fn move_tab(&mut self, panel: &str, slot: usize, index: Option<usize>, cx: &mut Context<Self>) {
        let registered = self.registered();
        self.layout.move_tab(panel, slot, index, &registered);
        self.layout_changed(cx);
    }

    /// Gives an extension panel a slot of its own; returns it.
    pub fn move_to_free_slot(&mut self, panel: &str, cx: &mut Context<Self>) -> Option<usize> {
        let registered = self.registered();
        let slot = self.layout.move_to_free_slot(panel, &registered);
        self.layout_changed(cx);
        slot
    }

    fn layout_changed(&mut self, cx: &mut Context<Self>) {
        let json = self.layout.to_json();
        let kvp = db::kvp::KeyValueStore::global(cx);
        cx.background_spawn(async move {
            if let Err(e) = kvp.write_kvp(LAYOUT_KEY.into(), json).await {
                log::error!("failed to save the extension layout: {e:#}");
            }
        })
        .detach();
        cx.emit(HostEvent::Changed);
        cx.notify();
    }

    fn add_panel(&mut self, info: PanelInfo, position: Option<workspace::dock::DockPosition>, cx: &mut Context<Self>) {
        self.panels.retain(|p| p.id != info.id);
        let id = info.id.clone();
        self.panels.push(info);
        let registered = self.registered();
        if self.layout.place(&id, &registered) {
            // First time here: a slot of its own goes where the extension asked.
            if let (Some(position), Some(slot)) = (position, self.layout.slot_of(&id)) {
                if self.layout.tabs(slot, &registered).all(|t| *t == id) {
                    cx.emit(HostEvent::Placed { slot, position });
                }
            }
            self.layout_changed(cx);
        } else {
            cx.emit(HostEvent::Changed);
            cx.notify();
        }
    }

    /// Stops an extension and undoes what it registered (panels, commands, listeners).
    pub fn unload(&mut self, id: &str, cx: &mut Context<Self>) -> Option<LoadedExtension> {
        if let Some(index) = self.inactive.iter().position(|i| i.info.id == id) {
            let inactive = self.inactive.remove(index);
            cx.emit(HostEvent::Changed);
            cx.notify();
            return Some(inactive.info);
        }
        let index = self.extensions.iter().position(|e| e.id == id)?;
        let extension = self.extensions.remove(index);
        self.js.send(ToJs::Unload { id: id.to_string() });
        self.kill_processes_of(id);
        self.agent_calls.fail_extension(id);
        crate::themes::unregister(&extension.themes, cx);
        // Unloading unregisters them too; this also covers an extension whose JS failed.
        forge_ui::agent_tools::agent_tools().unregister_extension(id);
        cx.emit(HostEvent::Changed);
        cx.notify();
        Some(extension)
    }

    /// Loads an extension again from its folder (after rebuilding or updating it).
    pub fn reload(&mut self, id: &str, cx: &mut Context<Self>) -> Result<()> {
        let extension = self.unload(id, cx).with_context(|| format!("{id} is not loaded"))?;
        self.errors.retain(|e| !mentions(e, id));
        let discovered = read_manifest(&extension.path)?.with_context(|| format!("{} is no longer an extension", extension.path.display()))?;
        self.load(discovered, cx);
        Ok(())
    }

    pub fn origin(&self, id: &str) -> Origin {
        let Some(extension) = self.find(id) else { return Origin::Development };
        let parent = extension.path.parent();
        if parent == Some(paths::data_dir().join("extensions").as_path()) {
            Origin::Installed
        } else if parent.is_some_and(|p| p.ends_with("Contents/Resources/extensions") || p.ends_with("share/forge/extensions")) {
            Origin::Bundled
        } else {
            Origin::Development
        }
    }

    /// Errors that name extension `id` (loading or activating it, its own messages).
    pub fn errors_of(&self, id: &str) -> Vec<String> {
        self.errors.iter().filter(|e| mentions(e, id)).cloned().collect()
    }

    /// Errors no extension is named in.
    pub fn other_errors(&self) -> Vec<String> {
        self.errors.iter().filter(|e| !self.extensions.iter().any(|x| mentions(e, &x.id))).cloned().collect()
    }

    /// Whether `id` was installed into Forge's extensions folder (and can be uninstalled).
    pub fn is_installed(&self, id: &str) -> bool {
        let installed = paths::data_dir().join("extensions");
        self.find(id).is_some_and(|e| e.path.parent() == Some(installed.as_path()))
    }

    /// Extension `id`, running or not.
    pub fn find(&self, id: &str) -> Option<&LoadedExtension> {
        self.extensions.iter().find(|e| e.id == id).or_else(|| self.inactive.iter().find(|i| i.info.id == id).map(|i| &i.info))
    }

    /// Turns extension `id` off (it stops, and doesn't start again until enabled) or on.
    pub fn set_enabled(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) -> Result<()> {
        self.disabled.retain(|d| d != id);
        if !enabled {
            self.disabled.push(id.to_string());
        }
        // Tests don't touch the user's settings.
        if !cfg!(test) {
            let file = forge_ui::settings_registry::SettingsFile::Config(SETTINGS_FILE.into());
            let value = (!self.disabled.is_empty()).then(|| Value::from(self.disabled.clone()));
            file.write(&[DISABLED_SETTING.to_string()], value.as_ref())?;
        }
        let extension = self.unload(id, cx).with_context(|| format!("{id} is not loaded"))?;
        self.errors.retain(|e| !mentions(e, id));
        match read_manifest(&extension.path)? {
            Some(discovered) => self.load(discovered, cx),
            None => bail!("{} is no longer an extension", extension.path.display()),
        }
        Ok(())
    }

    /// Why extension `id` isn't running, when it was found but isn't.
    pub fn inactive_reason(&self, id: &str) -> Option<&Inactive> {
        self.inactive.iter().find(|i| i.info.id == id).map(|i| &i.reason)
    }

    /// Unloads an installed extension and deletes its folder.
    pub fn uninstall(&mut self, id: &str, cx: &mut Context<Self>) -> Result<()> {
        anyhow::ensure!(self.is_installed(id), "only extensions in {} can be uninstalled", paths::data_dir().join("extensions").display());
        let extension = self.unload(id, cx).context("not loaded")?;
        std::fs::remove_dir_all(&extension.path).with_context(|| format!("cannot delete {}", extension.path.display()))?;
        // A copy shipped with Forge (that the installed one replaced) runs again.
        if let Some(other) = discover_one(&crate::extension_dirs(), id) {
            self.load(other, cx);
        }
        Ok(())
    }

    /// Makes extension panel `panel` the visible tab of its slot (the caller shows the slot).
    pub fn reveal(&self, panel: &str, cx: &mut Context<Self>) {
        cx.emit(HostEvent::Reveal { panel: panel.to_string() });
    }

    pub fn run_command(&self, id: &str) {
        self.js.send(ToJs::RunCommand { id: id.to_string() });
    }

    fn handle(&mut self, msg: FromJs, cx: &mut Context<Self>) {
        match msg {
            FromJs::Commit { panel, ops } => {
                // Unmounting a closed tab only removes nodes from a tree that is gone.
                if !self.trees.contains_key(&panel) && ops.iter().all(|op| matches!(op, crate::tree::Op::Remove { .. })) {
                    return;
                }
                self.trees.entry(panel.clone()).or_default().apply(ops);
                cx.emit(HostEvent::Committed { panel });
            }
            FromJs::Log { level, message } => {
                let level = match level.as_str() {
                    "error" => log::Level::Error,
                    "warn" => log::Level::Warn,
                    "debug" => log::Level::Debug,
                    _ => log::Level::Info,
                };
                log::log!(target: "forge::extensions", level, "{message}");
                if level == log::Level::Error {
                    self.errors.push(message);
                    cx.emit(HostEvent::Changed);
                    cx.notify();
                }
            }
            FromJs::Call { method, args, id } => self.call(method, args, id, cx),
        }
    }

    pub(crate) fn reply(&self, id: u64, result: Result<Value>) {
        if id == 0 {
            if let Err(e) = result {
                log::error!(target: "forge::extensions", "{e:#}");
            }
            return;
        }
        let (ok, json) = match result {
            Ok(v) => (true, v.to_string()),
            Err(e) => (false, json!(format!("{e:#}")).to_string()),
        };
        self.js.send(ToJs::Resolve { call: id, ok, json });
    }

    fn call(&mut self, method: String, args: Value, id: u64, cx: &mut Context<Self>) {
        let needs_workspace = ["workspace.", "editor.", "terminal.", "tabs.", "window."].iter().any(|p| method.starts_with(p));
        if needs_workspace {
            let Some(workspace) = self.workspace() else {
                self.deferred.push((method, args, id));
                return;
            };
            // Extensions read files and run processes on this machine, and a remote project's
            // files are on its host.
            if forge_ui::is_remote(workspace.read(cx).project().read(cx)) {
                return self.reply(id, Err(anyhow::anyhow!(forge_ui::not_on_remote("Extensions"))));
            }
        }
        let str_arg = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
        match method.as_str() {
            "panels.register" => {
                let info = PanelInfo {
                    id: str_arg("id").unwrap_or_default(),
                    title: str_arg("title").unwrap_or_default(),
                    icon: str_arg("icon").unwrap_or_else(|| "sparkle".into()),
                    fill: str_arg("layout").as_deref() == Some("fill"),
                    extension: str_arg("extension"),
                };
                let position = str_arg("position").and_then(|p| forge_ui::dock_position::decode(&p));
                self.add_panel(info, position, cx);
                self.reply(id, Ok(Value::Null));
            }
            "panels.unregister" => {
                let pid = str_arg("id").unwrap_or_default();
                self.panels.retain(|p| p.id != pid);
                self.trees.remove(&pid);
                cx.emit(HostEvent::Changed);
                cx.notify();
                self.reply(id, Ok(Value::Null));
            }
            "commands.register" => {
                let cmd = CommandInfo { id: str_arg("id").unwrap_or_default(), title: str_arg("title").unwrap_or_default(), extension: str_arg("extension") };
                self.commands.retain(|c| c.id != cmd.id);
                self.commands.push(cmd);
                cx.emit(HostEvent::Changed);
                cx.notify();
                self.reply(id, Ok(Value::Null));
            }
            "agents.registerTool" => {
                let result = crate::agent_tools::register(&args);
                self.reply(id, result.map(|()| Value::Null));
            }
            "agents.unregisterTool" => {
                crate::agent_tools::unregister(&args);
                self.reply(id, Ok(Value::Null));
            }
            "agents.toolResult" => {
                crate::agent_tools::answer(&self.agent_calls, &args);
                self.reply(id, Ok(Value::Null));
            }
            "commands.unregister" => {
                let cid = str_arg("id").unwrap_or_default();
                self.commands.retain(|c| c.id != cid);
                cx.emit(HostEvent::Changed);
                cx.notify();
                self.reply(id, Ok(Value::Null));
            }
            "settings.get" => {
                let key = str_arg("key").unwrap_or_default();
                self.reply(id, Ok(self.setting(&key)));
            }
            "window.showMessage" => {
                let message = str_arg("message").unwrap_or_default();
                let result = self.with_workspace(cx, |ws, cx| {
                    ws.show_toast(Toast::new(NotificationId::named("forge-extension".into()), message), cx);
                    Value::Null
                });
                self.reply(id, result);
            }
            "window.confirm" | "window.pickFiles" | "window.saveFile" => self.dialog(&method, &args, id, cx),
            "clipboard.writeText" => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(str_arg("text").unwrap_or_default()));
                self.reply(id, Ok(Value::Null));
            }
            "clipboard.readText" => {
                let text = cx.read_from_clipboard().and_then(|item| item.text());
                self.reply(id, Ok(json!(text)));
            }
            "secrets.get" | "secrets.set" | "secrets.delete" => self.secret(&method, &args, id, cx),
            "process.spawn" => self.spawn_process(&args, id, cx),
            "process.write" | "process.closeStdin" | "process.kill" => {
                let result = self.process_call(&method, &args);
                self.reply(id, result);
            }
            "tabs.open" | "tabs.close" | "tabs.update" => {
                let result = self.tab_call(&method, &args, cx);
                self.reply(id, result);
            }
            "workspace.roots" => {
                let result = self.with_workspace(cx, |ws, cx| {
                    let roots: Vec<String> = ws.visible_worktrees(cx).map(|wt| wt.read(cx).abs_path().to_string_lossy().into_owned()).collect();
                    json!(roots)
                });
                self.reply(id, result);
            }
            "workspace.activeFile" => {
                let result = self.with_workspace(cx, |ws, cx| {
                    let path = ws.active_item(cx).and_then(|item| item.project_path(cx)).and_then(|pp| ws.project().read(cx).absolute_path(&pp, cx));
                    json!(path.map(|p| p.to_string_lossy().into_owned()))
                });
                self.reply(id, result);
            }
            "workspace.readFile" => {
                let Some(path) = str_arg("path") else { return self.reply(id, Err(anyhow!("missing path"))) };
                let path = self.resolve_path(&path, cx);
                let fs = <dyn fs::Fs>::global(cx);
                let js = self.js.clone();
                cx.background_spawn(async move {
                    let result = fs.load(&path).await.with_context(|| format!("cannot read {}", path.display()));
                    let (ok, json) = match result {
                        Ok(text) => (true, json!(text).to_string()),
                        Err(e) => (false, json!(format!("{e:#}")).to_string()),
                    };
                    js.send(ToJs::Resolve { call: id, ok, json });
                })
                .detach();
            }
            "workspace.findFiles" => {
                let Some(pattern) = str_arg("pattern") else { return self.reply(id, Err(anyhow!("missing pattern"))) };
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
                let Some(workspace) = self.workspace() else { return self.reply(id, Err(anyhow!("no workspace is open"))) };
                let files = forge_ui::worktree::files(workspace.read(cx).project(), cx);
                let js = self.js.clone();
                cx.background_spawn(async move {
                    let found: Vec<String> = files
                        .await
                        .into_iter()
                        .flat_map(|(_, files)| files)
                        .filter(|path| path.file_name().and_then(|n| n.to_str()).is_some_and(|name| crate::api::name_matches(&pattern, name)))
                        .take(limit)
                        .map(|path| path.to_string_lossy().into_owned())
                        .collect();
                    js.send(ToJs::Resolve { call: id, ok: true, json: json!(found).to_string() });
                })
                .detach();
            }
            "workspace.writeFile" => {
                let Some(path) = str_arg("path") else { return self.reply(id, Err(anyhow!("missing path"))) };
                let Some(text) = str_arg("text") else { return self.reply(id, Err(anyhow!("missing text"))) };
                let path = self.resolve_path(&path, cx);
                let fs = <dyn fs::Fs>::global(cx);
                let js = self.js.clone();
                cx.background_spawn(async move {
                    let result = async {
                        if let Some(parent) = path.parent() {
                            fs.create_dir(parent).await?;
                        }
                        fs.atomic_write(path.clone(), text).await
                    }
                    .await
                    .with_context(|| format!("cannot write {}", path.display()));
                    let (ok, json) = match result {
                        Ok(()) => (true, String::new()),
                        Err(e) => (false, json!(format!("{e:#}")).to_string()),
                    };
                    js.send(ToJs::Resolve { call: id, ok, json });
                })
                .detach();
            }
            "workspace.openFile" => {
                let Some(path) = str_arg("path") else { return self.reply(id, Err(anyhow!("missing path"))) };
                let path = self.resolve_path(&path, cx);
                let (Some(workspace), Some((_, window))) = (self.workspace(), self.workspace.clone()) else {
                    return self.reply(id, Err(anyhow!("no workspace is open")));
                };
                let js = self.js.clone();
                window
                    .update(cx, |_, window, cx| {
                        let task = workspace.update(cx, |ws, cx| ws.open_abs_path(path, workspace::OpenOptions::default(), window, cx));
                        cx.spawn(async move |_| {
                            let (ok, json) = match task.await {
                                Ok(_) => (true, String::new()),
                                Err(e) => (false, json!(format!("{e:#}")).to_string()),
                            };
                            js.send(ToJs::Resolve { call: id, ok, json });
                        })
                        .detach();
                    })
                    .log_err();
            }
            "workspace.openText" => {
                let (Some(workspace), Some((_, window))) = (self.workspace(), self.workspace.clone()) else {
                    return self.reply(id, Err(anyhow!("no workspace is open")));
                };
                let key = str_arg("id");
                let text = str_arg("text").unwrap_or_default();
                let title = str_arg("title").unwrap_or_else(|| "Untitled".into());
                let language = str_arg("language").filter(|l| !l.is_empty());
                let existing = key.as_ref().and_then(|k| self.text_views.get(k)).and_then(|v| v.upgrade());
                let result = window.update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| crate::text_view::open(ws, existing, text, title, language, window, cx))
                }).and_then(|r| r);
                match result {
                    Ok(view) => {
                        if let Some(key) = key {
                            self.text_views.retain(|_, v| v.upgrade().is_some());
                            self.text_views.insert(key, view.downgrade());
                        }
                        self.reply(id, Ok(Value::Null));
                    }
                    Err(e) => self.reply(id, Err(e)),
                }
            }
            other if self.call_api(other, &args, id, cx) => {}
            other => self.reply(id, Err(anyhow!("unknown host method {other}"))),
        }
    }

    /// `tabs.open` / `tabs.close` / `tabs.update`.
    fn tab_call(&mut self, method: &str, args: &Value, cx: &mut Context<Self>) -> Result<Value> {
        let str_arg = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
        let tab = str_arg("id").context("missing tab id")?;
        let workspace = self.workspace().context("no workspace is open")?;
        let (_, window) = self.workspace.clone().context("no workspace is open")?;
        let host = cx.entity();
        let method = method.to_string();
        let args = args.clone();
        // Calls can arrive while the workspace is being updated: act on the next tick.
        cx.defer(move |cx| {
            window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| match method.as_str() {
                        "tabs.open" => {
                            let title = args.get("title").and_then(Value::as_str).unwrap_or(&tab).to_string();
                            let icon = args.get("icon").and_then(Value::as_str).unwrap_or("sparkle").to_string();
                            crate::tab::open(host, ws, tab, title, icon, window, cx);
                        }
                        "tabs.close" => crate::tab::close(ws, &tab, window, cx),
                        _ => {
                            let get = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
                            crate::tab::update(ws, &tab, get("title"), get("icon"), get("tooltip"), cx);
                        }
                    })
                })
                .ok();
        });
        Ok(Value::Null)
    }

    /// `window.confirm` (a native alert; replies with the index of the button chosen),
    /// `window.pickFiles` and `window.saveFile` (native file dialogs; null when cancelled).
    fn dialog(&mut self, method: &str, args: &Value, id: u64, cx: &mut Context<Self>) {
        let js = self.js.clone();
        let resolve = move |result: Result<Value>| {
            let (ok, json) = match result {
                Ok(v) => (true, v.to_string()),
                Err(e) => (false, json!(format!("{e:#}")).to_string()),
            };
            js.send(ToJs::Resolve { call: id, ok, json });
        };
        match method {
            "window.confirm" => {
                let Some((_, window)) = self.workspace.clone() else { return resolve(Err(anyhow!("no workspace is open"))) };
                let message = args.get("message").and_then(Value::as_str).unwrap_or_default().to_string();
                let detail = args.get("detail").and_then(Value::as_str).map(str::to_string);
                let mut buttons: Vec<String> = args.get("buttons").and_then(Value::as_array).into_iter().flatten().filter_map(|b| b.as_str().map(str::to_string)).collect();
                if buttons.is_empty() {
                    buttons = vec!["OK".into(), "Cancel".into()];
                }
                let level = match args.get("level").and_then(Value::as_str) {
                    Some("warning") => gpui::PromptLevel::Warning,
                    Some("error") | Some("danger") => gpui::PromptLevel::Critical,
                    _ => gpui::PromptLevel::Info,
                };
                cx.defer(move |cx| {
                    let answer = window.update(cx, |_, window, cx| {
                        let buttons: Vec<&str> = buttons.iter().map(String::as_str).collect();
                        window.prompt(level, &message, detail.as_deref(), &buttons, cx)
                    });
                    match answer {
                        Ok(answer) => cx.spawn(async move |_| resolve(Ok(answer.await.map(|i| json!(i)).unwrap_or(Value::Null)))).detach(),
                        Err(e) => resolve(Err(e)),
                    }
                });
            }
            "window.pickFiles" => {
                let flag = |k: &str, default: bool| args.get(k).and_then(Value::as_bool).unwrap_or(default);
                let options = gpui::PathPromptOptions {
                    files: flag("files", true),
                    directories: flag("directories", false),
                    multiple: flag("multiple", false),
                    prompt: args.get("prompt").and_then(Value::as_str).map(|p| p.to_string().into()),
                };
                let paths = cx.prompt_for_paths(options);
                cx.spawn(async move |_, _| {
                    let paths = paths.await.ok().and_then(Result::ok).flatten();
                    resolve(Ok(json!(paths.map(|p| p.into_iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>()))));
                })
                .detach();
            }
            _ => {
                let directory = args.get("directory").and_then(Value::as_str).map(PathBuf::from).or_else(|| self.workspace().and_then(|_| Some(self.resolve_path(".", cx)))).unwrap_or_else(|| paths::home_dir().clone());
                let name = args.get("name").and_then(Value::as_str).map(str::to_string);
                let path = cx.prompt_for_new_path(&directory, name.as_deref());
                cx.spawn(async move |_, _| {
                    let path = path.await.ok().and_then(Result::ok).flatten();
                    resolve(Ok(json!(path.map(|p| p.to_string_lossy().into_owned()))));
                })
                .detach();
            }
        }
    }

    /// `secrets.*`: strings an extension keeps in the system keychain (passwords, tokens),
    /// one entry per extension and key.
    fn secret(&mut self, method: &str, args: &Value, id: u64, cx: &mut Context<Self>) {
        let extension = args.get("extension").and_then(Value::as_str).unwrap_or_default();
        let key = args.get("key").and_then(Value::as_str).unwrap_or_default();
        let url = format!("forge-extension://{extension}/{key}");
        let js = self.js.clone();
        let task: gpui::Task<Result<Value>> = match method {
            "secrets.get" => {
                let read = cx.read_credentials(&url);
                cx.background_spawn(async move { Ok(json!(read.await?.map(|(_, secret)| String::from_utf8_lossy(&secret).into_owned()))) })
            }
            "secrets.set" => match args.get("value").and_then(Value::as_str) {
                Some(value) => {
                    let write = cx.write_credentials(&url, key, value.as_bytes());
                    cx.background_spawn(async move { write.await.map(|_| Value::Null) })
                }
                None => Self::delete_secret(url, cx),
            },
            _ => Self::delete_secret(url, cx),
        };
        cx.background_spawn(async move {
            let (ok, json) = match task.await {
                Ok(v) => (true, v.to_string()),
                Err(e) => (false, json!(format!("{e:#}")).to_string()),
            };
            js.send(ToJs::Resolve { call: id, ok, json });
        })
        .detach();
    }

    /// Deleting a secret that isn't there succeeds: the macOS keychain fails with
    /// "item not found" instead, which broke saving a connection with no password.
    fn delete_secret(url: String, cx: &mut Context<Self>) -> gpui::Task<Result<Value>> {
        let read = cx.read_credentials(&url);
        cx.spawn(async move |this, cx| {
            if read.await?.is_some() {
                this.update(cx, |_, cx| cx.delete_credentials(&url))?.await?;
            }
            Ok(Value::Null)
        })
    }

    fn with_workspace(&self, cx: &mut Context<Self>, f: impl FnOnce(&mut Workspace, &mut Context<Workspace>) -> Value) -> Result<Value> {
        let ws = self.workspace().context("no workspace is open")?;
        Ok(ws.update(cx, f))
    }

    /// Relative paths resolve against the first workspace root.
    pub(crate) fn resolve_path(&self, path: &str, cx: &App) -> PathBuf {
        let p = PathBuf::from(path);
        if p.is_absolute() {
            return p;
        }
        let root = self
            .workspace()
            .and_then(|ws| ws.read(cx).visible_worktrees(cx).next().map(|wt| wt.read(cx).abs_path().to_path_buf()));
        root.map(|r| r.join(&p)).unwrap_or(p)
    }
}

/// Whether an error message is about extension `id` (`id: …`, `… extension id: …`, `activate id: …`).
fn mentions(message: &str, id: &str) -> bool {
    message.starts_with(&format!("{id}:")) || message.contains(&format!(" {id}:")) || message.contains(&format!(" {id} ")) || message.ends_with(&format!(" {id}"))
}

pub(crate) struct Discovered {
    pub(crate) info: LoadedExtension,
    /// Its code; `None` for an extension that only brings themes.
    pub(crate) main: Option<PathBuf>,
    settings: Option<Value>,
    pub(crate) themes: Vec<PathBuf>,
    pub(crate) icon_themes: Vec<PathBuf>,
    /// Its `engines.forge`: the extension API versions it works with.
    pub(crate) engine: Option<String>,
}

#[derive(Deserialize)]
struct Manifest {
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default, rename = "displayName")]
    display_name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    forge: Option<ForgeManifest>,
    #[serde(default)]
    engines: Option<Engines>,
}

#[derive(Deserialize, Default)]
struct Engines {
    /// The extension API versions it works with (see [`crate::compat`]).
    #[serde(default)]
    forge: Option<String>,
}

#[derive(Deserialize, Default)]
struct ForgeManifest {
    #[serde(default)]
    main: Option<String>,
    /// Settings the extension declares, as a JSON schema object (`{ "properties": … }`).
    #[serde(default)]
    settings: Option<Value>,
    /// Theme files (Zed theme families or Forge palettes), or folders of them.
    #[serde(default)]
    themes: Vec<String>,
    /// Zed icon theme files, or folders of them; icon paths are relative to the extension.
    #[serde(default, rename = "iconThemes")]
    icon_themes: Vec<String>,
}

/// An extension is a folder with a `package.json` that has a `forge` section.
fn discover(dirs: &[PathBuf]) -> Vec<Discovered> {
    let mut out = Vec::new();
    let mut candidates = Vec::new();
    for dir in dirs {
        if dir.join("package.json").is_file() {
            candidates.push(dir.clone());
        } else if let Ok(entries) = std::fs::read_dir(dir) {
            let mut subdirs: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.join("package.json").is_file()).collect();
            subdirs.sort();
            candidates.extend(subdirs);
        }
    }
    for path in candidates {
        match read_manifest(&path) {
            Ok(Some(d)) => match out.iter().position(|o: &Discovered| o.info.id == d.info.id) {
                None => out.push(d),
                // The same extension in two folders (installed from the registry, and shipped
                // with Forge): the newer version runs; on a tie, the earlier folder's.
                Some(i) if newer(&d, &out[i]) => out[i] = d,
                Some(_) => {}
            },
            Ok(None) => {}
            Err(e) => log::warn!("skipping extension at {}: {e:#}", path.display()),
        }
    }
    out
}

fn newer(a: &Discovered, b: &Discovered) -> bool {
    match (&a.info.version, &b.info.version) {
        (Some(a), Some(b)) => crate::registry::compare_versions(a, b) == std::cmp::Ordering::Greater,
        _ => false,
    }
}

/// Extension `id` as found in `dirs`, if any (the copy [`discover`] would load).
pub(crate) fn discover_one(dirs: &[PathBuf], id: &str) -> Option<Discovered> {
    discover(dirs).into_iter().find(|d| d.info.id == id)
}

pub(crate) fn read_manifest(path: &Path) -> Result<Option<Discovered>> {
    let manifest: Manifest = serde_json::from_str(&std::fs::read_to_string(path.join("package.json"))?)?;
    let Some(forge) = manifest.forge else { return Ok(None) };
    let main = path.join(forge.main.as_deref().unwrap_or("dist/extension.js"));
    let has_themes = !forge.themes.is_empty() || !forge.icon_themes.is_empty();
    // Without code of its own (and without naming any), an extension can still bring themes.
    let main = if !main.is_file() && forge.main.is_none() && has_themes {
        None
    } else {
        anyhow::ensure!(main.is_file(), "{} not built (run `forge-ext build`)", main.display());
        Some(main)
    };
    let themes = crate::themes::resolve(path, &forge.themes).context("forge.themes")?;
    let icon_themes = crate::themes::resolve(path, &forge.icon_themes).context("forge.iconThemes")?;
    Ok(Some(Discovered {
        info: LoadedExtension {
            id: manifest.name.clone(),
            name: manifest.display_name.unwrap_or(manifest.name),
            path: path.to_path_buf(),
            version: manifest.version,
            description: manifest.description,
            has_settings: forge.settings.is_some(),
            themes: Default::default(),
        },
        main,
        settings: forge.settings,
        themes,
        icon_themes,
        engine: manifest.engines.and_then(|e| e.forge),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An extension in two folders runs from the one with the newer version, whichever
    /// folder comes first (an update from the registry, then a Forge that ships a newer one).
    #[test]
    fn the_newer_copy_of_an_extension_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let copy = |folder: &str, version: &str| {
            let dir = tmp.path().join(folder).join("dup");
            std::fs::create_dir_all(dir.join("dist")).unwrap();
            std::fs::write(dir.join("package.json"), format!(r#"{{"name":"dup","version":"{version}","forge":{{}}}}"#)).unwrap();
            std::fs::write(dir.join("dist/extension.js"), "").unwrap();
        };
        copy("installed", "1.2.0");
        copy("bundled", "1.10.0");
        copy("older", "1.0.0");
        let dirs = |names: &[&str]| names.iter().map(|n| tmp.path().join(n)).collect::<Vec<_>>();
        let found = |names: &[&str]| discover(&dirs(names)).into_iter().map(|d| d.info.version.unwrap()).collect::<Vec<_>>();
        assert_eq!(found(&["installed", "bundled"]), ["1.10.0"]);
        assert_eq!(found(&["installed", "older"]), ["1.2.0"]);
        assert_eq!(discover_one(&dirs(&["older", "installed"]), "dup").unwrap().info.path, tmp.path().join("installed/dup"));
    }

    #[test]
    fn discovers_built_extensions_only() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok");
        std::fs::create_dir_all(ok.join("dist")).unwrap();
        std::fs::write(ok.join("package.json"), r#"{"name":"ok","displayName":"OK","forge":{}}"#).unwrap();
        std::fs::write(ok.join("dist/extension.js"), "").unwrap();
        let unbuilt = dir.path().join("unbuilt");
        std::fs::create_dir_all(&unbuilt).unwrap();
        std::fs::write(unbuilt.join("package.json"), r#"{"name":"unbuilt","forge":{}}"#).unwrap();
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("package.json"), r#"{"name":"not-an-extension"}"#).unwrap();

        // Themes need no code; anything else does.
        let themes = dir.path().join("themes");
        std::fs::create_dir_all(themes.join("themes")).unwrap();
        std::fs::write(themes.join("package.json"), r#"{"name":"themes","forge":{"themes":["themes"]}}"#).unwrap();

        let found = discover(&[dir.path().to_path_buf()]);
        let names: Vec<_> = found.iter().map(|d| (d.info.name.as_str(), d.main.is_some())).collect();
        assert_eq!(names, [("OK", true), ("themes", false)]);
    }

    /// An extension for another version of the API is found but not run, says why, and can
    /// still be unloaded; one that declares this version, or nothing, runs.
    #[gpui::test]
    async fn incompatible_extensions_are_not_run(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
        });
        let tmp = tempfile::tempdir().unwrap();
        for (id, engines) in [("future", r#","engines":{"forge":"^99.0.0"}"#.to_string()), ("current", format!(r#","engines":{{"forge":"^{}"}}"#, crate::compat::API_VERSION)), ("plain", String::new())] {
            let ext = tmp.path().join(id);
            std::fs::create_dir_all(ext.join("dist")).unwrap();
            std::fs::write(ext.join("package.json"), format!(r#"{{"name":"{id}","forge":{{}}{engines}}}"#)).unwrap();
            std::fs::write(ext.join("dist/extension.js"), "var __forgeExtension = {};").unwrap();
        }
        let host = cx.update(|cx| ExtensionHost::init(vec![tmp.path().to_path_buf()], cx)).unwrap();
        host.read_with(cx, |h, _| {
            assert_eq!(h.extensions.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["current", "plain"]);
            assert!(matches!(h.inactive_reason("future"), Some(Inactive::Incompatible(why)) if why.contains("^99.0.0")));
            assert_eq!(h.find("future").map(|e| e.id.as_str()), Some("future"));
        });
        assert!(host.update(cx, |h, cx| h.unload("future", cx)).is_some());
        host.read_with(cx, |h, _| assert!(h.inactive.is_empty()));
    }

    /// Disabling stops an extension and keeps it found; enabling runs it again.
    #[gpui::test]
    async fn extensions_can_be_disabled_and_enabled(cx: &mut gpui::TestAppContext) {
        use std::time::{Duration, Instant};
        cx.executor().allow_parking();
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
        });
        let tmp = tempfile::tempdir().unwrap();
        let ext = tmp.path().join("toggled");
        std::fs::create_dir_all(ext.join("dist")).unwrap();
        std::fs::write(ext.join("package.json"), r#"{"name":"toggled","forge":{}}"#).unwrap();
        std::fs::write(ext.join("dist/extension.js"), "var __forgeExtension = { activate() { __forge.modules['@forge-ide/api'].forge.commands.register('toggled.run', 'Run', () => {}); } };").unwrap();
        let host = cx.update(|cx| ExtensionHost::init(vec![tmp.path().to_path_buf()], cx)).unwrap();
        let wait_for_commands = |count: usize, cx: &mut gpui::TestAppContext| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while host.read_with(cx, |h, _| h.commands.len()) != count {
                assert!(Instant::now() < deadline, "expected {count} commands");
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait_for_commands(1, cx);
        host.update(cx, |h, cx| h.set_enabled("toggled", false, cx)).unwrap();
        wait_for_commands(0, cx);
        host.read_with(cx, |h, _| {
            assert!(h.extensions.is_empty());
            assert_eq!(h.inactive_reason("toggled"), Some(&Inactive::Disabled));
        });
        host.update(cx, |h, cx| h.set_enabled("toggled", true, cx)).unwrap();
        wait_for_commands(1, cx);
        host.read_with(cx, |h, _| assert!(h.inactive.is_empty() && h.extensions.len() == 1));
    }

    /// `process.exec` writes its input while reading the output (a megabyte through `cat`
    /// would deadlock otherwise) and stops at its timeout; what `process.spawn` started,
    /// grandchildren included, goes when the extension unloads.
    #[cfg(unix)]
    #[gpui::test]
    async fn extension_processes_end_with_their_extension(cx: &mut gpui::TestAppContext) {
        use std::time::{Duration, Instant};
        cx.executor().allow_parking();
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
        });
        let tmp = tempfile::tempdir().unwrap();
        let ext = tmp.path().join("ext-p");
        std::fs::create_dir_all(ext.join("dist")).unwrap();
        std::fs::write(ext.join("package.json"), r#"{"name":"ext-p","forge":{}}"#).unwrap();
        let code = "var __forgeExtension = { activate() { const f = __forge.modules['@forge-ide/api'].forge; \
            const big = 'x'.repeat(1 << 20); \
            f.process.exec('cat', { stdin: big }).then(r => f.commands.register('exec-' + r.stdout.length, 'exec', () => {})); \
            f.process.exec('sleep', { args: ['30'], timeout: 200 }).catch(e => f.commands.register('timed-out', String(e), () => {})); \
            f.process.spawn('sh', { args: ['-c', 'sleep 300 & echo $!; wait'] }).then(p => p.onLine(pid => f.commands.register('grandchild-' + pid, 'pid', () => {}))); \
        } };";
        std::fs::write(ext.join("dist/extension.js"), code).unwrap();
        let host = cx.update(|cx| ExtensionHost::init(vec![tmp.path().to_path_buf()], cx)).unwrap();

        let wait_for = |prefix: &'static str, cx: &mut gpui::TestAppContext| -> String {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(id) = host.read_with(cx, |h, _| h.commands.iter().find(|c| c.id.starts_with(prefix)).map(|c| c.id.clone())) {
                    return id;
                }
                assert!(Instant::now() < deadline, "no command {prefix}…");
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        assert_eq!(wait_for("exec-", cx), format!("exec-{}", 1 << 20));
        wait_for("timed-out", cx);
        let grandchild = wait_for("grandchild-", cx).trim_start_matches("grandchild-").to_string();
        let alive = |pid: &str| std::process::Command::new("kill").args(["-0", pid]).status().unwrap().success();
        assert!(alive(&grandchild));
        host.update(cx, |h, cx| h.unload("ext-p", cx));
        let deadline = Instant::now() + forge_process::GRACE + Duration::from_secs(3);
        while alive(&grandchild) {
            assert!(Instant::now() < deadline, "the grandchild outlived its extension");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
