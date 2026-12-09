//! The files the agent touched in the session, for the thread's context panel: the ones it
//! read, and the ones it changed, created or deleted. Taken from its tool calls (ACP
//! `locations`, by the call's `kind`) and from the writes Forge saw. Unlike the changes
//! waiting for review (`Thread::changes`), they stay listed once the changes are kept.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CHECKLIST_PLAN, Entry, Thread};

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionFile {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "is_false")]
    pub read: bool,
    /// Changed by the agent (`created`: it didn't exist before).
    #[serde(default, skip_serializing_if = "is_false")]
    pub written: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub created: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
}

impl SessionFile {
    /// Whether the agent did more than read it.
    pub fn changed(&self) -> bool {
        self.written || self.created || self.deleted
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Touch {
    Read,
    Written,
    Created,
    Deleted,
}

/// What a tool call of `kind` does to the files at its locations, if it says.
fn touch_of(kind: &str) -> Option<Touch> {
    match kind {
        "read" => Some(Touch::Read),
        "edit" | "move" => Some(Touch::Written),
        "delete" => Some(Touch::Deleted),
        _ => None,
    }
}

/// The files a tool call update names (`locations`), with what its `kind` does to them.
pub(super) fn tool_touches(u: &Value, kind: Option<&str>) -> Vec<(PathBuf, Touch)> {
    let Some(touch) = kind.and_then(touch_of) else { return vec![] };
    let Some(locations) = u.get("locations").and_then(Value::as_array) else { return vec![] };
    locations.iter().filter_map(|l| l.get("path")?.as_str()).map(|p| (PathBuf::from(p), touch)).collect()
}

impl Thread {
    /// The files the agent touched so far, in the order it first did.
    pub fn files(&self) -> &[SessionFile] {
        &self.files
    }

    /// Notes that the agent did `touch` to `path` (a file: folders it lists are left out).
    pub(crate) fn touch_file(&mut self, path: &Path, touch: Touch) {
        if !path.is_absolute() || path == self.root || (touch == Touch::Read && path.is_dir()) {
            return;
        }
        let ix = match self.files.iter().position(|f| f.path == path) {
            Some(ix) => ix,
            None => {
                self.files.push(SessionFile { path: path.to_path_buf(), ..Default::default() });
                self.files.len() - 1
            }
        };
        let file = &mut self.files[ix];
        match touch {
            Touch::Read => file.read = true,
            Touch::Written => (file.written, file.deleted) = (true, false),
            Touch::Created => (file.written, file.created, file.deleted) = (true, true, false),
            Touch::Deleted => file.deleted = true,
        }
    }

    /// The agent's changes to `path` were undone: it is as if it hadn't changed it.
    pub(crate) fn untouch_file(&mut self, path: &Path) {
        if let Some(file) = self.files.iter_mut().find(|f| f.path == path) {
            (file.written, file.created, file.deleted) = (false, false, false);
        }
        self.files.retain(|f| f.read || f.changed());
    }

    /// The agent's latest plan (its checklist), if it made one: (step, status).
    pub fn current_plan(&self) -> Option<&[(String, String)]> {
        self.entries.iter().rev().find_map(|e| match e {
            Entry::Plan(id, items) if id == CHECKLIST_PLAN && !items.is_empty() => Some(items.as_slice()),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_what_a_tool_call_touches() {
        let u = json!({"locations": [{"path": "/p/a.rs", "line": 3}, {"path": "/p/b.rs"}]});
        assert_eq!(tool_touches(&u, Some("read")), vec![(PathBuf::from("/p/a.rs"), Touch::Read), (PathBuf::from("/p/b.rs"), Touch::Read)]);
        assert_eq!(tool_touches(&u, Some("edit"))[0].1, Touch::Written);
        assert_eq!(tool_touches(&u, Some("delete"))[0].1, Touch::Deleted);
        assert!(tool_touches(&u, Some("search")).is_empty(), "a search names where it looked, not what it read");
        assert!(tool_touches(&u, Some("execute")).is_empty());
        assert!(tool_touches(&u, None).is_empty());
    }

    #[test]
    fn saves_only_what_happened() {
        let file = SessionFile { path: "/p/a.rs".into(), read: true, ..Default::default() };
        assert_eq!(serde_json::to_value(&file).unwrap(), json!({"path": "/p/a.rs", "read": true}));
        let back: SessionFile = serde_json::from_value(json!({"path": "/p/a.rs", "written": true, "created": true})).unwrap();
        assert!(back.changed() && !back.read);
    }
}
