//! Items relating to updating the bars state
//!
//! The goal here is to allow for a variable amount of bar instances, without adding significant
//! overhead by having each one fetch updates from the daemon independently.
//!
//! See: [`StateBroker`]
use crate::app::AppMsg;
use common::multiplex;
use daemon::{config::ConfigProxy, osk::state::StateProxy, system::SystemProxy};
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
        let config = ConfigProxy::new(&self.connection).await?;
        let system = SystemProxy::new(&self.connection).await?;
        let osk = StateProxy::new(&self.connection).await?;

        multiplex! (
            config.config(c) => {
                let config = toml::from_str::<common::config::Config>(&c.get().await?)
                    .expect("Config string returned by daemon should always be valid.");
                self.send_update(&AppMsg::ConfigUpdated(Arc::new(config.bar)));
            },
            config.css(c) => relm4::set_global_css(&c.get().await?),
            system.cpu(s) => self.send_update(&AppMsg::SystemCpu(s.get().await?)),
            system.memory(s) => self.send_update(&AppMsg::SystemMemory(s.get().await?)),
            system.workspace(s) => self.send_update(&AppMsg::SystemWorkspace(s.get().await?)),
            system.network(s) => self.send_update(&AppMsg::SystemNetwork(s.get().await?)),
            system.battery(s) => self.send_update(&AppMsg::SystemBattery(s.get().await?.into())),
            system.disks(s) => self.send_update(&AppMsg::SystemDisks(s.get().await?)),
            system.bluetooth(s) => self.send_update(&AppMsg::SystemBluetooth(s.get().await?)),
            system.capslock(s) => self.send_update(&AppMsg::SystemCapslock(s.get().await?)),
            system.numlock(s) => self.send_update(&AppMsg::SystemNumlock(s.get().await?)),
            system.volume(s) => self.send_update(&AppMsg::SystemVolume(s.get().await?)),
            osk.active(a) => self.send_update(&AppMsg::OskActive(a.get().await?)),
            osk.active_locked(l) => self.send_update(&AppMsg::OskLocked(l.get().await?)),
        );
    }
}
