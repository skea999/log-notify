//! Notification backends: dry-run stdout and zbus D-Bus.

use std::collections::HashMap;
use std::time::Duration;

use zbus::Variant;

use super::types::{NotificationEvent, Notifier, NotifyError};
use super::util::{notification_text, one_line};

/// Timeout for one zbus method call.
const METHOD_TIMEOUT: Duration = Duration::from_secs(5);

/// Dry-run notifier: print one stable event line, never touch D-Bus.
#[derive(Debug, Default)]
pub struct DryRunNotifier;

impl Notifier for DryRunNotifier {
    fn notify(&mut self, event: &NotificationEvent, _replaces_id: u32) -> Result<u32, NotifyError> {
        println!(
            "[{}] {}: {}",
            one_line(&event.source_path.to_string_lossy()),
            one_line(&event.summary),
            one_line(&event.body)
        );
        Ok(0)
    }
}

/// zbus 6.6 notification backend.
#[derive(Debug, Default)]
pub struct ZbusNotifier {
    connection: Option<zbus::Connection>,
}

impl Notifier for ZbusNotifier {
    fn notify(&mut self, event: &NotificationEvent, replaces_id: u32) -> Result<u32, NotifyError> {
        if self.connection.is_none() {
            self.connection = Some(connect()?);
        }
        let Some(connection) = self.connection.as_ref() else {
            return Err(NotifyError::NoService("session bus unavailable".to_owned()));
        };
        let result = send(connection, event, replaces_id);
        if result.is_err() {
            self.connection = None;
        }
        result
    }
}

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Variant<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
}

fn connect() -> Result<zbus::Connection, NotifyError> {
    zbus::block_on(async {
        zbus::connection::Builder::session()
            .method_timeout(METHOD_TIMEOUT)
            .build()
            .await
    })
    .map_err(|error| NotifyError::NoService(error.to_string()))
}

fn send(
    connection: &zbus::Connection,
    event: &NotificationEvent,
    replaces_id: u32,
) -> Result<u32, NotifyError> {
    let proxy =
        zbus::block_on(NotificationsProxy::new(connection)).map_err(|error| classify(&error))?;
    let mut hints = HashMap::new();
    hints.insert("urgency", Variant::U8(event.urgency.hint()));
    let summary = notification_text(&event.summary);
    let body = notification_text(&event.body);
    zbus::block_on(proxy.notify(
        "log-notify",
        replaces_id,
        "",
        &summary,
        &body,
        &[],
        hints,
        event.urgency.expire_timeout(),
    ))
    .map_err(|error| classify(&error))
}

fn classify(error: &zbus::Error) -> NotifyError {
    if let zbus::Error::FDO(fdo) = error
        && matches!(
            fdo.as_ref(),
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)
        )
    {
        return NotifyError::NoService(error.to_string());
    }
    NotifyError::Transient(error.to_string())
}
