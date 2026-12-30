//!  Module for updating the hyprland workspace information
//!
//!  See: [`workspace_task`]
use anyhow::Result;
use hyprland::shared::HyprDataActive;
use tokio::{sync::watch::Receiver, time::sleep};

use common::{Config, types::PollValue};
use zbus::object_server::InterfaceRef;

use crate::system::System;
use common::updates::interface_mut;

/// Async task for updating the active hyprland workspace
///
/// Special workspaces don't have a number so 0 (`i32::Default`) is set as the workspace.
///
/// ## Polling behavior
///
/// This task uses polling configurable via the config.
pub async fn workspace_task(
    interface: &'static InterfaceRef<System>,
    config: Receiver<Config>,
) -> Result<()> {
    let mut workspace: PollValue<i32> = PollValue::default();

    loop {
        if workspace.update(get_workspace().await) {
            interface_mut(interface).await?.workspace = *workspace;
            if let Err(err) = interface
                .get()
                .await
                .workspace_changed(interface.signal_emitter())
                .await
            {
                log::error!("Failed to emit workspace update signal: {err}");
            }
        }

        let dur = { config.borrow().daemon.intervals.workspaces };
        sleep(dur).await;
    }
}

/// Helper function to get the active workspace
async fn get_workspace() -> i32 {
    tokio::task::spawn_blocking(|| {
        hyprland::data::Workspace::get_active()
            .inspect_err(|e| log::error!("Failed to get an active workspace: {e}"))
            .and_then(|w| w.id())
            .unwrap_or_default()
    })
    .await
    .expect("Join should never panic.")
}
