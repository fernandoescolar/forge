//! What guides the agent in a project besides the conversation, for the thread's context
//! panel: the instructions Forge sends (`rules`), the files the agent reads on its own
//! (Claude Code's `CLAUDE.md` and memory, Gemini's `GEMINI.md`…), and the user's skills
//! and prompts (`library`). Read from this machine's disk, off the main thread.

use std::path::{Path, PathBuf};

use crate::agent_setup::AgentKind;
use crate::library::Doc;

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// The user's instructions for every project; Forge sends them.
    Yours,
    /// The project's instructions (`sent_as`: as `instructions_files` names it); Forge
    /// sends them, and agents' notes go to the first.
    Project,
    /// A file the agent reads by itself.
    Agent,
    /// What the agent wrote down for itself.
    Memory,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InstructionFile {
    pub label: String,
    pub path: PathBuf,
    pub exists: bool,
    pub source: Source,
    /// As `rules::Rules` names it when sent.
    pub sent_as: Option<String>,
    /// Notes agents added to it (`remember`).
    pub notes: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Guidance {
    pub instructions: Vec<InstructionFile>,
    pub skills: Vec<Doc>,
    pub prompts: Vec<Doc>,
}

/// `path` as the user knows it: from the project's root, or from their home (`~/…`).
fn shown(path: &Path, root: &Path, home: Option<&Path>) -> String {
    if let Ok(rest) = path.strip_prefix(root) {
        return rest.to_string_lossy().into_owned();
    }
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) => format!("~/{}", rest.to_string_lossy()),
        None => path.to_string_lossy().into_owned(),
    }
}

/// The folder Claude Code keeps a project's memory in: the project's path with every
/// character that isn't a letter or a digit turned into a dash.
fn claude_memory(root: &Path, home: &Path) -> PathBuf {
    let slug: String = root.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    home.join(".claude/projects").join(slug).join("memory/MEMORY.md")
}

/// The files `kind` reads on its own in `root`, and its memory, that exist.
fn agent_files(kind: &AgentKind, root: &Path, home: Option<&Path>) -> Vec<(PathBuf, Source)> {
    let at_home = |rest: &str| home.map(|h| h.join(rest));
    let candidates: Vec<(Option<PathBuf>, Source)> = match kind {
        AgentKind::Claude => vec![
            (Some(root.join("CLAUDE.md")), Source::Agent),
            (Some(root.join(".claude/CLAUDE.md")), Source::Agent),
            (Some(root.join("CLAUDE.local.md")), Source::Agent),
            (at_home(".claude/CLAUDE.md"), Source::Agent),
            (home.map(|h| claude_memory(root, h)), Source::Memory),
        ],
        AgentKind::Gemini | AgentKind::Antigravity => vec![(Some(root.join("GEMINI.md")), Source::Agent), (at_home(".gemini/GEMINI.md"), Source::Agent)],
        AgentKind::Codex => vec![(at_home(".codex/AGENTS.md"), Source::Agent)],
        AgentKind::Copilot => vec![(Some(root.join(".github/copilot-instructions.md")), Source::Agent)],
        // Hermes reads one project file, the first of these there is (`AGENTS.md` is
        // listed as the project's already), and its `SOUL.md` from its home.
        AgentKind::Hermes => {
            let project = [".hermes.md", "HERMES.md", "AGENTS.override.md", "AGENTS.md", "CLAUDE.md", ".cursorrules"].into_iter().map(|name| root.join(name)).find(|path| path.is_file());
            vec![(project.filter(|path| !path.ends_with("AGENTS.md")), Source::Agent), (at_home(".hermes/SOUL.md"), Source::Agent)]
        }
        _ => vec![],
    };
    candidates.into_iter().filter_map(|(path, source)| Some((path?, source))).filter(|(path, _)| path.is_file()).collect()
}

/// Everything that guides an agent of `kind` in `root`. Reads files: not for the main thread.
pub fn gather(root: &Path, user_file: &Path, project_files: &[String], kind: &AgentKind, home: Option<&Path>) -> Guidance {
    let mut instructions = vec![InstructionFile {
        label: "Your AGENTS.md".into(),
        path: user_file.to_path_buf(),
        exists: user_file.is_file(),
        source: Source::Yours,
        sent_as: Some("your AGENTS.md".into()),
        notes: 0,
    }];
    // The project's: the ones that exist, or the one a first note would create.
    let notes_file = crate::rules::project_file(root, project_files);
    let existing: Vec<&String> = project_files.iter().filter(|f| root.join(f).is_file()).collect();
    if existing.is_empty() {
        instructions.push(InstructionFile { label: shown(&notes_file, root, home), path: notes_file.clone(), exists: false, source: Source::Project, sent_as: None, notes: 0 });
    }
    for file in existing {
        let path = root.join(file);
        let notes = if path == notes_file { std::fs::read_to_string(&path).map(|text| crate::rules::count_notes(&text)).unwrap_or(0) } else { 0 };
        instructions.push(InstructionFile { label: file.clone(), path, exists: true, source: Source::Project, sent_as: Some(file.clone()), notes });
    }
    for (path, source) in agent_files(kind, root, home) {
        // Already listed as the project's (an agent that reads AGENTS.md itself).
        if instructions.iter().any(|i| i.path == path) {
            continue;
        }
        let label = if source == Source::Memory { "Its memory of this project".to_string() } else { shown(&path, root, home) };
        instructions.push(InstructionFile { label, path, exists: true, source, sent_as: None, notes: 0 });
    }
    Guidance { instructions, skills: crate::library::skills(root), prompts: crate::library::prompts(root) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gathers_what_guides_the_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, home) = (tmp.path().join("proj"), tmp.path().join("home"));
        let write = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let files = crate::config::default_instructions_files();
        let user = home.join("forge/AGENTS.md");

        // Nothing yet: your file and the project's, to create.
        std::fs::create_dir_all(&root).unwrap();
        let empty = gather(&root, &user, &files, &AgentKind::Claude, Some(&home));
        assert_eq!(empty.instructions.iter().map(|i| (i.label.as_str(), i.exists)).collect::<Vec<_>>(), [("Your AGENTS.md", false), (".forge/AGENTS.md", false)]);

        write(user.clone(), "Answer briefly.");
        write(root.join("AGENTS.md"), "# Project\n\n## Notes from agents\n\n- One.\n- Two\n  lines.\n\n## Other\n\n- Not a note.\n");
        write(root.join("CLAUDE.md"), "Claude's.");
        write(home.join(".claude/CLAUDE.md"), "Mine.");
        write(claude_memory(&root, &home), "- [x](x.md)");
        write(root.join("GEMINI.md"), "Gemini's.");
        write(root.join(".forge/prompts/review.md"), "Review $ARGUMENTS");
        let all = gather(&root, &user, &files, &AgentKind::Claude, Some(&home));
        let rows: Vec<(&str, &Source, usize)> = all.instructions.iter().map(|i| (i.label.as_str(), &i.source, i.notes)).collect();
        assert_eq!(
            rows,
            [("Your AGENTS.md", &Source::Yours, 0), ("AGENTS.md", &Source::Project, 2), ("CLAUDE.md", &Source::Agent, 0), ("~/.claude/CLAUDE.md", &Source::Agent, 0), ("Its memory of this project", &Source::Memory, 0)]
        );
        assert!(all.instructions.iter().all(|i| i.exists));
        assert_eq!(all.instructions[1].sent_as.as_deref(), Some("AGENTS.md"));
        assert_eq!(all.prompts.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["review"]);
        // Another agent reads other files.
        let gemini = gather(&root, &user, &files, &AgentKind::Gemini, Some(&home));
        assert_eq!(gemini.instructions.iter().filter(|i| i.source == Source::Agent).map(|i| i.label.as_str()).collect::<Vec<_>>(), ["GEMINI.md"]);
        // Hermes reads the first project file it finds: `AGENTS.md` over `CLAUDE.md`, and
        // that one is listed as the project's already.
        let agent_labels = |kind: &AgentKind| gather(&root, &user, &files, kind, Some(&home)).instructions.iter().filter(|i| i.source == Source::Agent).map(|i| i.label.clone()).collect::<Vec<_>>();
        assert!(agent_labels(&AgentKind::Hermes).is_empty());
        write(root.join(".hermes.md"), "Hermes's.");
        write(home.join(".hermes/SOUL.md"), "Be kind.");
        assert_eq!(agent_labels(&AgentKind::Hermes), [".hermes.md", "~/.hermes/SOUL.md"]);
    }
}
