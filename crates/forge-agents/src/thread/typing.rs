//! The agent's text as if typed: agents (Claude Code's adapter among them) often send a
//! whole paragraph, or the whole answer, in one burst of chunks after a long silence. The
//! thread lets it out a few characters at a time instead, faster the more is waiting, so
//! a burst of any size is shown in about a second and a slow stream reads as it comes.
//!
//! Updates that come while text is still waiting (tool calls, plans…) wait behind it, so
//! the thread keeps their order; anything that needs the thread as the agent sees it now
//! (a permission request about a tool call, the agent exiting) flushes it first. The end
//! of a turn waits for the text to be out (`after_typing`).

use std::collections::VecDeque;
use std::time::Duration;

use gpui::{Context, Entity, Window};
use markdown::Markdown;
use serde_json::Value;

use super::{Entry, Thread, without_wrapper_tags};

/// How often the next piece of text is let out.
const TICK: Duration = Duration::from_millis(30);
/// Of the text waiting, the share let out each tick (1/`SHARE`): a burst eases out.
const SHARE: usize = 8;
/// The least let out each tick (about 130 characters a second).
const MIN_CHARS: usize = 4;
/// Drawn at the end of the text while more of it is coming.
const CURSOR: &str = "▍";

/// Runs once the text waiting is out.
type Then = Box<dyn FnOnce(&mut Thread, &mut Context<Thread>)>;

#[derive(Default)]
pub(crate) struct Typing {
    /// Session updates not applied yet, in the order they came.
    backlog: VecDeque<Value>,
    ticking: bool,
    then: Vec<Then>,
    /// The answer or thought showing `CURSOR` at its end.
    cursor: Option<Entity<Markdown>>,
}

/// The text of an update that is typed out, if it is one.
fn typed_text(u: &Value) -> Option<&str> {
    match u.get("sessionUpdate").and_then(Value::as_str)? {
        "agent_message_chunk" | "agent_thought_chunk" => u.pointer("/content/text").and_then(Value::as_str),
        _ => None,
    }
}

fn set_text(u: &mut Value, text: String) {
    if let Some(t) = u.pointer_mut("/content/text") {
        *t = Value::String(text);
    }
}

/// The first `n` characters of `text`, and the rest.
fn split_chars(text: &str, n: usize) -> (&str, &str) {
    let at = text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
    text.split_at(at)
}

/// How many characters to let out this tick, with `waiting` characters waiting.
fn budget(waiting: usize) -> usize {
    (waiting / SHARE).max(MIN_CHARS)
}

impl Thread {
    /// A session update of the thread's session: shown now, or after the text waiting.
    pub(super) fn receive_update(&mut self, mut u: Value, window: &mut Window, cx: &mut Context<Self>) {
        if u.get("sessionUpdate").and_then(Value::as_str) != Some("usage_update") {
            self.last_news = std::time::Instant::now();
        }
        // An imported session's history comes all at once, and is history.
        if !self.typewriter || self.importing {
            self.apply_update(u, window, cx);
            return;
        }
        let typed = typed_text(&u).map(str::to_string);
        if let Some(text) = typed {
            if text.is_empty() {
                return;
            }
            // Tags are whole in a chunk but may not be in its pieces.
            if u.get("sessionUpdate").and_then(Value::as_str) == Some("agent_message_chunk") {
                set_text(&mut u, without_wrapper_tags(&text));
            }
        } else if self.typing.backlog.is_empty() {
            self.apply_update(u, window, cx);
            return;
        }
        self.typing.backlog.push_back(u);
        if !self.typing.ticking {
            self.typing.ticking = true;
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(TICK).await;
                    match this.update_in(cx, |this, window, cx| this.type_tick(window, cx)) {
                        Ok(true) => {}
                        Ok(false) => break,
                        // The window went: the next update starts typing again in its own.
                        Err(_) => {
                            this.update(cx, |this, cx| {
                                this.typing.ticking = false;
                                this.hide_cursor(cx);
                            })
                            .ok();
                            break;
                        }
                    }
                }
            })
            .detach();
        }
    }

    /// Lets out the next piece of text (and the updates up to it); false once all is out.
    fn type_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // The next piece goes where the cursor is.
        self.hide_cursor(cx);
        let waiting: usize = self.typing.backlog.iter().filter_map(typed_text).map(|t| t.chars().count()).sum();
        let mut left = budget(waiting);
        while left > 0 {
            let Some(front) = self.typing.backlog.front_mut() else { break };
            let Some(text) = typed_text(front) else {
                let u = self.typing.backlog.pop_front().unwrap_or_default();
                self.apply_update(u, window, cx);
                continue;
            };
            let (head, rest) = split_chars(text, left);
            let (head, rest) = (head.to_string(), rest.to_string());
            left -= head.chars().count();
            let mut piece = front.clone();
            set_text(&mut piece, head);
            if rest.is_empty() {
                self.typing.backlog.pop_front();
            } else {
                set_text(front, rest);
            }
            self.apply_update(piece, window, cx);
        }
        // Whatever isn't text right after the last piece goes with it.
        while self.typing.backlog.front().is_some_and(|u| typed_text(u).is_none()) {
            let u = self.typing.backlog.pop_front().unwrap_or_default();
            self.apply_update(u, window, cx);
        }
        let more = !self.typing.backlog.is_empty();
        if more {
            self.show_cursor(cx);
        } else {
            self.typing.ticking = false;
            self.run_after_typing(cx);
        }
        self.changed(cx);
        more
    }

    /// Shows everything waiting at once.
    pub(crate) fn flush_typing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.typing.backlog.is_empty() {
            return;
        }
        self.hide_cursor(cx);
        while let Some(u) = self.typing.backlog.pop_front() {
            self.apply_update(u, window, cx);
        }
        self.run_after_typing(cx);
        self.changed(cx);
    }

    /// Runs `then` once the text waiting is out (now if none is).
    pub(super) fn after_typing(&mut self, then: impl FnOnce(&mut Thread, &mut Context<Thread>) + 'static, cx: &mut Context<Self>) {
        if self.typing.backlog.is_empty() {
            then(self, cx);
        } else {
            self.typing.then.push(Box::new(then));
        }
    }

    /// The cursor at the end of the latest answer or thought, if it is the last entry.
    fn show_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(Entry::Agent(md) | Entry::Thought(md)) = self.entries.last() else { return };
        let md = md.clone();
        md.update(cx, |m, cx| m.append(CURSOR, cx));
        self.typing.cursor = Some(md);
    }

    fn hide_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(md) = self.typing.cursor.take() else { return };
        md.update(cx, |m, cx| {
            if let Some(text) = m.source().strip_suffix(CURSOR) {
                let text = text.to_string();
                m.replace(text, cx);
            }
        });
    }

    fn run_after_typing(&mut self, cx: &mut Context<Self>) {
        for then in std::mem::take(&mut self.typing.then) {
            then(self, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MIN_CHARS, budget, split_chars, typed_text};
    use serde_json::json;

    #[test]
    fn splits_on_characters() {
        assert_eq!(split_chars("añadió", 3), ("aña", "dió"));
        assert_eq!(split_chars("ab", 5), ("ab", ""));
    }

    #[test]
    fn a_burst_eases_out() {
        assert_eq!(budget(0), MIN_CHARS);
        assert_eq!(budget(1200), 150);
        // A 3000-character burst is out in about a second (30 ms ticks).
        let (mut waiting, mut ticks) = (3000, 0);
        while waiting > 0 {
            waiting -= budget(waiting).min(waiting);
            ticks += 1;
        }
        assert!((20..60).contains(&ticks), "{ticks} ticks");
    }

    #[test]
    fn only_answers_and_thoughts_are_typed() {
        assert_eq!(typed_text(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}})), Some("hi"));
        assert_eq!(typed_text(&json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hm"}})), Some("hm"));
        assert_eq!(typed_text(&json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "yo"}})), None);
        assert_eq!(typed_text(&json!({"sessionUpdate": "tool_call", "toolCallId": "t"})), None);
    }
}
