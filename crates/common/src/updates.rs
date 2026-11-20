//! Items relating to updating values, mainly in the daemon.
use std::{pin::Pin, time::Duration};

use zbus::object_server::{InterfaceDeref, InterfaceDerefMut, InterfaceRef, SignalEmitter};

use crate::err;

/// A boxed future
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Type for a callback to updater
type UpdateCallback<Iface> = Box<
    dyn for<'r, 'd> FnOnce(
            &'r mut InterfaceDerefMut<'d, Iface>,
            &'r SignalEmitter<'d>,
        ) -> Option<Notify<Iface>>
        + Send,
>;

/// Emits a property-changed signal. Runs after the write guard is dropped.
type Notify<Iface> = Box<
    dyn for<'a> FnOnce(
            &'a InterfaceDeref<Iface>,
            &'a SignalEmitter<'static>,
        ) -> BoxFuture<'a, zbus::Result<()>>
        + Send,
>;

/// Struct to register updates to the interface
///
/// The idea is to only lock the interface once briefly and then perform all the changes needed.
/// This way we don't end up waiting for lock more than once.
pub struct Updater<const SIZE: usize, Iface: 'static> {
    /// Interface to update
    interface: &'static InterfaceRef<Iface>,
    /// Individual closures used for updating
    callbacks: [Option<UpdateCallback<Iface>>; SIZE],
}

impl<const SIZE: usize, Iface> Updater<SIZE, Iface> {
    /// Creates a new [`Updater<SIZE, Iface>`].
    #[must_use]
    pub fn new(interface: &'static InterfaceRef<Iface>) -> Self {
        Self {
            interface,
            callbacks: [const { None }; SIZE],
        }
    }

    /// Add a new update callback.
    ///
    /// # Panics
    ///
    /// Panics if the size of the Updater is too small.
    pub fn add_callback(&mut self, cb: UpdateCallback<Iface>) {
        let Some(slot) = self.callbacks.iter_mut().find(|s| s.is_none()) else {
            panic!("Updater too small for amount of callbacks.");
        };
        *slot = Some(cb);
    }

    /// Runs all the provided callbacks to update the values.
    ///
    /// If the callback returns a callback for emitting a property changed signal that is also run.
    ///
    /// # Errors
    ///
    /// This function will return an error if locking the for mutation times out.
    pub async fn update_all(&mut self) -> Result<(), err::Error> {
        // callbacks to signal changes, done without the mutable interface reference
        let mut signals = [const { None }; SIZE];
        let signal_emitter = self.interface.signal_emitter();

        {
            let mut guard = interface_mut(self.interface).await?;

            for (slot, signal) in &mut self.callbacks.iter_mut().zip(&mut signals) {
                if let Some(cb) = slot.take() {
                    *signal = cb(&mut guard, signal_emitter);
                }
            }
        }

        let signal_emitter = self.interface.signal_emitter();
        // non-mutable reference should not have to wait
        let guard = self.interface.get().await;
        for notify in signals.into_iter().flatten() {
            if let Err(e) = notify(&guard, signal_emitter).await {
                log::error!("Failed to emit property change: {e}");
            }
        }

        Ok(())
    }
}

/// Helper function to get a [`InterfaceDerefMut`] with a timeout
///
/// If you need to get a mutable interface reference this is how you should do it.
///
/// ## Errors
///
/// This function will return an error if locking the interface timed out.
pub async fn interface_mut<Iface: 'static>(
    interface: &InterfaceRef<Iface>,
) -> Result<InterfaceDerefMut<'_, Iface>, err::Error> {
    tokio::time::timeout(Duration::from_millis(100), interface.get_mut())
        .await
        .map_err(|_| {
            log::error!("Failed to lock interface after 100ms. There is most likely a deadlock.");
            err::Error::InterfaceLockTimedOut
        })
}
