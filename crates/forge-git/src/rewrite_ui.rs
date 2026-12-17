//! The commands and dialog over [`crate::rewrite`]: Cherry-pick, Revert and Interactive Rebase
//! in a commit's menu, Git › Interactive Rebase…, and Continue / Skip / Abort for the
//! operation git stopped in the middle of (the History panel shows it with those buttons).

use std::path::PathBuf;

use anyhow::{Result, anyhow};
use editor::Editor;
use git::Oid;
use gpui::{
    App, AppContext as _, AsyncWindowContext, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, actions, div, prelude::FluentBuilder as _,
    rems,
};
use menu::{Cancel, Confirm};
use project::git_store::Repository;
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonCommon as _, ButtonSize, ButtonStyle, Clickable as _, Color, ContextMenu, Disableable as _, Headline, HeadlineSize, Icon, IconButton,
    IconName, IconPosition, IconSize, Label, LabelCommon as _, LabelSize, PopoverMenu, StyledExt as _, Tooltip, h_flex, v_flex,
};
use workspace::{ModalView, Toast, Workspace, notifications::NotificationId};

use crate::HistoryPanel;
use crate::rewrite::{self, Commit, Ongoing, Outcome, Planned, Resume, Step};

actions!(
    git,
    [
        /// Rewrites the current branch's recent commits: reorder, reword, squash, fix up or drop them.
        InteractiveRebase,
        /// Continues the rebase, cherry-pick, revert or merge that stopped (once its conflicts are resolved).
        ContinueOperation,
        /// Skips the commit the rebase, cherry-pick or revert stopped at.
        SkipOperationCommit,
        /// Aborts the rebase, cherry-pick, revert or merge in progress, putting the branch back as it was.
        AbortOperation
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &InteractiveRebase, window, cx| {
            let Some((dir, _)) = active_dir(workspace, "Rebasing", cx) else { return };
            open_rebase(workspace, dir, None, window, cx);
        });
        workspace.register_action(|workspace, _: &ContinueOperation, window, cx| resume_active(workspace, Resume::Continue, window, cx));
        workspace.register_action(|workspace, _: &SkipOperationCommit, window, cx| resume_active(workspace, Resume::Skip, window, cx));
        workspace.register_action(|workspace, _: &AbortOperation, window, cx| resume_active(workspace, Resume::Abort, window, cx));
    })
    .detach();
}

/// The folder of the active repository, when git can run there (not on a remote host).
fn active_dir(workspace: &mut Workspace, feature: &str, cx: &mut Context<Workspace>) -> Option<(PathBuf, Entity<Repository>)> {
    if forge_ui::is_remote(workspace.project().read(cx)) {
        forge_ui::show_not_on_remote(workspace, feature, cx);
        return None;
    }
    let Some(repo) = workspace.project().read(cx).active_repository(cx) else {
        workspace.show_error(anyhow!("Open a folder in a git repository first."), cx);
        return None;
    };
    Some((repo.read(cx).work_directory_abs_path.to_path_buf(), repo))
}

/// Cherry-pick, Revert and Interactive Rebase for `sha`, after the menu's other entries.
pub fn commit_menu(menu: ContextMenu, sha: Oid, repo: Option<WeakEntity<Repository>>, workspace: WeakEntity<Workspace>, _: &mut Window, cx: &mut App) -> ContextMenu {
    let Some(repo) = repo.and_then(|r| r.upgrade()) else { return menu };
    let dir = repo.read(cx).work_directory_abs_path.to_path_buf();
    let branch = repo.read(cx).branch.as_ref().map(|b| b.name().to_string());
    let onto = branch.as_deref().map(|b| format!("Cherry-pick onto {b}")).unwrap_or_else(|| "Cherry-pick onto HEAD".into());
    let sha = sha.to_string();
    let (pick_dir, pick_sha, pick_ws) = (dir.clone(), sha.clone(), workspace.clone());
    let (revert_dir, revert_sha, revert_ws) = (dir.clone(), sha.clone(), workspace.clone());
    menu.separator()
        .header("Rewrite")
        .entry(onto, None, move |window, cx| {
            let (dir, sha) = (pick_dir.clone(), pick_sha.clone());
            let short = sha[..7.min(sha.len())].to_string();
            run(pick_ws.clone(), "Cherry-picking", format!("Cherry-picked {short}."), move || rewrite::cherry_pick(&dir, &sha), window, cx);
        })
        .entry("Revert Commit", None, move |window, cx| {
            let (dir, sha) = (revert_dir.clone(), revert_sha.clone());
            let short = sha[..7.min(sha.len())].to_string();
            run(revert_ws.clone(), "Reverting", format!("Reverted {short} with a new commit."), move || rewrite::revert(&dir, &sha), window, cx);
        })
        .entry("Interactive Rebase from Here…", None, move |window, cx| {
            let (dir, sha) = (dir.clone(), sha.clone());
            workspace
                .update(cx, |ws, cx| {
                    if forge_ui::is_remote(ws.project().read(cx)) {
                        return forge_ui::show_not_on_remote(ws, "Rebasing", cx);
                    }
                    open_rebase(ws, dir, Some(sha), window, cx)
                })
                .ok();
        })
}

fn toast(workspace: &WeakEntity<Workspace>, message: String, cx: &mut App) {
    struct RewriteToast;
    workspace.update(cx, |ws, cx| ws.show_toast(Toast::new(NotificationId::unique::<RewriteToast>(), message).autohide(), cx)).ok();
}

/// What to tell when git stopped: where to resolve, and where to go on from.
fn stopped_message(ongoing: &Ongoing) -> String {
    let what = ongoing.operation.title();
    match ongoing.conflicts {
        0 => format!("{what} stopped. Continue or abort it from the History panel."),
        1 => format!("{what} stopped on a conflict in 1 file. Resolve it (Git panel or merge editor), then Continue in the History panel."),
        n => format!("{what} stopped on conflicts in {n} files. Resolve them (Git panel or merge editor), then Continue in the History panel."),
    }
}

/// Runs a git operation that may stop on conflicts, and says how it went.
fn run(workspace: WeakEntity<Workspace>, feature: &'static str, done: String, op: impl FnOnce() -> Result<Outcome> + Send + 'static, window: &mut Window, cx: &mut App) {
    let remote = workspace.upgrade().is_some_and(|ws| forge_ui::is_remote(ws.read(cx).project().read(cx)));
    if remote {
        workspace.update(cx, |ws, cx| forge_ui::show_not_on_remote(ws, feature, cx)).ok();
        return;
    }
    window
        .spawn(cx, async move |cx| {
            let outcome = cx.background_spawn(async move { op() }).await;
            report(&workspace, outcome, done, cx);
        })
        .detach();
}

fn report(workspace: &WeakEntity<Workspace>, outcome: Result<Outcome>, done: String, cx: &mut AsyncWindowContext) {
    match outcome {
        Ok(Outcome::Done) => {
            cx.update(|_, cx| toast(workspace, done, cx)).ok();
        }
        Ok(Outcome::Stopped(ongoing)) => {
            workspace
                .update_in(cx, |ws, window, cx| {
                    ws.focus_panel::<HistoryPanel>(window, cx);
                    struct Stopped;
                    ws.show_toast(Toast::new(NotificationId::unique::<Stopped>(), stopped_message(&ongoing)), cx);
                })
                .ok();
        }
        Err(error) => {
            workspace.update(cx, |ws, cx| ws.show_error(error, cx)).ok();
        }
    }
}

/// Continue, Skip or Abort for what the active repository is in the middle of.
fn resume_active(workspace: &mut Workspace, how: Resume, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some((dir, _)) = active_dir(workspace, "Continuing git operations", cx) else { return };
    let weak = workspace.weak_handle();
    window
        .spawn(cx, async move |cx| {
            let outcome = cx
                .background_spawn(async move {
                    let ongoing = rewrite::ongoing(&dir).ok_or_else(|| anyhow!("No rebase, cherry-pick, revert or merge is in progress."))?;
                    let outcome = rewrite::resume(&dir, &ongoing.operation, how)?;
                    anyhow::Ok((ongoing.operation.title(), outcome))
                })
                .await;
            match outcome {
                Ok((title, outcome)) => {
                    let done = match how {
                        Resume::Abort => format!("{title}: aborted, everything is back as it was."),
                        _ => format!("{title}: done."),
                    };
                    report(&weak, Ok(outcome), done, cx)
                }
                Err(error) => report(&weak, Err(error), String::new(), cx),
            }
        })
        .detach();
}

/// Opens the rebase dialog: from `from` (included) when given, else the branch's commits not
/// pushed yet (or its last few).
fn open_rebase(workspace: &mut Workspace, dir: PathBuf, from: Option<String>, window: &mut Window, cx: &mut Context<Workspace>) {
    let weak = workspace.weak_handle();
    workspace.toggle_modal(window, cx, |window, cx| RebaseModal::new(weak, dir, from, window, cx));
}

struct Row {
    commit: Commit,
    step: Step,
    /// The new message of a reword.
    message: Option<Entity<Editor>>,
}

pub struct RebaseModal {
    workspace: WeakEntity<Workspace>,
    dir: PathBuf,
    /// The rebase rewrites what comes after it; `None`: from the first commit.
    base: Option<String>,
    rows: Vec<Row>,
    selected: usize,
    loading: bool,
    busy: bool,
    error: Option<SharedString>,
    focus_handle: FocusHandle,
}

impl RebaseModal {
    fn new(workspace: WeakEntity<Workspace>, dir: PathBuf, from: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let load_dir = dir.clone();
        cx.spawn_in(window, async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    if let Some(ongoing) = rewrite::ongoing(&load_dir) {
                        return Err(anyhow!("{} is in progress: continue or abort it first.", ongoing.operation.title()));
                    }
                    let base = match from {
                        Some(sha) => rewrite::base_before(&load_dir, &sha)?,
                        None => rewrite::default_base(&load_dir)?,
                    };
                    let commits = rewrite::commits(&load_dir, base.as_deref())?;
                    anyhow::Ok((base, commits))
                })
                .await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match loaded {
                    Ok((base, commits)) => {
                        this.base = base;
                        this.rows = commits.into_iter().map(|commit| Row { commit, step: Step::Pick, message: None }).collect();
                        if this.rows.is_empty() {
                            this.error = Some("No commits to rebase: the branch has nothing after its base.".into());
                        } else if let Some(merge) = this.rows.iter().find(|r| r.commit.merge) {
                            this.error = Some(format!("{} is a merge: Forge's rebase keeps history linear. Start after it.", merge.commit.short()).into());
                        }
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        Self { workspace, dir, base: None, rows: Vec::new(), selected: 0, loading: true, busy: false, error: None, focus_handle: cx.focus_handle() }
    }

    fn set_step(&mut self, ix: usize, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get_mut(ix) else { return };
        row.step = step;
        self.selected = ix;
        self.error = None;
        if step == Step::Reword {
            let editor = row.message.get_or_insert_with(|| {
                let message = row.commit.message.clone();
                cx.new(|cx| {
                    let mut editor = Editor::auto_height(1, 8, window, cx);
                    editor.set_text(message, window, cx);
                    editor
                })
            });
            window.focus(&editor.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn move_row(&mut self, ix: usize, down: bool, cx: &mut Context<Self>) {
        let to = if down { ix + 1 } else { ix.wrapping_sub(1) };
        if ix < self.rows.len() && to < self.rows.len() {
            self.rows.swap(ix, to);
            self.selected = to;
            self.error = None;
            cx.notify();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Letters go to a reword's message while it has the focus.
        if !self.focus_handle.is_focused(window) || self.rows.is_empty() {
            return;
        }
        let keystroke = &event.keystroke;
        let ix = self.selected.min(self.rows.len() - 1);
        match (keystroke.key.as_str(), keystroke.modifiers.alt) {
            ("up", true) => self.move_row(ix, false, cx),
            ("down", true) => self.move_row(ix, true, cx),
            ("up", false) => self.selected = ix.saturating_sub(1),
            ("down", false) => self.selected = (ix + 1).min(self.rows.len() - 1),
            (key, false) if !keystroke.modifiers.modified() => {
                let Some(step) = Step::ALL.into_iter().find(|s| s.key() == key) else { return };
                self.set_step(ix, step, window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn plan(&self, cx: &App) -> Vec<Planned> {
        self.rows
            .iter()
            .map(|row| Planned { commit: row.commit.clone(), step: row.step, message: row.message.as_ref().filter(|_| row.step == Step::Reword).map(|e| e.read(cx).text(cx)) })
            .collect()
    }

    fn summary(&self) -> String {
        let count = |step: Step| self.rows.iter().filter(|r| r.step == step).count();
        let mut parts = vec![format!("{} commit{}", self.rows.len(), if self.rows.len() == 1 { "" } else { "s" })];
        for (step, verb) in [(Step::Reword, "reworded"), (Step::Squash, "squashed"), (Step::Fixup, "fixed up"), (Step::Drop, "dropped")] {
            let n = count(step);
            if n > 0 {
                parts.push(format!("{n} {verb}"));
            }
        }
        parts.join(" · ")
    }

    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.start(window, cx);
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.loading || self.rows.is_empty() {
            return;
        }
        let plan = self.plan(cx);
        if let Err(error) = rewrite::check(&plan) {
            self.error = Some(error.to_string().into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let (dir, base, workspace) = (self.dir.clone(), self.base.clone(), self.workspace.clone());
        let kept = plan.iter().filter(|p| !matches!(p.step, Step::Drop | Step::Squash | Step::Fixup)).count();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx.background_spawn(async move { rewrite::rebase(&dir, base.as_deref(), &plan) }).await;
            if let Err(error) = &outcome {
                let message: SharedString = format!("{error:#}").into();
                this.update(cx, |this, cx| {
                    this.busy = false;
                    this.error = Some(message);
                    cx.notify();
                })
                .ok();
                return;
            }
            this.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
            report(&workspace, outcome, format!("Rebased: the branch now has {kept} rewritten commit{}.", if kept == 1 { "" } else { "s" }), cx);
        })
        .detach();
    }

    fn render_row(&self, ix: usize, row: &Row, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let step = row.step;
        let this = cx.entity().downgrade();
        let picker = PopoverMenu::new(("rebase-step", ix))
            .trigger(
                Button::new(("rebase-step-trigger", ix), step.label())
                    .style(ButtonStyle::Subtle)
                    .size(ButtonSize::Compact)
                    .label_size(LabelSize::Small)
                    .color(match step {
                        Step::Drop => Color::Error,
                        Step::Pick => Color::Default,
                        _ => Color::Accent,
                    })
                    .tooltip(Tooltip::text("What to do with this commit")),
            )
            .menu(move |window, cx| {
                let this = this.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    for option in Step::ALL {
                        let this = this.clone();
                        let label = format!("{}  ({})", option.label(), option.key().to_uppercase());
                        menu = menu.toggleable_entry(label, option == step, IconPosition::Start, None, move |window, cx| {
                            this.update(cx, |modal, cx| modal.set_step(ix, option, window, cx)).ok();
                        });
                    }
                    menu
                }))
            });
        let dimmed = matches!(step, Step::Drop);
        let last = self.rows.len().saturating_sub(1);
        v_flex()
            .id(("rebase-row", ix))
            .px_2()
            .py_0p5()
            .rounded_sm()
            .when(ix == self.selected, |row| row.bg(colors.element_selected))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.selected = ix;
                window.focus(&this.focus_handle, cx);
                cx.notify();
            }))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().w(rems(5.5)).child(picker))
                    .child(Label::new(row.commit.short().to_string()).size(LabelSize::Small).color(Color::Muted).buffer_font(cx))
                    .child(
                        div().flex_1().min_w_0().overflow_hidden().child(
                            Label::new(row.commit.subject.clone())
                                .size(LabelSize::Small)
                                .truncate()
                                .when(dimmed, |l| l.strikethrough())
                                .color(if dimmed { Color::Disabled } else { Color::Default }),
                        ),
                    )
                    .child(Label::new(row.commit.author.clone()).size(LabelSize::XSmall).color(Color::Muted))
                    .child(
                        IconButton::new(("rebase-up", ix), IconName::ArrowUp)
                            .icon_size(IconSize::XSmall)
                            .disabled(ix == 0)
                            .tooltip(Tooltip::text("Move up (Alt+↑)"))
                            .on_click(cx.listener(move |this, _, _, cx| this.move_row(ix, false, cx))),
                    )
                    .child(
                        IconButton::new(("rebase-down", ix), IconName::ArrowDown)
                            .icon_size(IconSize::XSmall)
                            .disabled(ix == last)
                            .tooltip(Tooltip::text("Move down (Alt+↓)"))
                            .on_click(cx.listener(move |this, _, _, cx| this.move_row(ix, true, cx))),
                    ),
            )
            .when_some(row.message.clone().filter(|_| step == Step::Reword), |col, editor| {
                col.child(div().ml(rems(6.)).mt_1().mb_1().px_2().py_1().rounded_md().border_1().border_color(colors.border).child(editor))
            })
    }
}

impl EventEmitter<DismissEvent> for RebaseModal {}
impl ModalView for RebaseModal {}

impl Focusable for RebaseModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for RebaseModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let base = match &self.base {
            Some(base) => format!("after {}", &base[..7.min(base.len())]),
            None => "from the first commit".into(),
        };
        let rows: Vec<_> = self.rows.iter().enumerate().map(|(ix, row)| self.render_row(ix, row, cx).into_any_element()).collect();
        let can_start = !self.busy && !self.loading && !self.rows.is_empty();
        v_flex()
            .key_context("RebaseModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .on_key_down(cx.listener(Self::key_down))
            .elevation_2(cx)
            .w(rems(46.))
            .p_3()
            .gap_2()
            .child(
                h_flex()
                    .gap_1p5()
                    .child(Icon::new(IconName::GitBranch).size(IconSize::Small).color(Color::Muted))
                    .child(Headline::new("Interactive Rebase").size(HeadlineSize::XSmall))
                    .child(Label::new(base).size(LabelSize::Small).color(Color::Muted)),
            )
            .child(
                Label::new("Oldest first, applied top to bottom. Keys: ↑↓ select, Alt+↑↓ move, P R S F D set the step.")
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
            .when(self.loading, |col| col.child(Label::new("Reading the branch's commits…").size(LabelSize::Small).color(Color::Muted)))
            .child(div().id("rebase-rows").max_h(rems(26.)).overflow_y_scroll().child(v_flex().gap_0p5().children(rows)))
            .children(self.error.clone().map(|e| Label::new(e).size(LabelSize::Small).color(Color::Error)))
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new(self.summary()).size(LabelSize::Small).color(Color::Muted))
                    .child(div().flex_1())
                    .child(Label::new("Uncommitted changes are stashed and put back.").size(LabelSize::XSmall).color(Color::Muted))
                    .child(Button::new("rebase-cancel", "Cancel").style(ButtonStyle::Subtle).on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))))
                    .child(
                        Button::new("rebase-start", if self.busy { "Rebasing…" } else { "Start Rebase" })
                            .style(ButtonStyle::Filled)
                            .disabled(!can_start)
                            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
                    ),
            )
    }
}

/// The History panel's bar for an operation in progress, with what can be done about it.
pub fn ongoing_bar(ongoing: &Ongoing, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors();
    let conflicts = match ongoing.conflicts {
        0 => "no conflicts left".to_string(),
        1 => "1 file with conflicts".to_string(),
        n => format!("{n} files with conflicts"),
    };
    h_flex()
        .px_2()
        .py_1()
        .gap_2()
        .border_b_1()
        .border_color(colors.border_variant)
        .bg(colors.element_background)
        .child(Icon::new(IconName::Warning).size(IconSize::Small).color(Color::Warning))
        .child(Label::new(ongoing.operation.title()).size(LabelSize::Small))
        .child(Label::new(conflicts).size(LabelSize::Small).color(if ongoing.conflicts > 0 { Color::Warning } else { Color::Muted }))
        .child(div().flex_1())
        .child(
            Button::new("op-continue", "Continue")
                .style(ButtonStyle::Filled)
                .size(ButtonSize::Compact)
                .disabled(ongoing.conflicts > 0)
                .tooltip(Tooltip::text("Commit the resolution and go on"))
                .on_click(|_, window, cx| window.dispatch_action(Box::new(ContinueOperation), cx)),
        )
        .when(ongoing.operation.can_skip(), |row| {
            row.child(
                Button::new("op-skip", "Skip")
                    .style(ButtonStyle::Subtle)
                    .size(ButtonSize::Compact)
                    .tooltip(Tooltip::text("Leave this commit out and go on"))
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(SkipOperationCommit), cx)),
            )
        })
        .child(
            Button::new("op-abort", "Abort")
                .style(ButtonStyle::Subtle)
                .size(ButtonSize::Compact)
                .tooltip(Tooltip::text("Stop and put the branch back as it was"))
                .on_click(|_, window, cx| window.dispatch_action(Box::new(AbortOperation), cx)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::VisualTestContext;
    use std::process::Command;

    #[gpui::test]
    async fn the_dialog_rebases_the_branch(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(dir.path()).args(args).output().unwrap().status.success(), "git {args:?}");
        git(&["init", "--quiet", "--initial-branch", "main"]);
        git(&["config", "user.name", "Forge"]);
        git(&["config", "user.email", "forge@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        for (file, message) in [("a.txt", "add a"), ("b.txt", "add b"), ("c.txt", "add c")] {
            std::fs::write(dir.path().join(file), file).unwrap();
            git(&["add", "."]);
            git(&["commit", "--quiet", "-m", message]);
        }
        cx.update(|cx| {
            let params = workspace::AppState::test(cx);
            drop(params);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({ "a.txt": "a" })).await;
        let project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
        let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);

        let path = dir.path().to_path_buf();
        workspace.update_in(cx, |ws, window, cx| open_rebase(ws, path, None, window, cx));
        let modal = workspace.read_with(cx, |ws, cx| ws.active_modal::<RebaseModal>(cx)).expect("the rebase dialog");
        // Reading commits runs git in the background.
        for _ in 0..200 {
            cx.run_until_parked();
            if !modal.read_with(cx, |m, _| m.loading) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(modal.read_with(cx, |m, _| m.rows.iter().map(|r| r.commit.subject.clone()).collect::<Vec<_>>()), ["add a", "add b", "add c"]);
        assert_eq!(modal.read_with(cx, |m, _| m.base.clone()), None, "a short branch is rebased from its root");

        modal.update_in(cx, |m, window, cx| {
            m.set_step(0, Step::Fixup, window, cx);
            m.start(window, cx);
        });
        assert!(modal.read_with(cx, |m, _| m.error.as_deref().is_some_and(|e| e.contains("first one kept"))), "checked before git runs");

        modal.update_in(cx, |m, window, cx| {
            m.set_step(0, Step::Pick, window, cx);
            m.set_step(2, Step::Drop, window, cx);
            m.move_row(1, false, cx);
            assert_eq!(m.summary(), "3 commits · 1 dropped");
            m.start(window, cx);
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if workspace.read_with(cx, |ws, cx| ws.active_modal::<RebaseModal>(cx)).is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(workspace.read_with(cx, |ws, cx| ws.active_modal::<RebaseModal>(cx)).is_none(), "closed once done");
        let log = Command::new("git").arg("-C").arg(dir.path()).args(["log", "--format=%s"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout).lines().collect::<Vec<_>>(), ["add a", "add b"], "b moved first, c dropped");
    }
}
