//! This module contains items relating to serving system-information
//!
//! It can be thought of as an interface between information gathered from outside the shell and
//! the components which need that information.
//!
//! The main types are [``System``] (the dbus interface) and [``system_task``] (which
//! gathers and updates the data).
mod battery;
mod bluetooth;
mod hardware;
mod key_states;
mod network;
mod volume;
mod workspace;

use std::sync::Arc;

use anyhow::{Context, Result};
use common::{Config, types::Percentage};
use serde::{Deserialize, Serialize};
use tokio::{sync::watch::Receiver, task::JoinSet};
use zbus::object_server::InterfaceRef;

/// Task used for updating the system dbus interface
///
/// # Panics
///
/// Panics if any of the spawned threads panic.
///
/// # Errors
///
/// This function will return an error if any of the spawned threads return an error. Otherwise this
/// function should never return.
pub async fn system_task(interface: InterfaceRef<System>, config: Receiver<Config>) -> Result<()> {
    let interface: &'static InterfaceRef<System> = Box::leak(Box::new(interface));

    let connection = Arc::new(
        zbus::Connection::system()
            .await
            .context("Failed to create system dbus connection.")?,
    );

    let mut set: JoinSet<Result<()>> = JoinSet::default();

    set.spawn(battery::battery_task(interface, config.clone()));
    set.spawn(bluetooth::bluetooth_task(interface, connection.clone()));
    set.spawn(hardware::hardware_task(interface, config.clone()));
    set.spawn(key_states::keys_task(interface, config.clone()));
    set.spawn(network::network_task(interface, connection));
    set.spawn(volume::volume_task(interface));
    set.spawn(workspace::workspace_task(interface, config));

    set.join_next().await.unwrap().unwrap()
}

/// Generates the [`System`] state struct together with its D-Bus property getters.
///
/// Each field becomes a struct field and a `#[zbus(property)]` getter of the same name.
macro_rules! system {
    (
        $(
            $(#[$field_meta:meta])*
            $field:ident: $ty:ty
        ),* $(,)?
    ) => {
        /// All of the State (aka. Information) gathered from the system
        ///
        /// Provides the [``Self::update``] method for updating said state.
        ///
        /// Internally holds [``SystemStateData``] to actually hold all of the data.
        ///
        /// Other than the data itself it contains Objects needed to update parts of the state, which
        /// shouldn't be re-created each time [``Self::update``] is run due to performance reasons
        ///
        /// # Dbus
        ///
        /// This struct implements [``zbus::object_server::Interface``], which means it acts as a dbus
        /// interface. For available zbus methods and properties see [``SystemStateProxy``]
        #[derive(Debug, Default)]
        pub struct System {
            $(
                $(#[$field_meta])*
                pub $field: $ty,
            )*
        }

        #[zbus::interface(
            name = "dod.shell.Daemon.System",
            proxy(
                default_path = "/dod/shell/Daemon",
                default_service = "dod.shell.Daemon"
            )
        )]
        #[allow(
            clippy::clone_on_copy,
            reason = "D-Bus property getters must return an owned value."
        )]
        impl System {
            $(
                $(#[$field_meta])*
                #[zbus(property)]
                fn $field(&self) -> $ty {
                    self.$field.clone()
                }
            )*
        }
    };
}

system! {
    /// CPU usage
    cpu: Percentage,
    /// Memory (only RAM no SWAP) usage
    memory: Percentage,
    /// The current workspace number
    workspace: i32,
    /// Data about the network connection
    network: ConnectionData,
    /// Data about the Battery
    battery: zbus::Optional<BatteryData>,
    /// List of data about different disks on the system
    disks: Vec<DiskData>,
    /// If there are currently any devices connected via Bluetooth
    bluetooth: bool,
    /// If capslock is active
    capslock: bool,
    /// If numlock is active
    numlock: bool,
    /// Volume of the default audio output
    volume: Percentage,
}

/// Information about a disk
///
/// See: [``sysinfo::Disks``]
#[derive(
    Debug, Clone, PartialEq, Serialize, Deserialize, zbus::Variant, zbus::OwnedVariant, zbus::Type,
)]
pub struct DiskData {
    /// Name
    pub name: String,
    /// Total space (in bytes)
    pub size: u64,
    /// Free space (in bytes)
    pub free: u64,
    /// Space used
    pub used: Percentage,
}

/// Data about a network connection
#[derive(Debug, Default, Clone, PartialEq)]
pub enum ConnectionData {
    /// Connection is wired
    Wired,
    /// Connection is wireless
    Wireless {
        /// Signal strength
        signal: Percentage,
        /// SSID of the Wi-Fi network
        ssid: String,
    },
    /// There is currently no connection to the internet
    #[default]
    None,
}

impl zbus::Type for ConnectionData {
    const SIGNATURE: &'static zbus::Signature = <(i32, Percentage, String)>::SIGNATURE;
}

impl Serialize for ConnectionData {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Wired => (0_i32, Percentage::default(), String::default()).serialize(serializer),
            Self::Wireless { signal, ssid } => (1_i32, *signal, ssid).serialize(serializer),
            Self::None => (2_i32, Percentage::default(), String::default()).serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ConnectionData {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let (variant, signal, ssid) =
            <(i32, Percentage, String) as Deserialize>::deserialize(deserializer)?;

        match variant {
            0 => Ok(Self::Wired),
            1 => Ok(Self::Wireless { signal, ssid }),
            2 => Ok(Self::None),
            _ => Err(serde::de::Error::custom("Invalid ConnectionData variant")),
        }
    }
}

impl TryFrom<zbus::Variant<'_>> for ConnectionData {
    type Error = zbus::Error;
    fn try_from(value: zbus::Variant<'_>) -> zbus::Result<Self> {
        if let zbus::Variant::Structure(v) = value {
            let mut field_iter = v.into_fields().into_iter();

            return match field_iter.next() {
                Some(zbus::Variant::I32(0)) => Ok(Self::Wired),
                Some(zbus::Variant::I32(1)) => Ok(Self::Wireless {
                    signal: field_iter
                        .next()
                        .ok_or(Self::Error::IncorrectType)?
                        .try_to_owned()?
                        .try_into()?,
                    ssid: field_iter
                        .next()
                        .ok_or(Self::Error::IncorrectType)?
                        .try_into()?,
                }),
                Some(zbus::Variant::I32(2)) => Ok(Self::None),
                _ => Err(Self::Error::IncorrectType),
            };
        }

        Err(Self::Error::IncorrectType)
    }
}

impl From<ConnectionData> for zbus::OwnedVariant {
    fn from(value: ConnectionData) -> Self {
        std::convert::Into::<zbus::Variant>::into(value)
            .try_to_owned()
            .expect("Should never fail since we don't have a fd (see docs for .try_to_owned()).")
    }
}

impl TryFrom<zbus::OwnedVariant> for ConnectionData {
    type Error = zbus::Error;

    fn try_from(value: zbus::OwnedVariant) -> zbus::Result<Self> {
        Self::try_from(zbus::Variant::from(value))
    }
}

impl From<ConnectionData> for zbus::Structure<'_> {
    fn from(value: ConnectionData) -> Self {
        match value {
            ConnectionData::Wired => (0, Percentage::default(), String::default()),
            ConnectionData::Wireless { signal, ssid } => (1, signal, ssid),
            ConnectionData::None => (2, Percentage::default(), String::default()),
        }
        .into()
    }
}

/// Data relating to a battery
#[derive(
    Default,
    Debug,
    Clone,
    PartialEq,
    PartialOrd,
    Serialize,
    Deserialize,
    zbus::Variant,
    zbus::OwnedVariant,
    zbus::Type,
)]
pub struct BatteryData {
    /// What percentage the battery is charged to
    pub charge: Percentage,
    /// The current status of the batter
    pub status: BatteryStatus,
}

/// What the battery is currently doing
#[derive(
    Default,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    zbus::Variant,
    zbus::OwnedVariant,
    zbus::Type,
)]
pub enum BatteryStatus {
    /// Losing charge
    Discharging,
    /// Being charged
    Charging,
    /// Any other states
    ///
    /// If any other states are encountered they should be added to this enum. This is only
    /// intended to act as a fallback and for [``Default``].
    #[default]
    Unknown,
}

impl From<&str> for BatteryStatus {
    fn from(value: &str) -> Self {
        match value {
            "Charging" => Self::Charging,
            "Discharging" => Self::Discharging,
            _ => Self::Unknown,
        }
    }
}
