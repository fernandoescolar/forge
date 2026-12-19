//! Saving a file the user may not write, such as `/etc/hosts`.
//!
//! When Save fails because the file can't be written for lack of permission, Forge says so
//! and offers to save it as an administrator instead of showing the raw error. On Linux the
//! file is written through `sudo`, whose password is asked in Forge's own password dialog
//! (the one `git push` uses), or through `pkexec` where there is no `sudo`. On macOS the
//! system's administrator dialog asks for the credentials. The file keeps its owner and
//! permissions: its contents are replaced in place.

use gpui::App;

pub fn init(cx: &mut App) {
    #[cfg(unix)]
    cx.set_global(workspace::SaveErrorHandler(std::sync::Arc::new(unix::handle)));
    #[cfg(not(unix))]
    let _ = cx;
}

/// Whether the error comes from the system refusing access to the file.
#[cfg_attr(not(unix), allow(dead_code))]
fn is_permission_denied(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied))
}

#[cfg(unix)]
mod unix {
    use std::path::{Path, PathBuf};

    use anyhow::{Context as _, Result};
    use editor::Editor;
    use gpui::{App, AsyncWindowContext, Entity, PromptLevel, SharedString, WeakEntity, Window};
    use language::{Buffer, DiskState, LineEnding};
    use workspace::{ItemHandle, Workspace};

    const SAVE_AS_ADMIN: &str = "Save as Administrator";

    pub(super) fn handle(err: &anyhow::Error, item: Box<dyn ItemHandle>, workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut App) -> bool {
        if !super::is_permission_denied(err) {
            return false;
        }
        let Some(buffer) = item.act_as::<Editor>(cx).and_then(|editor| editor.read(cx).buffer().read(cx).as_singleton()) else {
            return false;
        };
        let Some(path) = buffer.read(cx).file().filter(|file| matches!(file.disk_state(), DiskState::Present { .. })).and_then(|file| file.as_local()).map(|file| file.abs_path(cx)) else {
            return false;
        };
        let name = path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned());
        let detail = format!(
            "You don't have permission to write {}.\n\nDo you want to save it as an administrator? You will be asked for {}.",
            path.display(),
            if cfg!(target_os = "macos") { "an administrator's name and password" } else { "your password" }
        );
        let answer = window.prompt(PromptLevel::Warning, &format!("Cannot save \u{201c}{name}\u{201d}"), Some(&detail), &[SAVE_AS_ADMIN, "Cancel"], cx);
        window
            .spawn(cx, async move |cx| {
                if answer.await.ok() != Some(0) {
                    return;
                }
                if let Err(err) = save_as_admin(&buffer, &path, workspace, cx).await {
                    log::error!("saving {} as administrator: {err:#}", path.display());
                    let detail = format!("{err:#}");
                    if let Ok(prompt) = cx.update(|window, cx| window.prompt(PromptLevel::Critical, &format!("Failed to save \u{201c}{name}\u{201d} as administrator"), Some(&detail), &["OK"], cx)) {
                        prompt.await.ok();
                    }
                }
            })
            .detach();
        true
    }

    /// Writes the buffer to `path` with administrator rights, then marks it saved.
    /// Cancelling the password dialog leaves the buffer as it was, without an error.
    async fn save_as_admin(buffer: &Entity<Buffer>, path: &Path, workspace: WeakEntity<Workspace>, cx: &mut AsyncWindowContext) -> Result<()> {
        // The same bytes Zed's own save writes: line endings, encoding and BOM of the buffer.
        let bytes = buffer.read_with(cx, |buffer, _| {
            let text = buffer.as_rope().to_string();
            let text = match buffer.line_ending() {
                LineEnding::Windows => text.replace('\n', "\r\n"),
                LineEnding::Unix => text,
            };
            file_content::encode_text(text, buffer.encoding(), buffer.has_bom())
        });
        let staged = Staged::new(&bytes)?;
        if !write_privileged(staged.path(), path, workspace, cx).await? {
            return Ok(());
        }
        // The file now holds the buffer's text: reloading finds no difference and marks the
        // buffer as saved.
        let reloaded = buffer.update(cx, |buffer, cx| buffer.reload(cx));
        reloaded.await.ok();
        Ok(())
    }

    /// The new contents in a file only the user can read, removed when dropped.
    struct Staged(PathBuf);

    impl Staged {
        fn new(bytes: &[u8]) -> Result<Self> {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            let path = std::env::temp_dir().join(format!("forge-save-{}", uuid::Uuid::new_v4()));
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .with_context(|| format!("cannot create {}", path.display()))?;
            let staged = Self(path);
            file.write_all(bytes).and_then(|_| file.sync_all()).context("cannot write the file's new contents")?;
            Ok(staged)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Staged {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).ok();
        }
    }

    /// Copies `from` over `to` as root. `Ok(false)`: the user cancelled.
    #[cfg(target_os = "macos")]
    async fn write_privileged(from: &Path, to: &Path, _workspace: WeakEntity<Workspace>, _cx: &mut AsyncWindowContext) -> Result<bool> {
        // The paths go as arguments, so nothing has to be escaped in the script.
        let output = util::command::new_command("/usr/bin/osascript")
            .args(["-e", "on run argv", "-e", "do shell script \"/bin/cat \" & quoted form of (item 1 of argv) & \" > \" & quoted form of (item 2 of argv) with administrator privileges", "-e", "end run"])
            .arg(from)
            .arg(to)
            .output()
            .await
            .context("cannot run osascript")?;
        if output.status.success() {
            return Ok(true);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        // -128: the user pressed Cancel in the system dialog.
        if stderr.contains("(-128)") {
            return Ok(false);
        }
        anyhow::bail!("{}", stderr.trim())
    }

    /// Copies `from` over `to` as root. `Ok(false)`: the user cancelled.
    #[cfg(not(target_os = "macos"))]
    async fn write_privileged(from: &Path, to: &Path, workspace: WeakEntity<Workspace>, cx: &mut AsyncWindowContext) -> Result<bool> {
        use futures::{FutureExt as _, select_biased};

        // `cp` onto an existing file truncates and rewrites it: owner and mode stay.
        if which("sudo").is_none() {
            if which("pkexec").is_none() {
                anyhow::bail!("Neither sudo nor pkexec is installed.");
            }
            let output = util::command::new_command("pkexec").arg("cp").arg("--").arg(from).arg(to).output().await.context("cannot run pkexec")?;
            return match output.status.code() {
                Some(0) => Ok(true),
                // 126: the authentication dialog was dismissed.
                Some(126) => Ok(false),
                _ => anyhow::bail!("{}", String::from_utf8_lossy(&output.stderr).trim()),
            };
        }

        let window = cx.window_handle();
        let operation: SharedString = format!("Save {} as administrator", to.display()).into();
        let delegate = askpass::AskPassDelegate::new_with_cancellation(cx, move |prompt, tx, cancellation, cx| {
            let operation = operation.clone();
            window
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.toggle_modal(window, cx, |window, cx| git_ui_core::askpass_modal::AskPassModal::new(operation, prompt.into(), tx, cancellation, window, cx))
                        })
                        .ok();
                })
                .ok();
        });
        let executor = cx.background_executor().clone();
        let mut session = askpass::AskPassSession::new(executor, delegate).await.context("cannot set up the password prompt")?;
        let child = util::command::new_command("sudo")
            // -A: ask through Forge's dialog, never on a terminal; -k: always ask, as the
            // dialog promised, rather than reusing a password typed in a terminal earlier.
            .args(["-A", "-k", "--", "cp", "--"])
            .arg(from)
            .arg(to)
            .env("SUDO_ASKPASS", session.script_path())
            .stdin(util::command::Stdio::null())
            .stdout(util::command::Stdio::null())
            .stderr(util::command::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("cannot run sudo")?;
        select_biased! {
            _ = session.run(None).fuse() => Ok(false),
            output = child.output().fuse() => {
                let output = output.context("cannot run sudo")?;
                if output.status.success() {
                    Ok(true)
                } else {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let stderr = stderr.trim();
                    anyhow::bail!("{}", if stderr.is_empty() { "sudo failed" } else { stderr })
                }
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn which(program: &str) -> Option<PathBuf> {
        std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|dir| dir.join(program)).find(|path| path.is_file()))
    }
}

#[cfg(test)]
mod tests {
    use super::is_permission_denied;
    use anyhow::Context as _;

    #[test]
    fn recognizes_permission_denied_under_context() {
        let err = Err::<(), _>(std::io::Error::from(std::io::ErrorKind::PermissionDenied)).context("Failed to create file at \"/etc/hosts\"").unwrap_err();
        assert!(is_permission_denied(&err));
        let err = Err::<(), _>(std::io::Error::from(std::io::ErrorKind::NotFound)).context("Failed to create file").unwrap_err();
        assert!(!is_permission_denied(&err));
        assert!(!is_permission_denied(&anyhow::anyhow!("permission denied")));
    }
}
