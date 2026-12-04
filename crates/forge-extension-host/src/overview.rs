//! The Extensions panel: every extension as a card (what it is, where it comes from,
//! whether it is working, the panels and commands it adds) with its actions, plus
//! installing new ones.

use crate::{
    host::{ExtensionHost, LoadedExtension, Origin},
    panel::{ShowPanel, ToggleFocus},
};
use editor::{Editor, EditorEvent};
use gpui::{
    Action as _, AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use std::sync::Arc;
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonCommon as _, ButtonSize, ButtonStyle, Clickable as _, Color, ContextMenu, Disableable as _, Icon, IconButton, IconName, IconSize, Indicator, Label, LabelCommon as _, LabelSize,
    PopoverMenu, Tooltip, h_flex, v_flex,
};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent, PanelHandle},
};

/// What the panel lists.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum View {
    Installed,
    Browse,
}

pub struct ExtensionsPanel {
    host: Entity<ExtensionHost>,
    registry: Entity<crate::browse::RegistryState>,
    view: View,
    focus_handle: FocusHandle,
    position: DockPosition,
    search: Entity<Editor>,
    _subscriptions: Vec<Subscription>,
}

impl ExtensionsPanel {
    pub fn new(host: Entity<ExtensionHost>, workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let weak = workspace.weak_handle();
        let handle = window.window_handle();
        host.update(cx, |h, cx| h.set_workspace(weak, handle, cx));
        let search = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search extensions", window, cx);
            editor
        });
        let registry = crate::browse::RegistryState::global(cx);
        let subscriptions = vec![
            cx.observe(&host, |_, _, cx| cx.notify()),
            cx.observe(&registry, |_, _, cx| cx.notify()),
            cx.subscribe(&search, |_, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::Edited { .. }) {
                    cx.notify();
                }
            }),
        ];
        Self {
            host,
            registry,
            view: View::Installed,
            focus_handle: cx.focus_handle(),
            position: forge_ui::dock_position::load(<Self as Panel>::panel_key(), cx).unwrap_or(DockPosition::Right),
            search,
            _subscriptions: subscriptions,
        }
    }

    pub fn show_view(&mut self, view: View, cx: &mut Context<Self>) {
        self.view = view;
        let registry = &self.registry;
        if view == View::Browse && !registry.read(cx).loading {
            registry.update(cx, |r, cx| r.refresh(cx));
        }
        cx.notify();
    }

    fn view_switch(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = |id: &'static str, label: &'static str, view: View, current: View, cx: &mut Context<Self>| {
            Button::new(id, label)
                .style(if view == current { ButtonStyle::Filled } else { ButtonStyle::Subtle })
                .size(ButtonSize::Compact)
                .on_click(cx.listener(move |this, _, _, cx| this.show_view(view, cx)))
        };
        h_flex().gap_0p5().child(tab("forge-ext-view-installed", "Installed", View::Installed, self.view, cx)).child(tab("forge-ext-view-browse", "Browse", View::Browse, self.view, cx))
    }

    fn render_browse(&self, query: &str, cx: &mut Context<Self>) -> AnyElement {
        let registry = self.registry.read(cx);
        let mut list = v_flex().gap_2().p_2();
        if let Some(offline) = registry.fetched.as_ref().and_then(|f| f.offline.clone()) {
            list = list.child(Label::new(format!("Showing the last copy of the registry: {offline}")).size(LabelSize::XSmall).color(Color::Warning));
        }
        if registry.fetched.is_none() {
            let message = match (&registry.error, registry.loading) {
                (_, true) => Label::new("Reading the extension registry…").size(LabelSize::Small).color(Color::Muted),
                (Some(e), false) => Label::new(format!("Could not read the extension registry ({}): {e}", registry.url)).size(LabelSize::Small).color(Color::Error),
                (None, false) => Label::new("The extension registry hasn't been read yet.").size(LabelSize::Small).color(Color::Muted),
            };
            return list.child(message).into_any_element();
        }
        let entries: Vec<crate::registry::Entry> = registry.entries().iter().filter(|e| e.matches(query)).cloned().collect();
        let total = registry.entries().len();
        if total == 0 {
            list = list.child(Label::new("No extensions are published in the registry yet.").size(LabelSize::Small).color(Color::Muted));
        } else if entries.is_empty() {
            list = list.child(Label::new("No extension matches.").size(LabelSize::Small).color(Color::Muted));
        }
        let colors = cx.theme().colors().clone();
        for (i, entry) in entries.into_iter().enumerate() {
            let action = crate::browse::action_button(SharedString::from(format!("forge-ext-browse-action-{i}")), &entry, cx);
            let mut subtitle = h_flex().gap_1();
            if let Some(author) = &entry.author {
                subtitle = subtitle.child(Label::new(author.clone()).size(LabelSize::XSmall).color(Color::Muted));
            }
            if !entry.categories.is_empty() {
                subtitle = subtitle.child(Label::new(entry.categories.join(", ")).size(LabelSize::XSmall).color(Color::Muted));
            }
            let mut card = v_flex()
                .id(("forge-extension-browse-card", i))
                .gap_1()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(colors.border_variant)
                .bg(colors.surface_background)
                .cursor_pointer()
                .hover(|el| el.border_color(colors.border))
                .child(
                    h_flex()
                        .gap_2()
                        .w_full()
                        .child(Icon::new(IconName::Blocks).color(Color::Muted))
                        .child(v_flex().flex_1().min_w_0().child(Label::new(entry.name().to_string()).weight(FontWeight::MEDIUM).truncate()).child(subtitle))
                        .child(action),
                );
            if let Some(description) = &entry.description {
                card = card.child(Label::new(description.clone()).size(LabelSize::Small).color(Color::Muted));
            }
            let entry_for_click = entry.clone();
            list = list.child(card.on_click(move |_, window, cx| crate::browse::open_details(entry_for_click.clone(), window, cx)));
        }
        list.into_any_element()
    }

    fn install_menu() -> impl IntoElement {
        PopoverMenu::new("forge-extensions-install")
            .trigger(Button::new("forge-extensions-install-button", "Install").style(ButtonStyle::Filled).size(ButtonSize::Compact).start_icon(Icon::new(IconName::Plus).size(IconSize::XSmall)))
            .menu(|window, cx| {
                Some(ContextMenu::build(window, cx, |menu, _, _| {
                    menu.entry("From the Registry…", None, |window, cx| window.dispatch_action(Box::new(crate::browse::InstallFromRegistry), cx))
                        .entry("From a Package (.forgeext)…", None, |_, cx| crate::install::install_from_package(cx))
                        .entry("From a Folder…", None, |_, cx| crate::install::install_from_folder(cx))
                        .separator()
                        .entry("Reveal Extensions Folder", None, |_, cx| {
                            let dir = paths::data_dir().join("extensions");
                            std::fs::create_dir_all(&dir).ok();
                            cx.reveal_path(&dir);
                        })
                }))
            })
    }

    fn render_empty(&self) -> AnyElement {
        v_flex()
            .p_4()
            .gap_2()
            .child(Label::new("No extensions yet").weight(FontWeight::MEDIUM))
            .child(
                Label::new("Extensions add panels, tabs and commands to Forge. They are shared as .forgeext packages: install one with Install above.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .into_any_element()
    }

    fn render_card(&self, index: usize, extension: &LoadedExtension, cx: &App) -> AnyElement {
        let host = self.host.read(cx);
        let colors = cx.theme().colors();
        let errors = host.errors_of(&extension.id);
        let origin = host.origin(&extension.id);
        let panels: Vec<_> = host.panels.iter().filter(|p| p.extension.as_deref() == Some(extension.id.as_str())).cloned().collect();
        let commands: Vec<_> = host.commands.iter().filter(|c| c.extension.as_deref() == Some(extension.id.as_str())).cloned().collect();

        let status = if let Some(reason) = host.inactive_reason(&extension.id) {
            h_flex()
                .gap_1()
                .child(Indicator::dot().color(Color::Warning))
                .child(Label::new(match reason {
                    crate::host::Inactive::Incompatible(_) => "Incompatible",
                    crate::host::Inactive::Disabled => "Disabled",
                }).size(LabelSize::XSmall).color(Color::Warning))
        } else if errors.is_empty() {
            h_flex().gap_1().child(Indicator::dot().color(Color::Success)).child(Label::new("Running").size(LabelSize::XSmall).color(Color::Muted))
        } else {
            h_flex().gap_1().child(Indicator::dot().color(Color::Error)).child(Label::new("Error").size(LabelSize::XSmall).color(Color::Error))
        };

        let header = h_flex()
            .gap_2()
            .w_full()
            .child(Icon::new(IconName::Blocks).color(Color::Muted))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(Label::new(extension.name.clone()).weight(FontWeight::MEDIUM).truncate())
                            .children(extension.version.clone().map(|v| Label::new(v).size(LabelSize::XSmall).color(Color::Muted))),
                    )
                    .child(Label::new(origin.label()).size(LabelSize::XSmall).color(Color::Muted)),
            )
            .child(status)
            .child(self.actions_menu(index, extension, origin));

        let update = crate::browse::update_for(&extension.id, cx);
        let dimmed = host.inactive_reason(&extension.id).is_some();
        let mut card = v_flex().id(("forge-extension-card", index)).when(dimmed, |el| el.opacity(0.7)).gap_2().p_2().rounded_md().border_1().border_color(colors.border_variant).bg(colors.surface_background).child(header);
        if let Some(description) = &extension.description {
            card = card.child(Label::new(description.clone()).size(LabelSize::Small).color(Color::Muted));
        }
        for (kind, names) in [("Themes", &extension.themes.themes), ("Icon themes", &extension.themes.icon_themes)] {
            if !names.is_empty() {
                card = card.child(Label::new(format!("{kind}: {}", names.join(", "))).size(LabelSize::Small).color(Color::Muted));
            }
        }
        if !panels.is_empty() {
            let mut row = h_flex().gap_1().flex_wrap();
            for (i, panel) in panels.iter().enumerate() {
                let icon = forge_ui::named_icon(&panel.icon, IconName::Sparkle);
                let action = ShowPanel { id: panel.id.clone() };
                row = row.child(
                    Button::new(SharedString::from(format!("forge-ext-{index}-panel-{i}")), panel.title.clone())
                        .style(ButtonStyle::Outlined)
                        .size(ButtonSize::Compact)
                        .start_icon(icon.size(IconSize::XSmall))
                        .tooltip(Tooltip::text("Show this panel"))
                        .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx)),
                );
            }
            card = card.child(section("Panels", row));
        }
        if !commands.is_empty() {
            let mut list = v_flex().gap_0p5();
            for (i, command) in commands.iter().enumerate() {
                let (host, id) = (self.host.clone(), command.id.clone());
                list = list.child(
                    Button::new(SharedString::from(format!("forge-ext-{index}-command-{i}")), command.title.clone())
                        .style(ButtonStyle::Transparent)
                        .size(ButtonSize::Compact)
                        .start_icon(Icon::new(IconName::ChevronRight).size(IconSize::XSmall).color(Color::Muted))
                        .tooltip(Tooltip::text("Run this command (also in the Extensions menu and the command palette)"))
                        .on_click(move |_, _, cx| host.read(cx).run_command(&id)),
                );
            }
            card = card.child(section("Commands", list));
        }
        if let Some(candidate) = update {
            let name = extension.name.clone();
            let label = format!("Update to {}", candidate.version.version);
            card = card.child(
                h_flex().child(
                    Button::new(("forge-ext-update", index), label)
                        .style(ButtonStyle::Filled)
                        .size(ButtonSize::Compact)
                        .start_icon(Icon::new(IconName::Download).size(IconSize::XSmall))
                        .on_click(move |_, window, cx| crate::browse::install(name.clone(), candidate.clone(), window, cx)),
                ),
            );
        }
        if let Some(reason) = host.inactive_reason(&extension.id) {
            card = card.child(Label::new(reason.label()).size(LabelSize::XSmall).color(Color::Warning));
        }
        for error in errors.iter().rev().take(3) {
            card = card.child(
                h_flex()
                    .gap_1()
                    .items_start()
                    .child(Icon::new(IconName::XCircle).size(IconSize::XSmall).color(Color::Error))
                    .child(Label::new(error.clone()).size(LabelSize::XSmall).color(Color::Error)),
            );
        }
        card.into_any_element()
    }

    /// ⋯: Reload, Settings, Export, Reveal, Uninstall.
    fn actions_menu(&self, index: usize, extension: &LoadedExtension, origin: Origin) -> AnyElement {
        let (host, id, name, path, has_settings) = (self.host.clone(), extension.id.clone(), extension.name.clone(), extension.path.clone(), extension.has_settings);
        PopoverMenu::new(("forge-ext-actions", index))
            .trigger(IconButton::new(("forge-ext-actions-button", index), IconName::Ellipsis).icon_size(IconSize::Small).tooltip(Tooltip::text("Actions")))
            .menu(move |window, cx| {
                let (host, id, name, path) = (host.clone(), id.clone(), name.clone(), path.clone());
                Some(ContextMenu::build(window, cx, move |mut menu, _, cx| {
                    let (reload_host, reload_id) = (host.clone(), id.clone());
                    menu = menu.entry("Reload", None, move |_, cx| {
                        reload_host.update(cx, |h, cx| {
                            if let Err(e) = h.reload(&reload_id, cx) {
                                h.errors.push(format!("{reload_id}: {e:#}"));
                            }
                        })
                    });
                    if has_settings {
                        let page = format!("ext:{id}");
                        menu = menu.entry("Settings", None, move |window, cx| window.dispatch_action(Box::new(forge_ui::OpenSettingsPage { page: page.clone() }), cx));
                    }
                    let (toggle_host, toggle_id) = (host.clone(), id.clone());
                    let disabled = toggle_host.read(cx).inactive_reason(&id) == Some(&crate::host::Inactive::Disabled);
                    menu = menu.entry(if disabled { "Enable" } else { "Disable" }, None, move |_, cx| {
                        toggle_host.update(cx, |h, cx| {
                            if let Err(e) = h.set_enabled(&toggle_id, disabled, cx) {
                                h.errors.push(format!("{toggle_id}: {e:#}"));
                            }
                        })
                    });
                    let registry = crate::browse::RegistryState::global(cx);
                    if let Some(entry) = registry.read(cx).entry(&id).cloned() {
                        menu = menu.entry("Install Another Version…", None, move |window, cx| crate::browse::open_details(entry.clone(), window, cx));
                    }
                    let export_id = id.clone();
                    menu = menu.entry("Export as Package…", None, move |_, cx| crate::install::export(&export_id, cx));
                    let reveal = path.clone();
                    menu = menu.entry(forge_ui::reveal_label(), None, move |_, cx| cx.reveal_path(&reveal));
                    if origin == Origin::Installed {
                        let (host, id, name) = (host.clone(), id.clone(), name.clone());
                        menu = menu.separator().entry("Uninstall…", None, move |window, cx| {
                            let answer = window.prompt(gpui::PromptLevel::Warning, &format!("Uninstall {name}?"), Some("Its folder is deleted."), &["Uninstall", "Cancel"], cx);
                            let (host, id) = (host.clone(), id.clone());
                            cx.spawn(async move |cx| {
                                if answer.await.ok() == Some(0) {
                                    host.update(cx, |h, cx| {
                                        if let Err(e) = h.uninstall(&id, cx) {
                                            h.errors.push(format!("{id}: {e:#}"));
                                        }
                                    });
                                }
                            })
                            .detach();
                        });
                    }
                    menu
                }))
            })
            .into_any_element()
    }
}

fn section(title: &'static str, content: impl IntoElement) -> impl IntoElement {
    v_flex().gap_1().child(Label::new(title).size(LabelSize::XSmall).color(Color::Muted)).child(content)
}

impl Render for ExtensionsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let handle: Arc<dyn PanelHandle> = Arc::new(cx.entity());
        let header = h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(colors.border)
            .child(forge_ui::panel_grip("extensions-grip", handle, "Extensions", Some(IconName::Blocks)))
            .child(Label::new("Extensions").weight(FontWeight::BOLD))
            .child(div().flex_1())
            .when(self.view == View::Browse, |el| {
                let loading = self.registry.read(cx).loading;
                el.child(
                    IconButton::new("forge-ext-browse-refresh", IconName::RotateCw)
                        .icon_size(IconSize::Small)
                        .disabled(loading)
                        .tooltip(Tooltip::text("Read the registry again"))
                        .on_click(cx.listener(|this, _, _, cx| this.registry.update(cx, |r, cx| r.refresh(cx)))),
                )
            })
            .when(self.view == View::Installed && !crate::browse::available_updates(cx).is_empty(), |el| {
                el.child(
                    Button::new("forge-ext-update-all", "Update All")
                        .style(ButtonStyle::Subtle)
                        .size(ButtonSize::Compact)
                        .start_icon(Icon::new(IconName::Download).size(IconSize::XSmall))
                        .on_click(|_, _, cx| crate::browse::update_all(cx)),
                )
            })
            .child(Self::install_menu());
        let switch = div().px_2().pt_2().child(self.view_switch(cx));

        let query = self.search.read(cx).text(cx).to_lowercase();
        if self.view == View::Browse {
            let browse = self.render_browse(&query, cx);
            return v_flex()
                .key_context("ForgeExtensionsPanel")
                .track_focus(&self.focus_handle)
                .size_full()
                .bg(colors.panel_background)
                .child(header)
                .child(switch)
                .child(div().px_2().pt_2().child(div().px_2().py_1().border_1().border_color(colors.border).rounded_md().bg(colors.editor_background).child(self.search.clone())))
                .child(div().id("forge-extensions-browse").flex_1().overflow_y_scroll().child(browse));
        }
        let host = self.host.read(cx);
        let mut extensions: Vec<LoadedExtension> = host
            .extensions
            .iter()
            .chain(host.inactive.iter().map(|i| &i.info))
            .filter(|e| query.is_empty() || e.name.to_lowercase().contains(&query) || e.description.as_deref().is_some_and(|d| d.to_lowercase().contains(&query)))
            .cloned()
            .collect();
        extensions.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        let total = host.extensions.len() + host.inactive.len();
        let other_errors = host.other_errors();

        let mut list = v_flex().gap_2().p_2();
        if total == 0 {
            list = list.child(self.render_empty());
        } else if extensions.is_empty() {
            list = list.child(Label::new("No extension matches.").size(LabelSize::Small).color(Color::Muted));
        }
        for (i, extension) in extensions.iter().enumerate() {
            list = list.child(self.render_card(i, extension, cx));
        }
        if !other_errors.is_empty() {
            let mut errors = v_flex().gap_1().child(Label::new("Other errors").size(LabelSize::XSmall).color(Color::Muted));
            for error in other_errors.iter().rev().take(5) {
                errors = errors.child(Label::new(error.clone()).size(LabelSize::XSmall).color(Color::Error));
            }
            list = list.child(errors);
        }

        v_flex()
            .key_context("ForgeExtensionsPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(colors.panel_background)
            .child(header)
            .child(switch)
            .when(total > 0, |el| {
                el.child(div().px_2().pt_2().child(div().px_2().py_1().border_1().border_color(colors.border).rounded_md().bg(colors.editor_background).child(self.search.clone())))
            })
            .child(div().id("forge-extensions-overview").flex_1().overflow_y_scroll().child(list))
    }
}

impl Focusable for ExtensionsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for ExtensionsPanel {}

impl Panel for ExtensionsPanel {
    fn persistent_name() -> &'static str {
        "ForgeExtensionsPanel"
    }
    fn panel_key() -> &'static str {
        "ForgeExtensionsPanel"
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        self.position
    }
    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }
    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        self.position = position;
        forge_ui::dock_position::save(Self::panel_key(), position, cx);
        gpui::BorrowAppContext::update_global::<settings::SettingsStore, _>(cx, |_, _| {});
        cx.notify();
    }
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(320.)
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Blocks)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Extensions")
    }
    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(ToggleFocus)
    }
    fn activation_priority(&self) -> u32 {
        8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Each extension gets a card with its panels, commands and own errors; the search box
    /// filters them, and an empty panel explains how to install one.
    #[gpui::test]
    async fn cards_show_what_each_extension_offers(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let params = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init_for_tests(cx);
        });
        let tmp = tempfile::tempdir().unwrap();
        for (id, code) in [
            ("good", "var __forgeExtension = { activate() { const f = __forge.modules['@forge-ide/api'].forge; f.panels.register({ id: 'good.panel', title: 'Good Panel', render: () => null }); f.commands.register('good.run', 'Do It', () => {}); } };"),
            ("broken", "var __forgeExtension = { activate() { throw new Error('boom'); } };"),
        ] {
            let ext = tmp.path().join(id);
            std::fs::create_dir_all(ext.join("dist")).unwrap();
            std::fs::write(ext.join("package.json"), format!(r#"{{"name":"{id}","displayName":"{id} ext","version":"1.0.0","description":"The {id} one","forge":{{}}}}"#)).unwrap();
            std::fs::write(ext.join("dist/extension.js"), code).unwrap();
        }
        let host = cx.update(|cx| ExtensionHost::init(vec![tmp.path().to_path_buf()], cx)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while host.read_with(cx, |h, _| h.commands.is_empty() || h.errors.is_empty()) {
            assert!(Instant::now() < deadline, "the extensions never activated");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
        host.read_with(cx, |h, _| {
            assert_eq!(h.errors_of("broken").len(), 1, "{:?}", h.errors);
            assert!(h.errors_of("good").is_empty());
            assert!(h.other_errors().is_empty());
            assert_eq!(h.commands[0].extension.as_deref(), Some("good"));
            assert_eq!(h.panels[0].extension.as_deref(), Some("good"));
            assert_eq!(h.origin("good"), Origin::Development);
        });

        let project = project::Project::test(params.fs.clone(), [], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, |ws, window, cx| {
            crate::panel::add_panels(host.clone(), ws, window, cx);
            ws.focus_panel::<ExtensionsPanel>(window, cx).unwrap()
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let search = panel.read_with(cx, |p, _| p.search.clone());
        cx.update(|window, cx| search.update(cx, |e, cx| e.set_text("brok", window, cx)));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        // Browse lists the registry: what can be installed, what has an update, what can't run.
        use crate::browse::{EntryState, RegistryState, entry_state, update_for};
        let index = crate::registry::parse_index(&format!(
            r#"{{"version":1,"extensions":[
                {{"id":"good","versions":[{{"version":"1.1.0","packages":[{{"url":"https://r/good.forgeext","sha256":"aa"}}]}}]}},
                {{"id":"fresh","displayName":"Fresh","versions":[{{"version":"0.1.0","engine":"^{}","packages":[{{"url":"https://r/fresh.forgeext","sha256":"bb"}}]}}]}},
                {{"id":"later","versions":[{{"version":"1.0.0","engine":"^99.0.0","packages":[{{"url":"https://r/later.forgeext","sha256":"cc"}}]}}]}}
            ]}}"#,
            crate::compat::API_VERSION
        ))
        .unwrap();
        let registry = cx.update(|_, cx| RegistryState::global(cx));
        cx.update(|_, cx| registry.update(cx, |r, _| {
            r.loading = true; // nothing is fetched in this test
            r.fetched = Some(crate::registry::Fetched { index: std::sync::Arc::new(index.clone()), offline: None });
        }));
        cx.update(|window, cx| {
            search.update(cx, |e, cx| e.set_text("", window, cx));
            panel.update(cx, |p, cx| p.show_view(View::Browse, cx));
            window.refresh();
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let host = host.read(cx);
            // "good" is a development copy here, so the registry doesn't replace it.
            assert!(matches!(entry_state(&index.extensions[0], host), EntryState::Present { update: None, origin: Origin::Development, .. }));
            assert!(matches!(entry_state(&index.extensions[1], host), EntryState::Available(Ok(ref c)) if c.version.version == "0.1.0"));
            assert!(matches!(entry_state(&index.extensions[2], host), EntryState::Available(Err(ref why)) if why.contains("^99.0.0")));
            assert_eq!(update_for("good", cx), None);
        });
    }
}
