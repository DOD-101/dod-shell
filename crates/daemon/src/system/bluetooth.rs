//! Module for updating Bluetooth information
//!
//! See: [`bluetooth_task`]
use std::{collections::HashMap, sync::Arc};

use anyhow::{Context, Result};
use inotify::StreamExt;
use zbus::{OwnedObjectPath, Variant, object_server::InterfaceRef};

use crate::system::System;
use common::updates::interface_mut;

/// Async task for checking if any devices are connected via Bluetooth
///
/// Used in [``Self::update``]
pub async fn bluetooth_task(
    interface: &InterfaceRef<System>,
    connection: Arc<zbus::Connection>,
) -> Result<()> {
    // BlueZ: https://git.kernel.org/pub/scm/bluetooth/bluez.git/tree/
    let bluez_proxy = zbus::Proxy::new(
        &connection,
        "org.bluez",
        "/",
        "org.freedesktop.DBus.ObjectManager",
    )
    .await?;

    loop {
        // Call GetManagedObjects to retrieve all BlueZ objects (adapters, devices, etc.)
        let body = bluez_proxy
            .call_method("GetManagedObjects", &())
            .await
            .context("Failed get bluetooth objects.")?
            .body();

        // Type signature: Dict<ObjectPath, Dict<InterfaceName, Dict<PropertyName, Variant>>>
        let managed_objects: HashMap<
            OwnedObjectPath,
            HashMap<String, HashMap<String, Variant<'_>>>,
        > = body.deserialize()?;

        let mut found_connection = false;
        'outer: for (path, interfaces) in &managed_objects {
            // Check if this object implements the Device1 interface
            if let Some(device_props) = interfaces.get("org.bluez.Device1")
                // get the connected device
                && let Some(connected_value) = device_props.get("Connected")
                && bool::try_from(connected_value).is_ok_and(|v| v)
            {
                found_connection = true;
                let device_proxy =
                    zbus::Proxy::new(&connection, "org.bluez", path, "org.bluez.Device1").await?;

                {
                    interface_mut(interface).await?.bluetooth = true;
                }

                while let Some(property_changed) = device_proxy
                    .receive_property_changed("Connected")
                    .await
                    .next()
                    .await
                {
                    match property_changed.get().await {
                        Ok(true) => continue,
                        Ok(false) => {
                            interface_mut(interface).await?.bluetooth = false;
                        }
                        Err(err) => {
                            // on error we exit and go back to finding to finding an object with a
                            // connection
                            log::warn!(
                                "Failed to get updated property for bluetooth connection: {err}"
                            );
                        }
                    }

                    break 'outer;
                }

                log::warn!(
                    "Property changes for bluetooth connected returned None. This should not happen."
                );
                break;
            }
        }

        {
            interface_mut(interface).await?.bluetooth = false;
        }

        if !found_connection {
            log::trace!(
                "No active bluetooth connection found. Waiting for InterfacesAdded signal."
            );
            bluez_proxy
                .receive_signal("InterfacesAdded")
                .await?
                .next()
                .await;
        }
    }
}
