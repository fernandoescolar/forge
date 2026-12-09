//! How a thread's entries look: messages, thoughts, tool calls, plans, permission
//! requests, writes to review and sign-in cards. Shared by every view of a thread; the
//! buttons act on the thread itself.

use std::path::PathBuf;

use gpui::TaskExt as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{AnyElement, App, FontWeight, InteractiveElement as _, StatefulInteractiveElement as _, IntoElement, ParentElement as _, SharedString, Styled as _, WeakEntity, Window, div, px};
use markdown::{MarkdownElement, MarkdownFont, MarkdownStyle};
use theme::ActiveTheme as _;
use ui::{Button, ButtonCommon as _, ButtonSize, ButtonStyle, Clickable as _, Color, Disableable as _, Icon, IconButton, IconName, IconSize, Label, LabelCommon as _, LabelSize, Tooltip, h_flex, v_flex};

use crate::diff::DiffView;
use crate::thread::{AuthState, Entry, Thread};

/// Runs `f` on the thread behind a click.
fn on_thread(thread: &WeakEntity<Thread>, f: impl Fn(&mut Thread, &mut Window, &mut gpui::Context<Thread>) + 'static) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    let thread = thread.clone();
    move |_, window, cx| {
        thread.update(cx, |thread, cx| f(thread, window, cx)).ok();
    }
}

/// A message, answer or thought: its text selects with the mouse and copies with ⌘C or
/// the right-click menu, and each code block has a copy button.
pub(crate) fn chat_markdown(md: &gpui::Entity<markdown::Markdown>, ix: usize, window: &Window, cx: &App) -> AnyElement {
    let element = MarkdownElement::new(md.clone(), MarkdownStyle::themed(MarkdownFont::Agent, window, cx)).code_block_renderer(markdown::CodeBlockRenderer::Default {
        copy_button_visibility: markdown::CopyButtonVisibility::AlwaysVisible,
        wrap_button_visibility: markdown::WrapButtonVisibility::Hidden,
        border: false,
    });
    with_copy_menu(gpui::ElementId::NamedInteger("chat-markdown-menu".into(), md.entity_id().as_u64()), md, "Copy Message", true, div().min_w_0().debug_selector(move || format!("chat-markdown-{ix}")).child(element))
}

/// `element`, showing `md`, with the right-click menu that copies the selection (also as
/// Markdown, with `as_markdown`) or all of it (`whole`).
fn with_copy_menu(id: gpui::ElementId, md: &gpui::Entity<markdown::Markdown>, whole: &'static str, as_markdown: bool, element: gpui::Div) -> AnyElement {
    let md = md.clone();
    ui::right_click_menu(id)
        .trigger(move |_, _, _| element)
        .menu(move |window, cx| {
            let focus = window.focused(cx);
            let md = md.clone();
            ui::ContextMenu::build(window, cx, move |menu, _, cx| {
                let markdown = md.read(cx);
                let link = markdown.context_menu_link().cloned();
                let selected_text = markdown.context_menu_selected_text().cloned();
                let selected_markdown = markdown.context_menu_selected_markdown().cloned();
                let all = markdown.source().clone();
                let copy = |text: SharedString| move |_: &mut Window, cx: &mut App| cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_string()));
                menu.when_some(focus, |menu, focus| menu.context(focus))
                    .when_some(link, |menu, url| menu.entry("Copy Link", None, copy(url)).separator())
                    .when_some(selected_text, |menu, text| menu.entry("Copy", Some(Box::new(markdown::Copy)), copy(text)))
                    .when_some(selected_markdown.filter(|_| as_markdown), |menu, text| menu.entry("Copy as Markdown", Some(Box::new(markdown::CopyAsMarkdown)), copy(text)))
                    .entry(whole, None, copy(all))
            })
        })
        .into_any_element()
}

/// Text in a card that selects with the mouse and copies with ⌘C or the right-click menu,
/// as messages do; styled like a `Label`. Shown as plain text (only links stand out), and
/// kept, with its selection, while it stays on screen under the same `id`.
#[derive(gpui::IntoElement)]
pub(crate) struct Text {
    id: SharedString,
    text: SharedString,
    size: LabelSize,
    color: Color,
    weight: Option<FontWeight>,
    buffer_font: bool,
    strikethrough: bool,
}

impl Text {
    /// `id`: unique in the thread view, as `{entry}-{part}`.
    pub(crate) fn new(id: impl Into<SharedString>, text: impl Into<SharedString>) -> Self {
        Self { id: id.into(), text: text.into(), size: LabelSize::Default, color: Color::Default, weight: None, buffer_font: false, strikethrough: false }
    }

    pub(crate) fn size(mut self, size: LabelSize) -> Self {
        self.size = size;
        self
    }

    pub(crate) fn color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }

    pub(crate) fn weight(mut self, weight: FontWeight) -> Self {
        self.weight = Some(weight);
        self
    }

    pub(crate) fn buffer_font(mut self) -> Self {
        self.buffer_font = true;
        self
    }

    pub(crate) fn strikethrough(mut self) -> Self {
        self.strikethrough = true;
        self
    }
}

impl gpui::RenderOnce for Text {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let text = self.text.clone();
        let md = window.use_keyed_state(SharedString::from(format!("entry-text-{}", self.id)), cx, |_, cx| markdown::Markdown::new_text(text, cx));
        if md.read(cx).source() != &self.text {
            let text = self.text.clone();
            md.update(cx, |md, cx| md.replace(text, cx));
        }
        let size = match self.size {
            LabelSize::Large => ui::TextSize::Large.rems(cx),
            LabelSize::Default => ui::TextSize::Default.rems(cx),
            LabelSize::Small => ui::TextSize::Small.rems(cx),
            LabelSize::XSmall => ui::TextSize::XSmall.rems(cx),
            LabelSize::Custom(size) => size,
        };
        let mut base = window.text_style();
        base.font_size = size.into();
        base.color = self.color.color(cx);
        if self.buffer_font {
            let font = theme::theme_settings(cx).buffer_font(cx).clone();
            base.font_family = font.family;
            base.font_fallbacks = font.fallbacks;
            base.font_features = font.features;
            base.font_weight = font.weight;
        }
        if let Some(weight) = self.weight {
            base.font_weight = weight;
        }
        if self.strikethrough {
            base.strikethrough = Some(gpui::StrikethroughStyle { thickness: px(1.), color: Some(base.color) });
        }
        // While it is parsed (a frame, when it shows or changes), the same text unselectable,
        // so the card doesn't jump.
        if md.read(cx).is_parsing() {
            let mut label = Label::new(self.text).size(self.size).color(self.color);
            if let Some(weight) = self.weight {
                label = label.weight(weight);
            }
            if self.buffer_font {
                label = label.buffer_font(cx);
            }
            if self.strikethrough {
                label = label.strikethrough();
            }
            return div().min_w_0().child(label).into_any_element();
        }
        let style = MarkdownStyle { paragraph_line_height: base.line_height, base_text_style: base, paragraph_spacing: px(0.), ..MarkdownStyle::themed(MarkdownFont::Agent, window, cx) };
        let element = MarkdownElement::new(md.clone(), style);
        let id = self.id.clone();
        with_copy_menu(SharedString::from(format!("entry-text-menu-{}", self.id)).into(), &md, "Copy Text", false, div().min_w_0().debug_selector(move || format!("entry-text-{id}")).child(element))
    }
}

/// One entry of a thread, laid out as part of a full-width document.
/// Text that takes the rest of a row and wraps there instead of pushing the row wider.
fn wrapping(text: impl IntoElement) -> gpui::Div {
    div().flex_1().min_w_0().child(text)
}

/// `user_markdown`: the user's message as Markdown, for a user entry (plain text without),
/// or a command's line as a code block.
pub(crate) fn render_entry(thread: &Thread, handle: &WeakEntity<Thread>, ix: usize, entry: &Entry, user_markdown: Option<&gpui::Entity<markdown::Markdown>>, window: &Window, cx: &App) -> AnyElement {
    let colors = cx.theme().colors().clone();
    match entry {
        // Your message stands apart from the agent's work, so turns are easy to find when
        // scrolling back.
        Entry::User(text, context) => v_flex()
            .gap_1p5()
            .px_3()
            .py_2()
            .rounded_md()
            .border_l_2()
            .border_color(colors.text_accent)
            .bg(colors.element_background)
            .child(
                h_flex()
                    .justify_between()
                    .child(h_flex().gap_1p5().child(Icon::new(IconName::Person).size(IconSize::XSmall).color(Color::Accent)).child(Label::new("You").size(LabelSize::Small).color(Color::Accent)))
                    .child(div().flex_1())
                    .when(thread.can_fork_at(ix), |el| {
                        el.child(
                            IconButton::new(("fork-message", ix), IconName::GitBranch)
                                .icon_size(IconSize::XSmall)
                                .icon_color(Color::Muted)
                                .tooltip(Tooltip::text("Fork from here: a new thread that remembers the conversation before this message, with this message to edit"))
                                .on_click(on_thread(handle, move |thread, _, cx| thread.fork_at(ix, cx))),
                        )
                    })
                    .child({
                        let text = text.clone();
                        let files = thread.checkpoint_at(ix).map(|c| c.files.len()).unwrap_or(0);
                        IconButton::new(("edit-message", ix), IconName::Pencil)
                            .icon_size(IconSize::XSmall)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text("Edit and send again"))
                            .on_click(on_thread(handle, move |thread, window, cx| thread.edit_message(ix, text.clone(), files, window, cx)))
                    })
                    .children(thread.checkpoint_at(ix).map(|checkpoint| {
                        let n = checkpoint.files.len();
                        let detail = format!(
                            "The {n} file{} the agent changed after this message go back to how {} then. Changes you made to {} since are lost too. The conversation stays as it is.",
                            if n == 1 { "" } else { "s" },
                            if n == 1 { "it was" } else { "they were" },
                            if n == 1 { "it" } else { "them" },
                        );
                        Button::new(("restore-checkpoint", ix), "Restore checkpoint")
                            .style(ButtonStyle::Subtle)
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .tooltip(Tooltip::text(format!("Put the {n} file{} the agent changed after this message back as they were", if n == 1 { "" } else { "s" })))
                            .on_click(on_thread(handle, move |_, window, cx| {
                                let answer = window.prompt(gpui::PromptLevel::Warning, "Restore this checkpoint?", Some(&detail), &["Restore", "Cancel"], cx);
                                cx.spawn_in(window, async move |this, cx| {
                                    if answer.await == Ok(0) {
                                        this.update(cx, |t, cx| t.restore_checkpoint(ix, cx)).ok();
                                    }
                                })
                                .detach();
                            }))
                    })),
            )
            // Written in Markdown, as messages to agents often are, and shown so.
            .child(match user_markdown {
                Some(md) => chat_markdown(md, ix, window, cx),
                None => wrapping(Text::new(format!("{ix}-message"), text.clone())).into_any_element(),
            })
            .when(!context.is_empty(), |el| {
                el.child(h_flex().gap_2().flex_wrap().children(context.iter().enumerate().map(|(ci, c)| {
                    h_flex().gap_0p5().child(Icon::new(IconName::File).size(IconSize::XSmall).color(Color::Muted)).child(Text::new(format!("{ix}-context-{ci}"), c.clone()).size(LabelSize::Small).color(Color::Muted))
                })))
            })
            .into_any_element(),
        // The turn's header names the agent; its answer reads as plain text.
        Entry::Agent(md) => chat_markdown(md, ix, window, cx),
        Entry::Thought(md) => v_flex()
            .px_2()
            .py_1()
            .border_l_2()
            .border_color(colors.border)
            .child(h_flex().gap_1().child(Icon::new(IconName::ToolThink).size(IconSize::Small).color(Color::Muted)).child(Label::new("Thinking").size(LabelSize::Small).color(Color::Muted)))
            .child(div().opacity(0.7).child(chat_markdown(md, ix, window, cx)))
            .into_any_element(),
        Entry::Tool { id, title, kind, status, detail, terminal, diffs, command, .. } => {
            let terminal_view = terminal.as_ref().and_then(|t| thread.terminal_view(t));
            // The permission request about this tool call, shown inside its card.
            let permission = thread.entries.iter().find_map(|e| match e {
                Entry::Permission { request_id, tool_call_id: Some(tid), options, resolved, diffs, .. } if tid == id => Some((request_id, options, resolved, diffs)),
                _ => None,
            });
            let waiting = permission.is_some_and(|(_, _, resolved, _)| resolved.is_none());
            let permission_diffs: Vec<&DiffView> = match permission {
                Some((_, _, _, pdiffs)) if diffs.is_empty() => pdiffs.iter().collect(),
                _ => Vec::new(),
            };
            let (icon, color) = match status.as_str() {
                "completed" => (IconName::Check, Color::Success),
                "failed" => (IconName::XCircle, Color::Error),
                "in_progress" => (IconName::ArrowCircle, Color::Accent),
                _ => (IconName::Circle, Color::Muted),
            };
            v_flex()
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(if waiting { cx.theme().status().warning_border } else { colors.border })
                .bg(colors.surface_background)
                .child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(if waiting { Icon::new(IconName::Warning).size(IconSize::Small).color(Color::Warning) } else { Icon::new(icon).size(IconSize::Small).color(color) })
                        .child(wrapping(Text::new(format!("{ix}-title"), title.clone()).size(LabelSize::Small)))
                        .when_some((!kind.is_empty()).then(|| kind.clone()), |el, k| el.child(div().flex_none().child(Label::new(k).size(LabelSize::XSmall).color(Color::Muted)))),
                )
                // The command on its own line under what it is for, whole.
                .when_some(command.clone(), |el, c| el.child(div().pl_6().child(wrapping(Text::new(format!("{ix}-command"), c).size(LabelSize::XSmall).color(Color::Muted).buffer_font()))))
                .when_some(detail.clone().filter(|_| terminal_view.is_none()), |el, d| el.child(Text::new(format!("{ix}-detail"), d).size(LabelSize::XSmall).color(Color::Muted).buffer_font()))
                .when_some(terminal_view, |el, view| el.child(div().mt_1().rounded_sm().overflow_hidden().child(view)))
                .children(diffs.iter().chain(permission_diffs).map(|d| render_diff(thread, handle, d, cx)))
                .when_some(permission, |el, (request_id, options, resolved, _)| el.child(render_permission_answer(handle, request_id, options, resolved.as_deref())))
                .into_any_element()
        }
        Entry::Plan(id, items) => v_flex()
            .gap_0p5()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(colors.surface_background)
            .child(Label::new(if id.starts_with("plan:") { "Subagent's plan" } else { "Plan" }).size(LabelSize::Small).weight(FontWeight::BOLD))
            .children(items.iter().enumerate().map(|(pi, (text, status))| {
                let (icon, color) = match status.as_str() {
                    "completed" => (IconName::Check, Color::Success),
                    "in_progress" => (IconName::ArrowRight, Color::Accent),
                    _ => (IconName::Circle, Color::Muted),
                };
                h_flex().gap_2().items_start().child(Icon::new(icon).size(IconSize::XSmall).color(color)).child(wrapping(Text::new(format!("{ix}-plan-{pi}"), text.clone()).size(LabelSize::Small).color(if status == "completed" { Color::Muted } else { Color::Default })))
            }))
            .into_any_element(),
        Entry::Permission { request_id, tool_call_id, title, options, resolved, diffs } => {
            // Shown in its tool call's card when that card is in the thread.
            let in_card = tool_call_id.as_ref().is_some_and(|tid| thread.entries.iter().any(|e| matches!(e, Entry::Tool { id, .. } if id == tid)));
            if in_card {
                return div().into_any_element();
            }
            v_flex()
                .gap_1()
                .px_2()
                .py_1p5()
                .rounded_md()
                .border_1()
                .border_color(if resolved.is_none() { cx.theme().status().warning_border } else { colors.border })
                .bg(colors.surface_background)
                .child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(Icon::new(if resolved.is_none() { IconName::Warning } else { IconName::Check }).size(IconSize::Small).color(if resolved.is_none() { Color::Warning } else { Color::Muted }))
                        .child(wrapping(Text::new(format!("{ix}-title"), title.clone()).size(LabelSize::Small))),
                )
                .children(diffs.iter().map(|d| render_diff(thread, handle, d, cx)))
                .child(render_permission_answer(handle, request_id, options, resolved.as_deref()))
                .into_any_element()
        }
        Entry::Review { diff, hunks, reply, outcome } => {
            let selected = hunks.iter().filter(|(_, on)| *on).count();
            let pending = reply.is_some();
            let status = match outcome {
                Some(label) => Label::new(format!("→ {label}"))
                    .size(LabelSize::Small)
                    .color(if *label == "Rejected" { Color::Error } else { Color::Success })
                    .into_any_element(),
                None => h_flex()
                    .gap_1()
                    .child(
                        Button::new(("review-accept", ix), if selected == hunks.len() { "Accept".to_string() } else { format!("Accept selected ({selected}/{})", hunks.len()) })
                            .style(ButtonStyle::Filled)
                            .disabled(selected == 0)
                            .start_icon(Icon::new(IconName::Check).size(IconSize::Small))
                            .on_click(on_thread(handle, move |t, _, cx| t.answer_review(ix, true, cx))),
                    )
                    .child(Button::new(("review-reject", ix), "Reject").start_icon(Icon::new(IconName::Close).size(IconSize::Small)).on_click(on_thread(handle, move |t, _, cx| t.answer_review(ix, false, cx))))
                    .into_any_element(),
            };
            let hunk_list = (pending && hunks.len() > 1).then(|| {
                v_flex().gap_0p5().children(hunks.iter().enumerate().map(|(hi, (hunk, on))| {
                    ui::Checkbox::new(("review-hunk", ix * 1000 + hi), ui::ToggleState::from(*on))
                        .label(format!("{}  +{} −{}", hunk.label(), hunk.new.len(), hunk.old.len()))
                        .on_click({
                            let handle = handle.clone();
                            move |_, _, cx| {
                                handle.update(cx, |t, cx| t.toggle_hunk(ix, hi, cx)).ok();
                            }
                        })
                }))
            });
            let diff_el = render_diff(thread, handle, diff, cx);
            v_flex()
                .gap_1()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().status().info_border)
                .bg(cx.theme().status().info_background)
                .child(h_flex().gap_2().child(Icon::new(IconName::Pencil).size(IconSize::Small).color(Color::Info)).child(Label::new("The agent wants to edit a file").size(LabelSize::Small)))
                .child(diff_el)
                .when_some(hunk_list, |el, list| el.child(list))
                .child(status)
                .into_any_element()
        }
        Entry::Commit { message, files, signoff, signer, origin, state, .. } => render_commit(thread, handle, ix, message, files, (*signoff, signer.as_deref()), *origin, state, cx),
        Entry::Push { plan, origin, state, .. } => render_push(handle, ix, plan, *origin, state, cx),
        Entry::LspEdit { plan, state, .. } => render_edit(thread, handle, ix, plan, state, cx),
        Entry::ExtensionTool { tool, args, state, .. } => render_tool_card(handle, ix, &tool.title, Some(format!("from the {} extension", tool.extension)), args, state, Thread::answer_extension_tool, cx),
        Entry::ForgeTool { name, args, state, .. } => render_tool_card(handle, ix, &crate::thread::forge_tool_title(name), None, args, state, Thread::answer_forge_tool, cx),
        Entry::Remember { note, file, state, .. } => render_remember(thread, handle, ix, note, file, state, cx),
        Entry::Config { changes, state, .. } => render_config(handle, ix, changes, state, cx),
        Entry::Command { command, cwd, state, terminal, exit, .. } => render_command(thread, handle, ix, command, user_markdown, cwd, state, terminal.as_deref(), exit.as_deref(), window, cx),
        Entry::Question { question, options, input, answer, .. } => render_question(handle, ix, question, options, input, answer.as_deref(), cx),
        Entry::Form { message, fields, error, resolved, .. } => render_form(handle, ix, message, fields, error.as_deref(), resolved.as_deref(), cx),
        Entry::Sessions(sessions) => v_flex()
            .gap_0p5()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface_background)
            .child(Label::new(format!("{}'s sessions in this folder", thread.agent_label())).size(LabelSize::Small).weight(FontWeight::MEDIUM))
            .children(sessions.iter().take(30).enumerate().map(|(si, session)| {
                let (id, title) = (session.id.clone(), session.title.clone());
                // "2026-12-04T10:31:00Z" → "2026-12-04 10:31".
                let when = session.updated.as_deref().map(|u| u.chars().take(16).collect::<String>().replace('T', " "));
                h_flex()
                    .gap_2()
                    .child(wrapping(Text::new(format!("{ix}-session-{si}"), title.clone().unwrap_or_else(|| "Untitled session".into())).size(LabelSize::Small)))
                    .children(when.map(|w| Label::new(w).size(LabelSize::XSmall).color(Color::Muted)))
                    .child(
                        Button::new(("open-agent-session", ix * 100 + si), "Open")
                            .style(ButtonStyle::Subtle)
                            .size(ButtonSize::Compact)
                            .tooltip(Tooltip::text("Open it in a thread of its own"))
                            .on_click(on_thread(handle, move |t, _, cx| t.open_agent_session(id.clone(), title.clone(), cx))),
                    )
            }))
            .into_any_element(),
        Entry::System(text, color) => h_flex()
            .gap_1p5()
            .items_start()
            .child(Icon::new(match color {
                Color::Error => IconName::XCircle,
                Color::Warning => IconName::Warning,
                Color::Success => IconName::Check,
                _ => IconName::Info,
            }).size(IconSize::XSmall).color(*color))
            .child(wrapping(Text::new(format!("{ix}-system"), text.clone()).size(LabelSize::Small).color(*color)))
            .into_any_element(),
        Entry::Check(None) => h_flex()
            .gap_1()
            .child(Icon::new(IconName::ArrowCircle).size(IconSize::XSmall).color(Color::Muted))
            .child(Label::new("Checking the changed files…").size(LabelSize::Small).color(Color::Muted))
            .into_any_element(),
        Entry::Check(Some(checks)) => render_check(thread, handle, ix, checks, &colors),
        Entry::Auth { methods, terminal, state } => {
            let name = thread.agent_label();
            let buttons = h_flex().gap_1().flex_wrap().children(methods.iter().enumerate().map(|(mi, m)| {
                let mut b = Button::new(("auth-method", ix * 100 + mi), m.name.clone())
                    .style(if mi == 0 { ButtonStyle::Filled } else { ButtonStyle::Subtle })
                    .start_icon(Icon::new(IconName::Person).size(IconSize::Small))
                    .on_click(on_thread(handle, move |t, window, cx| t.run_auth(ix, mi, window, cx)));
                if let Some(d) = &m.description {
                    b = b.tooltip(Tooltip::text(d.clone()));
                }
                b
            }));
            let body = match state {
                AuthState::Waiting => v_flex().gap_1().child(Label::new("Choose how to sign in. The login runs here, in an embedded terminal.").size(LabelSize::Small).color(Color::Muted)).child(buttons).into_any_element(),
                AuthState::Running(m) => Label::new(format!("{m}: follow the steps below (a browser window may open).")).size(LabelSize::Small).color(Color::Accent).into_any_element(),
                AuthState::Done => Label::new("✓ Signed in").size(LabelSize::Small).color(Color::Success).into_any_element(),
                AuthState::Failed(err) => v_flex().gap_1().child(Text::new(format!("{ix}-auth-error"), format!("Sign-in failed: {err}")).size(LabelSize::Small).color(Color::Error)).child(buttons).into_any_element(),
            };
            v_flex()
                .gap_1()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().status().warning_border)
                .bg(cx.theme().status().warning_background)
                .child(h_flex().gap_2().items_start().child(Icon::new(IconName::Lock).size(IconSize::Small).color(Color::Warning)).child(wrapping(Label::new(format!("Sign in to {name}")).weight(FontWeight::BOLD))))
                .child(body)
                .when_some(terminal.clone().filter(|_| *state != AuthState::Done), |el, view| el.child(div().mt_1().rounded_sm().overflow_hidden().child(view)))
                .into_any_element()
        }
    }
}

/// The question's buttons, or how it was answered. Allowing once is the main choice;
/// allowing for the session and rejecting sit next to it, each with its icon.
pub(crate) fn render_permission_answer(handle: &WeakEntity<Thread>, request_id: &str, options: &[crate::thread::PermissionOption], resolved: Option<&str>) -> AnyElement {
    if let Some(answer) = resolved {
        let allowed = !answer.starts_with("Cancel") && !answer.to_lowercase().starts_with("no") && !answer.to_lowercase().contains("reject");
        return h_flex()
            .pt_1()
            .gap_1()
            .child(Icon::new(if allowed { IconName::Check } else { IconName::Close }).size(IconSize::XSmall).color(if allowed { Color::Success } else { Color::Muted }))
            .child(wrapping(Text::new(format!("perm-{request_id}-answer"), answer.to_string()).size(LabelSize::XSmall).color(Color::Muted)))
            .into_any_element();
    }
    let mut row = h_flex().pt_1().gap_1().flex_wrap();
    for o in options {
        let (rid, oid, name) = (request_id.to_string(), o.id.clone(), o.name.clone());
        let (style, icon) = match o.kind.as_str() {
            crate::thread::COMMIT_IN_FORGE => (ButtonStyle::Outlined, IconName::GitCommit),
            crate::thread::PUSH_IN_FORGE => (ButtonStyle::Outlined, IconName::ArrowUp),
            "allow_once" => (ButtonStyle::Filled, IconName::Check),
            "allow_always" => (ButtonStyle::Outlined, IconName::CheckDouble),
            k if k.starts_with("reject") => (ButtonStyle::Subtle, IconName::Close),
            _ if o.allow => (ButtonStyle::Outlined, IconName::Check),
            _ => (ButtonStyle::Subtle, IconName::Close),
        };
        row = row.child(
            Button::new(SharedString::from(format!("perm-{request_id}-{}", o.id)), o.name.clone())
                .style(style)
                .size(ButtonSize::Medium)
                .start_icon(Icon::new(icon).size(IconSize::XSmall))
                .on_click(on_thread(handle, move |t, _, cx| t.answer_permission(rid.clone(), Some((oid.clone(), name.clone())), cx))),
        );
    }
    if options.is_empty() {
        let rid = request_id.to_string();
        row = row.child(Button::new(SharedString::from(format!("perm-dismiss-{request_id}")), "Dismiss").on_click(on_thread(handle, move |t, _, cx| t.answer_permission(rid.clone(), None, cx))));
    }
    row.into_any_element()
}

/// A commit the agent proposes: its message and files, whether it is signed off (and as
/// whom), and how the user makes it.
#[allow(clippy::too_many_arguments)]
fn render_commit(thread: &Thread, handle: &WeakEntity<Thread>, ix: usize, message: &str, files: &[PathBuf], (signoff, signer): (bool, Option<&str>), origin: crate::commit_proposal::Origin, state: &crate::commit_proposal::CommitState, cx: &App) -> AnyElement {
    use crate::commit_proposal::{CommitState, Origin, short};
    let colors = cx.theme().colors().clone();
    let root = thread.root().clone();
    let open = state.is_open();
    let headline = match origin {
        Origin::Tool => "The agent proposes a commit",
        Origin::Command => "The agent tried to run git commit; make it from here",
    };
    let file_rows = files.iter().enumerate().map(|(fi, f)| {
        let shown = f.strip_prefix(&root).unwrap_or(f).to_string_lossy().into_owned();
        h_flex().gap_1().child(Icon::new(IconName::File).size(IconSize::XSmall).color(Color::Muted)).child(wrapping(Text::new(format!("{ix}-file-{fi}"), shown).size(LabelSize::Small).buffer_font()))
    });
    let footer = match state {
        CommitState::Committed { sha, .. } => h_flex()
            .gap_1()
            .child(Icon::new(IconName::Check).size(IconSize::XSmall).color(Color::Success))
            .child(Text::new(format!("{ix}-committed"), format!("Committed as {}", short(sha))).size(LabelSize::Small).color(Color::Success))
            .into_any_element(),
        CommitState::Declined => Label::new("→ Declined").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        CommitState::Committing => Label::new("Committing…").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        CommitState::InPanel { .. } => h_flex()
            .gap_1()
            .flex_wrap()
            .child(wrapping(Label::new("Staged and waiting in the Git panel: commit there.").size(LabelSize::Small).color(Color::Accent)))
            .child(Button::new(("commit-decline", ix), "Decline").start_icon(Icon::new(IconName::Close).size(IconSize::Small)).on_click(on_thread(handle, move |t, _, cx| t.decline_commit_proposal(ix, cx))))
            .into_any_element(),
        CommitState::Waiting | CommitState::Failed(_) => h_flex()
            .gap_1()
            .flex_wrap()
            .child(
                Button::new(("commit-now", ix), "Commit")
                    .style(ButtonStyle::Filled)
                    .disabled(message.trim().is_empty())
                    .start_icon(Icon::new(IconName::GitCommit).size(IconSize::Small))
                    .on_click(on_thread(handle, move |t, _, cx| t.commit_proposal(ix, cx))),
            )
            // The Git panel shows the project's repository, not a thread's worktree.
            .when(!thread.in_worktree(), |el| {
                el.child(
                    Button::new(("commit-panel", ix), "Edit in Git panel")
                        .style(ButtonStyle::Outlined)
                        .start_icon(Icon::new(IconName::Pencil).size(IconSize::Small))
                        .on_click(on_thread(handle, move |t, window, cx| t.commit_proposal_in_panel(ix, window, cx))),
                )
            })
            .child(Button::new(("commit-decline", ix), "Decline").start_icon(Icon::new(IconName::Close).size(IconSize::Small)).on_click(on_thread(handle, move |t, _, cx| t.decline_commit_proposal(ix, cx))))
            .into_any_element(),
    };
    let shown_message = match state {
        CommitState::Committed { message, .. } => message.clone(),
        _ if message.trim().is_empty() => "(no message: write one in the Git panel)".to_string(),
        _ => message.to_string(),
    };
    // In the Git panel, its own Signoff toggle decides.
    let signoff_row = matches!(state, CommitState::Waiting | CommitState::Failed(_)).then(|| {
        ui::Checkbox::new(("commit-signoff", ix), ui::ToggleState::from(signoff))
            .label(match signer {
                Some(signer) => format!("Sign off (Signed-off-by: {signer})"),
                None => "Sign off (Signed-off-by: you)".to_string(),
            })
            .on_click({
                let handle = handle.clone();
                move |_, _, cx| {
                    handle.update(cx, |t, cx| t.toggle_commit_signoff(ix, cx)).ok();
                }
            })
    });
    v_flex()
        .gap_1()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(if open { cx.theme().status().info_border } else { colors.border })
        .when(open, |el| el.bg(cx.theme().status().info_background))
        .child(h_flex().gap_2().child(Icon::new(IconName::GitCommit).size(IconSize::Small).color(if open { Color::Info } else { Color::Muted })).child(wrapping(Label::new(headline).size(LabelSize::Small))))
        .child(div().px_2().py_1().rounded_sm().border_1().border_color(colors.border).bg(colors.editor_background).child(Text::new(format!("{ix}-message"), shown_message).size(LabelSize::Small).buffer_font()))
        .child(v_flex().gap_0p5().children(file_rows))
        .children(signoff_row)
        .when_some(if let CommitState::Failed(e) = state { Some(e.clone()) } else { None }, |el, e| {
            el.child(h_flex().gap_1().items_start().child(Icon::new(IconName::XCircle).size(IconSize::XSmall).color(Color::Error)).child(wrapping(Text::new(format!("{ix}-error"), format!("The commit failed: {e}")).size(LabelSize::Small).color(Color::Error))))
        })
        .child(footer)
        .into_any_element()
}

/// A question from the agent: its options as buttons, a box for another answer, and Skip.
fn render_question(handle: &WeakEntity<Thread>, ix: usize, question: &str, options: &[String], input: &gpui::Entity<editor::Editor>, answer: Option<&str>, cx: &App) -> AnyElement {
    let colors = cx.theme().colors().clone();
    let open = answer.is_none();
    let body = match answer {
        Some("") => Label::new("→ Skipped: the agent decides").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        Some(answer) => h_flex().gap_1().child(Icon::new(IconName::Check).size(IconSize::XSmall).color(Color::Success)).child(wrapping(Text::new(format!("{ix}-answer"), answer.to_string()).size(LabelSize::Small))).into_any_element(),
        None => v_flex()
            .gap_1()
            .when(!options.is_empty(), |el| {
                el.child(h_flex().gap_1().flex_wrap().children(options.iter().enumerate().map(|(oi, option)| {
                    let option = option.clone();
                    Button::new(("question-option", ix * 10 + oi), option.clone())
                        .style(if oi == 0 { ButtonStyle::Filled } else { ButtonStyle::Outlined })
                        .on_click(on_thread(handle, move |t, _, cx| t.answer_question(ix, Some(option.clone()), cx)))
                })))
            })
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        div()
                            .id(("question-input", ix))
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.editor_background)
                            // Enter sends what was written.
                            .on_action({
                                let handle = handle.clone();
                                move |_: &menu::Confirm, _, cx| {
                                    handle.update(cx, |t, cx| t.answer_question(ix, None, cx)).ok();
                                }
                            })
                            .child(input.clone()),
                    )
                    .child(Button::new(("question-send", ix), "Answer").on_click(on_thread(handle, move |t, _, cx| t.answer_question(ix, None, cx))))
                    .child(Button::new(("question-skip", ix), "Skip").style(ButtonStyle::Subtle).tooltip(Tooltip::text("Let the agent decide")).on_click(on_thread(handle, move |t, _, cx| t.answer_question(ix, Some(String::new()), cx)))),
            )
            .into_any_element(),
    };
    v_flex()
        .gap_1p5()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(if open { cx.theme().status().warning_border } else { colors.border })
        .when(open, |el| el.bg(cx.theme().status().warning_background))
        .child(h_flex().gap_2().items_start().child(Icon::new(IconName::Info).size(IconSize::Small).color(if open { Color::Warning } else { Color::Muted })).child(wrapping(Text::new(format!("{ix}-question"), question.to_string()).size(LabelSize::Small).weight(FontWeight::MEDIUM))))
        .child(body)
        .into_any_element()
}

/// A form from the agent: each field (options to pick, text to type, a yes/no), then
/// Submit or Skip; once answered, what was answered.
fn render_form(handle: &WeakEntity<Thread>, ix: usize, message: &str, fields: &[crate::thread::forms::FormField], error: Option<&str>, resolved: Option<&str>, cx: &App) -> AnyElement {
    use crate::thread::forms::FieldKind;
    let colors = cx.theme().colors().clone();
    let open = resolved.is_none();
    let header = h_flex()
        .gap_2()
        .items_start()
        .child(Icon::new(IconName::Info).size(IconSize::Small).color(if open { Color::Warning } else { Color::Muted }))
        .child(wrapping(Text::new(format!("{ix}-message"), message.to_string()).size(LabelSize::Small).weight(FontWeight::MEDIUM)));
    let body = match resolved {
        Some(answer) => h_flex()
            .gap_1()
            .items_start()
            .child(Icon::new(if answer == "Skipped" || answer.starts_with("Cancel") { IconName::Close } else { IconName::Check }).size(IconSize::XSmall).color(Color::Muted))
            .child(wrapping(Text::new(format!("{ix}-answer"), answer.to_string()).size(LabelSize::Small).color(Color::Muted)))
            .into_any_element(),
        None => v_flex()
            .gap_2()
            .children(fields.iter().enumerate().map(|(fi, field)| {
                let id = ix * 1000 + fi * 50;
                let control = match &field.kind {
                    FieldKind::Choice { options, multi, picked } => h_flex()
                        .gap_1()
                        .flex_wrap()
                        .children(options.iter().enumerate().map(|(oi, option)| {
                            let on = picked.contains(&oi);
                            let icon = match (*multi, on) {
                                (_, true) => IconName::Check,
                                (true, false) => IconName::SquarePlus,
                                (false, false) => IconName::Circle,
                            };
                            let mut button = Button::new(("form-option", id + oi), option.title.clone())
                                .style(if on { ButtonStyle::Filled } else { ButtonStyle::Outlined })
                                .start_icon(Icon::new(icon).size(IconSize::XSmall))
                                .on_click(on_thread(handle, move |t, _, cx| t.pick_form_option(ix, fi, oi, cx)));
                            if let Some(d) = &option.description {
                                button = button.tooltip(Tooltip::text(d.clone()));
                            }
                            button
                        }))
                        .into_any_element(),
                    FieldKind::Flag(on) => Button::new(("form-flag", id), if *on { "Yes" } else { "No" })
                        .style(if *on { ButtonStyle::Filled } else { ButtonStyle::Outlined })
                        .start_icon(Icon::new(if *on { IconName::Check } else { IconName::Close }).size(IconSize::XSmall))
                        .on_click(on_thread(handle, move |t, _, cx| t.pick_form_option(ix, fi, 0, cx)))
                        .into_any_element(),
                    FieldKind::Text { input, .. } => div()
                        .id(("form-input", id))
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.editor_background)
                        // Enter sends the form.
                        .on_action({
                            let handle = handle.clone();
                            move |_: &menu::Confirm, _, cx| {
                                handle.update(cx, |t, cx| t.answer_form(ix, true, cx)).ok();
                            }
                        })
                        .child(input.clone())
                        .into_any_element(),
                };
                // With one question, the message is the question: its description would repeat it.
                let description = field.description.clone().filter(|d| d != message && !matches!(field.kind, FieldKind::Text { .. }));
                v_flex()
                    .gap_0p5()
                    .when_some(field.title.clone(), |el, title| el.child(Text::new(format!("{ix}-field-{fi}-title"), if field.required { format!("{title} *") } else { title }).size(LabelSize::XSmall).color(Color::Muted)))
                    .when_some(description, |el, d| el.child(wrapping(Text::new(format!("{ix}-field-{fi}-description"), d).size(LabelSize::Small))))
                    .child(control)
            }))
            .when_some(error.map(str::to_string), |el, e| el.child(Text::new(format!("{ix}-error"), e).size(LabelSize::XSmall).color(Color::Error)))
            .child(
                h_flex()
                    .gap_1()
                    .child(Button::new(("form-submit", ix), "Submit").style(ButtonStyle::Filled).on_click(on_thread(handle, move |t, _, cx| t.answer_form(ix, true, cx))))
                    .child(Button::new(("form-skip", ix), "Skip").style(ButtonStyle::Subtle).tooltip(Tooltip::text("Let the agent decide")).on_click(on_thread(handle, move |t, _, cx| t.answer_form(ix, false, cx)))),
            )
            .into_any_element(),
    };
    v_flex()
        .gap_1p5()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(if open { cx.theme().status().warning_border } else { colors.border })
        .when(open, |el| el.bg(cx.theme().status().warning_background))
        .child(header)
        .child(body)
        .into_any_element()
}

/// A note the agent wants kept in the project's instructions: editable until answered.
fn render_remember(thread: &Thread, handle: &WeakEntity<Thread>, ix: usize, note: &gpui::Entity<editor::Editor>, file: &std::path::Path, state: &crate::forge_tools::EditState, cx: &App) -> AnyElement {
    use crate::forge_tools::EditState;
    let colors = cx.theme().colors().clone();
    let open = state.is_open();
    let shown = file.strip_prefix(thread.root()).unwrap_or(file).to_string_lossy().into_owned();
    let footer = match state {
        EditState::Applied => h_flex().gap_1().child(Icon::new(IconName::Check).size(IconSize::XSmall).color(Color::Success)).child(Text::new(format!("{ix}-kept"), format!("Kept in {shown}")).size(LabelSize::Small).color(Color::Success)).into_any_element(),
        EditState::Declined => Label::new("→ Not kept").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        EditState::Applying => Label::new("Saving…").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        EditState::Waiting | EditState::Failed(_) => h_flex()
            .gap_1()
            .child(Button::new(("remember-keep", ix), "Remember").style(ButtonStyle::Filled).start_icon(Icon::new(IconName::Check).size(IconSize::Small)).on_click(on_thread(handle, move |t, _, cx| t.answer_remember(ix, true, cx))))
            .child(Button::new(("remember-skip", ix), "Don't").start_icon(Icon::new(IconName::Close).size(IconSize::Small)).on_click(on_thread(handle, move |t, _, cx| t.answer_remember(ix, false, cx))))
            .into_any_element(),
    };
    v_flex()
        .gap_1()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(if open { cx.theme().status().info_border } else { colors.border })
        .when(open, |el| el.bg(cx.theme().status().info_background))
        .child(
            h_flex()
                .gap_1()
                .child(Icon::new(IconName::Book).size(IconSize::Small).color(if open { Color::Info } else { Color::Muted }))
                .child(Label::new("The agent wants to remember this for the project, in").size(LabelSize::Small))
                .child(Text::new(format!("{ix}-file"), shown).size(LabelSize::Small).buffer_font()),
        )
        .child(div().px_2().py_1().rounded_sm().border_1().border_color(colors.border).bg(colors.editor_background).child(note.clone()))
        .when(open, |el| el.child(Label::new("Edit it before keeping it, if you like. Agents read it at the start of every new session.").size(LabelSize::XSmall).color(Color::Muted)))
        .when_some(if let EditState::Failed(e) = state { Some(e.clone()) } else { None }, |el, e| {
            el.child(h_flex().gap_1().items_start().child(Icon::new(IconName::XCircle).size(IconSize::XSmall).color(Color::Error)).child(wrapping(Text::new(format!("{ix}-error"), e).size(LabelSize::Small).color(Color::Error))))
        })
        .child(footer)
        .into_any_element()
}

/// A command the agent runs with `run_command`: what and where, *Run* / *Don't* while it
/// waits for the user, then its terminal (live) and how it ended.
#[allow(clippy::too_many_arguments)]
fn render_command(thread: &Thread, handle: &WeakEntity<Thread>, ix: usize, command: &str, command_md: Option<&gpui::Entity<markdown::Markdown>>, cwd: &std::path::Path, state: &crate::forge_tools::EditState, terminal: Option<&str>, exit: Option<&str>, window: &Window, cx: &App) -> AnyElement {
    use crate::forge_tools::EditState;
    let colors = cx.theme().colors().clone();
    let waiting = *state == EditState::Waiting;
    let place = cwd.strip_prefix(thread.root()).ok().filter(|p| !p.as_os_str().is_empty()).map(|p| format!(" in {}", p.display())).unwrap_or_default();
    let terminal_view = terminal.and_then(|t| thread.terminal_view(t));
    let (icon, color) = match state {
        EditState::Waiting => (IconName::Terminal, Color::Info),
        EditState::Applying => (IconName::ArrowCircle, Color::Accent),
        EditState::Applied => (IconName::Check, if exit.is_some_and(|e| e.starts_with("Exit code 0") || e == "It ended.") { Color::Success } else { Color::Warning }),
        EditState::Declined => (IconName::Close, Color::Muted),
        EditState::Failed(_) => (IconName::XCircle, Color::Error),
    };
    v_flex()
        .gap_1()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(if waiting { cx.theme().status().info_border } else { colors.border })
        .when(waiting, |el| el.bg(cx.theme().status().info_background))
        .child(
            h_flex()
                .gap_1()
                .child(div().flex_none().child(Icon::new(icon).size(IconSize::Small).color(color)))
                .child(div().flex_none().child(Label::new(if waiting { "The agent wants to run" } else { "Ran" }).size(LabelSize::Small).color(Color::Muted)))
                .when(!place.is_empty(), |el| el.child(wrapping(Text::new(format!("{ix}-place"), place).size(LabelSize::Small).color(Color::Muted)))),
        )
        // The command on its own, to select and copy; a long one stays inside the card.
        .child(match command_md {
            Some(md) => chat_markdown(md, ix, window, cx),
            None => wrapping(Text::new(format!("{ix}-command"), command.to_string()).size(LabelSize::Small).buffer_font()).into_any_element(),
        })
        .when_some(terminal_view, |el, view| el.child(div().mt_1().rounded_sm().overflow_hidden().child(view)))
        .when_some(exit.map(str::to_string), |el, exit| el.child(Text::new(format!("{ix}-exit"), exit).size(LabelSize::XSmall).color(Color::Muted)))
        .when(waiting, |el| {
            el.child(
                h_flex()
                    .gap_1()
                    .child(Button::new(("command-run", ix), "Run").style(ButtonStyle::Filled).start_icon(Icon::new(IconName::PlayFilled).size(IconSize::Small)).on_click(on_thread(handle, move |t, window, cx| t.answer_command(ix, true, window, cx))))
                    .child(Button::new(("command-skip", ix), "Don't").start_icon(Icon::new(IconName::Close).size(IconSize::Small)).on_click(on_thread(handle, move |t, window, cx| t.answer_command(ix, false, window, cx)))),
            )
        })
        .into_any_element()
}

/// Settings and key bindings the agent wants to change: each one with its value before and
/// after, and *Apply* / *Discard*.
fn render_config(handle: &WeakEntity<Thread>, ix: usize, changes: &[crate::configure::ConfigChange], state: &crate::forge_tools::EditState, cx: &App) -> AnyElement {
    use crate::configure::ConfigChange;
    use crate::forge_tools::EditState;
    let colors = cx.theme().colors().clone();
    let open = state.is_open();
    let value = |v: Option<&serde_json::Value>, unset: &str| v.map(|v| v.to_string()).unwrap_or_else(|| unset.to_string());
    let rows = changes.iter().enumerate().map(|(ci, change)| {
        let (what, place, before, after) = match change {
            ConfigChange::Setting(s) => (s.title.clone(), format!("{} · {}", s.page, s.path.join(".")), value(s.before.as_ref(), "default"), value(s.after.as_ref(), "default")),
            ConfigChange::Binding(b) => (
                b.keys.clone(),
                format!("keymap.json{}", b.context.as_ref().map(|c| format!(" · when {c}")).unwrap_or_default()),
                b.before.clone().map(|line| line.split(" → ").nth(1).unwrap_or(&line).to_string()).unwrap_or_else(|| "nothing".into()),
                match (&b.action, &b.args) {
                    (None, _) => "nothing".into(),
                    (Some(a), None) => a.clone(),
                    (Some(a), Some(args)) => format!("{a} {args}"),
                },
            ),
        };
        v_flex()
            .gap_0p5()
            .child(h_flex().gap_1().flex_wrap().child(Text::new(format!("{ix}-change-{ci}-what"), what).size(LabelSize::Small).weight(gpui::FontWeight::MEDIUM)).child(Text::new(format!("{ix}-change-{ci}-place"), place).size(LabelSize::XSmall).color(Color::Muted)))
            .child(
                h_flex()
                    .gap_1()
                    .child(Text::new(format!("{ix}-change-{ci}-before"), before).size(LabelSize::Small).buffer_font().color(Color::Muted).strikethrough())
                    .child(Icon::new(IconName::ArrowRight).size(IconSize::XSmall).color(Color::Muted))
                    .child(Text::new(format!("{ix}-change-{ci}-after"), after).size(LabelSize::Small).buffer_font().color(Color::Success)),
            )
    });
    let footer = match state {
        EditState::Applied => h_flex().gap_1().child(Icon::new(IconName::Check).size(IconSize::XSmall).color(Color::Success)).child(Label::new("Applied").size(LabelSize::Small).color(Color::Success)).into_any_element(),
        EditState::Declined => Label::new("→ Discarded").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        EditState::Applying => Label::new("Applying…").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        EditState::Waiting | EditState::Failed(_) => h_flex()
            .gap_1()
            .child(Button::new(("config-apply", ix), "Apply").style(ButtonStyle::Filled).start_icon(Icon::new(IconName::Check).size(IconSize::Small)).on_click(on_thread(handle, move |t, _, cx| t.answer_config(ix, true, cx))))
            .child(Button::new(("config-discard", ix), "Discard").start_icon(Icon::new(IconName::Close).size(IconSize::Small)).on_click(on_thread(handle, move |t, _, cx| t.answer_config(ix, false, cx))))
            .into_any_element(),
    };
    v_flex()
        .gap_1()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(if open { cx.theme().status().info_border } else { colors.border })
        .when(open, |el| el.bg(cx.theme().status().info_background))
        .child(
            h_flex()
                .gap_1()
                .child(Icon::new(IconName::Settings).size(IconSize::Small).color(if open { Color::Info } else { Color::Muted }))
                .child(Label::new("The agent wants to change Forge's setup").size(LabelSize::Small)),
        )
        .child(v_flex().gap_1p5().px_2().py_1().rounded_sm().border_1().border_color(colors.border).bg(colors.editor_background).children(rows))
        .when_some(if let EditState::Failed(e) = state { Some(e.clone()) } else { None }, |el, e| {
            el.child(h_flex().gap_1().items_start().child(Icon::new(IconName::XCircle).size(IconSize::XSmall).color(Color::Error)).child(wrapping(Text::new(format!("{ix}-error"), e).size(LabelSize::Small).color(Color::Error))))
        })
        .child(footer)
        .into_any_element()
}

/// An agent's call to an extension's tool, waiting for the user: which extension, which
/// tool, and with what.
/// A tool call that waits for the user: what runs (`title`, from `source`), its arguments,
/// and Allow / Deny, which call `answer`.
#[allow(clippy::too_many_arguments)]
fn render_tool_card(
    handle: &WeakEntity<Thread>,
    ix: usize,
    title: &str,
    source: Option<String>,
    args: &serde_json::Value,
    state: &crate::forge_tools::EditState,
    answer: fn(&mut Thread, usize, bool, &mut Window, &mut gpui::Context<Thread>),
    cx: &App,
) -> AnyElement {
    use crate::forge_tools::EditState;
    let colors = cx.theme().colors().clone();
    let open = state.is_open();
    // Each argument on a line: `name: value`, long values cut.
    let shown = |v: &serde_json::Value| {
        let text = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
        if text.chars().count() > 300 { format!("{}…", text.chars().take(300).collect::<String>()) } else { text }
    };
    let rows: Vec<(String, String)> = match args {
        serde_json::Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), shown(v))).collect(),
        serde_json::Value::Null => vec![],
        other => vec![(String::new(), shown(other))],
    };
    let footer = match state {
        EditState::Applied => h_flex().gap_1().child(Icon::new(IconName::Check).size(IconSize::XSmall).color(Color::Success)).child(Label::new("Ran").size(LabelSize::Small).color(Color::Success)).into_any_element(),
        EditState::Declined => Label::new("→ Not allowed").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        EditState::Applying => Label::new("Running…").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        EditState::Waiting => h_flex()
            .gap_1()
            .child(Button::new(("ext-tool-allow", ix), "Allow").style(ButtonStyle::Filled).start_icon(Icon::new(IconName::Check).size(IconSize::Small)).on_click(on_thread(handle, move |t, window, cx| answer(t, ix, true, window, cx))))
            .child(Button::new(("ext-tool-deny", ix), "Deny").start_icon(Icon::new(IconName::Close).size(IconSize::Small)).on_click(on_thread(handle, move |t, window, cx| answer(t, ix, false, window, cx))))
            .into_any_element(),
        EditState::Failed(e) => h_flex().gap_1().items_start().child(Icon::new(IconName::XCircle).size(IconSize::XSmall).color(Color::Error)).child(wrapping(Text::new(format!("{ix}-error"), e.clone()).size(LabelSize::Small).color(Color::Error))).into_any_element(),
    };
    v_flex()
        .gap_1()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(if open { cx.theme().status().warning_border } else { colors.border })
        .when(open, |el| el.bg(cx.theme().status().warning_background))
        .child(
            h_flex()
                .gap_1()
                .child(Icon::new(IconName::Sparkle).size(IconSize::Small).color(if open { Color::Warning } else { Color::Muted }))
                .child(Label::new("The agent wants to run").size(LabelSize::Small))
                .child(Text::new(format!("{ix}-title"), title.to_string()).size(LabelSize::Small).weight(FontWeight::MEDIUM))
                .children(source.map(|s| Text::new(format!("{ix}-source"), s).size(LabelSize::Small).color(Color::Muted))),
        )
        .when(!rows.is_empty(), |el| {
            el.child(v_flex().px_2().py_1().rounded_sm().border_1().border_color(colors.border).bg(colors.editor_background).children(rows.into_iter().enumerate().map(|(ai, (k, v))| {
                h_flex()
                    .gap_2()
                    .items_start()
                    .when(!k.is_empty(), |el| el.child(div().flex_none().child(Text::new(format!("{ix}-arg-{ai}-name"), k).size(LabelSize::Small).color(Color::Muted))))
                    .child(wrapping(Text::new(format!("{ix}-arg-{ai}"), v).size(LabelSize::Small).buffer_font()))
            })))
        })
        .child(footer)
        .into_any_element()
}

/// A language-server edit the agent asks for: what it does and the files it touches.
fn render_edit(thread: &Thread, handle: &WeakEntity<Thread>, ix: usize, plan: &crate::forge_tools::EditPlan, state: &crate::forge_tools::EditState, cx: &App) -> AnyElement {
    use crate::forge_tools::{EditKind, EditState};
    use crate::push_proposal::plural;
    let colors = cx.theme().colors().clone();
    let open = state.is_open();
    let root = thread.root().clone();
    let files = plan.files.iter().enumerate().map(|(fi, f)| {
        let shown = f.strip_prefix(&root).unwrap_or(f).to_string_lossy().into_owned();
        h_flex().gap_1().child(Icon::new(IconName::File).size(IconSize::XSmall).color(Color::Muted)).child(wrapping(Text::new(format!("{ix}-file-{fi}"), shown).size(LabelSize::Small).buffer_font()))
    });
    let (headline, button) = match &plan.kind {
        EditKind::Rename { symbol, new_name } => (
            h_flex()
                .gap_1()
                .child(Label::new("The agent wants to rename").size(LabelSize::Small))
                .child(Text::new(format!("{ix}-symbol"), symbol.clone()).size(LabelSize::Small).buffer_font())
                .child(Label::new("→").size(LabelSize::Small).color(Color::Muted))
                .child(Text::new(format!("{ix}-new-name"), new_name.clone()).size(LabelSize::Small).buffer_font().color(Color::Accent)),
            "Rename",
        ),
        EditKind::CodeAction { title } => (h_flex().gap_1().child(Label::new("The agent wants to apply").size(LabelSize::Small)).child(wrapping(Text::new(format!("{ix}-action"), title.clone()).size(LabelSize::Small).color(Color::Accent))), "Apply"),
        EditKind::Format => (h_flex().child(Label::new("The agent wants to format this file").size(LabelSize::Small)), "Format"),
    };
    let detail = match plan.places {
        Some(places) => format!("{} in {}, with the language server", plural(places, "place"), plural(plan.files.len(), "file")),
        None => "With the language server; the changes join this conversation's".to_string(),
    };
    let footer = match state {
        EditState::Applied => h_flex().gap_1().child(Icon::new(IconName::Check).size(IconSize::XSmall).color(Color::Success)).child(Label::new("Done: the files are in this conversation's changes").size(LabelSize::Small).color(Color::Success)).into_any_element(),
        EditState::Declined => Label::new("→ Declined").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        EditState::Applying => Label::new("Working…").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        EditState::Waiting | EditState::Failed(_) => h_flex()
            .gap_1()
            .child(Button::new(("edit-apply", ix), button).style(ButtonStyle::Filled).start_icon(Icon::new(IconName::Check).size(IconSize::Small)).on_click(on_thread(handle, move |t, window, cx| t.apply_edit_proposal(ix, window, cx))))
            .child(Button::new(("edit-decline", ix), "Decline").start_icon(Icon::new(IconName::Close).size(IconSize::Small)).on_click(on_thread(handle, move |t, _, cx| t.decline_edit(ix, cx))))
            .into_any_element(),
    };
    v_flex()
        .gap_1()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(if open { cx.theme().status().info_border } else { colors.border })
        .when(open, |el| el.bg(cx.theme().status().info_background))
        .child(h_flex().gap_2().child(Icon::new(IconName::Pencil).size(IconSize::Small).color(if open { Color::Info } else { Color::Muted })).child(headline))
        .child(Label::new(detail).size(LabelSize::XSmall).color(Color::Muted))
        .child(v_flex().gap_0p5().children(files))
        .when_some(if let EditState::Failed(e) = state { Some(e.clone()) } else { None }, |el, e| {
            el.child(h_flex().gap_1().items_start().child(Icon::new(IconName::XCircle).size(IconSize::XSmall).color(Color::Error)).child(wrapping(Text::new(format!("{ix}-error"), e).size(LabelSize::Small).color(Color::Error))))
        })
        .child(footer)
        .into_any_element()
}

/// A push the agent proposes: the branch, where it goes and its commits.
fn render_push(handle: &WeakEntity<Thread>, ix: usize, plan: &crate::push_proposal::PushPlan, origin: crate::commit_proposal::Origin, state: &crate::push_proposal::PushState, cx: &App) -> AnyElement {
    use crate::commit_proposal::Origin;
    use crate::push_proposal::{PushState, plural};
    let colors = cx.theme().colors().clone();
    let open = state.is_open();
    let headline = match origin {
        Origin::Tool => "The agent proposes a push",
        Origin::Command => "The agent tried to run git push; make it from here",
    };
    let route = format!("{} → {}{}", plan.branch, plan.target(), if plan.set_upstream { " (new branch, becomes its upstream)" } else { "" });
    let commits = plan.commits.iter().enumerate().map(|(ci, (sha, subject))| {
        h_flex()
            .gap_1p5()
            .child(div().flex_none().child(Text::new(format!("{ix}-commit-{ci}-sha"), sha.clone()).size(LabelSize::Small).buffer_font().color(Color::Muted)))
            .child(wrapping(Text::new(format!("{ix}-commit-{ci}"), subject.clone()).size(LabelSize::Small)))
    });
    let summary = match plan.commits.len() {
        0 => "No new commits".to_string(),
        n if n >= 50 => "50 or more commits".to_string(),
        n => plural(n, "commit"),
    };
    let footer = match state {
        PushState::Pushed => h_flex()
            .gap_1()
            .child(Icon::new(IconName::Check).size(IconSize::XSmall).color(Color::Success))
            .child(Label::new(format!("Pushed to {}", plan.target())).size(LabelSize::Small).color(Color::Success))
            .into_any_element(),
        PushState::Declined => Label::new("→ Declined").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        PushState::Pushing => Label::new("Pushing…").size(LabelSize::Small).color(Color::Muted).into_any_element(),
        PushState::Waiting | PushState::Failed(_) => h_flex()
            .gap_1()
            .flex_wrap()
            .child(
                Button::new(("push-now", ix), "Push")
                    .style(ButtonStyle::Filled)
                    .start_icon(Icon::new(IconName::ArrowUp).size(IconSize::Small))
                    .on_click(on_thread(handle, move |t, window, cx| t.push_proposal(ix, window, cx))),
            )
            .child(Button::new(("push-decline", ix), "Decline").start_icon(Icon::new(IconName::Close).size(IconSize::Small)).on_click(on_thread(handle, move |t, _, cx| t.decline_push_proposal(ix, cx))))
            .into_any_element(),
    };
    v_flex()
        .gap_1()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(if open { cx.theme().status().info_border } else { colors.border })
        .when(open, |el| el.bg(cx.theme().status().info_background))
        .child(h_flex().gap_2().child(Icon::new(IconName::ArrowUp).size(IconSize::Small).color(if open { Color::Info } else { Color::Muted })).child(wrapping(Label::new(headline).size(LabelSize::Small))))
        .child(h_flex().gap_1().child(Icon::new(IconName::GitBranch).size(IconSize::XSmall).color(Color::Muted)).child(wrapping(Text::new(format!("{ix}-route"), route).size(LabelSize::Small).buffer_font())))
        .child(Label::new(summary).size(LabelSize::XSmall).color(Color::Muted))
        .child(v_flex().gap_0p5().children(commits))
        .when_some(if let PushState::Failed(e) = state { Some(e.clone()) } else { None }, |el, e| {
            el.child(h_flex().gap_1().items_start().child(Icon::new(IconName::XCircle).size(IconSize::XSmall).color(Color::Error)).child(wrapping(Text::new(format!("{ix}-error"), format!("The push failed: {e}")).size(LabelSize::Small).color(Color::Error))))
        })
        .child(footer)
        .into_any_element()
}

pub(crate) fn render_diff(thread: &Thread, handle: &WeakEntity<Thread>, diff: &DiffView, cx: &App) -> AnyElement {
    let colors = cx.theme().colors().clone();
    let open_path = PathBuf::from(&diff.edit.path);
    let path = std::path::Path::new(&diff.edit.path);
    let shown = path.strip_prefix(thread.root()).unwrap_or(path).to_string_lossy().into_owned();
    let (added, removed) = diff.stats;
    v_flex()
        .mt_1()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .overflow_hidden()
        .child(
            h_flex()
                .gap_2()
                .px_2()
                .py_1()
                .bg(colors.surface_background)
                .border_b_1()
                .border_color(colors.border)
                .child(Icon::new(IconName::File).size(IconSize::Small).color(Color::Muted))
                // The path takes the free space (and wraps); the rest keeps its size.
                .child(wrapping(Text::new(format!("diff-{}", diff.edit.path), shown).size(LabelSize::Small).buffer_font()))
                .when(diff.edit.old_text.is_none(), |el| el.child(div().flex_none().child(Label::new("new file").size(LabelSize::XSmall).color(Color::Accent))))
                .child(div().flex_none().child(Label::new(format!("+{added}")).size(LabelSize::XSmall).color(Color::Created)))
                .child(div().flex_none().child(Label::new(format!("-{removed}")).size(LabelSize::XSmall).color(Color::Deleted)))
                .child(
                    IconButton::new(gpui::ElementId::Name(format!("open-{}", diff.edit.path).into()), IconName::ArrowUpRight)
                        .icon_size(IconSize::XSmall)
                        .tooltip(Tooltip::text("Open in editor"))
                        .on_click({
                            let handle = handle.clone();
                            move |_, window, cx| {
                                let Some(workspace) = handle.upgrade().and_then(|t| t.read(cx).workspace().upgrade()) else { return };
                                workspace.update(cx, |ws, cx| ws.open_abs_path(open_path.clone(), workspace::OpenOptions::default(), window, cx).detach_and_log_err(cx));
                            }
                        }),
                ),
        )
        .child(div().max_h(px(360.)).overflow_hidden().bg(colors.editor_background).child(diff.editor.clone()))
        .into_any_element()
}

/// The problems in the files the agent just changed, each opening its line, and a button
/// to send them back.
fn render_check(thread: &Thread, handle: &WeakEntity<Thread>, ix: usize, checks: &[crate::verify::FileCheck], colors: &theme::ThemeColors) -> AnyElement {
    let (errors, warnings) = checks.iter().fold((0, 0), |(e, w), c| {
        let (ce, cw) = c.counts();
        (e + ce, w + cw)
    });
    let files = checks.len();
    if errors + warnings == 0 {
        return h_flex()
            .gap_1()
            .child(Icon::new(IconName::Check).size(IconSize::XSmall).color(Color::Success))
            .child(Label::new(format!("No errors or warnings in the {files} changed file{}", if files == 1 { "" } else { "s" })).size(LabelSize::Small).color(Color::Muted))
            .into_any_element();
    }
    let worse = checks.iter().any(|c| c.got_worse());
    let plural = |n: usize, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
    let summary = match (errors, warnings) {
        (0, w) => plural(w, "warning"),
        (e, 0) => plural(e, "error"),
        (e, w) => format!("{}, {}", plural(e, "error"), plural(w, "warning")),
    };
    let headline = format!("{summary} in the changed files{}", if worse { "" } else { " (there before this turn too)" });
    let root = thread.root().clone();
    let mut rows = Vec::new();
    for (fi, check) in checks.iter().enumerate() {
        let rel = check.path.strip_prefix(&root).unwrap_or(&check.path).to_string_lossy().into_owned();
        for (pi, problem) in check.problems.iter().enumerate() {
            let (path, line) = (check.path.clone(), problem.line);
            rows.push(
                h_flex()
                    .id(("check-problem", ix * 10_000 + fi * 100 + pi))
                    .gap_1()
                    .px_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|el| el.bg(colors.element_hover))
                    .child(Icon::new(if problem.error { IconName::XCircle } else { IconName::Warning }).size(IconSize::XSmall).color(if problem.error { Color::Error } else { Color::Warning }))
                    .child(Label::new(format!("{rel}:{}", line + 1)).size(LabelSize::Small).color(Color::Muted))
                    .child(wrapping(Label::new(problem.message.clone()).size(LabelSize::Small)))
                    .on_click(on_thread(handle, move |thread, window, cx| thread.open_at(path.clone(), line, window, cx)))
                    .into_any_element(),
            );
        }
    }
    v_flex()
        .gap_1()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .child(
            h_flex()
                .gap_1()
                .child(Icon::new(IconName::Warning).size(IconSize::XSmall).color(if errors > 0 { Color::Error } else { Color::Warning }))
                .child(wrapping(Label::new(headline).size(LabelSize::Small)))
                .child(
                    Button::new(("check-fix", ix), "Ask the agent to fix them")
                        .style(ButtonStyle::Filled)
                        .size(ButtonSize::Compact)
                        .label_size(LabelSize::Small)
                        .on_click(on_thread(handle, move |thread, window, cx| thread.fix_problems(ix, window, cx))),
                ),
        )
        .children(rows)
        .into_any_element()
}
