//! Config options relating to the daemon
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// See module level documentation
#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub struct DaemonConfig {
    /// See: [`UpdateIntervals`]
    #[serde(default)]
    pub intervals: UpdateIntervals,
}

/// Different update interval (aka how often things should be updated)
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct UpdateIntervals {
    /// Interval for updating the hardware information
    #[serde(default = "hardware_interval_default")]
    pub hardware: Duration,
    /// Interval for updating the workspace
    #[serde(default = "workspaces_interval_default")]
    pub workspaces: Duration,
    /// Interval for updating the battery status
    #[serde(default = "battery_interval_default")]
    pub battery: Duration,
}

impl Default for UpdateIntervals {
    fn default() -> Self {
        Self {
            hardware: hardware_interval_default(),
            workspaces: workspaces_interval_default(),
            battery: battery_interval_default(),
        }
    }
}

/// Default for [`UpdateIntervals::hardware`]
const fn hardware_interval_default() -> Duration {
    Duration::from_secs(1)
}

/// Default for [`UpdateIntervals::workspaces`]
const fn workspaces_interval_default() -> Duration {
    Duration::from_millis(500)
}

/// Default for [`UpdateIntervals::battery`]
const fn battery_interval_default() -> Duration {
    Duration::from_secs(2)
}
