//! Items relating to updating the bars state
//!
//! The goal here is to allow for a variable amount of bar instances, without adding significant
//! overhead by having each one fetch updates from the daemon independently.
//!
//! See: [`StateBroker`]
use crate::app::AppMsg;
use daemon::{config::ConfigProxy, osk::state::StateProxy, system::SystemProxy};
use futures_util::StreamExt;
use std::{
    marker::PhantomData,
    sync::{Arc, RwLock},
};
use zbus::Connection;

/// Default state of [`StateBroker`]
///
/// This is the default state. Here components can be added, by adding them with
/// [`StateBroker::subscribe`]. Once all components have been added the state is changed to
/// [`SendingUpdates`] using [`StateBroker::finish`].
pub struct GatheringSubscribers;

/// Second state of [`StateBroker`]
///
/// In this state the [`StateBroker`] no longer accepts new components and will start sending
/// updates to all subscribers previously added.
pub struct SendingUpdates;

/// Manages updates from the daemon for all instances of the [`super::App`]
pub struct StateBroker<State = GatheringSubscribers> {
    /// The zbus connection used to talk to the daemon
    connection: Connection,
    /// Senders of components updates will be sent to
    subscribers: RwLock<Vec<relm4::Sender<AppMsg>>>,

    /// Marker to support type-state pattern
    _marker: PhantomData<State>,
}

impl StateBroker {
    /// Create a new instance of [`Self`]
    pub async fn new() -> Self {
        Self {
            connection: zbus::Connection::session().await.unwrap(),
            subscribers: RwLock::new(Vec::new()),

            _marker: PhantomData,
        }
    }

    /// Add a subscriber, which will receive state updates
    pub fn subscribe(&self, subscriber: relm4::Sender<AppMsg>) {
        let mut guard = self.subscribers.write().expect("Should never poison.");

        guard.push(subscriber);
    }

    /// Finish allowing components to be added.
    pub fn finish(self) -> StateBroker<SendingUpdates> {
        StateBroker::<SendingUpdates> {
            connection: self.connection,
            subscribers: self.subscribers,
            _marker: PhantomData,
        }
    }
}

impl StateBroker<SendingUpdates> {
    /// Send an update to all subscribers
    fn send_update(&self, msg: &AppMsg) {
        let guard = self.subscribers.read().expect("Should never poison.");

        for subscriber in &*guard {
            if subscriber.send(msg.clone()).is_err() {
                log::error!("Failed to send update to bar (subscriber).");
            }
        }
        log::trace!("Sent update to all bars.");
    }

    /// Loops getting updates from the daemon and sending them to all components
    ///
    /// This function will only exit if it encounters an error.
    pub async fn start_updating(&self) -> zbus::Result<()> {
        let config_proxy = ConfigProxy::new(&self.connection).await?;
        let system_proxy = SystemProxy::new(&self.connection).await?;
        let osk_state_proxy = StateProxy::new(&self.connection).await?;

        let mut cpu_stream = system_proxy.receive_cpu_changed().await.fuse();
        let mut memory_stream = system_proxy.receive_memory_changed().await.fuse();
        let mut workspace_stream = system_proxy.receive_workspace_changed().await.fuse();
        let mut network_stream = system_proxy.receive_network_changed().await.fuse();
        let mut battery_stream = system_proxy.receive_battery_changed().await.fuse();
        let mut disks_stream = system_proxy.receive_disks_changed().await.fuse();
        let mut bluetooth_stream = system_proxy.receive_bluetooth_changed().await.fuse();
        let mut capslock_stream = system_proxy.receive_capslock_changed().await.fuse();
        let mut numlock_stream = system_proxy.receive_numlock_changed().await.fuse();
        let mut volume_stream = system_proxy.receive_volume_changed().await.fuse();

        let mut config_stream = config_proxy.receive_config_changed().await.fuse();
        let mut css_stream = config_proxy.receive_css_changed().await.fuse();
        let mut osk_active_stream = osk_state_proxy.receive_active_changed().await.fuse();
        let mut osk_active_locked_stream =
            osk_state_proxy.receive_active_locked_changed().await.fuse();

        loop {
            futures_util::select! {
                c = config_stream.select_next_some() => {
                    let config = toml::from_str::<common::config::Config>(&c.get().await?)
                        .expect("Config string returned by daemon should always be valid.");

                    self.send_update(&AppMsg::ConfigUpdated(Arc::new(config.bar)));
                }
                css = css_stream.select_next_some() => {
                    relm4::set_global_css(&css.get().await?);
                }
                s = cpu_stream.select_next_some() => {
                    self.send_update(&AppMsg::SystemCpu(s.get().await?));
                }
                s = memory_stream.select_next_some() => {
                    self.send_update(&AppMsg::SystemMemory(s.get().await?));
                }
                s = workspace_stream.select_next_some() => {
                    self.send_update(&AppMsg::SystemWorkspace(s.get().await?));
                }
                s = network_stream.select_next_some() => {
                    self.send_update(&AppMsg::SystemNetwork(s.get().await?));
                }
                s = battery_stream.select_next_some() => {
                    self.send_update(&AppMsg::SystemBattery(s.get().await?.into()));
                }
                s = disks_stream.select_next_some() => {
                    self.send_update(&AppMsg::SystemDisks(s.get().await?));
                }
                s = bluetooth_stream.select_next_some() => {
                    self.send_update(&AppMsg::SystemBluetooth(s.get().await?));
                }
                s = capslock_stream.select_next_some() => {
                    self.send_update(&AppMsg::SystemCapslock(s.get().await?));
                }
                s = numlock_stream.select_next_some() => {
                    self.send_update(&AppMsg::SystemNumlock(s.get().await?));
                }
                s = volume_stream.select_next_some() => {
                    self.send_update(&AppMsg::SystemVolume(s.get().await?));
                }
                active = osk_active_stream.select_next_some() => {
                    self.send_update(&AppMsg::OskActive(active.get().await?));
                }
                locked = osk_active_locked_stream.select_next_some() => {
                    self.send_update(&AppMsg::OskLocked(locked.get().await?));
                }
            }
        }
    }
}
