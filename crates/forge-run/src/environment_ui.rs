//! Run › Select Run Environment…, Edit Run Environments… and Set Run Secret…: choosing the
//! environment Run and Debug use, editing `.forge/run.json`, and keeping a secret its
//! `${secret:NAME}` values use in the system keychain.

use std::path::PathBuf;

use editor::Editor;
use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, WeakEntity, Window, actions, div, rems,
};
use menu::{Cancel, Confirm};
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonCommon as _, ButtonStyle, Clickable as _, Color, Disableable as _, Headline, HeadlineSize, Icon, IconName, IconSize, Label,
    LabelCommon as _, LabelSize, StyledExt as _, h_flex, v_flex,
};
use workspace::{ModalView, OpenOptions, Toast, Workspace, notifications::NotificationId};

use crate::RunController;
use crate::environments;

actions!(
    run,
    [
        /// Chooses the run environment (`.forge/run.json`) Run and Debug use.
        SelectRunEnvironment,
        /// Opens the project's run environments (`.forge/run.json`), creating it if needed.
        EditRunEnvironments,
        /// Keeps a secret for `${secret:NAME}` in run environments, in the system keychain.
        SetRunSecret
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &SelectRunEnvironment, window, cx| select(workspace, window, cx));
        workspace.register_action(|workspace, _: &EditRunEnvironments, window, cx| edit(workspace, window, cx));
        workspace.register_action(|workspace, _: &SetRunSecret, window, cx| {
            let Some(root) = local_root(workspace, "Run secrets", cx) else { return };
            ask_secret(workspace, root, None, window, cx);
        });
    })
    .detach();
}

/// The project's first folder, when it is on this machine.
fn local_root(workspace: &mut Workspace, feature: &str, cx: &mut Context<Workspace>) -> Option<PathBuf> {
    if forge_ui::is_remote(workspace.project().read(cx)) {
        forge_ui::show_not_on_remote(workspace, feature, cx);
        return None;
    }
    let root = workspace.project().read(cx).visible_worktrees(cx).next().map(|t| t.read(cx).abs_path().to_path_buf());
    if root.is_none() {
        workspace.show_error(anyhow::anyhow!("Open a folder first."), cx);
    }
    root
}

fn select(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(controller) = RunController::for_workspace(&cx.entity(), cx) else { return };
    let (names, current) = {
        let c = controller.read(cx);
        (c.environments(), c.environment())
    };
    if names.is_empty() {
        return edit(workspace, window, cx);
    }
    let mut choices = vec![forge_ui::pick::Choice::new("No environment").detail(if current.is_none() { "current" } else { "" })];
    choices.extend(names.iter().map(|n| forge_ui::pick::Choice::new(n.clone()).detail(if current.as_ref() == Some(n) { "current" } else { "" })));
    forge_ui::pick::pick(workspace, "Run environment for Run and Debug", choices, window, cx, move |index, _, cx| {
        let chosen = index.checked_sub(1).and_then(|i| names.get(i).cloned());
        controller.update(cx, |c, cx| c.select_environment(chosen, cx));
    });
}

fn edit(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(root) = local_root(workspace, "Run environments", cx) else { return };
    let path = root.join(environments::FILE);
    if !path.exists() {
        let created = path.parent().map(std::fs::create_dir_all).transpose().and_then(|_| std::fs::write(&path, environments::TEMPLATE));
        if let Err(error) = created {
            workspace.show_error(anyhow::Error::from(error).context("creating .forge/run.json"), cx);
            return;
        }
    }
    workspace.open_abs_path(path, OpenOptions::default(), window, cx).detach();
}

/// Asks for a secret's value (and its name, unless given) and keeps it in the keychain.
pub fn ask_secret(workspace: &mut Workspace, root: PathBuf, name: Option<String>, window: &mut Window, cx: &mut Context<Workspace>) {
    let weak = workspace.weak_handle();
    workspace.toggle_modal(window, cx, |window, cx| SecretModal::new(weak, root, name, window, cx));
}

pub struct SecretModal {
    workspace: WeakEntity<Workspace>,
    root: PathBuf,
    /// Asked for by a run that needs it: the name is fixed.
    needed: bool,
    name: Entity<Editor>,
    value: Entity<Editor>,
    error: Option<SharedString>,
    busy: bool,
}

impl SecretModal {
    fn new(workspace: WeakEntity<Workspace>, root: PathBuf, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let needed = name.is_some();
        let name_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("API_KEY", window, cx);
            if let Some(name) = &name {
                editor.set_text(name.clone(), window, cx);
                editor.set_read_only(true);
            }
            editor
        });
        let value = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_masked(true, cx);
            editor.set_placeholder_text("Value", window, cx);
            editor
        });
        let focus = if needed { value.focus_handle(cx) } else { name_editor.focus_handle(cx) };
        window.focus(&focus, cx);
        Self { workspace, root, needed, name: name_editor, value, error: None, busy: false }
    }

    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.save(window, cx);
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let name = self.name.read(cx).text(cx).trim().to_string();
        let value = self.value.read(cx).text(cx);
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-') {
            self.error = Some("Name it with letters, digits, _ . or -, as ${secret:NAME} uses it.".into());
            cx.notify();
            return;
        }
        if value.is_empty() {
            self.error = Some("Enter the value.".into());
            cx.notify();
            return;
        }
        self.busy = true;
        cx.notify();
        let write = cx.write_credentials(&environments::secret_url(&self.root, &name), "forge", value.as_bytes());
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            match write.await {
                Ok(()) => {
                    this.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
                    struct SecretSaved;
                    let message = format!("Saved the run secret {name} in the system keychain. Run again to use it.");
                    workspace.update(cx, |ws, cx| ws.show_toast(Toast::new(NotificationId::unique::<SecretSaved>(), message).autohide(), cx)).ok();
                }
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.busy = false;
                        this.error = Some(format!("The keychain refused it: {error:#}").into());
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();
    }
}

impl EventEmitter<DismissEvent> for SecretModal {}
impl ModalView for SecretModal {}

impl Focusable for SecretModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.needed { self.value.focus_handle(cx) } else { self.name.focus_handle(cx) }
    }
}

impl Render for SecretModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let field = |label: &'static str, editor: Entity<Editor>, cx: &App| {
            v_flex()
                .gap_1()
                .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                .child(div().px_2().py_1().rounded_md().border_1().border_color(cx.theme().colors().border).child(editor))
        };
        let intro = if self.needed {
            "The run environment needs this secret. It is kept in the system keychain, never in a file."
        } else {
            "For ${secret:NAME} in .forge/run.json. It is kept in the system keychain, never in a file."
        };
        v_flex()
            .key_context("RunSecretModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_2(cx)
            .w(rems(30.))
            .p_3()
            .gap_3()
            .child(
                h_flex()
                    .gap_1p5()
                    .child(Icon::new(IconName::Lock).size(IconSize::Small).color(Color::Muted))
                    .child(Headline::new("Run Secret").size(HeadlineSize::XSmall)),
            )
            .child(Label::new(intro).size(LabelSize::Small).color(Color::Muted))
            .child(field("Name", self.name.clone(), cx))
            .child(field("Value", self.value.clone(), cx))
            .children(self.error.clone().map(|e| Label::new(e).size(LabelSize::Small).color(Color::Error)))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(Button::new("secret-cancel", "Cancel").style(ButtonStyle::Subtle).on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))))
                    .child(
                        Button::new("secret-save", if self.busy { "Saving…" } else { "Save" })
                            .style(ButtonStyle::Filled)
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    ),
            )
    }
}
