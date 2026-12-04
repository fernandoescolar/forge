//! Browsing the extension registry ([`crate::registry`]): the index as Forge last read it,
//! what each of its extensions is to this Forge (installable, installed, with an update,
//! incompatible), installing with a warning the first time and for native programs, and a
//! tab with an extension's details and README.

use std::collections::HashSet;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, Global, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, actions, div,
};
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use theme::ActiveTheme as _;
use ui::{Button, ButtonCommon as _, ButtonSize, ButtonStyle, Clickable as _, Color, Disableable as _, Icon, IconName, IconSize, Label, LabelCommon as _, LabelSize, Tooltip, h_flex, v_flex};
use workspace::{
    Workspace,
    item::{Item, ItemEvent},
};

use crate::host::{ExtensionHost, Origin};
use crate::registry::{self, Candidate, Entry, Fetched};

actions!(extensions, [
    /// Installs an extension from the extension registry.
    InstallFromRegistry
]);

/// Set once the user has accepted that extensions run with their permissions.
const TRUST_KEY: &str = "forge-extensions-registry-trusted";

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|_, _: &InstallFromRegistry, window, cx| pick_and_install(window, cx));
    })
    .detach();
}

/// The registry as Forge last read it, shared by every window.
pub struct RegistryState {
    pub url: String,
    pub fetched: Option<Fetched>,
    pub loading: bool,
    pub error: Option<String>,
    /// Extensions being installed, by id.
    pub busy: HashSet<String>,
}

struct GlobalRegistry(Entity<RegistryState>);
impl Global for GlobalRegistry {}

impl RegistryState {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalRegistry>() {
            return global.0.clone();
        }
        let state = cx.new(|_| Self { url: registry::index_url(), fetched: None, loading: false, error: None, busy: HashSet::new() });
        cx.set_global(GlobalRegistry(state.clone()));
        state
    }

    pub fn entries(&self) -> &[Entry] {
        self.fetched.as_ref().map(|f| f.index.extensions.as_slice()).unwrap_or_default()
    }

    pub fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries().iter().find(|e| e.id == id)
    }

    /// Reads the index again (unless it is being read), then calls `then`.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_then(cx, |_, _| {});
    }

    pub fn refresh_then(&mut self, cx: &mut Context<Self>, then: impl FnOnce(&mut Self, &mut Context<Self>) + 'static) {
        if self.loading {
            return;
        }
        self.url = registry::index_url();
        self.loading = true;
        cx.notify();
        let (url, client) = (self.url.clone(), cx.http_client());
        cx.spawn(async move |this, cx| {
            let result = registry::fetch_index(&client, &url, &registry::cache_path()).await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(fetched) => {
                        this.error = None;
                        this.fetched = Some(fetched);
                    }
                    Err(e) => this.error = Some(format!("{e:#}")),
                }
                cx.notify();
                then(this, cx);
            })
            .ok();
        })
        .detach();
    }
}

/// What a registry extension is to this Forge.
#[derive(Debug, Clone, PartialEq)]
pub enum EntryState {
    /// Not here; the version to install, or why none can be.
    Available(Result<Candidate, String>),
    /// Here (installed, bundled or in development), maybe with an update.
    Present { version: Option<String>, origin: Origin, update: Option<Candidate> },
}

pub fn entry_state(entry: &Entry, host: &ExtensionHost) -> EntryState {
    let (api, platform) = (crate::compat::API_VERSION, crate::process::platform());
    match host.find(&entry.id) {
        None => EntryState::Available(registry::best(entry, api, &platform, false)),
        Some(extension) => {
            let origin = host.origin(&entry.id);
            // A development copy is the author's: the registry doesn't replace it.
            let update = (origin != Origin::Development).then(|| registry::update(entry, extension.version.as_deref(), api, &platform)).flatten();
            EntryState::Present { version: extension.version.clone(), origin, update }
        }
    }
}

/// The update the registry has for installed extension `id`, if any.
pub fn update_for(id: &str, cx: &App) -> Option<Candidate> {
    let registry = cx.try_global::<GlobalRegistry>()?.0.read(cx);
    let host = ExtensionHost::global(cx)?;
    match entry_state(registry.entry(id)?, host.read(cx)) {
        EntryState::Present { update, .. } => update,
        EntryState::Available(_) => None,
    }
}

/// The button that installs or updates `entry` (or says why it can't), as cards and the
/// details tab show it.
pub fn action_button(key: impl Into<SharedString>, entry: &Entry, cx: &mut App) -> AnyElement {
    let registry = RegistryState::global(cx);
    let Some(host) = ExtensionHost::global(cx) else { return div().into_any_element() };
    let state = entry_state(entry, host.read(cx));
    let key = key.into();
    let name = entry.name().to_string();
    if registry.read(cx).busy.contains(&entry.id) {
        return Button::new(key, "Installing…").style(ButtonStyle::Filled).size(ButtonSize::Compact).disabled(true).into_any_element();
    }
    let install = |label: String, candidate: Candidate| {
        Button::new(key.clone(), label)
            .style(ButtonStyle::Filled)
            .size(ButtonSize::Compact)
            .on_click(move |_, window, cx| install(name.clone(), candidate.clone(), window, cx))
            .into_any_element()
    };
    match state {
        EntryState::Available(Ok(candidate)) => install("Install".into(), candidate),
        EntryState::Present { update: Some(candidate), .. } => install(format!("Update to {}", candidate.version.version), candidate),
        EntryState::Available(Err(why)) => h_flex()
            .id(key.clone())
            .gap_1()
            .child(Icon::new(IconName::Warning).size(IconSize::XSmall).color(Color::Warning))
            .child(Label::new("Unavailable").size(LabelSize::XSmall).color(Color::Warning))
            .tooltip(Tooltip::text(why))
            .into_any_element(),
        EntryState::Present { origin, .. } => Label::new(match origin {
            Origin::Bundled => "Included with Forge",
            Origin::Installed => "Installed",
            Origin::Development => "Development copy",
        })
        .size(LabelSize::XSmall)
        .color(Color::Muted)
        .into_any_element(),
    }
}

/// Installs `candidate` of extension `name`, warning first (once) that extensions run with
/// the user's permissions, and (every time) when it brings native programs.
pub fn install(name: String, candidate: Candidate, window: &mut Window, cx: &mut App) {
    let kvp = db::kvp::KeyValueStore::global(cx);
    let trusted = kvp.read_kvp(TRUST_KEY).ok().flatten().is_some();
    let mut warnings = Vec::new();
    if !trusted {
        warnings.push("Extensions run with your permissions: they can read your files and run programs. Install only extensions you trust.");
    }
    if candidate.package.has_sidecars() {
        warnings.push("This one includes native programs that it runs on this computer.");
    }
    if warnings.is_empty() {
        return start_install(name, candidate, cx);
    }
    let answer = window.prompt(gpui::PromptLevel::Warning, &format!("Install {name} {}?", candidate.version.version), Some(&warnings.join("\n\n")), &["Install", "Cancel"], cx);
    cx.spawn(async move |cx| {
        if answer.await.ok() != Some(0) {
            return;
        }
        if !trusted && let Err(e) = kvp.write_kvp(TRUST_KEY.into(), "true".into()).await {
            log::warn!("cannot remember the extension warning was accepted: {e:#}");
        }
        cx.update(|cx| start_install(name, candidate, cx));
    })
    .detach();
}

fn start_install(name: String, candidate: Candidate, cx: &mut App) {
    let registry = RegistryState::global(cx);
    let url = registry.update(cx, |r, cx| {
        r.busy.insert(candidate.id.clone());
        cx.notify();
        r.url.clone()
    });
    cx.spawn(async move |cx| {
        let target = paths::data_dir().join("extensions");
        let message = match crate::install::install_from_registry(&candidate, &url, &target, cx).await {
            Ok(crate::install::Installed::Loaded(_)) => format!("Installed {name} {}.", candidate.version.version),
            Ok(crate::install::Installed::Replaced(_)) => format!("Updated {name} to {}.", candidate.version.version),
            Err(e) => format!("Could not install {name}: {e:#}"),
        };
        cx.update(|cx| {
            registry.update(cx, |r, cx| {
                r.busy.remove(&candidate.id);
                cx.notify();
            });
            crate::install::show(message, cx);
        });
    })
    .detach();
}

/// The command palette's way in: pick one of the registry's extensions and install it.
fn pick_and_install(window: &mut Window, cx: &mut Context<Workspace>) {
    let registry = RegistryState::global(cx);
    let workspace = cx.entity().downgrade();
    let window_handle = window.window_handle();
    registry.update(cx, |r, cx| {
        r.refresh_then(cx, move |r, cx| {
            if let Some(error) = r.error.clone() {
                crate::install::show(format!("Could not read the extension registry: {error}"), cx);
                return;
            }
            let entries: Vec<Entry> = r.entries().to_vec();
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            let host = ExtensionHost::global(cx);
                            let choices = entries
                                .iter()
                                .map(|e| {
                                    let state = host.as_ref().map(|h| entry_state(e, h.read(cx)));
                                    let status = match state {
                                        Some(EntryState::Available(Ok(c))) => c.version.version,
                                        Some(EntryState::Available(Err(why))) => format!("unavailable: {why}"),
                                        Some(EntryState::Present { update: Some(c), .. }) => format!("update to {}", c.version.version),
                                        Some(EntryState::Present { .. }) => "installed".into(),
                                        None => String::new(),
                                    };
                                    forge_ui::pick::Choice::new(e.name().to_string()).detail(format!("{status} · {}", e.description.as_deref().unwrap_or(&e.id)))
                                })
                                .collect();
                            forge_ui::pick::pick(workspace, "Install an extension…", choices, window, cx, move |index, window, cx| {
                                let entry = &entries[index];
                                let Some(host) = ExtensionHost::global(cx) else { return };
                                match entry_state(entry, host.read(cx)) {
                                    EntryState::Available(Ok(c)) | EntryState::Present { update: Some(c), .. } => install(entry.name().to_string(), c, window, cx),
                                    EntryState::Available(Err(why)) => crate::install::show(format!("{} cannot be installed: {why}", entry.name()), cx),
                                    EntryState::Present { .. } => crate::install::show(format!("{} is already installed, and up to date.", entry.name()), cx),
                                }
                            });
                        })
                        .ok();
                })
                .ok();
        });
    });
}

/// Opens (or shows again) the details tab of registry extension `entry`.
pub fn open_details(entry: Entry, window: &mut Window, cx: &mut App) {
    let Some(workspace) = ExtensionHost::global(cx).and_then(|h| h.read(cx).workspace()) else { return };
    workspace.update(cx, |workspace, cx| {
        let existing = workspace.items_of_type::<ExtensionDetails>(cx).find(|d| d.read(cx).entry.id == entry.id);
        if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
            return;
        }
        let languages = workspace.app_state().languages.clone();
        let view = cx.new(|cx| ExtensionDetails::new(entry, languages, cx));
        workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
    });
}

/// A registry extension's page: what it is, its versions and its README.
pub struct ExtensionDetails {
    entry: Entry,
    readme: Option<Result<Entity<Markdown>, String>>,
    focus_handle: FocusHandle,
}

impl ExtensionDetails {
    fn new(entry: Entry, languages: Arc<language::LanguageRegistry>, cx: &mut Context<Self>) -> Self {
        let registry = RegistryState::global(cx);
        cx.observe(&registry, |_, _, cx| cx.notify()).detach();
        if let Some(host) = ExtensionHost::global(cx) {
            cx.observe(&host, |_, _, cx| cx.notify()).detach();
        }
        if let Some(url) = entry.readme.clone() {
            let client = cx.http_client();
            cx.spawn(async move |this, cx| {
                let text = registry::fetch_text(&client, &url).await;
                this.update(cx, |this, cx| {
                    this.readme = Some(match text {
                        Ok(text) => Ok(cx.new(|cx| Markdown::new(text.into(), Some(languages), None, cx))),
                        Err(e) => Err(format!("{e:#}")),
                    });
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        Self { entry, readme: None, focus_handle: cx.focus_handle() }
    }
}

impl Render for ExtensionDetails {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let entry = self.entry.clone();
        let (api, platform) = (crate::compat::API_VERSION, crate::process::platform());

        let mut title = v_flex().gap_1().flex_1().min_w_0().child(Label::new(entry.name().to_string()).size(LabelSize::Large).weight(FontWeight::BOLD));
        let mut byline = h_flex().gap_2().child(Label::new(entry.id.clone()).size(LabelSize::Small).color(Color::Muted));
        if let Some(author) = &entry.author {
            byline = byline.child(Label::new(format!("by {author}")).size(LabelSize::Small).color(Color::Muted));
        }
        if let Some(repository) = entry.repository.clone() {
            byline = byline.child(
                Button::new("forge-ext-details-repository", "Repository")
                    .style(ButtonStyle::Transparent)
                    .size(ButtonSize::Compact)
                    .start_icon(Icon::new(IconName::Github).size(IconSize::XSmall))
                    .on_click(move |_, _, cx| cx.open_url(&repository)),
            );
        }
        title = title.child(byline);
        if let Some(description) = &entry.description {
            title = title.child(Label::new(description.clone()).color(Color::Muted));
        }
        let header = h_flex().gap_3().items_start().child(Icon::new(IconName::Blocks).size(IconSize::XLarge).color(Color::Muted)).child(title).child(action_button("forge-ext-details-action", &entry, cx));

        let mut versions = v_flex().gap_1();
        let installable = registry::installable(&entry, api, &platform, true);
        for (i, version) in entry.versions.iter().rev().enumerate() {
            let candidate = installable.iter().find(|c| c.version.version == version.version).cloned();
            let mut row = h_flex().gap_2().child(Label::new(version.version.clone()).size(LabelSize::Small)).children(version.published.clone().map(|p| Label::new(p).size(LabelSize::XSmall).color(Color::Muted)));
            row = match candidate {
                Some(candidate) => {
                    let name = entry.name().to_string();
                    row.child(
                        Button::new(("forge-ext-details-version", i), "Install this version")
                            .style(ButtonStyle::Transparent)
                            .size(ButtonSize::Compact)
                            .on_click(move |_, window, cx| install(name.clone(), candidate.clone(), window, cx)),
                    )
                }
                None => row.child(Label::new("not for this Forge or platform").size(LabelSize::XSmall).color(Color::Muted)),
            };
            versions = versions.child(row);
        }

        let readme: AnyElement = match &self.readme {
            None if entry.readme.is_none() => Label::new("No README.").color(Color::Muted).into_any_element(),
            None => Label::new("Loading the README…").color(Color::Muted).into_any_element(),
            Some(Err(e)) => Label::new(format!("Could not load the README: {e}")).color(Color::Error).into_any_element(),
            Some(Ok(markdown)) => MarkdownElement::new(markdown.clone(), MarkdownStyle::themed(MarkdownFont::Agent, window, cx)).into_any_element(),
        };

        div().id("forge-ext-details").track_focus(&self.focus_handle).size_full().overflow_y_scroll().bg(colors.editor_background).child(
            v_flex()
                .p_6()
                .gap_4()
                .max_w(gpui::px(900.))
                .child(header)
                .child(v_flex().gap_1().child(Label::new("Versions").size(LabelSize::Small).color(Color::Muted)).child(versions))
                .child(div().border_t_1().border_color(colors.border_variant).pt_4().child(readme)),
        )
    }
}

impl Focusable for ExtensionDetails {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ItemEvent> for ExtensionDetails {}

impl Item for ExtensionDetails {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _: &App) -> SharedString {
        format!("Extension: {}", self.entry.name()).into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Blocks))
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}
