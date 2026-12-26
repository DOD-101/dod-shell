//! Common functionality shared among all components of the shell
use std::{io::Write, path::PathBuf, sync::LazyLock};

use env_logger::fmt::style::{AnsiColor, Style};

pub mod config;
pub mod css;
pub mod err;
pub mod types;
pub mod updates;

pub use config::{Config, layouts::Layouts};

#[doc(hidden)]
pub mod __private {
    pub use futures_util;
    pub use paste;
}

/// The path to the config dir
///
/// Changes depending on weather the build is for release or debug.
pub static CONFIG_PATH: LazyLock<PathBuf> = LazyLock::new(|| {
    cfg_select! {
        debug_assertions => {
            PathBuf::from("test")
        }
        _ => {
            dirs::config_dir()
                .expect("Failed to get config dir.")
                .join("dod-shell")
        }
    }
});

/// Calls [`function@logger`] with `CARGO_PKG_NAME`
#[macro_export]
macro_rules! logger {
    () => {
        $crate::logger(env!("CARGO_PKG_NAME"));
    };
}

/// Macro used to simplify updating a [`types::PollValue`] with a [`types::Updater`]
#[macro_export]
macro_rules! update {
    ($updater:ident, $iface:ty, $({ $poll:ident, $calc:expr$(,)? }),+  ) => {
        $(

        if $poll.update($calc) {
            let owned_val = $poll.value().to_owned();
            $updater.add_callback(Box::new(
                move |deref: &mut zbus::object_server::InterfaceDerefMut<'_, $iface>,
                      signal_emitter: &zbus::object_server::SignalEmitter<'_>| {
                    deref.$poll = owned_val;

                    paste::paste! {
                        Some(Box::new(|deref, emitter| Box::pin(deref.[<$poll _changed>](emitter))))
                    }
                },
            ));
        }

        )+
    };
}

/// Listens to multiple D-Bus property change streams in one `select!` loop.
/// ```rust,ignore
/// multiplex! {
///     system.cpu(change) => update_cpu(change.get().await?),
///     config.css(change) => set_css(&change.get().await?),
/// }
/// ```
#[macro_export]
macro_rules! multiplex {
    // Changes only: `proxy.property(change) => handler`
    ($($proxy:ident . $method:ident ($change:ident) => $body:expr),+ $(,)?) => {{
        use $crate::__private::futures_util::StreamExt as _;
        $crate::__private::paste::paste! {
            $(
                let mut [<$proxy _ $method _stream>] =
                    $proxy.[<receive_ $method _changed>]().await.fuse();
            )+
            loop {
                $crate::__private::futures_util::select! {
                    $(
                        $change = [<$proxy _ $method _stream>].select_next_some() => $body,
                    )+
                }
            }
        }
    }};
}

/// Init the logger for a crate
///
/// Used to ensure consistent formatting across the project
///
/// Do not use this function directly use [`macro@logger`].
pub fn logger(target: &'static str) {
    env_logger::Builder::new()
        .filter_level(if cfg!(debug_assertions) {
            log::LevelFilter::Trace
        } else {
            log::LevelFilter::Info
        })
        .parse_env("DOD_SHELL_LOG")
        .default_format()
        .format(move |formatter, record| {
            let time = formatter.timestamp();
            let level = record.level();

            let style = Style::new().fg_color(match level {
                log::Level::Error => Some(AnsiColor::Red.into()),
                log::Level::Warn => Some(AnsiColor::Yellow.into()),
                log::Level::Info => Some(AnsiColor::Cyan.into()),
                log::Level::Debug | log::Level::Trace => None,
            });

            writeln!(
                formatter,
                "{time} [{target}] {style}{level}{style:#} {}",
                record.args()
            )
        })
        .write_style(env_logger::WriteStyle::Always)
        .init();
}
