//! The context panel's sections on how the session went: its activity (every step the
//! agent took, the latest first, all of them on demand and by kind), the session's numbers
//! (context, tokens, cache, cost, time, what was repeated, subagents) and what keeps the
//! context small (see `thread::savers`), each turned on or off here.

use gpui::prelude::FluentBuilder as _;
use gpui::{AnyElement, App, AppContext as _, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, StatefulInteractiveElement as _, Styled as _, div, px, relative};
use theme::ActiveTheme as _;
use ui::{Button, ButtonCommon as _, ButtonSize, ButtonStyle, Clickable as _, Color, Disableable as _, Icon, IconName, IconSize, Label, LabelCommon as _, LabelSize, Switch, ToggleState, Tooltip, h_flex};

use super::ThreadView;
use crate::thread::Status;
use crate::thread::activity::{self, ActivityItem, ActivityKind, ActivityState, duration_text};
use crate::thread::savers::{AUTO_COMPACT_AT, Savers};

/// Steps shown before "Show all".
pub(super) const ACTIVITY_SHOWN: usize = 10;

const COLLAPSED_KEY: &str = "forge-agents-context-collapsed";

#[cfg(test)]
thread_local! {
    static COLLAPSED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The panel's sections folded as the user left them last (their titles).
pub(super) fn collapsed_by_default(cx: &App) -> std::collections::HashSet<String> {
    #[cfg(test)]
    let saved = {
        let _ = cx;
        COLLAPSED.with(|c| c.borrow().clone())
    };
    #[cfg(not(test))]
    let saved = db::kvp::KeyValueStore::global(cx).read_kvp(COLLAPSED_KEY).ok().flatten();
    saved.map(|s| s.split(',').filter(|t| !t.is_empty()).map(str::to_string).collect()).unwrap_or_default()
}

fn remember_collapsed(collapsed: &std::collections::HashSet<String>, cx: &App) {
    let mut titles: Vec<&str> = collapsed.iter().map(String::as_str).collect();
    titles.sort();
    let value = titles.join(",");
    #[cfg(test)]
    {
        let _ = cx;
        COLLAPSED.with(|c| *c.borrow_mut() = Some(value));
        return;
    }
    #[allow(unreachable_code)]
    let kvp = db::kvp::KeyValueStore::global(cx);
    cx.background_spawn(async move {
        if let Err(e) = kvp.write_kvp(COLLAPSED_KEY.to_string(), value).await {
            log::warn!("remembering the context panel's folded sections: {e:#}")
        }
    })
    .detach();
}

fn kind_icon(kind: ActivityKind) -> IconName {
    match kind {
        ActivityKind::Command => IconName::Terminal,
        ActivityKind::Read => IconName::Eye,
        ActivityKind::Edit => IconName::Pencil,
        ActivityKind::Search => IconName::MagnifyingGlass,
        ActivityKind::Web => IconName::Public,
        ActivityKind::Mcp => IconName::Server,
        ActivityKind::Skill => IconName::Sparkle,
        ActivityKind::Subagent => IconName::UserGroup,
        ActivityKind::Asked => IconName::Person,
        ActivityKind::Forge => IconName::ToolHammer,
        ActivityKind::Compaction => IconName::Minimize,
        ActivityKind::Other => IconName::Ellipsis,
    }
}

/// Token counts short: 950, 12.3k, 1.2M.
pub(super) fn short_count(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1_000.0).replace(".0k", "k"),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0).replace(".0M", "M"),
    }
}

impl ThreadView {
    /// A section's title row: folds the section with a click (remembered for the next
    /// threads); `count` says what is in it, folded or not.
    pub(super) fn section_header(&self, title: &'static str, count: String, cx: &mut Context<Self>) -> AnyElement {
        let folded = self.collapsed.contains(title);
        h_flex()
            .id(gpui::SharedString::from(format!("context-section-{title}")))
            .gap_1p5()
            .px_3()
            .pt_2()
            .pb_1()
            .cursor_pointer()
            .tooltip(Tooltip::text(if folded { "Unfold" } else { "Fold" }))
            .child(Icon::new(if folded { IconName::ChevronRight } else { IconName::ChevronDown }).size(IconSize::XSmall).color(Color::Muted))
            .child(Label::new(title).size(LabelSize::XSmall).weight(FontWeight::SEMIBOLD).color(Color::Muted))
            .child(Label::new(count).size(LabelSize::XSmall).color(Color::Muted))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.collapsed.remove(title) {
                    this.collapsed.insert(title.to_string());
                }
                remember_collapsed(&this.collapsed, cx);
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn is_folded(&self, title: &str) -> bool {
        self.collapsed.contains(title)
    }

    /// The row under a list cut short: shows all of it, or only the first ones again.
    pub(super) fn show_all_row(&self, list: &'static str, hidden: usize, total: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.expanded.contains(list);
        if !open && hidden == 0 {
            return None;
        }
        let label = if open { "Show less".to_string() } else { format!("Show all {total}") };
        Some(
            h_flex()
                .px_3()
                .py_0p5()
                .child(
                    Button::new(gpui::SharedString::from(format!("context-show-{list}")), label)
                        .style(ButtonStyle::Subtle)
                        .size(ButtonSize::Compact)
                        .label_size(LabelSize::XSmall)
                        .color(Color::Accent)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.expanded.remove(list) {
                                this.expanded.insert(list);
                            }
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    /// The ACTIVITY section: how many steps of each kind (a filter, with a click), then the
    /// latest steps, or all of them.
    pub(super) fn render_activity(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let thread = self.thread.read(cx);
        let items: Vec<ActivityItem> = thread.steps().to_vec();
        if items.is_empty() {
            return vec![];
        }
        let now = activity::now_ms();
        let colors = cx.theme().colors().clone();
        let running = items.iter().filter(|i| i.state.is_open()).count();
        let failed = items.iter().filter(|i| i.state == ActivityState::Failed).count();
        let mut count = items.len().to_string();
        if running > 0 {
            count.push_str(&format!(" · {running} running"));
        }
        if failed > 0 {
            count.push_str(&format!(" · {failed} failed"));
        }
        let mut out = vec![self.section_header("ACTIVITY", count, cx)];
        if self.is_folded("ACTIVITY") {
            return out;
        }

        // Kinds, as chips that filter the list.
        let filter = self.activity_filter;
        let mut chips = h_flex().flex_wrap().gap_1().px_3().pb_1();
        for (kind, n, failed) in activity::stats(&items, now).by_kind {
            let on = filter == Some(kind);
            let text = if failed > 0 { format!("{} {n} ({failed}✗)", kind.label()) } else { format!("{} {n}", kind.label()) };
            chips = chips.child(
                h_flex()
                    .id(gpui::SharedString::from(format!("activity-kind-{kind:?}")))
                    .gap_0p5()
                    .px_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(if on { colors.border_focused } else { colors.border_variant })
                    .when(on, |el| el.bg(colors.element_selected))
                    .cursor_pointer()
                    .hover(|el| el.bg(colors.element_hover))
                    .tooltip(Tooltip::text(if on { "Show every kind again" } else { "Show only these" }))
                    .child(Icon::new(kind_icon(kind)).size(IconSize::XSmall).color(Color::Muted))
                    .child(Label::new(text).size(LabelSize::XSmall).color(if failed > 0 { Color::Warning } else { Color::Muted }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.activity_filter = if this.activity_filter == Some(kind) { None } else { Some(kind) };
                        cx.notify();
                    })),
            );
        }
        out.push(chips.into_any_element());

        let shown: Vec<&ActivityItem> = items.iter().filter(|i| filter.is_none_or(|k| i.kind == k)).collect();
        let all = self.expanded.contains("activity");
        let hidden = if all { 0 } else { shown.len().saturating_sub(ACTIVITY_SHOWN) };
        // The latest first; the whole list grouped by the message each step answers.
        let mut last_turn = None;
        for (ix, item) in shown.iter().rev().take(shown.len() - hidden).enumerate() {
            if all && last_turn != Some(item.turn) {
                last_turn = Some(item.turn);
                out.push(div().px_3().pt_1().child(Label::new(format!("Message {}", item.turn)).size(LabelSize::XSmall).color(Color::Muted)).into_any_element());
            }
            out.push(self.activity_row(ix, item, now, cx));
        }
        out.extend(self.show_all_row("activity", hidden, shown.len(), cx));
        out
    }

    fn activity_row(&self, ix: usize, item: &ActivityItem, now: u64, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors().clone();
        let icon = match item.state {
            ActivityState::Running => super::turns::spinner(IconSize::XSmall, Color::Accent),
            ActivityState::Waiting => Icon::new(IconName::Warning).size(IconSize::XSmall).color(Color::Warning).into_any_element(),
            ActivityState::Failed => Icon::new(IconName::Close).size(IconSize::XSmall).color(Color::Error).into_any_element(),
            ActivityState::Done | ActivityState::Stopped => Icon::new(kind_icon(item.kind)).size(IconSize::XSmall).color(Color::Muted).into_any_element(),
        };
        let took = item.duration_ms(now);
        let mut tip = vec![format!("{} · message {}", item.kind.label(), item.turn)];
        if let Some(detail) = &item.detail {
            tip.push(detail.clone());
        }
        let when = chrono::DateTime::from_timestamp_millis(item.started as i64).map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string()).unwrap_or_default();
        tip.push(match item.state {
            ActivityState::Running => format!("Started at {when}, running for {}", duration_text(took)),
            ActivityState::Waiting => format!("Waiting for you since {when} ({})", duration_text(took)),
            ActivityState::Stopped => format!("Started at {when}; stopped with the turn"),
            ActivityState::Failed => format!("Started at {when}, failed after {}", duration_text(took)),
            ActivityState::Done => format!("Started at {when}, took {}", duration_text(took)),
        });
        let key = item.key.clone();
        let can_reveal = self.thread.read(cx).activity_entry(&key).is_some();
        if can_reveal {
            tip.push("Click to see it in the conversation".into());
        }
        let label = match (&item.kind, &item.detail) {
            (ActivityKind::Mcp | ActivityKind::Skill, Some(detail)) if !item.label.contains(detail.as_str()) => format!("{} ({detail})", item.label),
            _ => item.label.clone(),
        };
        let is_command = item.kind == ActivityKind::Command;
        let mut text = Label::new(label).size(LabelSize::Small).color(if item.state == ActivityState::Failed { Color::Error } else { Color::Default }).truncate();
        if is_command {
            text = text.buffer_font(cx);
        }
        h_flex()
            .id(gpui::SharedString::from(format!("activity-{ix}-{}", item.key)))
            .gap_1p5()
            .px_3()
            .h(ui::rems_from_px(22_f32))
            .when(item.parent.is_some(), |el| el.pl_6())
            .when(can_reveal, |el| el.cursor_pointer().hover(|el| el.bg(colors.element_hover)))
            .tooltip(Tooltip::text(tip.join("\n")))
            .child(div().flex_none().w(px(16.)).flex().justify_center().child(icon))
            .child(div().flex_1().min_w_0().child(text))
            .when(took >= 1000 || item.state.is_open(), |el| el.child(Label::new(duration_text(took)).size(LabelSize::XSmall).color(Color::Muted)))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(entry) = this.thread.read(cx).activity_entry(&key) {
                    this.reveal_entry(entry, cx);
                }
            }))
            .into_any_element()
    }

    /// The SESSION section: the context and what the session cost, and where its time and
    /// steps went.
    pub(super) fn render_session(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let thread = self.thread.read(cx);
        let usage = thread.usage.clone();
        let items = thread.steps().to_vec();
        let working_ms: u64 = thread.checkpoints.iter().map(|c| c.duration.unwrap_or_else(|| c.started.elapsed()).as_millis() as u64).sum();
        if usage.is_empty() && items.is_empty() {
            return vec![];
        }
        let now = activity::now_ms();
        let stats = activity::stats(&items, now);
        let colors = cx.theme().colors().clone();
        let count = if usage.turns > 0 { format!("{} turn{}", usage.turns, if usage.turns == 1 { "" } else { "s" }) } else { String::new() };
        let mut out = vec![self.section_header("SESSION", count, cx)];
        if self.is_folded("SESSION") {
            return out;
        }
        let row = |name: &str, value: String, tip: Option<String>| {
            h_flex()
                .id(gpui::SharedString::from(format!("session-{name}")))
                .gap_2()
                .px_3()
                .py_px()
                .child(div().w(px(84.)).flex_none().child(Label::new(name.to_string()).size(LabelSize::XSmall).color(Color::Muted)))
                .child(div().flex_1().min_w_0().child(Label::new(value).size(LabelSize::XSmall).truncate()))
                .when_some(tip, |el, tip| el.tooltip(Tooltip::text(tip)))
                .into_any_element()
        };

        // The context, and how it grew turn by turn.
        if let (Some(used), Some(size)) = (usage.context_used, usage.context_size) {
            let ratio = usage.context_ratio().unwrap_or(0.0);
            out.push(row("Context", format!("{} of {} ({}%)", short_count(used), short_count(size), (ratio * 100.0).round()), Some("Tokens in the agent's context window now".into())));
        }
        let points: Vec<u64> = usage.per_turn.iter().filter_map(|t| t.context_used).collect();
        if points.len() >= 2 {
            let size = usage.context_size.unwrap_or_else(|| points.iter().copied().max().unwrap_or(1)).max(1);
            let bars = points.iter().rev().take(40).rev().map(|&p| {
                let r = (p as f32 / size as f32).clamp(0.03, 1.0);
                let fill = if r >= AUTO_COMPACT_AT { cx.theme().status().warning } else { colors.text_accent };
                div().w(px(4.)).h(relative(r)).bg(fill).rounded_t_sm()
            });
            out.push(
                h_flex()
                    .id("session-context-bars")
                    .mx_3()
                    .my_1()
                    .h(px(28.))
                    .items_end()
                    .gap_px()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .children(bars)
                    .tooltip(Tooltip::text("The context after each turn (the last 40)"))
                    .into_any_element(),
            );
        }
        if usage.turns > 0 {
            let fresh_in = usage.input + usage.cached_read;
            let cache = (fresh_in > 0 && usage.cached_read > 0).then(|| format!(" · {}% from cache", (usage.cached_read as f64 * 100.0 / fresh_in as f64).round()));
            out.push(row(
                "Tokens",
                format!("{} in, {} out{}", short_count(usage.input), short_count(usage.output), cache.unwrap_or_default()),
                Some(format!("Input {} · cache reads {} · output {} · reasoning {}\nReads from cache cost a fraction of new input: the higher the share, the cheaper the session.", usage.input, usage.cached_read, usage.output, usage.thought)),
            ));
            if let Some(last) = usage.per_turn.last() {
                out.push(row("Last turn", format!("{} in, {} out", short_count(last.input + last.cached_read), short_count(last.output)), None));
            }
        }
        if let Some((amount, currency)) = &usage.cost {
            let per_turn = if usage.turns > 0 { format!(" · {:.3} per turn", amount / usage.turns as f64) } else { String::new() };
            let last = usage.per_turn.iter().rev().filter_map(|t| t.cost).take(2).collect::<Vec<_>>();
            let tip = (last.len() == 2).then(|| format!("The last turn cost {:.3} {currency}", last[0] - last[1]));
            out.push(row("Cost", format!("{amount:.2} {currency}{per_turn}"), tip));
        }
        if working_ms > 0 || stats.waiting_ms > 0 {
            let mut text = format!("agent {}", duration_text(working_ms));
            if stats.waiting_ms > 0 {
                text.push_str(&format!(" · waiting for you {}", duration_text(stats.waiting_ms)));
            }
            out.push(row("Time", text, Some("How long the agent worked on your messages, and how long it waited for your answers (permissions, reviews, questions)".into())));
        }
        if !stats.repeated_commands.is_empty() {
            let text = stats.repeated_commands.iter().take(3).map(|(c, n, f)| if *f > 0 { format!("{c} ×{n} ({f} failed)") } else { format!("{c} ×{n}") }).collect::<Vec<_>>().join(" · ");
            out.push(row("Repeated", text, Some("Commands run more than once".into())));
        }
        if !stats.reread.is_empty() {
            let text = stats.reread.iter().take(3).map(|(r, n)| format!("{} ×{n}", r.trim_start_matches("Read "))).collect::<Vec<_>>().join(" · ");
            out.push(row("Read again", text, Some("Files read more than once: each read takes context. \"Skip rereads\" below saves some.".into())));
        }
        if !stats.mcp.is_empty() {
            out.push(row("MCP", stats.mcp.iter().map(|(s, n)| format!("{s} ×{n}")).collect::<Vec<_>>().join(" · "), None));
        }
        for (ix, (what, steps, ms)) in stats.subagents.iter().enumerate().rev().take(5) {
            out.push(row(if ix + 1 == stats.subagents.len() || stats.subagents.len() == 1 { "Subagents" } else { "" }, format!("{what} · {steps} steps · {}", duration_text(*ms)), None));
        }
        out
    }

    /// The SAVE CONTEXT section: compact now, a fresh session with a summary, and the
    /// savers turned on or off (for this thread and the next ones).
    pub(super) fn render_savers(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let thread = self.thread.read(cx);
        let savers = thread.savers();
        let (connected, ready) = (thread.session_id().is_some(), thread.status() == Status::Ready);
        let can_compact = thread.can_compact();
        let on = [savers.lean_output, savers.outline_first, savers.skip_rereads, savers.auto_compact].iter().filter(|s| **s).count();
        let mut out = vec![self.section_header("SAVE CONTEXT", format!("{on}/4 on"), cx)];
        if self.is_folded("SAVE CONTEXT") {
            return out;
        }
        let switch = |id: &'static str, title: &'static str, tip: &'static str, value: bool, set: fn(&mut Savers, bool), thread: gpui::Entity<crate::thread::Thread>| {
            h_flex()
                .id(id)
                .gap_2()
                .px_3()
                .py_0p5()
                .justify_between()
                .tooltip(Tooltip::text(tip))
                .child(Label::new(title).size(LabelSize::Small))
                .child(Switch::new(gpui::SharedString::from(format!("{id}-switch")), ToggleState::from(value)).on_click(move |state, _, cx| {
                    thread.update(cx, |t, cx| {
                        let mut savers = t.savers();
                        set(&mut savers, *state == ToggleState::Selected);
                        t.set_savers(savers, cx);
                    })
                }))
                .into_any_element()
        };
        out.push(switch(
            "saver-lean-output",
            "Lean command output",
            "Command output reaches the agent without its noise: colors, progress bars, repeated lines, and what each kind of command says for nothing (cargo's Compiling lines, tests that passed, git's hints…); long output as its start, its errors and warnings, and its end. For run_command, and for the builds, tests, git and listings Claude runs itself (Forge runs them for it). You still see all of it; the agent can ask for all of it with FORGE_RAW=1.",
            savers.lean_output,
            |s, v| s.lean_output = v,
            self.thread.clone(),
        ));
        out.push(switch(
            "saver-outline-first",
            "Outline first",
            "A file over 400 lines that the agent reads whole with Forge's read_file (or cat) comes as its outline: its types and functions with their lines. The agent then reads the parts it needs, by symbol or by lines.",
            savers.outline_first,
            |s, v| s.outline_first = v,
            self.thread.clone(),
        ));
        out.push(switch(
            "saver-skip-rereads",
            "Skip rereads",
            "A file the agent reads again with Forge's read_file, unchanged and asked the same way, isn't sent again (once): the agent hears it already has it. Forgotten when the conversation is compacted.",
            savers.skip_rereads,
            |s, v| s.skip_rereads = v,
            self.thread.clone(),
        ));
        out.push(switch(
            "saver-auto-compact",
            "Compact at 80%",
            "When a turn ends with the context 80% full or more, the conversation is compacted (the agent's /compact).",
            savers.auto_compact,
            |s, v| s.auto_compact = v,
            self.thread.clone(),
        ));
        out.push(
            h_flex()
                .gap_1()
                .px_3()
                .pt_1()
                .child(
                    Button::new("saver-compact-now", "Compact now")
                        .style(ButtonStyle::Filled)
                        .size(ButtonSize::Compact)
                        .label_size(LabelSize::XSmall)
                        .disabled(!(can_compact && ready))
                        .tooltip(Tooltip::text(match (can_compact, ready) {
                            (false, _) => "This agent has no /compact command: start a fresh session instead",
                            (true, false) => "Once the agent finishes its turn",
                            (true, true) => "The agent sums up the conversation so far and goes on from the summary",
                        }))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.thread.update(cx, |t, cx| {
                                t.compact(cx);
                            })
                        })),
                )
                .child(
                    Button::new("saver-fresh-session", "Fresh session")
                        .style(ButtonStyle::Subtle)
                        .size(ButtonSize::Compact)
                        .label_size(LabelSize::XSmall)
                        .disabled(!(connected && ready))
                        .tooltip(Tooltip::text("Goes on in a new session of the same agent, which starts from a summary of this thread (what you asked, its last answer, its plan and the files changed): the conversation stays here, the context empties"))
                        .on_click(cx.listener(|this, _, window, cx| this.thread.update(cx, |t, cx| t.fresh_session(window, cx)))),
                )
                .into_any_element(),
        );
        out
    }
}
