//! Module for updating caps- and numlock information
//!
//! See: [`keys_task`]
use anyhow::Result;
use std::path::Path;
use tokio::{fs, sync::watch::Receiver, time::sleep};
use zbus::object_server::InterfaceRef;

use crate::system::System;
use common::{Config, types::PollValue, update, updates::Updater};

/// Async task for updating caps- and numlock keys
///
/// ## Polling behavior
///
/// This task uses polling configurable via the config.
pub async fn keys_task(
    interface: &'static InterfaceRef<System>,
    config: Receiver<Config>,
) -> Result<()> {
    // Helper function to read the brightness of the given path
    let led_dir = Path::new("/sys/class/leds");
    let read_brightness = async |path: &str| {
        let content = fs::read_to_string(path).await?;
        Ok::<u32, std::io::Error>(
            content
                .trim()
                .parse()
                .expect("Value of brightness file should always be a number"),
        )
    };

    let mut updater = Updater::<2, System>::new(interface);

    let mut capslock: PollValue<bool> = PollValue::default();
    let mut numlock: PollValue<bool> = PollValue::default();

    loop {
        let mut entries = fs::read_dir(led_dir).await?;

        let mut capslock_brightness_sum = 0;
        let mut numlock_brightness_sum = 0;

        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if let Some(file_name) = path.file_name() {
                let file_name_str = file_name.to_string_lossy();
                let brightness_path = path.join("brightness");

                if !file_name_str.starts_with("input") {
                    continue;
                }

                // Check if the directory name matches the Caps Lock or Num Lock pattern
                if file_name_str.ends_with("::capslock") && brightness_path.exists() {
                    capslock_brightness_sum +=
                        read_brightness(&brightness_path.to_string_lossy()).await?;
                } else if file_name_str.ends_with("::numlock") && brightness_path.exists() {
                    numlock_brightness_sum +=
                        read_brightness(&brightness_path.to_string_lossy()).await?;
                }
            }
        }

        update!(updater, System,{capslock, capslock_brightness_sum > 0}, {numlock, numlock_brightness_sum > 0} );

        updater.update_all().await?;

        let dur = { config.borrow().daemon.intervals.workspaces };
        sleep(dur).await;
    }
}
