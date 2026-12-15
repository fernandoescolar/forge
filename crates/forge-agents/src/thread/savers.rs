//! Ways to keep the agent's context small, each turned on or off from the thread's context
//! panel: shorter command output, no second copy of a file the agent already has, and
//! compacting the conversation when the context fills up. Forge only shapes what passes
//! through it (its own tools and what it sends); the agent's own tools are the agent's.
//!
//! Each thread has its own; the last ones set are the next threads'.

use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Savers {
    /// Command output without the noise (see `lean`): `run_command`'s, and that of the
    /// noisy commands Claude runs itself, which Forge's hook hands to Forge to run.
    pub lean_output: bool,
    /// `read_file` of a file the agent read the same way since the last compaction, and
    /// that hasn't changed: it hears so instead of getting it again (once; reading it a
    /// third time gets it).
    pub skip_rereads: bool,
    /// `read_file` of a long file, whole: its outline instead, from which the agent reads
    /// the parts it needs (`symbol`, or lines).
    pub outline_first: bool,
    /// Compacts the conversation once a turn ends with the context this full (the agent's
    /// `/compact`, when it has one).
    pub auto_compact: bool,
}

/// How full the context is (0–1) when `auto_compact` compacts it.
pub const AUTO_COMPACT_AT: f32 = 0.8;

const SAVERS_KEY: &str = "forge-agents-savers";

#[cfg(test)]
thread_local! {
    static SAVED: std::cell::Cell<Option<Savers>> = const { std::cell::Cell::new(None) };
}

/// The ones set last (for a new thread).
pub(crate) fn savers_by_default(cx: &gpui::App) -> Savers {
    #[cfg(test)]
    {
        let _ = cx;
        SAVED.with(|s| s.get()).unwrap_or_default()
    }
    #[cfg(not(test))]
    {
        db::kvp::KeyValueStore::global(cx).read_kvp(SAVERS_KEY).ok().flatten().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }
}

fn remember_savers(savers: Savers, cx: &gpui::App) {
    #[cfg(test)]
    {
        let _ = cx;
        SAVED.with(|s| s.set(Some(savers)));
        return;
    }
    #[allow(unreachable_code)]
    let kvp = db::kvp::KeyValueStore::global(cx);
    let Ok(json) = serde_json::to_string(&savers) else { return };
    cx.background_spawn(async move {
        if let Err(e) = kvp.write_kvp(SAVERS_KEY.to_string(), json).await {
            log::warn!("remembering the context savers: {e:#}")
        }
    })
    .detach();
}

/// What `read_file` answered before, by what it was asked: the answer's hash, and whether
/// the agent was already told it had it.
#[derive(Default)]
pub(crate) struct ReadsSeen(HashMap<String, (u64, bool)>);

impl ReadsSeen {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// `answer` to the read asked with `args`, or a note that the agent already has it.
    pub fn answer(&mut self, args: &Value, answer: String) -> String {
        use std::hash::{Hash as _, Hasher as _};
        let key = args.to_string();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        answer.hash(&mut h);
        let hash = h.finish();
        match self.0.get_mut(&key) {
            Some((seen, told)) if *seen == hash && !*told => {
                *told = true;
                let lines = answer.lines().count();
                format!("Unchanged since you read it earlier in this conversation (the same {lines} lines): use what you have. If you no longer have it, ask again and you'll get it.")
            }
            Some(entry) => {
                *entry = (hash, false);
                answer
            }
            None => {
                self.0.insert(key, (hash, false));
                answer
            }
        }
    }
}

impl Thread {
    pub fn savers(&self) -> Savers {
        self.savers
    }

    /// Turns the savers to `savers` for this thread (and the next ones).
    pub fn set_savers(&mut self, savers: Savers, cx: &mut Context<Self>) {
        if !savers.skip_rereads {
            self.reads_seen.clear();
        }
        self.savers = savers;
        if let Some(registration) = &self.forge_mcp {
            registration.set_lean_shell(savers.lean_output);
        }
        remember_savers(savers, cx);
        self.changed(cx);
    }

    /// Whether the agent can compact its conversation (it offers `/compact`).
    pub fn can_compact(&self) -> bool {
        self.agent_commands.iter().any(|c| c.name == "compact")
    }

    /// Asks the agent to compact the conversation now.
    pub fn compact(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.can_compact() || self.status != Status::Ready {
            return false;
        }
        self.reads_seen.clear();
        self.send("/compact".into(), None, cx)
    }

    /// At the end of a turn: compacts when the context is full enough and the user wants it.
    pub(super) fn maybe_auto_compact(&mut self, cx: &mut Context<Self>) {
        let full = self.usage.context_ratio().is_some_and(|r| r >= AUTO_COMPACT_AT);
        if !(self.savers.auto_compact && full && self.can_compact() && self.queue.is_empty() && self.status == Status::Ready) {
            return;
        }
        // Once per turn: a compaction that didn't make room isn't tried again and again.
        if self.auto_compacted_at == Some(self.usage.turns) {
            return;
        }
        self.auto_compacted_at = Some(self.usage.turns + 1);
        let percent = (self.usage.context_ratio().unwrap_or(0.0) * 100.0).round();
        self.system(format!("The context is {percent}% full: compacting the conversation (Context panel › Save context)."), Color::Muted);
        self.compact(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reread_is_skipped_once() {
        let mut seen = ReadsSeen::default();
        let args = json!({ "path": "a.rs" });
        assert_eq!(seen.answer(&args, "fn a() {}".into()), "fn a() {}");
        assert!(seen.answer(&args, "fn a() {}".into()).starts_with("Unchanged since you read it"));
        assert_eq!(seen.answer(&args, "fn a() {}".into()), "fn a() {}", "asked again: it gets it");
        assert_eq!(seen.answer(&args, "fn b() {}".into()), "fn b() {}", "changed");
        assert_eq!(seen.answer(&json!({ "path": "a.rs", "start_line": 3 }), "fn b() {}".into()), "fn b() {}", "another part");
    }
}
