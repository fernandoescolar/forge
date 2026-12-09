//! The notifications Forge showed, kept after they are gone.
//!
//! Notifications show for a few seconds in a corner of the window, and one that went by
//! unread is gone. Forge logs the text of each as it shows (the last [`MAX`], until Forge
//! quits); the bell in the status bar says how many arrived since the list was last open,
//! and View › Notifications lists them, newest first: picking one copies its text.

use gpui::{App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, SharedString, Styled as _, Subscription, Window};
use std::{collections::VecDeque, sync::Arc};
use ui::{ButtonCommon as _, ButtonLike, ButtonStyle, Clickable as _, Color, Icon, IconName, IconSize, Label, LabelCommon as _, LabelSize, Tooltip, h_flex};
use workspace::{ItemHandle, StatusItemView, Workspace, notifications::simple_message_notification::MessageNotificationObserver};

gpui::actions!(
    forge,
    [
        /// Lists the notifications shown since Forge started; picking one copies it.
        ShowNotifications,
        /// Empties the list of notifications.
        ClearNotifications,
    ]
);

/// How many notifications are kept.
const MAX: usize = 200;

pub struct Entry {
    pub message: SharedString,
    pub at: chrono::DateTime<chrono::Local>,
    /// Times in a row it was shown.
    pub count: usize,
}

/// Every window's notifications, newest last.
#[derive(Default)]
pub struct NotificationLog {
    entries: VecDeque<Entry>,
    unread: usize,
}

struct GlobalLog(Entity<NotificationLog>);
impl gpui::Global for GlobalLog {}

impl NotificationLog {
    pub fn global(cx: &mut App) -> Entity<NotificationLog> {
        if let Some(log) = cx.try_global::<GlobalLog>() {
            return log.0.clone();
        }
        let log = cx.new(|_| NotificationLog::default());
        cx.set_global(GlobalLog(log.clone()));
        log
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &Entry> {
        self.entries.iter()
    }

    pub fn unread(&self) -> usize {
        self.unread
    }

    /// Adds a notification; one shown again right after itself (a progress message, a
    /// retry) counts on the entry it already has.
    pub fn push(&mut self, message: SharedString, cx: &mut Context<Self>) {
        if message.trim().is_empty() {
            return;
        }
        let now = chrono::Local::now();
        match self.entries.back_mut().filter(|last| last.message == message) {
            Some(last) => {
                last.count += 1;
                last.at = now;
            }
            None => {
                self.entries.push_back(Entry { message, at: now, count: 1 });
                if self.entries.len() > MAX {
                    self.entries.pop_front();
                }
            }
        }
        self.unread += 1;
        cx.notify();
    }

    fn mark_read(&mut self, cx: &mut Context<Self>) {
        if self.unread > 0 {
            self.unread = 0;
            cx.notify();
        }
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.entries.clear();
        self.unread = 0;
        cx.notify();
    }
}

pub fn init(cx: &mut App) {
    let log = NotificationLog::global(cx);
    cx.set_global(MessageNotificationObserver(Arc::new(move |message, cx| {
        let message = message.clone();
        // Deferred: notifications are built while their workspace is being updated.
        let log = log.clone();
        cx.defer(move |cx| log.update(cx, |log, cx| log.push(message, cx)));
    })));
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ShowNotifications, window, cx| show(workspace, window, cx));
        workspace.register_action(|_, _: &ClearNotifications, _, cx| NotificationLog::global(cx).update(cx, |log, cx| log.clear(cx)));
    })
    .detach();
}

/// The first line of `message`, and whether there is more.
fn first_line(message: &str) -> String {
    let mut lines = message.lines().filter(|line| !line.trim().is_empty());
    let first = lines.next().unwrap_or_default().trim().to_string();
    if lines.next().is_some() { format!("{first} …") } else { first }
}

fn show(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let log = NotificationLog::global(cx);
    log.update(cx, |log, cx| log.mark_read(cx));
    let today = chrono::Local::now().date_naive();
    let entries: Vec<(SharedString, forge_ui::pick::Choice)> = log
        .read(cx)
        .entries()
        .rev()
        .map(|entry| {
            let when = if entry.at.date_naive() == today { entry.at.format("%H:%M").to_string() } else { entry.at.format("%b %-d, %H:%M").to_string() };
            let detail = if entry.count > 1 { format!("{when} · {} times", entry.count) } else { when };
            (entry.message.clone(), forge_ui::pick::Choice::new(first_line(&entry.message)).detail(detail))
        })
        .collect();
    if entries.is_empty() {
        workspace.show_toast(workspace::Toast::new(workspace::notifications::NotificationId::unique::<NotificationLog>(), "No notifications since Forge started.").autohide(), cx);
        // That one isn't news.
        cx.defer(|cx| NotificationLog::global(cx).update(cx, |log, cx| log.mark_read(cx)));
        return;
    }
    let (messages, choices): (Vec<SharedString>, Vec<forge_ui::pick::Choice>) = entries.into_iter().unzip();
    forge_ui::pick::pick(workspace, "Notifications, newest first (pick one to copy it)", choices, window, cx, move |ix, _, cx| {
        if let Some(message) = messages.get(ix) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(message.to_string()));
        }
    });
}

/// The bell in the status bar: how many notifications arrived since the list was last
/// open; click to open it.
pub struct NotificationBell {
    log: Entity<NotificationLog>,
    _subscription: Subscription,
}

impl NotificationBell {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let log = NotificationLog::global(cx);
        let subscription = cx.observe(&log, |_, _, cx| cx.notify());
        Self { log, _subscription: subscription }
    }
}

impl Render for NotificationBell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let unread = self.log.read(cx).unread();
        let color = if unread > 0 { Color::Accent } else { Color::Muted };
        ButtonLike::new("forge-notifications")
            .style(ButtonStyle::Subtle)
            .child(
                h_flex()
                    .gap_1()
                    .child(Icon::new(IconName::Bell).size(IconSize::XSmall).color(color))
                    .children((unread > 0).then(|| Label::new(unread.to_string()).size(LabelSize::XSmall).color(color))),
            )
            .tooltip(Tooltip::text(if unread > 0 { "New notifications: click to see them" } else { "Notifications" }))
            .on_click(|_, window, cx| window.dispatch_action(Box::new(ShowNotifications), cx))
    }
}

impl StatusItemView for NotificationBell {
    fn set_active_pane_item(&mut self, _: Option<&dyn ItemHandle>, _: &mut Window, _: &mut Context<Self>) {}
    /// Always shown: no "Hide Button" entry.
    fn hide_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn logs_notifications_and_counts_the_unread(cx: &mut gpui::TestAppContext) {
        let log = cx.update(|cx| NotificationLog::global(cx));
        log.update(cx, |log, cx| {
            log.push("Build failed".into(), cx);
            log.push("Restoring…".into(), cx);
            log.push("Restoring…".into(), cx);
            log.push("  ".into(), cx);
        });
        log.read_with(cx, |log, _| {
            let entries: Vec<(&str, usize)> = log.entries().map(|e| (e.message.as_ref(), e.count)).collect();
            assert_eq!(entries, [("Build failed", 1), ("Restoring…", 2)], "a repeat counts on its entry; blanks are left out");
            assert_eq!(log.unread(), 3);
        });
        log.update(cx, |log, cx| log.mark_read(cx));
        assert_eq!(log.read_with(cx, |log, _| log.unread()), 0);
        log.update(cx, |log, cx| {
            for i in 0..MAX + 5 {
                log.push(format!("n{i}").into(), cx);
            }
        });
        assert_eq!(log.read_with(cx, |log, _| log.entries().count()), MAX, "only the last ones are kept");
    }

    /// What Zed shows as a message notification reaches the log.
    #[gpui::test]
    fn message_notifications_reach_the_log(cx: &mut gpui::TestAppContext) {
        cx.update(init);
        cx.update(|cx| {
            let _ = workspace::notifications::simple_message_notification::MessageNotification::new("Saved a copy", cx);
        });
        cx.run_until_parked();
        let log = cx.update(|cx| NotificationLog::global(cx));
        assert_eq!(log.read_with(cx, |log, _| log.entries().map(|e| e.message.to_string()).collect::<Vec<_>>()), ["Saved a copy"]);
    }

    #[test]
    fn first_line_marks_longer_messages() {
        assert_eq!(first_line("one"), "one");
        assert_eq!(first_line("\n one \n\n two"), "one …");
    }
}
