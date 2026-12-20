//! Desktop notifications through `org.freedesktop.Notifications` on the session bus (any
//! freedesktop-compliant desktop: GNOME, KDE, sway with mako, …). Falls back to the log when
//! no notification daemon answers, so a message is never lost silently.

use std::collections::HashMap;

use tapelib_ports::{LogNotifier, Notifier};
use zbus::blocking::Connection;
use zbus::zvariant::Value;

#[derive(Debug)]
pub struct Desktop {
    bus: Option<Connection>,
}

impl Desktop {
    /// Connects to the session bus (absent outside a desktop session: log only).
    #[must_use]
    pub fn session() -> Self {
        Self {
            bus: Connection::session().ok(),
        }
    }

    /// A specific bus (tests, or a session bus found another way).
    pub fn at(address: &str) -> zbus::Result<Self> {
        Ok(Self {
            bus: Some(zbus::blocking::connection::Builder::address(address)?.build()?),
        })
    }

    /// Sends one notification; `urgent` maps to the critical urgency (stays until dismissed).
    pub fn send(&self, title: &str, body: &str, urgent: bool) -> zbus::Result<u32> {
        let bus = self
            .bus
            .as_ref()
            .ok_or_else(|| zbus::Error::Failure("no session bus".into()))?;
        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
        hints.insert("urgency", Value::U8(if urgent { 2 } else { 1 }));
        hints.insert("desktop-entry", Value::from("tapelib"));
        let r = bus.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "tapelib",
                0u32,
                "drive-harddisk",
                title,
                body,
                Vec::<&str>::new(),
                hints,
                if urgent { 0i32 } else { -1i32 },
            ),
        )?;
        r.body().deserialize()
    }
}

impl Notifier for Desktop {
    fn notify(&self, title: &str, body: &str) {
        if self.send(title, body, false).is_err() {
            LogNotifier.notify(title, body);
        }
    }
}
