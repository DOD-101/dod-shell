//! This module contains items relating to getting information about the current active playback
//!
//! This works, by using the mpris2 API under the hood. Sometimes the data returned from this API
//! can be out-of-date or missing entirely. It is a best effort approach.
//!
//! Playback is only reported while a player is actively playing. Spotify takes priority over any
//! other player.
//!
//! See: <https://specifications.freedesktop.org/mpris/latest/>
use std::time::Duration;

use anyhow::{Result, bail};
use common::updates::interface_mut;
use futures_util::{Stream, StreamExt, stream};

use mpris2_zbus::{
    bindings::player::PlayerProxy,
    enumerator::{Enumerator, Event},
    metadata::Metadata,
    player::Player,
};
use serde::{Deserialize, Serialize};
use strum::{Display, EnumIs};
use zbus::{OwnedObjectPath, connection::Connection, interface, object_server::InterfaceRef};

/// Bus name prefix of players that take priority over all others
///
/// Matched as a prefix, which also covers instance suffixes and clients such as `spotifyd`.
const PREFERRED_PLAYER_PREFIX: &str = "org.mpris.MediaPlayer2.spotify";

/// State relating to the active media playback
///
/// Under the hood this data relies on the mpris2 API.
///
/// If a value isn't available from the underlying API, the default value is used.
///
/// ## Dbus
///
/// This struct implements [``zbus::object_server::Interface``], which means it acts as a dbus
/// interface. For available zbus methods and properties see [``PlaybackProxy``]
///
/// This only holds the *published* data. Gathering is done by [``playback_task``] so that this
/// interface never holds a lock while slow work is ongoing.
pub struct Playback {
    /// Total length of the playback
    length: f64,
    /// Current position in the playback
    ///
    /// While logically this value should always be between 0 and [`Self::length`], this isn't
    /// assured.
    position: f64,
    /// Artists of the current playback
    artists: Vec<String>,
    /// The title of the current playback
    title: String,
    /// The status of the playback
    status: PlaybackStatus,
    /// Playback rate in track seconds per wall-clock second
    rate: f64,
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            length: 0.0,
            position: 0.0,
            artists: Vec::new(),
            title: String::new(),
            status: PlaybackStatus::default(),
            rate: 1.0,
        }
    }
}

/// Async task for keeping the [``Playback``] interface up-to-date
///
/// This task watches all mpris2 players for playback status changes and the selected player for
/// metadata, rate and seek events. Player selection is refreshed on status changes and on player
/// add/remove events from the mpris2 [``Enumerator``].
///
/// The published state is a snapshot of the player. Consumers track elapsed playback locally.
///
/// # Errors
///
/// This function will return an error if the mpris2 [``Enumerator``] or the [``Player``] signal
/// subscriptions fail.
pub async fn playback_task(interface: InterfaceRef<Playback>) -> Result<()> {
    let connection = interface.signal_emitter().connection().clone();
    let enumerator = Enumerator::new(&connection).await?;
    let mut player_changes = enumerator.receive_changes().await?;

    loop {
        let players = available_players(&connection, &enumerator).await;
        let selected = find_active_player(&players).await;

        // Pinned outside the inner loop so that no event is lost when another branch wins.
        let reselection = wait_for_reselection(&players, selected.as_ref(), &mut player_changes);
        tokio::pin!(reselection);

        let Some(player) = selected.as_ref() else {
            log::debug!("No playing mpris2 player found, waiting for one.");
            reset_published(&interface).await?;
            reselection.await?;
            continue;
        };

        let mut metadata = player.receive_metadata_changed().await.fuse();
        let mut rate = player.receive_rate_changed().await.fuse();
        let mut seeked = player.receive_seeked().await?.fuse();

        let mut track = publish_player(player, &interface).await?;

        loop {
            tokio::select! {
                result = &mut reselection => {
                    result?;
                    break;
                }
                Some(_) = metadata.next() => {
                    match player.metadata().await {
                        Ok(metadata) => {
                            let new_track = (metadata.track_id(), metadata.title());
                            set_metadata(&interface, &metadata).await?;
                            if is_track_change(
                                track.0.as_ref(),
                                track.1.as_deref(),
                                new_track.0.as_ref(),
                                new_track.1.as_deref(),
                            ) {
                                track = new_track;
                                let position = player_position(player).await.unwrap_or_default();
                                set_position(&interface, position).await?;
                            }
                        }
                        Err(err) => log::warn!("Failed to get changed metadata: {err}"),
                    }
                }
                Some(_) = rate.next() => {
                    match player.rate().await {
                        Ok(Some(rate)) => {
                            set_rate(&interface, rate).await?;
                            // Clients need a new anchor to extrapolate at the new rate.
                            if let Some(position) = player_position(player).await {
                                set_position(&interface, position).await?;
                            }
                        }
                        Ok(None) => log::debug!("Player did not report a rate."),
                        Err(err) => log::warn!("Failed to get changed playback rate: {err}"),
                    }
                }
                Some(signal) = seeked.next() => {
                    let position = match signal.args() {
                        Ok(args) => {
                            // Mpris2 reports the position in microseconds.
                            Some(
                                Duration::from_micros(u64::try_from(args.position).unwrap_or_default())
                                    .as_secs_f64(),
                            )
                        }
                        Err(err) => {
                            log::debug!("Failed to parse seeked signal: {err}");
                            player_position(player).await
                        }
                    };
                    if let Some(position) = position {
                        set_position(&interface, position).await?;
                    }
                }
            }
        }
    }
}

/// Wait until the player selection has to be refreshed
///
/// Returns when a status change means a different player should be selected, or when a player is
/// added or removed. Status streams yield the current value first, so changes made between
/// selecting a player and subscribing are not missed.
async fn wait_for_reselection(
    players: &[Player],
    selected: Option<&Player>,
    player_changes: &mut (impl Stream<Item = zbus::Result<Event>> + Unpin),
) -> Result<()> {
    let mut status_streams = Vec::with_capacity(players.len());
    for player in players {
        status_streams.push(player.receive_playback_status_changed().await);
    }
    let mut status_changes = stream::select_all(status_streams);
    let selected = selected.map(|player| player.inner().destination());

    loop {
        tokio::select! {
            Some(_) = status_changes.next() => {
                let next = find_active_player(players).await;
                if next.as_ref().map(|player| player.inner().destination()) != selected {
                    return Ok(());
                }
            }
            change = player_changes.next() => {
                match change {
                    Some(Ok(_)) => {}
                    Some(Err(err)) => log::warn!("Failed to receive mpris2 player change: {err}"),
                    None => bail!("Mpris2 enumerator stream ended unexpectedly."),
                }
                return Ok(());
            }
        }
    }
}

/// Read the current playback position in seconds from the player
async fn player_position(player: &Player) -> Option<f64> {
    match player.position().await {
        Ok(Some(position)) => Some(position.as_secs_f64()),
        Ok(None) => {
            log::debug!("Player did not report a position.");
            None
        }
        Err(err) => {
            log::debug!("Failed to get player position: {err}");
            None
        }
    }
}

/// Whether metadata changed to a different track
///
/// Compares both track ID and title because some players reuse a constant track ID for every
/// track.
fn is_track_change(
    previous_id: Option<&OwnedObjectPath>,
    previous_title: Option<&str>,
    next_id: Option<&OwnedObjectPath>,
    next_title: Option<&str>,
) -> bool {
    previous_id != next_id || previous_title != next_title
}

/// Publish the full initial state of a newly selected player
///
/// Returns the track ID and title of the current track.
async fn publish_player(
    player: &Player,
    interface: &InterfaceRef<Playback>,
) -> Result<(Option<OwnedObjectPath>, Option<String>)> {
    let track = match player.metadata().await {
        Ok(metadata) => {
            set_metadata(interface, &metadata).await?;
            (metadata.track_id(), metadata.title())
        }
        Err(err) => {
            log::warn!("Failed to get player metadata: {err}");
            set_metadata_values(interface, 0.0, Vec::new(), String::new()).await?;
            (None, None)
        }
    };

    let status = match player.playback_status().await {
        Ok(status) => status.into(),
        Err(err) => {
            log::warn!("Failed to get player playback status: {err}");
            PlaybackStatus::Stopped
        }
    };
    set_status(interface, status).await?;

    let rate = match player.rate().await {
        Ok(Some(rate)) => rate,
        Ok(None) => {
            log::debug!("Player did not report a rate.");
            1.0
        }
        Err(err) => {
            log::debug!("Failed to get player rate: {err}");
            1.0
        }
    };
    set_rate(interface, rate).await?;

    let position = player_position(player).await.unwrap_or_default();
    set_position(interface, position).await?;

    Ok(track)
}

/// Reset the published playback state when nothing is playing
async fn reset_published(interface: &InterfaceRef<Playback>) -> Result<()> {
    set_metadata_values(interface, 0.0, Vec::new(), String::new()).await?;
    set_status(interface, PlaybackStatus::Stopped).await?;
    set_rate(interface, 1.0).await?;
    set_position(interface, 0.0).await
}

/// Get all mpris2 players currently on the bus, preferred players first.
///
/// `Position` is left uncached because some players never signal position updates, so reads of it
/// must query the player directly.
async fn available_players(connection: &Connection, enumerator: &Enumerator) -> Vec<Player> {
    let mut names = match enumerator.players().await {
        Ok(names) => names,
        Err(err) => {
            log::error!("Failed to find media players: {err}");
            return Vec::new();
        }
    };
    // Stable sort: all other players keep the order the bus listed them in.
    names.sort_by_key(|name| !name.starts_with(PREFERRED_PLAYER_PREFIX));

    let mut players = Vec::with_capacity(names.len());
    for name in names {
        let proxy = PlayerProxy::builder(connection)
            .destination(name)
            .uncached_properties(&["Position"])
            .build()
            .await;
        match proxy {
            Ok(proxy) => players.push(proxy.into()),
            Err(err) => log::warn!("Failed to connect to media player: {err}"),
        }
    }
    players
}

/// Update the published metadata.
async fn set_metadata(interface: &InterfaceRef<Playback>, metadata: &Metadata) -> Result<()> {
    let length = metadata
        .length()
        .map(|length| length.as_secs_f64())
        .unwrap_or_default();
    let artists = metadata.artists().unwrap_or_default();
    let title = metadata.title().unwrap_or_default();

    set_metadata_values(interface, length, artists, title).await
}

/// Update the published metadata fields.
#[allow(
    clippy::float_cmp,
    reason = "Player metadata values are rounded to a fixed precision; exact comparison only skips redundant signals"
)]
async fn set_metadata_values(
    interface: &InterfaceRef<Playback>,
    length: f64,
    artists: Vec<String>,
    title: String,
) -> Result<()> {
    let (length_changed, artists_changed, title_changed) = {
        let mut published = interface_mut(interface).await?;
        let changed = (
            published.length != length,
            published.artists != artists,
            published.title != title,
        );
        published.length = length;
        published.artists = artists;
        published.title = title;
        log::trace!("Metadata updated");
        changed
    };

    let published = interface.get().await;
    let ctxt = interface.signal_emitter();
    if length_changed {
        published.length_changed(ctxt).await?;
    }
    if artists_changed {
        published.artists_changed(ctxt).await?;
    }
    if title_changed {
        published.title_changed(ctxt).await?;
    }

    Ok(())
}

/// Update the published playback status.
async fn set_status(interface: &InterfaceRef<Playback>, status: PlaybackStatus) -> Result<()> {
    // Only signal real changes: a player is republished whenever the selection is refreshed
    let changed = {
        let mut published = interface_mut(interface).await?;
        if published.status == status {
            false
        } else {
            published.status = status;
            log::trace!("Status updated: {status}");
            true
        }
    };

    if changed {
        let published = interface.get().await;
        published.status_changed(interface.signal_emitter()).await?;
    }

    Ok(())
}

/// Update the published position.
///
/// Always emits the signal because clients use each notification as an anchor for local
/// extrapolation, even when the numeric position repeats (for example a restart at zero).
async fn set_position(interface: &InterfaceRef<Playback>, position: f64) -> Result<()> {
    {
        let mut published = interface_mut(interface).await?;
        published.position = position;
    }

    let published = interface.get().await;
    published
        .position_changed(interface.signal_emitter())
        .await?;

    Ok(())
}

/// Update the published playback rate.
#[allow(
    clippy::float_cmp,
    reason = "Exact comparison only skips redundant signals when the rate did not change"
)]
async fn set_rate(interface: &InterfaceRef<Playback>, rate: f64) -> Result<()> {
    let changed = {
        let mut published = interface_mut(interface).await?;
        if published.rate == rate {
            false
        } else {
            published.rate = rate;
            true
        }
    };

    if changed {
        let published = interface.get().await;
        published.rate_changed(interface.signal_emitter()).await?;
    }

    Ok(())
}

#[interface(
    name = "dod.shell.Daemon.Playback",
    proxy(
        default_path = "/dod/shell/Daemon",
        default_service = "dod.shell.Daemon"
    )
)]
impl Playback {
    /// Total length of the playback
    #[zbus(property)]
    const fn length(&self) -> f64 {
        self.length
    }

    /// Artists of the current playback
    #[zbus(property)]
    fn artists(&self) -> Vec<String> {
        self.artists.clone()
    }

    /// Current position in the playback
    #[zbus(property)]
    const fn position(&self) -> f64 {
        self.position
    }

    /// Current title of the playback
    #[zbus(property)]
    fn title(&self) -> String {
        self.title.clone()
    }

    /// Current status of the playback
    #[zbus(property)]
    const fn status(&self) -> PlaybackStatus {
        self.status
    }

    /// Playback rate in track seconds per wall-clock second
    #[zbus(property)]
    const fn rate(&self) -> f64 {
        self.rate
    }
}

/// Find the first player that is actively playing
///
/// Players must be ordered by priority, as returned by [`available_players`].
///
/// ## License
///
/// This function is adapted from <https://github.com/Mange/mpris-rs/blob/master/src/find.rs>.
/// [mpris-rs](https://github.com/Mange/mpris-rs/) is licensed under the Apache License 2.0 License.
async fn find_active_player(players: &[Player]) -> Option<Player> {
    for player in players {
        match player.playback_status().await {
            Ok(status) if PlaybackStatus::from(status).is_playing() => return Some(player.clone()),
            Ok(_) => {}
            Err(err) => log::warn!(
                "Could not get playback status from {}: {err}",
                player.inner().destination()
            ),
        }
    }
    None
}

#[derive(
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    Default,
    Display,
    EnumIs,
    Serialize,
    Deserialize,
    zbus::Variant,
    zbus::OwnedVariant,
    zbus::Type,
)]
/// Playback status
///
/// See: [`mpris2_zbus::player::PlaybackStatus`]
pub enum PlaybackStatus {
    /// A track is currently playing.
    Playing,
    /// A track is currently paused.
    Paused,
    /// There is no track currently playing.
    #[default]
    Stopped,
}

impl From<mpris2_zbus::player::PlaybackStatus> for PlaybackStatus {
    fn from(value: mpris2_zbus::player::PlaybackStatus) -> Self {
        match value {
            mpris2_zbus::player::PlaybackStatus::Playing => Self::Playing,
            mpris2_zbus::player::PlaybackStatus::Paused => Self::Paused,
            mpris2_zbus::player::PlaybackStatus::Stopped => Self::Stopped,
        }
    }
}

#[cfg(test)]
mod tests {
    use zbus::OwnedObjectPath;

    use super::is_track_change;

    #[test]
    fn title_change_is_track_change_with_reused_track_id() {
        let track_id = OwnedObjectPath::try_from("/").unwrap();

        assert!(is_track_change(
            Some(&track_id),
            Some("Old title"),
            Some(&track_id),
            Some("New title"),
        ));
    }

    #[test]
    fn different_track_ids_are_different_tracks() {
        let first = OwnedObjectPath::try_from("/track/1").unwrap();
        let second = OwnedObjectPath::try_from("/track/2").unwrap();

        assert!(is_track_change(
            Some(&first),
            Some("Title"),
            Some(&second),
            Some("Title"),
        ));
    }

    #[test]
    fn same_id_and_title_is_not_track_change() {
        assert!(!is_track_change(None, Some("Title"), None, Some("Title")));
    }
}
