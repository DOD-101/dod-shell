//! Module for updating battery information
//!
//! See: [`battery_task`]
use std::path::PathBuf;

use anyhow::Result;
use common::{
    Config,
    types::{Percentage, PollValue},
};
use tokio::{fs, join, sync::watch::Receiver, time::sleep};
use zbus::object_server::InterfaceRef;

use crate::system::{BatteryData, BatteryStatus, System};
use common::updates::interface_mut;

/// Async task for updating data related to the battery, if one is set in the shell [Config](``common::config::Config``)
///
/// ## Polling behavior
///
/// This task uses polling configurable via the config. If no battery is configured it will not
/// poll, instead simply waiting for a config change and then re-checking if a battery is
/// configured.
///
/// Used in [``Self::update``]
pub async fn battery_task(
    interface: &'static InterfaceRef<System>,
    mut config: Receiver<Config>,
) -> Result<()> {
    let mut percentage: PollValue<Percentage> = PollValue::default();
    let mut status: PollValue<BatteryStatus> = PollValue::default();

    loop {
        let path = config
            .borrow_and_update()
            .bar
            .battery
            .as_ref()
            .map(|p| PathBuf::from("/sys/class/power_supply/").join(p));

        if let Some(battery_path) = path {
            if !battery_path.exists() {
                log::warn!(
                    "Config battery path `{}` does not exist.",
                    battery_path.to_string_lossy()
                );

                config.changed().await?;

                continue;
            }

            let dur = { config.borrow().daemon.intervals.battery };
            while !config.has_changed()? {
                let (percentage_res, status_res) = join!(
                    fs::read_to_string(battery_path.join("capacity")),
                    fs::read_to_string(battery_path.join("status"))
                );

                if percentage.update(percentage_res.map(|s| {
                    Percentage::from(
                        s.trim()
                            .parse::<u8>()
                            .expect("Value in capacity file should be number"),
                    )
                })?) || status.update(status_res.map(|s| BatteryStatus::from(s.trim()))?)
                {
                    interface_mut(interface).await?.battery = Some(BatteryData {
                        charge: *percentage.value(),
                        status: *status,
                    })
                    .into();
                }

                sleep(dur).await;
            }
        } else {
            config.changed().await?;
        }
    }
}
