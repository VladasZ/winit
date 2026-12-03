//! The light or dark preference of the desktop.
//!
//! GNOME, KDE and other desktops serve it as `color-scheme` in the `org.freedesktop.appearance`
//! namespace of the settings of the XDG desktop portal, over D-Bus. Firefox, GTK and Qt read it
//! there too.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

use crate::window::Theme;

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.portal.Settings";
const NAMESPACE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";

const UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const NOT_FOUND: &str = "org.freedesktop.portal.Error.NotFound";

/// How long a new event loop waits for the first answer of the portal. Within it the first window
/// opens with the right theme. A later answer still comes, as a `ThemeChanged` event.
const FIRST_ANSWER_WAIT: Duration = Duration::from_millis(200);

const NO_PREFERENCE: u8 = 0;
const DARK: u8 = 1;
const LIGHT: u8 = 2;

static PREFERENCE: AtomicU8 = AtomicU8::new(NO_PREFERENCE);

/// The theme the desktop prefers. `None` when it has no preference or no portal answered.
pub fn system_theme() -> Option<Theme> {
    match PREFERENCE.load(Ordering::Relaxed) {
        DARK => Some(Theme::Dark),
        LIGHT => Some(Theme::Light),
        _ => None,
    }
}

/// Follows the preference of the desktop on a thread of its own.
///
/// `changed` runs on that thread after every change, and after a first answer that came later
/// than [`FIRST_ANSWER_WAIT`].
pub fn watch(changed: impl Fn() + Send + 'static) {
    let (answered, first_answer) = mpsc::channel();
    let spawned = thread::Builder::new().name("winit-system-theme".into()).spawn(move || {
        if let Err(error) = follow(&answered, &changed) {
            tracing::debug!("no system theme from the desktop portal: {error}");
        }
    });
    if let Err(error) = spawned {
        tracing::warn!("failed to start the system theme thread: {error}");
        return;
    }
    if let Err(RecvTimeoutError::Timeout) = first_answer.recv_timeout(FIRST_ANSWER_WAIT) {
        tracing::debug!("the desktop portal did not answer within {FIRST_ANSWER_WAIT:?}");
    }
}

fn follow(answered: &Sender<()>, changed: &impl Fn()) -> zbus::Result<()> {
    let connection = Connection::session()?;
    let portal = Proxy::new(&connection, DESTINATION, PATH, INTERFACE)?;
    // Listening starts before the first read, so a change in between is not lost.
    let changes = portal.receive_signal_with_args("SettingChanged", &[(0, NAMESPACE), (1, KEY)])?;
    let first_changed = store(read(&portal)?);
    // Nobody waits any more when the first answer came late, so that answer is a change.
    if answered.send(()).is_err() && first_changed {
        changed();
    }
    for message in changes {
        let (_, _, value): (String, String, OwnedValue) = message.body().deserialize()?;
        if store(color_scheme(&value)) {
            changed();
        }
    }
    Ok(())
}

/// Reads `color-scheme`. `ReadOne` came with version 2 of the interface, `Read` of version 1
/// wraps the value in 1 more variant.
fn read(portal: &Proxy<'_>) -> zbus::Result<Option<u32>> {
    let value: zbus::Result<OwnedValue> = match portal.call("ReadOne", &(NAMESPACE, KEY)) {
        Err(zbus::Error::MethodError(name, ..)) if name.as_str() == UNKNOWN_METHOD => {
            portal.call("Read", &(NAMESPACE, KEY))
        },
        result => result,
    };
    match value {
        Ok(value) => Ok(color_scheme(&value)),
        // A portal with no backend that serves the setting.
        Err(zbus::Error::MethodError(name, ..)) if name.as_str() == NOT_FOUND => Ok(None),
        Err(error) => Err(error),
    }
}

fn color_scheme(value: &Value<'_>) -> Option<u32> {
    match value {
        Value::U32(scheme) => Some(*scheme),
        Value::Value(inner) => color_scheme(inner),
        _ => None,
    }
}

/// Keeps `scheme` as the preference and says whether it changed.
fn store(scheme: Option<u32>) -> bool {
    let preference = match scheme {
        Some(1) => DARK,
        Some(2) => LIGHT,
        _ => NO_PREFERENCE,
    };
    PREFERENCE.swap(preference, Ordering::Relaxed) != preference
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use zbus::blocking::connection;
    use zbus::interface;
    use zbus::zvariant::Value;

    use super::{color_scheme, system_theme, watch, DESTINATION, INTERFACE, KEY, NAMESPACE, PATH};
    use crate::window::Theme;

    #[test]
    fn reads_the_value_and_the_wrapped_value_of_version_1() {
        assert_eq!(color_scheme(&Value::U32(1)), Some(1));
        assert_eq!(color_scheme(&Value::Value(Box::new(Value::U32(2)))), Some(2));
        assert_eq!(color_scheme(&Value::from("dark")), None);
    }

    struct Portal;

    #[interface(name = "org.freedesktop.portal.Settings")]
    impl Portal {
        fn read_one(&self, namespace: &str, key: &str) -> Value<'static> {
            if (namespace, key) == (NAMESPACE, KEY) {
                Value::U32(1)
            } else {
                Value::U32(0)
            }
        }
    }

    fn wait_for(theme: Theme) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while system_theme() != Some(theme) {
            assert!(Instant::now() < deadline, "the system theme never became {theme:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "needs a D-Bus session bus, run it under dbus-run-session"]
    fn follows_the_portal() {
        let portal = connection::Builder::session()
            .unwrap()
            .name(DESTINATION)
            .unwrap()
            .serve_at(PATH, Portal)
            .unwrap()
            .build()
            .unwrap();
        let (changed, changes) = mpsc::channel();
        watch(move || changed.send(()).unwrap());
        wait_for(Theme::Dark);
        while changes.try_recv().is_ok() {}

        portal
            .emit_signal(
                None::<&str>,
                PATH,
                INTERFACE,
                "SettingChanged",
                &(NAMESPACE, KEY, Value::U32(2)),
            )
            .unwrap();
        changes.recv_timeout(Duration::from_secs(5)).unwrap();
        wait_for(Theme::Light);
    }
}
