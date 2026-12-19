//! Forge's run controls: finds what a workspace can run (Aspire app hosts, .NET apps and tests, Rust and Go
//! programs, `package.json` scripts and Python programs) and runs, debugs or stops the selected target or
//! group of targets; several can run at once, and the Running panel lists them.

#[cfg(feature = "ui")]
pub mod aspire;
#[cfg(feature = "ui")]
pub mod controller;
#[cfg(feature = "ui")]
pub mod environment_ui;
pub mod environments;
pub mod host;
#[cfg(feature = "ui")]
pub mod panel;
pub mod targets;

#[cfg(feature = "ui")]
mod agent_tools;
#[cfg(feature = "ui")]
pub use controller::{Debug, Execution, Mode, OpenDashboard, Run, RunController, RunId, State, Status, Stop, StopAll, Watch};
#[cfg(feature = "ui")]
pub use panel::RunningPanel;

#[cfg(feature = "ui")]
pub fn init(cx: &mut gpui::App) {
    controller::init(cx);
    environment_ui::init(cx);
    panel::init(cx);
    agent_tools::init(cx);
}
