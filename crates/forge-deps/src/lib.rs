//! Dependencies of Rust, JavaScript, Go and Python projects, as the .NET side does for NuGet:
//!
//! - in `Cargo.toml`, `package.json`, `go.mod`, `pyproject.toml` and `requirements*.txt`,
//!   a hint after each dependency with a newer version, names and versions as completions,
//!   and code actions (⌘.) to update one, pick another version or update them all;
//! - the **Dependencies** tab (Tools › Dependencies…), which lists the outdated ones of
//!   every manifest in the workspace, updates them and then runs the package manager.
//!
//! Versions come from each ecosystem's registry ([`registry`]); where they are in the text,
//! from [`manifest`].

pub mod config;
pub mod in_editor;
pub mod manifest;
pub mod registry;
pub mod version;
pub mod view;

use gpui::{App, Global};

pub use manifest::Ecosystem;
pub use registry::Registry;

gpui::actions!(dependencies, [
    /// Opens the Dependencies tab: the outdated dependencies of every manifest.
    OpenDependencies
]);

struct SharedRegistry(Registry);

impl Global for SharedRegistry {}

/// The app-wide registry client: one cache for every window.
pub fn registry(cx: &App) -> Option<Registry> {
    cx.try_global::<SharedRegistry>().map(|r| r.0.clone())
}

pub fn init(cx: &mut App) {
    cx.set_global(SharedRegistry(Registry::new(cx.http_client())));
    config::init(cx);
    in_editor::init(cx);
    view::init(cx);
}
