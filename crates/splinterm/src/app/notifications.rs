//! Bounded, rate-limited, unfocused-only desktop notifications via D-Bus
//! (`org.freedesktop.Notifications`).

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use splinterm::endpoint::EndpointId;
use splinterm_core::SplintId;
use splinterm_protocol::{TerminalNotification, sanitize_terminal_notification};
use tokio::sync::mpsc;

/// Maximum notifications dispatched in one rolling window.
const MAX_NOTIFICATIONS_PER_WINDOW: usize = 5;
/// Rolling window length for global notification rate limiting.
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(10);
/// Minimum interval between notifications from the same Splint.
const PER_SPLINT_COOLDOWN: Duration = Duration::from_secs(1);
/// Bounded pending delivery queue so noisy programs can never back up memory.
const NOTIFICATION_QUEUE_CAPACITY: usize = 8;
/// Default desktop notification expiry in milliseconds.
const DEFAULT_EXPIRE_TIMEOUT_MS: i32 = 5_000;

/// Sanitized, origin-tagged payload ready for D-Bus delivery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) struct DesktopNotificationPayload {
    pub(in crate::app) summary: String,
    pub(in crate::app) body: String,
}

/// Pure rate-limiter and origin-formatting gate for desktop notifications.
#[derive(Debug)]
pub(in crate::app) struct NotificationGate {
    recent_global: VecDeque<Instant>,
    last_by_splint: HashMap<SplintId, Instant>,
}

impl Default for NotificationGate {
    fn default() -> Self {
        Self {
            recent_global: VecDeque::with_capacity(MAX_NOTIFICATIONS_PER_WINDOW),
            last_by_splint: HashMap::new(),
        }
    }
}

impl NotificationGate {
    /// Evaluates focus, sanitization, origin tagging, and rate limits for one
    /// incoming terminal notification. Returns `None` when suppressed.
    pub(in crate::app) fn accept(
        &mut self,
        now: Instant,
        window_focused: bool,
        endpoint: &EndpointId,
        splint_id: SplintId,
        notification: &TerminalNotification,
    ) -> Option<DesktopNotificationPayload> {
        if window_focused {
            return None;
        }
        let sanitized = sanitize_terminal_notification(&notification.title, &notification.body)?;
        if self
            .last_by_splint
            .get(&splint_id)
            .is_some_and(|last| now.saturating_duration_since(*last) < PER_SPLINT_COOLDOWN)
        {
            return None;
        }
        while self
            .recent_global
            .front()
            .is_some_and(|oldest| now.saturating_duration_since(*oldest) >= RATE_LIMIT_WINDOW)
        {
            self.recent_global.pop_front();
        }
        if self.recent_global.len() >= MAX_NOTIFICATIONS_PER_WINDOW {
            return None;
        }
        self.recent_global.push_back(now);
        self.last_by_splint.insert(splint_id, now);
        // Keep the per-Splint map bounded if many panes come and go.
        if self.last_by_splint.len() > 256 {
            self.last_by_splint
                .retain(|_, last| now.saturating_duration_since(*last) < RATE_LIMIT_WINDOW);
        }
        Some(format_payload(endpoint, &sanitized))
    }
}

fn format_payload(
    endpoint: &EndpointId,
    sanitized: &TerminalNotification,
) -> DesktopNotificationPayload {
    let base_title = if sanitized.title.is_empty() {
        "Splinterm"
    } else {
        sanitized.title.as_str()
    };
    // Unforgeable origin prefix for remote endpoints so a remote program can
    // never impersonate a local desktop notification.
    let summary = match endpoint {
        EndpointId::Local => base_title.to_owned(),
        EndpointId::Remote(profile) => format!("[Remote: {profile}] {base_title}"),
    };
    DesktopNotificationPayload {
        summary,
        body: sanitized.body.clone(),
    }
}

/// Shared, non-blocking handle that delivers unfocused terminal notifications
/// to `org.freedesktop.Notifications` over the session D-Bus.
#[derive(Clone, Debug)]
pub(in crate::app) struct DesktopNotificationHub {
    window_focused: Arc<AtomicBool>,
    gate: Arc<Mutex<NotificationGate>>,
    sender: mpsc::Sender<DesktopNotificationPayload>,
}

impl DesktopNotificationHub {
    /// Spawns the bounded D-Bus notification dispatcher for one Window.
    #[must_use]
    pub(in crate::app) fn spawn(window_focused: Arc<AtomicBool>) -> Self {
        let (sender, mut receiver) =
            mpsc::channel::<DesktopNotificationPayload>(NOTIFICATION_QUEUE_CAPACITY);
        let focused = Arc::clone(&window_focused);
        tokio::spawn(async move {
            let mut connection: Option<zbus::Connection> = None;
            while let Some(payload) = receiver.recv().await {
                if connection.is_none() {
                    connection = zbus::Connection::session().await.ok();
                }
                let Some(dbus) = connection.as_ref() else {
                    continue;
                };
                // A queued message may have waited on session bus activation.
                if focused.load(Ordering::Acquire) {
                    continue;
                }
                if send_freedesktop_notification(dbus, &payload).await.is_err() {
                    // Drop broken session handle; next notification may retry once.
                    connection = None;
                }
            }
        });
        Self {
            window_focused,
            gate: Arc::new(Mutex::new(NotificationGate::default())),
            sender,
        }
    }

    /// Offers a terminal notification for unfocused desktop delivery.
    /// Drops silently when focused, invalid, rate-limited, or queue is full.
    pub(in crate::app) fn notify(
        &self,
        endpoint: &EndpointId,
        splint_id: SplintId,
        notification: &TerminalNotification,
    ) {
        let focused = self.window_focused.load(Ordering::Acquire);
        let payload = {
            let mut gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
            gate.accept(Instant::now(), focused, endpoint, splint_id, notification)
        };
        if let Some(payload) = payload {
            let _ = self.sender.try_send(payload);
        }
    }
}

async fn send_freedesktop_notification(
    connection: &zbus::Connection,
    payload: &DesktopNotificationPayload,
) -> zbus::Result<u32> {
    let proxy = zbus::Proxy::new(
        connection,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .await?;
    let actions: Vec<&str> = Vec::new();
    let hints: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
    proxy
        .call(
            "Notify",
            &(
                "Splinterm",
                0_u32,
                "",
                payload.summary.as_str(),
                payload.body.as_str(),
                actions,
                hints,
                DEFAULT_EXPIRE_TIMEOUT_MS,
            ),
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notif(title: Option<&str>, body: &str) -> TerminalNotification {
        TerminalNotification {
            title: title.unwrap_or_default().to_owned(),
            body: body.to_owned(),
        }
    }

    #[test]
    fn initial_and_added_panes_share_window_focus_and_one_sender() {
        let window_focused = Arc::new(AtomicBool::new(true));
        let (sender, mut receiver) = mpsc::channel(4);
        let initial = DesktopNotificationHub {
            window_focused: Arc::clone(&window_focused),
            gate: Arc::new(Mutex::new(NotificationGate::default())),
            sender,
        };
        let added = initial.clone();
        let local = SplintId::new();
        let remote = SplintId::new();
        let endpoint = EndpointId::remote("build").unwrap();
        let post = || {
            initial.notify(&EndpointId::Local, local, &notif(None, "initial"));
            added.notify(&endpoint, remote, &notif(None, "added"));
        };
        post();
        assert!(receiver.try_recv().is_err());
        window_focused.store(false, Ordering::Release);
        post();
        assert_eq!(receiver.try_recv().unwrap().body, "initial");
        let forwarded = receiver.try_recv().unwrap();
        assert_eq!(forwarded.body, "added");
        assert!(forwarded.summary.contains("build"));
        window_focused.store(true, Ordering::Release);
        added.notify(&endpoint, SplintId::new(), &notif(None, "focused"));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn suppresses_when_focused_and_prefixes_remote_origin() {
        let mut gate = NotificationGate::default();
        let splint = SplintId::new();
        let now = Instant::now();
        let item = notif(Some("Build done"), "All tests passed");

        // Suppressed while focused.
        assert_eq!(
            gate.accept(now, true, &EndpointId::Local, splint, &item),
            None
        );

        // Local unfocused passes without remote prefix.
        let local = gate
            .accept(now, false, &EndpointId::Local, splint, &item)
            .expect("local notification accepted");
        assert_eq!(local.summary, "Build done");
        assert_eq!(local.body, "All tests passed");

        // Remote unfocused carries unforgeable profile prefix.
        let remote_ep = EndpointId::remote("wintermute").unwrap();
        let remote = gate
            .accept(
                now + Duration::from_secs(2),
                false,
                &remote_ep,
                splint,
                &notif(Some("Alert\u{202e}\x07"), "Done\x1b[31m"),
            )
            .expect("remote notification accepted");
        assert_eq!(remote.summary, "[Remote: wintermute] Alert");
        assert!(!remote.summary.contains('\u{202e}'));
        assert!(!remote.body.contains('\x1b'));
    }

    #[test]
    fn enforces_per_splint_cooldown_and_global_window_cap() {
        let mut gate = NotificationGate::default();
        let now = Instant::now();
        let splint_a = SplintId::new();
        let item = notif(None, "ping");

        assert!(
            gate.accept(now, false, &EndpointId::Local, splint_a, &item)
                .is_some()
        );
        // Same splint inside cooldown is dropped.
        assert!(
            gate.accept(
                now + Duration::from_millis(200),
                false,
                &EndpointId::Local,
                splint_a,
                &item,
            )
            .is_none()
        );
        // Distinct splints fill up to MAX_NOTIFICATIONS_PER_WINDOW.
        for _ in 1..MAX_NOTIFICATIONS_PER_WINDOW {
            assert!(
                gate.accept(now, false, &EndpointId::Local, SplintId::new(), &item)
                    .is_some()
            );
        }
        // One more in the same window is rejected.
        assert!(
            gate.accept(now, false, &EndpointId::Local, SplintId::new(), &item)
                .is_none()
        );
        // After the rolling window elapses, delivery resumes.
        assert!(
            gate.accept(
                now + RATE_LIMIT_WINDOW + Duration::from_millis(1),
                false,
                &EndpointId::Local,
                splint_a,
                &item,
            )
            .is_some()
        );
    }
}
