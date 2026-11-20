//! Module for updating hardware information
//!
//! See: [`hardware_task`]
use anyhow::Result;
use common::{
    Config,
    types::{Percentage, PollValue},
};
use futures_util::FutureExt;
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind};
use tokio::{sync::watch::Receiver, task::spawn_blocking, time::sleep};
use zbus::object_server::InterfaceRef;

use super::{DiskData, System};
use common::{update, updates::Updater};

/// Async task for updating of the hardware related system information
///
/// ## Polling behavior
///
/// This tasks uses polling configurable via the config.
///
/// See: [`sysinfo`]
#[allow(
    clippy::cast_precision_loss,
    reason = "Precision loss only occurs when calculating percentages, where we don't care since they are just for display."
)]
pub(super) async fn hardware_task(
    interface: &'static InterfaceRef<System>,
    config: Receiver<Config>,
) -> Result<()> {
    let mut updater = Updater::<3, System>::new(interface);

    let mut sys = sysinfo::System::new().expect("Failed to initialize sysinfo");
    let mut sys_disks = sysinfo::Disks::new().expect("Failed to initialize sysinfo disks");

    let mut cpu: PollValue<Percentage> = PollValue::default();
    let mut memory: PollValue<Percentage> = PollValue::default();
    let mut disks: PollValue<Vec<DiskData>> = PollValue::default();

    loop {
        let sys_refresh_handle = spawn_blocking(move || {
            sys.refresh_specifics(
                RefreshKind::nothing()
                    .with_cpu(CpuRefreshKind::nothing().with_usage())
                    .with_memory(MemoryRefreshKind::nothing().with_ram()),
            );
            sys
        })
        .map(|res| res.unwrap());

        let sys_disks_refresh_handle = spawn_blocking(move || {
            sys_disks.refresh(true);
            sys_disks
        })
        .map(|res| res.unwrap());

        (sys, sys_disks) = tokio::join!(sys_refresh_handle, sys_disks_refresh_handle);

        update!(
            updater,
            System,
            { cpu, f64::from(sys.global_cpu_usage()) / 100.0 },
            { memory, sys.used_memory() as f64 / sys.total_memory() as f64 },
            { disks,
            (&sys_disks)
                .into_iter()
                .map(|d| {
                    let size = d.total_space();
                    let free = d.available_space();
                    let used = ((size as f64 - free as f64) / size as f64).into();
                    DiskData {
                        name: d.name().to_string_lossy().to_string(),
                        size,
                        free,
                        used,
                    }
                })
                .collect::<Vec<_>>() }
        );

        updater.update_all().await?;

        let dur = { config.borrow().daemon.intervals.hardware };
        sleep(dur).await;
    }
}
