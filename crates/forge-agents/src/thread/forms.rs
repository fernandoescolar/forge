//! Forms the agent asks the user to fill in (ACP `elicitation/create` in form mode): Claude
//! Code's questions with their options (`AskUserQuestion`), or an MCP server's. The schema is
//! a flat JSON Schema object: a choice of options (one, or several), free text, a number, a
//! yes/no. The thread shows it as a card; submitting answers with what was chosen and
//! typed, skipping declines.

use editor::Editor;
use gpui::{AppContext as _, Context, Entity, Window};
use serde_json::{Map, Value, json};

use super::{Entry, Thread};

pub(crate) struct FormField {
    pub key: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub required: bool,
    pub kind: FieldKind,
}

pub(crate) enum FieldKind {
    /// Options to pick from; `multi`: several at once. `picked` are indices into `options`.
    Choice { options: Vec<FormOption>, multi: bool, picked: Vec<usize> },
    /// Free text, or a number (`integer`: a whole one).
    Text { input: Entity<Editor>, number: bool, integer: bool },
    Flag(bool),
}

pub(crate) struct FormOption {
    /// What the answer carries (the enum `const`).
    pub value: Value,
    pub title: String,
    pub description: Option<String>,
}

/// An option list from `oneOf`/`anyOf` (`{const, title, description}`) or `enum` (with
/// `enumNames` for titles).
fn options(schema: &Value) -> Option<Vec<FormOption>> {
    if let Some(list) = schema.get("oneOf").or_else(|| schema.get("anyOf")).and_then(Value::as_array) {
        return Some(
            list.iter()
                .filter_map(|o| {
                    let value = o.get("const")?.clone();
                    let title = o.get("title").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| value_text(&value));
                    Some(FormOption { value, title, description: o.get("description").and_then(Value::as_str).map(str::to_string) })
                })
                .collect(),
        );
    }
    let values = schema.get("enum")?.as_array()?;
    let names = schema.get("enumNames").and_then(Value::as_array);
    Some(
        values
            .iter()
            .enumerate()
            .map(|(i, value)| FormOption {
                value: value.clone(),
                title: names.and_then(|n| n.get(i)).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| value_text(value)),
                description: None,
            })
            .collect(),
    )
}

fn value_text(value: &Value) -> String {
    value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string())
}

/// The fields of the form `schema` describes (`requestedSchema`), in its order.
pub(crate) fn fields(schema: &Value, window: &mut Window, cx: &mut Context<Thread>) -> Vec<FormField> {
    let required: Vec<&str> = schema.get("required").and_then(Value::as_array).map(|r| r.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else { return vec![] };
    properties
        .iter()
        .map(|(key, prop)| {
            let default = prop.get("default");
            let kind = match prop.get("type").and_then(Value::as_str).unwrap_or("string") {
                "array" => {
                    let options = prop.get("items").and_then(options).unwrap_or_default();
                    let defaults = default.and_then(Value::as_array);
                    let picked = options.iter().enumerate().filter(|(_, o)| defaults.is_some_and(|d| d.contains(&o.value))).map(|(i, _)| i).collect();
                    FieldKind::Choice { options, multi: true, picked }
                }
                "boolean" => FieldKind::Flag(default.and_then(Value::as_bool).unwrap_or(false)),
                kind => match options(prop).filter(|_| kind == "string") {
                    Some(options) => {
                        let picked = options.iter().position(|o| Some(&o.value) == default).into_iter().collect();
                        FieldKind::Choice { options, multi: false, picked }
                    }
                    None => {
                        let (number, integer) = (kind == "number" || kind == "integer", kind == "integer");
                        let placeholder = prop.get("description").and_then(Value::as_str).unwrap_or(if number { "A number" } else { "Your answer" }).to_string();
                        let text = default.map(value_text);
                        let input = cx.new(|cx| {
                            let mut editor = Editor::single_line(window, cx);
                            editor.set_placeholder_text(&placeholder, window, cx);
                            if let Some(text) = text {
                                editor.set_text(text, window, cx);
                            }
                            editor
                        });
                        FieldKind::Text { input, number, integer }
                    }
                },
            };
            FormField {
                key: key.clone(),
                title: prop.get("title").and_then(Value::as_str).map(str::to_string),
                description: prop.get("description").and_then(Value::as_str).map(str::to_string),
                required: required.contains(&key.as_str()),
                kind,
            }
        })
        .collect()
}

/// What `field` answers, if anything (an empty text or no pick answers nothing). `Err`: a
/// number that isn't one.
fn answer(field: &FormField, cx: &gpui::App) -> Result<Option<Value>, String> {
    Ok(match &field.kind {
        FieldKind::Choice { options, multi: false, picked } => picked.first().map(|&i| options[i].value.clone()),
        FieldKind::Choice { options, multi: true, picked } => (!picked.is_empty()).then(|| Value::Array(picked.iter().map(|&i| options[i].value.clone()).collect())),
        FieldKind::Flag(on) => Some(Value::Bool(*on)),
        FieldKind::Text { input, number, integer } => {
            let text = input.read(cx).text(cx).trim().to_string();
            if text.is_empty() {
                None
            } else if *integer {
                Some(json!(text.parse::<i64>().map_err(|_| format!("“{text}” isn't a whole number"))?))
            } else if *number {
                Some(json!(text.parse::<f64>().map_err(|_| format!("“{text}” isn't a number"))?))
            } else {
                Some(Value::String(text))
            }
        }
    })
}

/// The answer as the thread shows it: each field that got one.
fn summary(fields: &[FormField], content: &Map<String, Value>) -> String {
    let parts: Vec<String> = fields
        .iter()
        .filter_map(|f| {
            let value = content.get(&f.key)?;
            let text = match (&f.kind, value) {
                (FieldKind::Choice { options, .. }, value) => {
                    let title = |v: &Value| options.iter().find(|o| &o.value == v).map(|o| o.title.clone()).unwrap_or_else(|| value_text(v));
                    match value {
                        Value::Array(vs) => vs.iter().map(title).collect::<Vec<_>>().join(", "),
                        v => title(v),
                    }
                }
                (FieldKind::Flag(_), Value::Bool(on)) => if *on { "yes" } else { "no" }.to_string(),
                (_, v) => value_text(v),
            };
            Some(match &f.title {
                Some(title) if title != "Other" || fields.len() > 2 => format!("{title}: {text}"),
                _ => text,
            })
        })
        .collect();
    if parts.is_empty() { "Answered nothing".into() } else { parts.join(" · ") }
}

impl Thread {
    /// A form from the agent (`ElicitationRequested`).
    pub(super) fn add_form(&mut self, request_id: String, params: &Value, window: &mut Window, cx: &mut Context<Self>) {
        let message = params.get("message").and_then(Value::as_str).unwrap_or("The agent asks you to fill this in").to_string();
        let fields = fields(params.get("requestedSchema").unwrap_or(&Value::Null), window, cx);
        self.entries.push(Entry::Form { request_id, message, fields, error: None, resolved: None });
        self.changed(cx);
    }

    /// Picks (or, in a multiple choice, toggles) option `option` of field `field` of the form at `ix`.
    pub(crate) fn pick_form_option(&mut self, ix: usize, field: usize, option: usize, cx: &mut Context<Self>) {
        let Some(Entry::Form { fields, resolved: None, .. }) = self.entries.get_mut(ix) else { return };
        match fields.get_mut(field).map(|f| &mut f.kind) {
            Some(FieldKind::Choice { multi: true, picked, .. }) => match picked.iter().position(|&p| p == option) {
                Some(at) => {
                    picked.remove(at);
                }
                None => picked.push(option),
            },
            // Picking the chosen one again leaves the question unanswered.
            Some(FieldKind::Choice { picked, .. }) => *picked = if picked.first() == Some(&option) { vec![] } else { vec![option] },
            Some(FieldKind::Flag(on)) => *on = !*on,
            _ => {}
        }
        self.changed(cx);
    }

    /// Sends the form at `ix`: what was filled in (`submit`), or that the user skipped it.
    pub(crate) fn answer_form(&mut self, ix: usize, submit: bool, cx: &mut Context<Self>) {
        let Some(Entry::Form { request_id, fields, error, resolved: resolved @ None, .. }) = self.entries.get_mut(ix) else { return };
        let response = if submit {
            let mut content = Map::new();
            for field in fields.iter() {
                match answer(field, cx) {
                    Ok(Some(value)) => {
                        content.insert(field.key.clone(), value);
                    }
                    Ok(None) if field.required => {
                        *error = Some(format!("“{}” needs an answer.", field.title.as_deref().unwrap_or(&field.key)));
                        return self.changed(cx);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        *error = Some(e);
                        return self.changed(cx);
                    }
                }
            }
            *resolved = Some(summary(fields, &content));
            json!({ "action": "accept", "content": content })
        } else {
            *resolved = Some("Skipped".into());
            json!({ "action": "decline" })
        };
        *error = None;
        let request_id = request_id.clone();
        self.respond_form(request_id, response, cx);
        self.changed(cx);
    }

    pub(super) fn respond_form(&mut self, request_id: String, response: Value, cx: &mut Context<Self>) {
        let Some((agent, _)) = self.connected.clone() else { return };
        let rt = self.runtime.clone();
        gpui_tokio::Tokio::spawn(cx, async move {
            use ide_api::AgentService as _;
            if let Err(e) = rt.respond_elicitation(&agent, &request_id, response).await {
                log::warn!("couldn't answer {agent}'s form: {e}");
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(options: &[&str], multi: bool, picked: Vec<usize>) -> FieldKind {
        FieldKind::Choice { options: options.iter().map(|o| FormOption { value: json!(o), title: o.to_string(), description: None }).collect(), multi, picked }
    }

    #[test]
    fn reads_options_from_one_of_and_enum() {
        let one_of = options(&json!({"oneOf": [{"const": "pg", "title": "Postgres", "description": "Relational"}, {"const": "redis"}]})).unwrap();
        assert_eq!(one_of.iter().map(|o| o.title.as_str()).collect::<Vec<_>>(), ["Postgres", "redis"]);
        assert_eq!(one_of[0].description.as_deref(), Some("Relational"));
        let named = options(&json!({"enum": ["a", "b"], "enumNames": ["First", "Second"]})).unwrap();
        assert_eq!((named[1].value.clone(), named[1].title.as_str()), (json!("b"), "Second"));
        assert!(options(&json!({"type": "string"})).is_none());
    }

    #[test]
    fn summarizes_the_answers() {
        let field = |key: &str, title: Option<&str>, kind| FormField { key: key.into(), title: title.map(str::to_string), description: None, required: false, kind };
        let fields = vec![field("question_0", Some("Database"), choice(&["Postgres", "Redis"], false, vec![0])), field("question_0_custom", Some("Other"), FieldKind::Flag(false))];
        let content = json!({"question_0": "Postgres"});
        assert_eq!(summary(&fields, content.as_object().unwrap()), "Database: Postgres");
        let multi = vec![field("tags", Some("Tags"), choice(&["a", "b", "c"], true, vec![0, 2]))];
        assert_eq!(summary(&multi, json!({"tags": ["a", "c"]}).as_object().unwrap()), "Tags: a, c");
        assert_eq!(summary(&multi, &Map::new()), "Answered nothing");
    }
}
