//! Time-Playing Component
//!
//! This [`relm4::Component`] shows the current time and, if there is any playback the title,
//! artists and progress of that playback.
//!
//! The formatting of the time (and the playback information) can be adjusted via
//! [`common::config::bar::BarConfig::date_time_format`] and [`common::config::bar::BarConfig::date_time_playing_format`].
//!
//! The data relating to the playback is received from the daemon whenever it changes. This
//! component tracks elapsed playback locally between updates and smooths the progress bar.
//!
//! ## Progress animation
//!
//! [`gtk::ProgressBar`] can't be smooth: its fill is allocated in whole pixels, so it can never
//! move by less than 1px. Instead the bar is a [`gtk::DrawingArea`] drawn by a
//! [`ProgressAnimator`]. It runs as a frame-clock tick callback directly on the widget (no round
//! trip through the component's message queue) and does two things every frame:
//!
//! 1. It eases the displayed fraction towards the latest target using exponential smoothing. This
//!    smooths jumps from seeks and status changes instead of snapping.
//! 2. It redraws the bar with cairo, placing the (anti-aliased) edge of the fill at a fractional
//!    pixel position, which is what makes slow movement look continuous.
//!
//! The trough, background, border and rounding come from the widget's CSS. Only the moving fill is
//! drawn by the animator, using the widget's CSS `color`, and CSS `min-height` controls the bar's
//! thickness.
//!
//! The tick callback is only registered while there is something to animate. When the bar has
//! caught up with the target, the callback removes itself so the bar doesn't force the frame clock
//! to run for nothing.
//!
//! See: [`daemon::playback::PlaybackProxy`]
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use common::{config::bar::BarConfig, css::Class};
use daemon::playback::{PlaybackProxy, PlaybackStatus};
use futures_util::{FutureExt, StreamExt};
use relm4::{gtk::prelude::*, prelude::*, tokio};
use time::{
    OffsetDateTime, UtcOffset,
    format_description::{self, OwnedFormatItem},
};

/// Time constant (in seconds) of the exponential smoothing applied to the progress bar
///
/// After this amount of time the bar has covered ~63% of the distance to its target. Larger values
/// feel floatier, smaller values follow the target more tightly. This smooths jumps from seeks
/// and status changes.
const SMOOTHING_TIME: f64 = 0.15;

/// If the target is further than this (as a fraction of the bar) *behind* the displayed value the
/// bar snaps instead of animating backwards.
///
/// Playback only moves backwards on a seek, a track change or a repeat, and a bar rapidly sweeping
/// back across its whole width looks wrong in all of those cases.
const BACKWARD_SNAP_THRESHOLD: f64 = 0.01;

/// Once the playback stands still and the displayed fraction is closer than this to the target,
/// the animation ends
const SETTLE_EPSILON: f64 = 1e-5;

/// See module level documentation
#[derive(Debug)]
pub struct TimePlaying {
    /// Config from the daemon
    ///
    /// See: [`TimePlayingInput::ConfigUpdated`]
    config: Arc<BarConfig>,
    /// Cached format description
    ///
    /// The bool indicates whether playback was shown at the time the value was set.
    ///
    /// See: [`Self::current_format_description`]
    current_format_description: Option<(OwnedFormatItem, bool)>,
    /// Dbus connection
    ///
    /// Used for communication with the mpris2 API
    connection: zbus::Connection,
    /// Artists of the current playback
    artists: Vec<String>,
    /// Title of the current playback
    title: String,
    /// Last known state of the playback position
    playhead: Playhead,
    /// Drives the progress bar, see the module level documentation
    animator: Rc<ProgressAnimator>,
}

/// Input messages sent to the [`TimePlaying`] component from other parts of the application
#[derive(Debug)]
pub enum TimePlayingInput {
    /// Sent by the main App component when it receives a config change
    ConfigUpdated(Arc<BarConfig>),
}

/// Output messages from commands spawned by the [`TimePlaying`] component
///
/// There are two commands that run alongside the component
///
/// ## Time Updates
///
/// One command handles the updating of the current time. It sends an update every second with the
/// current time.
///
/// ## Playback Updates
///
/// The other command gets updates from the daemon with changes about the information about the
/// current playback.
#[derive(Debug)]
pub enum TPCommandOutput {
    /// Current time (as Unix time stamp)
    TimeUpdate(i64),
    /// Current position in the playback (seconds)
    Position(f64),
    /// Total length of the playback (seconds)
    Length(f64),
    /// Playback rate in track seconds per wall-clock second
    Rate(f64),
    /// Title of the playback
    Title(String),
    /// Artists of the playback
    Artists(Vec<String>),
    /// Status of the playback
    Status(PlaybackStatus),
}

/// Auto-generated widget for [`TimePlaying`]
#[relm4::component(pub, async)]
impl AsyncComponent for TimePlaying {
    type Input = TimePlayingInput;
    type CommandOutput = TPCommandOutput;
    type Output = ();
    type Init = ();

    view! {
        #[root]
        gtk::Box {
            set_orientation: gtk::Orientation::Vertical,
            /// Main label for displaying the current time & date and playback information
            #[name(date_time)]
            gtk::Label {
                add_css_class: Class::TimePlayingLabel.as_ref(),
            },

            /// Progress bar for the current playback
            //
            // This is a custom drawn widget, see [`ProgressAnimator`]. The draw function is set in
            // [`AsyncComponent::init`] since it needs the model's animator.
            //
            // The widget's CSS box is the trough (background, border and border-radius) and its
            // CSS `color` is used as the fill color. CSS `min-height` controls the thickness; the
            // content height is only a fallback when no stylesheet is applied.
            append: progress_bar = &gtk::DrawingArea {
                add_css_class: Class::TimePlayingProgressbar.as_ref(),
                set_content_height: 4,
                #[watch]
                set_visible: !model.playhead.status.is_stopped(),
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "The command setup keeps all playback subscriptions in one place."
    )]
    async fn init(
        _init: Self::Init,
        root: Self::Root,
        sender: AsyncComponentSender<Self>,
    ) -> AsyncComponentParts<Self> {
        let model = Self {
            config: BarConfig::default().into(),
            current_format_description: None,
            connection: zbus::Connection::session().await.unwrap(),
            artists: Vec::default(),
            title: String::default(),
            playhead: Playhead::default(),
            animator: ProgressAnimator::default().into(),
        };

        let playback_proxy = PlaybackProxy::new(&model.connection).await.unwrap();

        sender.command(|out, shutdown| {
            shutdown
                .register(async move {
                    let mut interval = tokio::time::interval(Duration::from_secs(1));
                    loop {
                        interval.tick().await;
                        let _ = out.send(TPCommandOutput::TimeUpdate(
                            time::UtcDateTime::now().unix_timestamp(),
                        ));
                    }
                })
                .drop_on_shutdown()
                .boxed()
        });

        sender.command(|out, shutdown| {
            shutdown
                .register(async move {
                    let mut position_tx = playback_proxy
                        .receive_position_changed()
                        .await
                        .fuse();
                    let mut length_tx = playback_proxy
                        .receive_length_changed()
                        .await
                        .fuse();
                    let mut rate_tx = playback_proxy.receive_rate_changed().await.fuse();
                    let mut title_tx = playback_proxy
                        .receive_title_changed()
                        .await
                        .fuse();
                    let mut artists_tx = playback_proxy
                        .receive_artists_changed()
                        .await
                        .fuse();
                    let mut status_tx = playback_proxy
                        .receive_status_changed()
                        .await
                        .fuse();

                    out.emit(TPCommandOutput::Position(
                        playback_proxy.position().await.unwrap_or_default(),
                    ));
                    out.emit(TPCommandOutput::Length(
                        playback_proxy.length().await.unwrap_or_default(),
                    ));
                    out.emit(TPCommandOutput::Rate(
                        playback_proxy.rate().await.unwrap_or(1.0),
                    ));
                    out.emit(TPCommandOutput::Title(
                        playback_proxy.title().await.unwrap_or_default(),
                    ));
                    out.emit(TPCommandOutput::Artists(
                        playback_proxy.artists().await.unwrap_or_default(),
                    ));
                    out.emit(TPCommandOutput::Status(
                        playback_proxy.status().await.unwrap_or_default(),
                    ));

                    loop {
                        futures_util::select! {
                            position = position_tx.select_next_some() => {
                                out.emit(TPCommandOutput::Position(position.get().await.unwrap_or_default()));
                            }
                            length = length_tx.select_next_some() => {
                                out.emit(TPCommandOutput::Length(length.get().await.unwrap_or_default()));
                            }
                            rate = rate_tx.select_next_some() => {
                                out.emit(TPCommandOutput::Rate(rate.get().await.unwrap_or(1.0)));
                            }
                            title = title_tx.select_next_some() => {
                                out.emit(TPCommandOutput::Title(title.get().await.unwrap_or_default()));
                            }
                            artists = artists_tx.select_next_some() => {
                                out.emit(TPCommandOutput::Artists(artists.get().await.unwrap_or_default()));
                            }
                            status = status_tx.select_next_some() => {
                                out.emit(TPCommandOutput::Status(status.get().await.unwrap_or_default()));
                            }
                        }
                    }
                })
                .drop_on_shutdown()
                .boxed()
        });

        let widgets = view_output!();

        let animator = Rc::clone(&model.animator);
        widgets
            .progress_bar
            .set_draw_func(move |area, cr, width, height| {
                animator.draw(area, cr, width, height);
            });

        AsyncComponentParts { model, widgets }
    }

    async fn update(
        &mut self,
        message: Self::Input,
        _sender: AsyncComponentSender<Self>,
        _root: &Self::Root,
    ) {
        match message {
            TimePlayingInput::ConfigUpdated(config) => {
                self.config = config;
                self.current_format_description = None;
            }
        }
    }

    async fn update_cmd_with_view(
        &mut self,
        widgets: &mut Self::Widgets,
        message: Self::CommandOutput,
        sender: AsyncComponentSender<Self>,
        _root: &Self::Root,
    ) {
        match message {
            TPCommandOutput::TimeUpdate(time) => {
                widgets
                    .date_time
                    .set_label(&self.update_date_time_label(time));
            }
            TPCommandOutput::Position(position) => {
                self.playhead.set_position(position);
                self.animator.update(self.playhead, &widgets.progress_bar);
            }
            TPCommandOutput::Length(length) => {
                self.playhead.set_length(length);
                self.animator.update(self.playhead, &widgets.progress_bar);
            }
            TPCommandOutput::Rate(rate) => {
                self.playhead.set_rate(rate);
                self.animator.update(self.playhead, &widgets.progress_bar);
            }
            TPCommandOutput::Title(title) => {
                self.title = title;
            }
            TPCommandOutput::Artists(artists) => {
                self.artists = artists;
            }
            TPCommandOutput::Status(status) => {
                self.playhead.set_status(status);
                self.animator.update(self.playhead, &widgets.progress_bar);
            }
        }

        self.update_view(widgets, sender);
    }
}

impl TimePlaying {
    /// Helper function to set the main label
    fn update_date_time_label(&mut self, time: i64) -> String {
        OffsetDateTime::from_unix_timestamp(time)
            .expect("Unix timestamp from daemon should always be valid")
            .to_offset(
                UtcOffset::current_local_offset()
                    .inspect_err(|e| log::error!("Failed to get local offset: {e}"))
                    .unwrap_or(UtcOffset::UTC),
            )
            .format(&self.current_format_description())
            .unwrap()
            .replace(
                "{artists}",
                &self
                    .artists
                    .iter()
                    .fold(String::new(), |acc, a| acc + " " + a),
            )
            .replace("{title}", &self.title)
    }

    /// Gets the current format description to use
    ///
    /// If the cached value can be used that is returned if not the new one is computed, cached and
    /// then returned.
    fn current_format_description(&mut self) -> OwnedFormatItem {
        let show_playing = !self.playhead.status.is_stopped();
        if let Some((ref fmt_desc, playing)) = self.current_format_description
            && playing == show_playing
        {
            return fmt_desc.clone();
        }

        let fmt_desc = if show_playing {
            format_description::parse_owned::<2>(&self.config.date_time_playing_format)
                .unwrap_or_else(|_| default_playing_format_description())
        } else {
            format_description::parse_owned::<2>(&self.config.date_time_format)
                .unwrap_or_else(|_| default_format_description())
        };

        self.current_format_description = Some((fmt_desc.clone(), show_playing));

        fmt_desc
    }
}

/// Playback state and the instant its position was anchored
///
/// This is a plain `Copy` snapshot so it can be handed to the [`ProgressAnimator`] cheaply.
#[derive(Debug, Clone, Copy)]
struct Playhead {
    /// Position in seconds at [`Self::anchored_at`]
    position: f64,
    /// Total length of the playback in seconds
    length: f64,
    /// Playback rate in track seconds per wall-clock second
    rate: f64,
    /// Status of the playback
    status: PlaybackStatus,
    /// When [`Self::position`] was anchored
    anchored_at: Instant,
}

impl Default for Playhead {
    fn default() -> Self {
        Self {
            position: 0.0,
            length: 0.0,
            rate: 1.0,
            status: PlaybackStatus::default(),
            anchored_at: Instant::now(),
        }
    }
}

impl Playhead {
    /// Position after `elapsed` seconds since [`Self::anchored_at`]
    const fn position_at(&self, elapsed: f64) -> f64 {
        if self.status.is_playing() {
            elapsed.mul_add(self.rate, self.position)
        } else {
            self.position
        }
    }

    /// Current extrapolated position in seconds
    fn current_position(&self) -> f64 {
        self.position_at(self.anchored_at.elapsed().as_secs_f64())
    }

    /// Current progress as a fraction from 0.0 to 1.0
    fn progress(&self) -> f64 {
        if self.length == 0.0 {
            return 0.0;
        }
        self.current_position() / self.length
    }

    /// Anchors a new position read from the player
    fn set_position(&mut self, position: f64) {
        self.position = position;
        self.anchored_at = Instant::now();
    }

    /// Updates the length without changing the anchored position
    const fn set_length(&mut self, length: f64) {
        self.length = length;
    }

    /// Changes the playback rate, keeping the position continuous
    fn set_rate(&mut self, rate: f64) {
        self.set_position(self.current_position());
        self.rate = rate;
    }

    /// Changes the playback status, keeping the position continuous
    fn set_status(&mut self, status: PlaybackStatus) {
        self.set_position(self.current_position());
        self.status = status;
    }
}

/// Animates and draws a [`gtk::DrawingArea`] as a progress bar for the progress described by a
/// [`Playhead`]
///
/// See the module level documentation for details. All of this lives on the GTK main thread, which
/// is why plain [`Cell`]s / [`RefCell`]s behind an [`Rc`] are enough.
#[derive(Default)]
struct ProgressAnimator {
    /// The playback state the bar is animating towards
    playhead: Cell<Playhead>,
    /// The fraction that is currently displayed
    shown: Cell<f64>,
    /// Frame time (in microseconds) of the previous tick, used to compute the frame delta
    last_frame_time: Cell<Option<i64>>,
    /// Handle of the registered tick callback, `None` while the animation is idle
    tick_id: RefCell<Option<relm4::gtk::TickCallbackId>>,
}

impl std::fmt::Debug for ProgressAnimator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgressAnimator")
            .field("playhead", &self.playhead.get())
            .field("shown", &self.shown.get())
            .field("last_frame_time", &self.last_frame_time.get())
            .field("running", &self.tick_id.borrow().is_some())
            .finish()
    }
}

impl ProgressAnimator {
    /// Sets the new target and makes sure the animation is running
    fn update(self: &Rc<Self>, playhead: Playhead, bar: &gtk::DrawingArea) {
        self.playhead.set(playhead);

        if self.tick_id.borrow().is_some() {
            return;
        }

        self.last_frame_time.set(None);

        let this = Rc::clone(self);
        let id = bar.add_tick_callback(move |bar, clock| this.tick(bar, clock));
        *self.tick_id.borrow_mut() = Some(id);
    }

    /// Advances the animation by one frame
    #[allow(
        clippy::cast_precision_loss,
        reason = "Frame deltas are small; f64 has enough precision for smoothing"
    )]
    fn tick(
        &self,
        bar: &gtk::DrawingArea,
        clock: &relm4::gtk::gdk::FrameClock,
    ) -> relm4::gtk::glib::ControlFlow {
        use relm4::gtk::glib::ControlFlow;

        // Time since the previous frame in seconds, taken from the frame clock so it stays
        // correct regardless of the refresh rate. The first frame of a run has no delta.
        let frame_time = clock.frame_time();
        let dt = self
            .last_frame_time
            .replace(Some(frame_time))
            .map_or(0.0, |previous| {
                (frame_time - previous).max(0) as f64 / 1_000_000.0
            });

        let playhead = self.playhead.get();
        let target = playhead.progress();
        let (shown, settled) =
            frame_step(self.shown.get(), target, dt, playhead.status.is_playing());
        self.shown.set(shown);

        // Callbacks run before the frame is painted, so this redraw lands in the current frame
        bar.queue_draw();

        if settled {
            // Returning `Break` removes the callback, only the stored handle has to be cleared
            self.tick_id.borrow_mut().take();
            ControlFlow::Break
        } else {
            ControlFlow::Continue
        }
    }

    /// Draws the moving fill of the bar
    ///
    /// The trough, background, border and rounding come from the widget's CSS, which GTK paints
    /// itself. Only the fill is drawn here, using the widget's CSS `color`, because its moving edge
    /// has to be placed at a fractional pixel position and anti-aliased by cairo (unlike
    /// [`gtk::ProgressBar`], whose fill is allocated in whole pixels).
    ///
    /// The fill is clipped to the rounded content box inside the CSS border, so its left end
    /// follows the trough's shape and its right edge stays straight.
    ///
    /// Note: GTK4 does not expose the CSS `border-radius` to custom drawing code, so the clip uses a
    /// pill radius of half the content height, which matches the usual `border-radius >= height/2`
    /// styling.
    #[allow(
        deprecated,
        reason = "The style context is the only way to read the CSS border width in GTK4"
    )]
    fn draw(
        &self,
        area: &gtk::DrawingArea,
        cr: &relm4::gtk::cairo::Context,
        width: i32,
        height: i32,
    ) {
        use std::f64::consts::{FRAC_PI_2, PI};

        let border = area.style_context().border();
        let inner_x = f64::from(border.left());
        let inner_y = f64::from(border.top());
        let inner_width = (f64::from(width) - inner_x - f64::from(border.right())).max(0.0);
        let inner_height = (f64::from(height) - inner_y - f64::from(border.bottom())).max(0.0);
        if inner_width <= 0.0 || inner_height <= 0.0 {
            return;
        }

        let radius = (inner_height / 2.0).min(inner_width / 2.0);

        let color = area.color();
        let (red, green, blue, alpha) = (
            f64::from(color.red()),
            f64::from(color.green()),
            f64::from(color.blue()),
            f64::from(color.alpha()),
        );

        // Rounded clip, so the fill follows the trough's shape on its left end
        cr.new_sub_path();
        cr.arc(
            inner_x + inner_width - radius,
            inner_y + radius,
            radius,
            -FRAC_PI_2,
            0.0,
        );
        cr.arc(
            inner_x + inner_width - radius,
            inner_y + inner_height - radius,
            radius,
            0.0,
            FRAC_PI_2,
        );
        cr.arc(
            inner_x + radius,
            inner_y + inner_height - radius,
            radius,
            FRAC_PI_2,
            PI,
        );
        cr.arc(
            inner_x + radius,
            inner_y + radius,
            radius,
            PI,
            3.0 * FRAC_PI_2,
        );
        cr.close_path();
        cr.clip();

        cr.set_source_rgba(red, green, blue, alpha);
        cr.rectangle(
            inner_x,
            inner_y,
            inner_width * self.shown.get().clamp(0.0, 1.0),
            inner_height,
        );
        let _ = cr.fill();
    }
}

/// Advances the displayed progress by one frame
///
/// Returns the new displayed fraction and whether the animation has settled.
fn frame_step(shown: f64, target: f64, dt: f64, playing: bool) -> (f64, bool) {
    let backward = target < shown - BACKWARD_SNAP_THRESHOLD;
    let mut shown = if backward {
        // Seek backwards, track change or repeat, don't sweep back across the bar
        target
    } else {
        // Frame-rate independent exponential smoothing:
        // shown += (target - shown) * (1 - e^(-dt / tau))
        (target - shown).mul_add(1.0 - (-dt / SMOOTHING_TIME).exp(), shown)
    };

    // Nothing left to animate once the bar has caught up. While playing, require exact equality
    // so slow progress keeps smoothing; stationary playback still stops ticking. A backward snap
    // reaches equality immediately, but playback continues, so it must keep ticking.
    let settled = if playing {
        !backward && (target - shown).abs() < f64::EPSILON
    } else {
        (target - shown).abs() < SETTLE_EPSILON
    };
    if settled {
        shown = target;
    }
    (shown, settled)
}

/// Get [`common::config::bar::date_time_default`] as an [`OwnedFormatItem`]
fn default_format_description() -> OwnedFormatItem {
    format_description::parse_owned::<2>(&common::config::bar::date_time_default())
        .expect("Parsing default format description should never fail.")
}

/// Get [`common::config::bar::date_time_playing_default`] as an [`OwnedFormatItem`]
fn default_playing_format_description() -> OwnedFormatItem {
    format_description::parse_owned::<2>(&common::config::bar::date_time_playing_default())
        .expect("Parsing default format description should never fail.")
}

#[cfg(test)]
mod tests {
    use super::{PlaybackStatus, Playhead, SMOOTHING_TIME, frame_step};

    #[test]
    fn local_position_advances_by_rate_only_while_playing() {
        let playhead = Playhead {
            position: 10.0,
            rate: 2.0,
            status: PlaybackStatus::Playing,
            ..Default::default()
        };
        assert!((playhead.position_at(2.0) - 14.0).abs() < f64::EPSILON);

        let playhead = Playhead {
            status: PlaybackStatus::Paused,
            ..playhead
        };
        assert!((playhead.position_at(2.0) - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn progress_is_zero_without_length() {
        let playhead = Playhead {
            position: 10.0,
            ..Default::default()
        };
        assert!(playhead.progress().abs() < f64::EPSILON);
    }

    #[test]
    fn backward_snap_keeps_ticking_while_playing() {
        let (shown, settled) = frame_step(0.8, 0.1, 1.0 / 60.0, true);

        assert!((shown - 0.1).abs() < f64::EPSILON);
        assert!(!settled);
    }

    #[test]
    fn forward_progress_smooths_without_settling_while_playing() {
        let (shown, settled) = frame_step(0.2, 0.4, SMOOTHING_TIME, true);

        assert!(shown > 0.2 && shown < 0.4);
        assert!(!settled);
    }

    #[test]
    fn paused_bar_settles_once_close_to_target() {
        let (shown, settled) = frame_step(0.5, 0.500_001, 1.0 / 60.0, false);

        assert!((shown - 0.500_001).abs() < f64::EPSILON);
        assert!(settled);
    }

    #[test]
    fn stationary_playback_settles() {
        let (shown, settled) = frame_step(0.0, 0.0, 1.0 / 60.0, true);

        assert!(shown.abs() < f64::EPSILON);
        assert!(settled);
    }
}
