//! Writing `.http` files for an API: from its OpenAPI document (a file or a URL), or from
//! an ASP.NET Core project's endpoints. The file is written next to the document (or the
//! project), or at the workspace's root for a URL, and opened.

pub mod aspnet;
pub mod openapi;

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use futures::AsyncReadExt as _;
use gpui::{App, AppContext as _, Context, PathPromptOptions, WeakEntity, Window};
use gpui::TaskExt as _;
use http_client::{AsyncBody, HttpRequestExt as _, RedirectPolicy, Request};
use workspace::Workspace;

/// Writes a `.http` file with a request for each operation of an OpenAPI document.
#[derive(PartialEq, Clone, Default, serde::Deserialize, schemars::JsonSchema, gpui::Action)]
#[action(namespace = http)]
#[serde(deny_unknown_fields)]
pub struct GenerateFromOpenApi;

/// Writes a `.http` file with a request for each endpoint of an ASP.NET Core project (the
/// one whose project file is `project`, or one picked from the workspace).
#[derive(PartialEq, Clone, Default, serde::Deserialize, schemars::JsonSchema, gpui::Action)]
#[action(namespace = http)]
#[serde(deny_unknown_fields)]
pub struct GenerateFromAspNetCore {
    #[serde(default)]
    pub project: Option<PathBuf>,
}

pub fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &GenerateFromOpenApi, window, cx| from_openapi(workspace, window, cx));
    workspace.register_action(|workspace, action: &GenerateFromAspNetCore, window, cx| from_aspnet(workspace, action.project.clone(), window, cx));
}

fn toast(workspace: &mut Workspace, message: impl Into<String>, cx: &mut Context<Workspace>) {
    workspace.show_toast(workspace::Toast::new(workspace::notifications::NotificationId::named("forge-http-generate".into()), message.into()), cx);
}

fn from_openapi(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if forge_ui::is_remote(workspace.project().read(cx)) {
        forge_ui::show_not_on_remote(workspace, "Generating requests", cx);
        return;
    }
    let choices = vec![forge_ui::pick::Choice::new("From a file…").detail("openapi.json, swagger.yaml…"), forge_ui::pick::Choice::new("From a URL…").detail("https://…/swagger/v1/swagger.json")];
    let handle = workspace.weak_handle();
    forge_ui::pick::pick(workspace, "Generate requests from an OpenAPI document", choices, window, cx, move |ix, window, cx| {
        if ix == 0 {
            let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Generate".into()) });
            let handle = handle.clone();
            window
                .spawn(cx, async move |cx| {
                    let Ok(Ok(Some(paths))) = paths.await else { return };
                    let Some(path) = paths.into_iter().next() else { return };
                    let result = cx.background_spawn({
                        let path = path.clone();
                        async move {
                            let text = std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
                            let (title, http) = openapi::to_http(&text)?;
                            let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).filter(|s| !matches!(s.as_str(), "openapi" | "swagger")).unwrap_or(title);
                            let target = path.parent().unwrap_or(Path::new(".")).join(format!("{}.http", file_stem(&stem)));
                            Ok::<_, anyhow::Error>((target, http))
                        }
                    });
                    write_and_open(handle, result.await, cx).await;
                })
                .detach();
        } else {
            forge_ui::pick::defer_workspace(handle.clone(), window, cx, move |workspace, window, cx| {
                let handle = workspace.weak_handle();
                let root = workspace.project().read(cx).visible_worktrees(cx).next().map(|wt| wt.read(cx).abs_path().to_path_buf());
                forge_ui::pick::ask(workspace, "The OpenAPI document's URL", "https://", window, cx, move |url, window, cx| {
                    let http = cx.http_client();
                    window
                        .spawn(cx, async move |cx| {
                            let result = async {
                                let root = root.context("open a folder first: the file is written at its root")?;
                                let text = download(http, url.trim()).await?;
                                let (title, http) = openapi::to_http(&text)?;
                                Ok::<_, anyhow::Error>((root.join(format!("{}.http", file_stem(&title))), http))
                            }
                            .await;
                            write_and_open(handle, result, cx).await;
                        })
                        .detach();
                });
            });
        }
    });
}

async fn download(http: std::sync::Arc<dyn http_client::HttpClient>, url: &str) -> Result<String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("{url} is not an http(s) URL");
    }
    let request = Request::get(url).follow_redirects(RedirectPolicy::FollowAll).header("Accept", "application/json, application/yaml, text/yaml, */*").body(AsyncBody::default())?;
    let mut response = http.send(request).await.with_context(|| format!("requesting {url}"))?;
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    if !response.status().is_success() {
        bail!("{url} answered {}", response.status());
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// A file name for `title`: `Petstore API` → `Petstore-API`.
fn file_stem(title: &str) -> String {
    let stem: String = title.chars().map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' }).collect();
    let stem = stem.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    if stem.is_empty() { "requests".into() } else { stem }
}

/// Writes `http` to `target` (asking first when it exists) and opens it; reports errors.
async fn write_and_open(workspace: WeakEntity<Workspace>, result: Result<(PathBuf, String)>, cx: &mut gpui::AsyncWindowContext) {
    let (target, http) = match result {
        Ok(generated) => generated,
        Err(error) => {
            workspace.update(cx, |workspace, cx| toast(workspace, format!("Could not generate the requests: {error:#}"), cx)).ok();
            return;
        }
    };
    if target.exists() {
        let detail = format!("{} exists. Replace it with the generated requests?", target.display());
        let Ok(answer) = cx.update(|window, cx| window.prompt(gpui::PromptLevel::Warning, "Replace the file?", Some(&detail), &["Replace", "Cancel"], cx)) else { return };
        if answer.await != Ok(0) {
            return;
        }
    }
    if let Err(error) = std::fs::write(&target, http) {
        workspace.update(cx, |workspace, cx| toast(workspace, format!("Could not write {}: {error}", target.display()), cx)).ok();
        return;
    }
    cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| workspace.open_abs_path(target, Default::default(), window, cx).detach_and_log_err(cx)).ok();
    })
    .ok();
}

fn from_aspnet(workspace: &mut Workspace, project: Option<PathBuf>, window: &mut Window, cx: &mut Context<Workspace>) {
    if forge_ui::is_remote(workspace.project().read(cx)) {
        forge_ui::show_not_on_remote(workspace, "Generating requests", cx);
        return;
    }
    let handle = workspace.weak_handle();
    if let Some(project) = project {
        generate_for_project(handle, project, window, cx);
        return;
    }
    let files = forge_ui::worktree::files(workspace.project(), cx);
    cx.spawn_in(window, async move |_, cx| {
        let listed = files.await;
        let projects: Vec<PathBuf> = cx
            .background_spawn(async move {
                listed
                    .into_iter()
                    .flat_map(|(_, files)| files)
                    .filter(|p| p.extension().is_some_and(|e| e == "csproj"))
                    .filter(|p| std::fs::read_to_string(p).is_ok_and(|text| aspnet::is_web_project(&text)))
                    .collect()
            })
            .await;
        cx.update(|window, cx| match projects.as_slice() {
            [] => {
                handle.update(cx, |workspace, cx| toast(workspace, "No ASP.NET Core project (Microsoft.NET.Sdk.Web) in this workspace.", cx)).ok();
            }
            [one] => generate_for_project(handle, one.clone(), window, cx),
            _ => {
                let choices = projects.iter().map(|p| forge_ui::pick::Choice::new(project_name(p)).detail(p.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default())).collect();
                let workspace = handle.clone();
                forge_ui::pick::defer_workspace(workspace, window, cx, move |workspace, window, cx| {
                    let handle = workspace.weak_handle();
                    forge_ui::pick::pick(workspace, "Generate requests for which project?", choices, window, cx, move |ix, window, cx| {
                        generate_for_project(handle, projects[ix].clone(), window, cx);
                    });
                });
            }
        })
        .ok();
    })
    .detach();
}

fn project_name(project: &Path) -> String {
    project.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Api".into())
}

fn generate_for_project(workspace: WeakEntity<Workspace>, project: PathBuf, window: &mut Window, cx: &mut App) {
    window
        .spawn(cx, async move |cx| {
            let result = cx
                .background_spawn(async move {
                    let dir = project.parent().context("the project file has no folder")?.to_path_buf();
                    let name = project_name(&project);
                    let (http, count) = aspnet::to_http(&dir, &name);
                    if count == 0 {
                        bail!("found no endpoints (MapGet…, or [HttpGet] actions of controllers) in {name}");
                    }
                    Ok((dir.join(format!("{name}.http")), http))
                })
                .await;
            write_and_open(workspace, result, cx).await;
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        assert_eq!(file_stem("Petstore API v2"), "Petstore-API-v2");
        assert_eq!(file_stem("///"), "requests");
    }
}
