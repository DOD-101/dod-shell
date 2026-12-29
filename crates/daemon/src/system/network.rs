//! Module for updating network information
//!
//! See: [`network_task`]
use std::sync::Arc;

use anyhow::Result;
use futures_util::StreamExt;
use zbus::{OwnedObjectPath, Proxy, names::InterfaceName, object_server::InterfaceRef};

use crate::system::{ConnectionData, System};
use common::updates::interface_mut;

/// D-bus service name for `NetworkManager` used by [``SystemState::update_network``]
const NM_SERVICE_NAME: &str = "org.freedesktop.NetworkManager";

/// Async task for updating information about the current internet connection
///
/// ## Polling behavior
///
/// This task uses no polling, solely relying on D-bus signals.
pub async fn network_task(
    interface: &'static InterfaceRef<System>,
    connection: Arc<zbus::Connection>,
) -> Result<()> {
    let nm_proxy = Proxy::new(
        &connection,
        NM_SERVICE_NAME,
        "/org/freedesktop/NetworkManager",
        InterfaceName::from_str_unchecked(NM_SERVICE_NAME),
    )
    .await?;

    let mut primary_stream = nm_proxy
        .receive_property_changed::<OwnedObjectPath>("PrimaryConnection")
        .await;
    let mut next = primary_stream.next().await;
    'primary: while let Some(active_connection) = match next.take() {
        Some(active_connection) => Some(active_connection),
        None => primary_stream.next().await,
    } {
        let active_connection = active_connection.get().await?;
        let state: u32 = nm_proxy.call("state", &()).await?;

        // NMState = 70 means connected to the internet
        // See: https://networkmanager.dev/docs/api/latest/nm-dbus-types.html#NMState
        if state != 70 || active_connection.as_ref() == "/" {
            interface_mut(interface).await?.network = ConnectionData::None;
            emit_signal(interface).await;
            continue;
        }

        let connection_proxy = Proxy::new(
            &connection,
            NM_SERVICE_NAME,
            active_connection,
            "org.freedesktop.NetworkManager.Connection.Active",
        )
        .await?;

        let conn_type: String = connection_proxy.get_property("Type").await?;

        if !conn_type.ends_with("wireless") {
            interface_mut(interface).await?.network = ConnectionData::Wired;
            emit_signal(interface).await;
            continue;
        }

        let access_point_path = connection_proxy
            .get_property::<OwnedObjectPath>("SpecificObject")
            .await?;

        let ap_proxy = Proxy::new(
            &connection,
            NM_SERVICE_NAME,
            access_point_path,
            "org.freedesktop.NetworkManager.AccessPoint",
        )
        .await?;

        let ssid: String = connection_proxy.get_property("Id").await?;

        let mut strength_stream = ap_proxy.receive_property_changed::<u8>("Strength").await;
        loop {
            tokio::select! {
                Some(signal) = strength_stream.next() => {
                    let signal = signal.get().await?.into();
                    interface_mut(interface).await?.network = ConnectionData::Wireless {
                        signal,
                        ssid: ssid.clone(),
                    };
                    emit_signal(interface).await;
                }
                changed = primary_stream.next() => {
                    next = changed;
                    continue 'primary;
                }
            }
        }
    }

    Ok(())
}

/// Helper for emitting `network_changed` signal
async fn emit_signal(interface: &'static InterfaceRef<System>) {
    if let Err(e) = interface
        .get()
        .await
        .network_changed(interface.signal_emitter())
        .await
    {
        log::error!("Failed to emit volume network signal: {e}");
    }
}
