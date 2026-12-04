//! Completions an extension gives an input as a list (`completions` on `<Input>`): as the
//! word before the cursor is typed, the items that start with it (then those that contain
//! it) are offered. After a `.` only the part after it is matched and replaced, so
//! `orders.cu` offers `customer_id`. The extension keeps the list current (a query editor's
//! tables and columns, say); nothing goes back and forth while typing.

use std::cell::RefCell;
use std::rc::Rc;

use editor::{CompletionProvider, Editor};
use gpui::{Context, Entity, Task, Window};
use language::{Buffer, CodeLabel, ToOffset as _};
use project::{Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource};
use serde_json::Value;

/// One item of an input's list.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub label: String,
    /// What the item is (`table`, `column`, `keyword`…), shown after it.
    pub kind: Option<String>,
    /// A longer description, shown beside the list.
    pub detail: Option<String>,
}

/// The `completions` prop: `[{ label, kind?, detail? }]` (or plain strings).
pub fn items(value: Option<&Value>) -> Vec<Item> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| match item {
            Value::String(label) => Some(Item { label: label.clone(), kind: None, detail: None }),
            Value::Object(object) => Some(Item {
                label: object.get("label")?.as_str()?.to_string(),
                kind: object.get("kind").and_then(Value::as_str).map(str::to_string),
                detail: object.get("detail").and_then(Value::as_str).map(str::to_string),
            }),
            _ => None,
        })
        .filter(|item| !item.label.is_empty())
        .collect()
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The items for `word`: those starting with it first, then those containing it, at most
/// `limit`. Case doesn't matter.
pub fn matching<'a>(items: &'a [Item], word: &str, limit: usize) -> Vec<&'a Item> {
    let word = word.to_lowercase();
    let mut starts: Vec<&Item> = Vec::new();
    let mut contains: Vec<&Item> = Vec::new();
    for item in items {
        let label = item.label.to_lowercase();
        if label == word {
            continue;
        }
        if label.starts_with(&word) {
            starts.push(item);
        } else if word.len() >= 2 && label.contains(&word) {
            contains.push(item);
        }
    }
    starts.extend(contains);
    starts.dedup_by(|a, b| a.label == b.label && a.kind == b.kind);
    starts.truncate(limit);
    starts
}

pub struct StaticCompletions {
    pub items: Rc<RefCell<Vec<Item>>>,
}

impl CompletionProvider for StaticCompletions {
    fn completions(&self, buffer: &Entity<Buffer>, position: language::Anchor, _: editor::CompletionContext, _: &mut Window, cx: &mut Context<Editor>) -> Task<anyhow::Result<Vec<CompletionResponse>>> {
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let before: String = snapshot.text_for_range(offset.saturating_sub(128)..offset).collect();
        let word_len: usize = before.chars().rev().take_while(|c| is_word(*c)).map(char::len_utf8).sum();
        let word = &before[before.len() - word_len..];
        let items = self.items.borrow();
        if word.is_empty() && !before.ends_with('.') {
            return Task::ready(Ok(Vec::new()));
        }
        let replace_range = snapshot.anchor_before(offset - word_len)..position;
        let completions = matching(&items, word, 50)
            .into_iter()
            .map(|item| {
                let label = match &item.kind {
                    Some(kind) => format!("{}  {kind}", item.label),
                    None => item.label.clone(),
                };
                Completion {
                    replace_range: replace_range.clone(),
                    label: CodeLabel::plain(label, Some(&item.label)),
                    new_text: item.label.clone(),
                    documentation: item.detail.clone().map(|d| project::lsp_store::CompletionDocumentation::SingleLine(d.into())),
                    source: CompletionSource::Custom,
                    icon_path: None,
                    icon_color: None,
                    group: None,
                    match_start: None,
                    snippet_deduplication_key: None,
                    insert_text_mode: None,
                    confirm: None,
                }
            })
            .collect();
        Task::ready(Ok(vec![CompletionResponse { completions, display_options: CompletionDisplayOptions { dynamic_width: true }, is_incomplete: true }]))
    }

    fn is_completion_trigger(&self, _: &Entity<Buffer>, _: language::Anchor, text: &str, _: bool, _: &mut Context<Editor>) -> bool {
        !self.items.borrow().is_empty() && (text == "." || text.chars().all(is_word))
    }

    fn sort_completions(&self) -> bool {
        false
    }

    fn filter_completions(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_matches_items() {
        let items = items(Some(&serde_json::json!(["SELECT", {"label": "orders", "kind": "table"}, {"label": "customer_id", "kind": "column", "detail": "orders.customer_id int"}, {"label": ""}])));
        assert_eq!(items.len(), 3);
        let labels = |word: &str| matching(&items, word, 10).into_iter().map(|i| i.label.as_str()).collect::<Vec<_>>();
        assert_eq!(labels("ord"), ["orders"]);
        assert_eq!(labels("se"), ["SELECT"]);
        assert_eq!(labels("id"), ["customer_id"]);
        assert_eq!(labels("orders"), Vec::<&str>::new());
        assert_eq!(labels("").len(), 3);
    }
}
