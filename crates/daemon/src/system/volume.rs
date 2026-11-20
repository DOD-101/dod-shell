//! Module for updating volume information
//!
//! See: [`volume_task`]
use anyhow::{Result, bail};
use common::types::{Percentage, PollValue};
use libpulse_binding::{
    callbacks::ListResult,
    context::{
        Context, FlagSet, State,
        introspect::SinkInfo,
        subscribe::{Facility, InterestMaskSet},
    },
    mainloop::threaded::Mainloop,
    volume::Volume,
};
use std::{
    sync::mpsc,
    thread::{self, sleep},
    time::Duration,
};
use tokio::sync::mpsc as tokio_mpsc;
use zbus::object_server::InterfaceRef;

use crate::system::System;
use common::updates::interface_mut;

/// How long to wait after an event before querying `PulseAudio`.
///
/// A single logical change can produce a burst of events (for example while a volume slider is
/// being dragged), so waiting briefly allows them to be coalesced into one query.
const EVENT_DEBOUNCE: Duration = Duration::from_millis(50);

/// How long to wait for a single `PulseAudio` query to complete.
const QUERY_TIMEOUT: Duration = Duration::from_secs(1);

/// The default sink
const DEFAULT_SINK: &str = "@DEFAULT_SINK@";

/// Async task for updating the volume of the default audio output
///
/// The `PulseAudio` connection is owned by the thread spawned in [`spawn_volume_thread`], which
/// keeps the `!Send` [`Mainloop`] off the async runtime. That thread pushes volume updates to this
/// task, so the task only has to wait for changes and publish them to the [`System`] interface.
///
/// ## Polling behavior
///
/// This tasks uses no polling. It uses [`libpulse_binding`] callbacks on the pulse main loop to
/// listen for events and subsequently query the information.
pub(super) async fn volume_task(interface: &'static InterfaceRef<System>) -> Result<()> {
    let mut volume: PollValue<Percentage> = PollValue::default();
    let mut volume_rx = spawn_volume_thread();

    loop {
        if let Some(new_volume) = volume_rx.recv().await {
            log::trace!("Volume update received.");
            if volume.update(new_volume) {
                interface_mut(interface).await?.volume = *volume;
                if let Err(e) = interface
                    .get()
                    .await
                    .volume_changed(interface.signal_emitter())
                    .await
                {
                    log::error!("Failed to emit volume changed signal: {e}");
                }
            }
        } else {
            log::error!("PulseAudio volume channel closed, volume will no longer update");
            bail!("PulseAudio updating failed.")
        }
    }
}

/// Spawn the `PulseAudio` background thread and return the receiver for volume updates.
///
/// The thread owns the `!Send` [`Mainloop`], subscribes to the `PulseAudio` facilities that can
/// change the default sink's volume, and pushes the resulting [`Percentage`] to the async task. It
/// lives for the lifetime of the program.
fn spawn_volume_thread() -> tokio_mpsc::UnboundedReceiver<Percentage> {
    let (update_tx, update_rx) = tokio_mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::channel::<()>();

    thread::spawn(move || {
        let Some(mut mainloop) = Mainloop::new() else {
            log::error!("Failed to create PulseAudio mainloop");
            return;
        };
        let Some(mut context) = Context::new(&mainloop, "dod-shell-daemon") else {
            log::error!("Failed to create PulseAudio context");
            return;
        };
        if let Err(e) = context.connect(None, FlagSet::NOFLAGS, None) {
            log::error!("Failed to connect to PulseAudio: {e:?}");
            return;
        }
        if let Err(e) = mainloop.start() {
            log::error!("Failed to start PulseAudio mainloop: {e:?}");
            return;
        }

        let mut ready = false;
        for _ in 0..200 {
            match context.get_state() {
                State::Ready => {
                    ready = true;
                    break;
                }
                State::Failed | State::Terminated => {
                    log::error!("PulseAudio connection failed");
                    return;
                }
                _ => sleep(Duration::from_millis(10)),
            }
        }
        if !ready {
            log::error!("Timed out waiting for PulseAudio connection");
            return;
        }

        // The subscription callback runs on the `PulseAudio` mainloop thread with the mainloop
        // lock held, so it only forwards a notification and leaves querying to this thread.
        mainloop.lock();
        context.set_subscribe_callback(Some(Box::new(move |facility, _operation, _index| {
            // All sink events can affect the default sink's volume, and the server facility
            // reports default sink changes.
            if matches!(facility, Some(Facility::Sink | Facility::Server)) {
                let _ = event_tx.send(());
            }
        })));
        let _subscription =
            context.subscribe(InterestMaskSet::SINK | InterestMaskSet::SERVER, |success| {
                if !success {
                    log::error!("Failed to subscribe to PulseAudio events");
                }
            });
        mainloop.unlock();

        // Subscription events are only emitted for *changes*, so push the initial state as well.
        push_volume(&mut mainloop, &context, &update_tx);

        while event_rx.recv().is_ok() {
            // Coalesce bursts of events into a single query.
            sleep(EVENT_DEBOUNCE);
            while event_rx.try_recv().is_ok() {}

            push_volume(&mut mainloop, &context, &update_tx);
        }

        mainloop.stop();
    });

    update_rx
}

/// Query the current volume and push it to the async task.
///
/// If the volume is muted the [`common::types::Percentage`] has value -1.0.
/// If no information could be gathered it is 0 and an error is logged.
fn push_volume(
    mainloop: &mut Mainloop,
    context: &Context,
    update_tx: &tokio_mpsc::UnboundedSender<Percentage>,
) {
    let volume = match query_volume(mainloop, context) {
        Some((_raw_vol, true)) => Percentage::from(-1.0),
        Some((raw_vol, false)) => {
            let ratio = f64::from(raw_vol) / f64::from(Volume::NORMAL.0);
            Percentage::from(ratio)
        }
        None => {
            log::error!("PulseAudio returned no sink info");
            Percentage::default()
        }
    };

    let _ = update_tx.send(volume);
}

/// Helper function to get the volume from the given [`Context`]
///
/// Returns the volume and mute status.
///
/// The mainloop lock is released before waiting for the reply, otherwise the mainloop thread could
/// not dispatch it.
fn query_volume(mainloop: &mut Mainloop, context: &Context) -> Option<(u32, bool)> {
    let (tx, rx) = mpsc::channel();
    let introspector = context.introspect();

    mainloop.lock();
    introspector.get_sink_info_by_name(DEFAULT_SINK, move |res: ListResult<&SinkInfo<'_>>| {
        if let ListResult::Item(info) = res {
            let _ = tx.send((info.volume.avg().0, info.mute));
        }
    });
    mainloop.unlock();

    rx.recv_timeout(QUERY_TIMEOUT).ok()
}
