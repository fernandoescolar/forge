//! Rewriting history: cherry-pick and revert from a commit's menu (History and Git panels),
//! an interactive rebase dialog (reorder, reword, squash, fixup, drop), and the operation in
//! progress (a rebase, cherry-pick, revert or merge stopped on conflicts) with Continue, Skip
//! and Abort.
//!
//! Everything runs this machine's `git` in the repository's folder. The rebase is git's own
//! `rebase -i`: Forge writes the todo list it would open in an editor, and hands it over with
//! `GIT_SEQUENCE_EDITOR`.

use std::path::{Path, PathBuf};
use std::process::Output;

use anyhow::{Context as _, Result, anyhow, bail};

/// What a rebase does with a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Pick,
    /// Keeps the changes, with a new message.
    Reword,
    /// Melds into the commit above, keeping both messages.
    Squash,
    /// Melds into the commit above, keeping only its message.
    Fixup,
    Drop,
}

impl Step {
    pub const ALL: [Step; 5] = [Step::Pick, Step::Reword, Step::Squash, Step::Fixup, Step::Drop];

    pub fn label(self) -> &'static str {
        match self {
            Step::Pick => "Pick",
            Step::Reword => "Reword",
            Step::Squash => "Squash",
            Step::Fixup => "Fixup",
            Step::Drop => "Drop",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Step::Pick => "Keep the commit as it is",
            Step::Reword => "Keep the changes, change the message",
            Step::Squash => "Meld into the commit above, keeping both messages",
            Step::Fixup => "Meld into the commit above, discarding this message",
            Step::Drop => "Remove the commit and its changes",
        }
    }

    /// The key that picks the step in the rebase dialog.
    pub fn key(self) -> &'static str {
        match self {
            Step::Pick => "p",
            Step::Reword => "r",
            Step::Squash => "s",
            Step::Fixup => "f",
            Step::Drop => "d",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Commit {
    pub sha: String,
    pub subject: String,
    /// The whole message.
    pub message: String,
    pub author: String,
    pub merge: bool,
}

impl Commit {
    pub fn short(&self) -> &str {
        &self.sha[..self.sha.len().min(7)]
    }
}

/// A commit of the rebase and what to do with it; `message` is the new one of a reword.
#[derive(Clone, Debug)]
pub struct Planned {
    pub commit: Commit,
    pub step: Step,
    pub message: Option<String>,
}

/// An operation git stopped in the middle of, waiting for Continue, Skip or Abort.
#[derive(Clone, Debug, PartialEq)]
pub enum Operation {
    /// `step` of `total` commits, rebasing `branch`.
    Rebase { step: usize, total: usize, branch: Option<String> },
    CherryPick,
    Revert,
    Merge,
}

impl Operation {
    pub fn title(&self) -> String {
        match self {
            Operation::Rebase { step, total, branch } => {
                let branch = branch.as_ref().map(|b| format!(" {b}")).unwrap_or_default();
                if *total > 0 { format!("Rebasing{branch} ({step}/{total})") } else { format!("Rebasing{branch}") }
            }
            Operation::CherryPick => "Cherry-picking".into(),
            Operation::Revert => "Reverting".into(),
            Operation::Merge => "Merging".into(),
        }
    }

    fn command(&self) -> &'static str {
        match self {
            Operation::Rebase { .. } => "rebase",
            Operation::CherryPick => "cherry-pick",
            Operation::Revert => "revert",
            Operation::Merge => "merge",
        }
    }

    pub fn can_skip(&self) -> bool {
        !matches!(self, Operation::Merge)
    }
}

/// The operation in progress and how many files still have conflicts.
#[derive(Clone, Debug, PartialEq)]
pub struct Ongoing {
    pub operation: Operation,
    pub conflicts: usize,
}

/// How an operation that may stop on conflicts went.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Done,
    /// Git stopped and waits (conflicts, or an `edit`): see [`ongoing`].
    Stopped(Ongoing),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resume {
    Continue,
    Skip,
    Abort,
}

impl Resume {
    pub fn label(self) -> &'static str {
        match self {
            Resume::Continue => "Continue",
            Resume::Skip => "Skip",
            Resume::Abort => "Abort",
        }
    }
}

/// Runs `git -C dir args`, with any editor git would open answered at once (it keeps the
/// message it proposes): Forge has no terminal for it to wait in.
fn git_with(dir: &Path, args: &[&str], env: &[(&str, String)]) -> Result<Output> {
    let mut command = ide_api::std_command("git");
    command.arg("-C").arg(dir).args(args).env("GIT_EDITOR", "true").env("GIT_TERMINAL_PROMPT", "0").stdin(std::process::Stdio::null());
    for (name, value) in env {
        command.env(name, value);
    }
    command.output().context("cannot run git; is it installed?")
}

fn git(dir: &Path, args: &[&str]) -> Result<Output> {
    git_with(dir, args, &[])
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// What git said went wrong, without its `error:`/`hint:` decoration.
fn complaint(output: &Output) -> String {
    let text = format!("{}\n{}", String::from_utf8_lossy(&output.stderr), String::from_utf8_lossy(&output.stdout));
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("hint:"))
        .map(|l| l.trim_start_matches("fatal: ").trim_start_matches("error: "))
        .collect();
    if lines.is_empty() { "git failed".into() } else { lines.join("\n") }
}

fn git_dir(dir: &Path) -> Result<PathBuf> {
    let output = git(dir, &["rev-parse", "--absolute-git-dir"])?;
    if !output.status.success() {
        bail!("{}", complaint(&output));
    }
    Ok(PathBuf::from(stdout(&output)))
}

/// The operation git is in the middle of in `dir`, if any.
pub fn ongoing(dir: &Path) -> Option<Ongoing> {
    let git_dir = git_dir(dir).ok()?;
    let read = |path: PathBuf| std::fs::read_to_string(path).ok().map(|s| s.trim().to_string());
    let number = |path: PathBuf| read(path).and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
    let operation = if git_dir.join("rebase-merge").is_dir() {
        let state = git_dir.join("rebase-merge");
        let branch = read(state.join("head-name")).map(|h| h.trim_start_matches("refs/heads/").to_string()).filter(|h| h != "detached HEAD");
        Operation::Rebase { step: number(state.join("msgnum")), total: number(state.join("end")), branch }
    } else if git_dir.join("rebase-apply").is_dir() {
        let state = git_dir.join("rebase-apply");
        let branch = read(state.join("head-name")).map(|h| h.trim_start_matches("refs/heads/").to_string());
        Operation::Rebase { step: number(state.join("next")), total: number(state.join("last")), branch }
    } else if git_dir.join("CHERRY_PICK_HEAD").exists() {
        Operation::CherryPick
    } else if git_dir.join("REVERT_HEAD").exists() {
        Operation::Revert
    } else if git_dir.join("MERGE_HEAD").exists() {
        Operation::Merge
    } else {
        return None;
    };
    Some(Ongoing { operation, conflicts: conflicted(dir).len() })
}

/// The files with unresolved conflicts.
pub fn conflicted(dir: &Path) -> Vec<String> {
    git(dir, &["diff", "--name-only", "--diff-filter=U"]).map(|o| stdout(&o).lines().map(str::to_string).collect()).unwrap_or_default()
}

/// Ends a command that may stop on conflicts: done, stopped (and waiting), or failed.
fn outcome(dir: &Path, output: Output) -> Result<Outcome> {
    match ongoing(dir) {
        Some(ongoing) => Ok(Outcome::Stopped(ongoing)),
        None if output.status.success() => Ok(Outcome::Done),
        None => Err(anyhow!("{}", complaint(&output))),
    }
}

fn is_merge(dir: &Path, sha: &str) -> bool {
    git(dir, &["rev-parse", "--verify", "--quiet", &format!("{sha}^2")]).is_ok_and(|o| o.status.success())
}

/// Applies `sha`'s changes on top of the current branch, as a new commit.
pub fn cherry_pick(dir: &Path, sha: &str) -> Result<Outcome> {
    if is_merge(dir, sha) {
        bail!("{} is a merge commit: cherry-pick the commits it merged instead.", &sha[..sha.len().min(7)]);
    }
    let output = git(dir, &["cherry-pick", sha])?;
    outcome(dir, output)
}

/// Undoes `sha`'s changes with a new commit.
pub fn revert(dir: &Path, sha: &str) -> Result<Outcome> {
    if is_merge(dir, sha) {
        bail!("{} is a merge commit: Forge doesn't revert merges.", &sha[..sha.len().min(7)]);
    }
    let output = git(dir, &["revert", "--no-edit", sha])?;
    outcome(dir, output)
}

/// Continues, skips the current commit of, or aborts the operation in progress.
pub fn resume(dir: &Path, operation: &Operation, how: Resume) -> Result<Outcome> {
    let flag = match how {
        Resume::Continue => "--continue",
        Resume::Skip => "--skip",
        Resume::Abort => "--abort",
    };
    if how == Resume::Continue {
        let left = conflicted(dir);
        if !left.is_empty() {
            bail!("Resolve the conflicts first ({}), then Continue.", summarize(&left));
        }
    }
    let output = git(dir, &[operation.command(), flag])?;
    outcome(dir, output)
}

fn summarize(files: &[String]) -> String {
    match files {
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} and {} more", rest.len()),
        [] => String::new(),
    }
}

/// Whether `sha` is on the current branch (HEAD or before it).
pub fn on_current_branch(dir: &Path, sha: &str) -> bool {
    git(dir, &["merge-base", "--is-ancestor", sha, "HEAD"]).is_ok_and(|o| o.status.success())
}

/// The base of a rebase that starts at `sha` (rewrites it and what follows): its parent, or
/// `None` when it is the first commit (`--root`).
pub fn base_before(dir: &Path, sha: &str) -> Result<Option<String>> {
    if !on_current_branch(dir, sha) {
        bail!("{} is not on the current branch: only its commits can be rebased.", &sha[..sha.len().min(7)]);
    }
    let parent = git(dir, &["rev-parse", "--verify", "--quiet", &format!("{sha}^")])?;
    Ok(parent.status.success().then(|| stdout(&parent)))
}

/// Where a rebase from the Git menu starts: the commits not on the upstream branch yet, or
/// else the last `RECENT` ones.
pub fn default_base(dir: &Path) -> Result<Option<String>> {
    const RECENT: usize = 15;
    if let Ok(output) = git(dir, &["merge-base", "HEAD", "@{upstream}"])
        && output.status.success()
    {
        let base = stdout(&output);
        let head = git(dir, &["rev-parse", "HEAD"]).map(|o| stdout(&o)).unwrap_or_default();
        if base != head {
            return Ok(Some(base));
        }
    }
    let count = git(dir, &["rev-list", "--count", "HEAD"])?;
    if !count.status.success() {
        bail!("The repository has no commits yet.");
    }
    let count: usize = stdout(&count).parse().unwrap_or(0);
    if count <= RECENT { Ok(None) } else { Ok(Some(stdout(&git(dir, &["rev-parse", &format!("HEAD~{RECENT}")])?))) }
}

/// The commits after `base` (all of them when `None`) up to HEAD, oldest first: the order a
/// rebase applies them in.
pub fn commits(dir: &Path, base: Option<&str>) -> Result<Vec<Commit>> {
    let range = match base {
        Some(base) => format!("{base}..HEAD"),
        None => "HEAD".into(),
    };
    let output = git(dir, &["log", "--reverse", "--format=%H%x1f%P%x1f%an%x1f%s%x1f%B%x1e", &range])?;
    if !output.status.success() {
        bail!("{}", complaint(&output));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\x1e')
        .filter_map(|record| {
            let mut fields = record.trim_start_matches('\n').splitn(5, '\x1f');
            let sha = fields.next()?.trim().to_string();
            if sha.is_empty() {
                return None;
            }
            let parents = fields.next()?;
            Some(Commit {
                sha,
                merge: parents.split_whitespace().count() > 1,
                author: fields.next()?.to_string(),
                subject: fields.next()?.to_string(),
                message: fields.next().unwrap_or_default().trim_end().to_string(),
            })
        })
        .collect())
}

/// Quotes `text` for the POSIX shell git runs editors and `exec` lines with (Git for
/// Windows' too).
fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn sh_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    sh_quote(&if cfg!(windows) { path.replace('\\', "/") } else { path.into_owned() })
}

/// Checks a plan before git sees it.
pub fn check(plan: &[Planned]) -> Result<()> {
    if plan.iter().any(|p| p.commit.merge) {
        bail!("The range has merge commits; Forge's rebase keeps history linear. Start after the last merge.");
    }
    match plan.iter().find(|p| p.step != Step::Drop) {
        None if !plan.is_empty() => bail!("Every commit would be dropped. Reset the branch instead if that's what you want."),
        Some(first) if matches!(first.step, Step::Squash | Step::Fixup) => {
            bail!("{} can't be melded into the commit above: it is the first one kept. Pick it instead.", first.commit.short())
        }
        _ => {}
    }
    for planned in plan {
        if planned.step == Step::Reword && planned.message.as_deref().is_none_or(|m| m.trim().is_empty()) {
            bail!("Write the new message of {}.", planned.commit.short());
        }
    }
    Ok(())
}

/// The todo list git's `rebase -i` would have you edit, for `plan`. A reword is a pick then an
/// amend of its message from a file under `scratch`, so git opens no editor.
pub fn todo(plan: &[Planned], scratch: &Path) -> Result<String> {
    check(plan)?;
    let mut lines = Vec::new();
    for (ix, planned) in plan.iter().enumerate() {
        let Planned { commit, step, message } = planned;
        let subject = commit.subject.replace('\n', " ");
        match step {
            Step::Pick => lines.push(format!("pick {} {subject}", commit.sha)),
            Step::Squash => lines.push(format!("squash {} {subject}", commit.sha)),
            Step::Fixup => lines.push(format!("fixup {} {subject}", commit.sha)),
            Step::Drop => lines.push(format!("drop {} {subject}", commit.sha)),
            Step::Reword => {
                let file = scratch.join(format!("message-{ix}.txt"));
                std::fs::write(&file, format!("{}\n", message.as_deref().unwrap_or_default().trim_end())).context("writing the new message")?;
                lines.push(format!("pick {} {subject}", commit.sha));
                lines.push(format!("exec git commit --amend --only --no-verify --quiet --allow-empty -F {}", sh_path(&file)));
            }
        }
    }
    lines.push(String::new());
    Ok(lines.join("\n"))
}

/// Rebases the commits after `base` (all when `None`) as `plan` says. Uncommitted changes are
/// stashed for the rebase and put back after (`--autostash`).
pub fn rebase(dir: &Path, base: Option<&str>, plan: &[Planned]) -> Result<Outcome> {
    if let Some(ongoing) = ongoing(dir) {
        bail!("{} is in progress: continue or abort it first.", ongoing.operation.title());
    }
    let scratch = git_dir(dir)?.join("forge-rebase");
    std::fs::create_dir_all(&scratch).context("creating a folder for the rebase")?;
    let todo_file = scratch.join("todo");
    std::fs::write(&todo_file, todo(plan, &scratch)?).context("writing the rebase's todo list")?;
    let editor = format!("cp {}", sh_path(&todo_file));
    let mut args = vec!["-c", "rebase.abbreviateCommands=false", "-c", "rebase.missingCommitsCheck=ignore", "rebase", "--interactive", "--autostash"];
    let base_arg;
    match base {
        Some(base) => {
            base_arg = base.to_string();
            args.push(&base_arg);
        }
        None => args.push("--root"),
    }
    let output = git_with(dir, &args, &[("GIT_SEQUENCE_EDITOR", editor)])?;
    outcome(dir, output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn repo(commits: &[(&str, &str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(dir.path()).args(args).output().unwrap().status.success(), "git {args:?}");
        git(&["init", "--quiet", "--initial-branch", "main"]);
        git(&["config", "user.name", "Forge"]);
        git(&["config", "user.email", "forge@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        for (file, text, message) in commits {
            std::fs::write(dir.path().join(file), text).unwrap();
            git(&["add", "."]);
            git(&["commit", "--quiet", "--message", message]);
        }
        dir
    }

    fn log(dir: &Path) -> Vec<String> {
        commits(dir, None).unwrap().into_iter().map(|c| c.message).collect()
    }

    fn plan(dir: &Path, base: Option<&str>, steps: &[(Step, Option<&str>)]) -> Vec<Planned> {
        commits(dir, base).unwrap().into_iter().zip(steps).map(|(commit, (step, message))| Planned { commit, step: *step, message: message.map(str::to_string) }).collect()
    }

    #[test]
    fn rebases_as_planned() {
        let dir = repo(&[("a.txt", "a", "add a"), ("b.txt", "b", "add b"), ("b.txt", "b2", "fix b"), ("c.txt", "c", "add c"), ("d.txt", "d", "add d")]);
        let base = base_before(dir.path(), &commits(dir.path(), None).unwrap()[1].sha).unwrap();
        assert!(base.is_some(), "from the second commit");
        let mut planned = plan(dir.path(), base.as_deref(), &[(Step::Reword, Some("add b, properly\n\nWith a body.")), (Step::Fixup, None), (Step::Drop, None), (Step::Pick, None)]);
        // Reorder: d before b.
        let d = planned.remove(3);
        planned.insert(0, d);
        assert_eq!(rebase(dir.path(), base.as_deref(), &planned).unwrap(), Outcome::Done);
        assert_eq!(log(dir.path()), ["add a", "add d", "add b, properly\n\nWith a body."]);
        assert_eq!(std::fs::read_to_string(dir.path().join("b.txt")).unwrap(), "b2", "the fixup's changes are kept");
        assert!(!dir.path().join("c.txt").exists(), "the dropped commit's changes are gone");
    }

    #[test]
    fn squashes_keep_both_messages_and_root_rebases_work() {
        let dir = repo(&[("a.txt", "a", "add a"), ("b.txt", "b", "add b")]);
        let planned = plan(dir.path(), None, &[(Step::Pick, None), (Step::Squash, None)]);
        assert_eq!(rebase(dir.path(), None, &planned).unwrap(), Outcome::Done);
        let messages = log(dir.path());
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("add a") && messages[0].contains("add b"), "{messages:?}");
    }

    #[test]
    fn checks_the_plan() {
        let dir = repo(&[("a.txt", "a", "add a"), ("b.txt", "b", "add b")]);
        let error = |steps: &[(Step, Option<&str>)]| check(&plan(dir.path(), None, steps)).unwrap_err().to_string();
        assert!(error(&[(Step::Fixup, None), (Step::Pick, None)]).contains("first one kept"));
        assert!(error(&[(Step::Drop, None), (Step::Squash, None)]).contains("first one kept"));
        assert!(error(&[(Step::Drop, None), (Step::Drop, None)]).contains("Every commit"));
        assert!(error(&[(Step::Reword, Some("  ")), (Step::Pick, None)]).contains("new message"));
    }

    #[test]
    fn stops_on_conflicts_then_continues_or_aborts() {
        let dir = repo(&[("a.txt", "one\n", "add a"), ("a.txt", "two\n", "change a"), ("a.txt", "three\n", "change a again")]);
        let before = log(dir.path());
        // Dropping the middle commit makes the last one conflict.
        let planned = plan(dir.path(), None, &[(Step::Pick, None), (Step::Drop, None), (Step::Pick, None)]);
        let Outcome::Stopped(stopped) = rebase(dir.path(), None, &planned).unwrap() else { panic!("expected a conflict") };
        assert!(matches!(stopped.operation, Operation::Rebase { step: 3, total: 3, branch: Some(ref b) } if b == "main"), "{stopped:?}");
        assert_eq!(stopped.conflicts, 1);
        assert!(resume(dir.path(), &stopped.operation, Resume::Continue).unwrap_err().to_string().contains("a.txt"), "conflicts first");
        assert_eq!(resume(dir.path(), &stopped.operation, Resume::Abort).unwrap(), Outcome::Done);
        assert_eq!(log(dir.path()), before, "aborting puts everything back");
        assert!(ongoing(dir.path()).is_none());

        // Resolved and continued.
        let Outcome::Stopped(stopped) = rebase(dir.path(), None, &planned).unwrap() else { panic!() };
        std::fs::write(dir.path().join("a.txt"), "three\n").unwrap();
        git(dir.path(), &["add", "a.txt"]).unwrap();
        assert_eq!(resume(dir.path(), &stopped.operation, Resume::Continue).unwrap(), Outcome::Done);
        assert_eq!(log(dir.path()), ["add a", "change a again"]);
    }

    #[test]
    fn cherry_picks_and_reverts() {
        let dir = repo(&[("a.txt", "a", "add a")]);
        git(dir.path(), &["switch", "--quiet", "-c", "feature"]).unwrap();
        std::fs::write(dir.path().join("b.txt"), "b").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(dir.path(), &["commit", "--quiet", "-m", "add b"]).unwrap();
        let feature = stdout(&git(dir.path(), &["rev-parse", "HEAD"]).unwrap());
        git(dir.path(), &["switch", "--quiet", "main"]).unwrap();
        assert!(!on_current_branch(dir.path(), &feature));
        assert!(base_before(dir.path(), &feature).is_err(), "not on this branch");

        assert_eq!(cherry_pick(dir.path(), &feature).unwrap(), Outcome::Done);
        assert_eq!(log(dir.path()), ["add a", "add b"]);
        let picked = stdout(&git(dir.path(), &["rev-parse", "HEAD"]).unwrap());
        assert_eq!(revert(dir.path(), &picked).unwrap(), Outcome::Done);
        assert!(!dir.path().join("b.txt").exists());
        assert!(log(dir.path())[2].starts_with("Revert \"add b\""));
    }

    #[test]
    fn a_conflicting_cherry_pick_waits() {
        let dir = repo(&[("a.txt", "a\n", "add a")]);
        git(dir.path(), &["switch", "--quiet", "-c", "feature"]).unwrap();
        std::fs::write(dir.path().join("a.txt"), "feature\n").unwrap();
        git(dir.path(), &["commit", "--quiet", "-am", "feature a"]).unwrap();
        let feature = stdout(&git(dir.path(), &["rev-parse", "HEAD"]).unwrap());
        git(dir.path(), &["switch", "--quiet", "main"]).unwrap();
        std::fs::write(dir.path().join("a.txt"), "main\n").unwrap();
        git(dir.path(), &["commit", "--quiet", "-am", "main a"]).unwrap();

        let Outcome::Stopped(stopped) = cherry_pick(dir.path(), &feature).unwrap() else { panic!("expected a conflict") };
        assert_eq!(stopped, Ongoing { operation: Operation::CherryPick, conflicts: 1 });
        assert!(stopped.operation.can_skip());
        assert_eq!(resume(dir.path(), &Operation::CherryPick, Resume::Abort).unwrap(), Outcome::Done);
        assert!(ongoing(dir.path()).is_none());
    }

    #[test]
    fn quotes_for_the_shell() {
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }
}
