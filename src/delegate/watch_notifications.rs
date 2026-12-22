use serde::Serialize;

#[cfg(windows)]
#[path = "watch_notifications_windows.rs"]
mod platform;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum DesktopNotification {
    #[cfg(not(windows))]
    Unsupported,
    #[cfg(windows)]
    PackageRequired,
    #[cfg(windows)]
    PermissionRequired,
    #[cfg(windows)]
    PermissionDenied,
    #[cfg(windows)]
    Unavailable,
    #[cfg(windows)]
    None,
    #[cfg(windows)]
    Unlinked,
    #[cfg(windows)]
    Matched {
        id: u32,
        application: String,
        #[serde(serialize_with = "serialize_timestamp")]
        received_at: jiff::Timestamp,
        title: String,
        body: String,
        origin: NotificationOrigin,
    },
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NotificationOrigin {
    SiteAttribution,
    TitleAndTaskMarker,
}

#[cfg(windows)]
fn serialize_timestamp<S: serde::Serializer>(
    timestamp: &jiff::Timestamp,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(timestamp)
}

impl DesktopNotification {
    pub(super) fn matched(&self) -> bool {
        #[cfg(windows)]
        return matches!(self, Self::Matched { .. });
        #[cfg(not(windows))]
        false
    }

    pub(super) fn awaiting_match(&self) -> bool {
        #[cfg(windows)]
        return matches!(self, Self::None | Self::Unlinked);
        #[cfg(not(windows))]
        false
    }
}

pub(super) async fn desktop_notification(
    result_marker: Option<String>,
    created_at: Option<jiff::Timestamp>,
) -> DesktopNotification {
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(move || platform::read(result_marker.as_deref(), created_at))
            .await
            .unwrap_or(DesktopNotification::Unavailable)
    }
    #[cfg(not(windows))]
    {
        let _ = (result_marker, created_at);
        DesktopNotification::Unsupported
    }
}

pub async fn request_desktop_notification_access() -> i32 {
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(platform::request_access)
            .await
            .unwrap_or(1)
    }
    #[cfg(not(windows))]
    {
        eprintln!("gemlatch task notification-access: only available on Windows");
        1
    }
}

#[cfg(any(windows, test))]
fn from_gemini(attribution: &str) -> bool {
    matches!(
        attribution.trim().to_ascii_lowercase().as_str(),
        "gemini.google.com" | "https://gemini.google.com" | "https://gemini.google.com/"
    )
}

#[cfg(any(windows, test))]
fn matches_task(body: &str, marker: Option<&str>) -> bool {
    marker.is_some_and(|marker| body.trim_start().starts_with(marker))
}

#[cfg(any(windows, test))]
fn notification_origin(
    gemini_attribution: Option<bool>,
    title: &str,
    task_matches: bool,
) -> Option<NotificationOrigin> {
    match gemini_attribution {
        Some(true) => Some(NotificationOrigin::SiteAttribution),
        // Windows can omit site attribution from the notification snapshot.
        None if title == "Gemini" && task_matches => Some(NotificationOrigin::TitleAndTaskMarker),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_exact_origin_and_the_result_marker_at_the_start() {
        assert!(from_gemini("gemini.google.com"));
        assert!(from_gemini("https://gemini.google.com/"));
        for other in [
            "example.com",
            "gemini.google.com.example.com",
            "http://gemini.google.com",
        ] {
            assert!(!from_gemini(other));
        }
        let marker = "[[[GL_RESULT_a8db62fb13083c5c]]]";
        assert!(matches_task(
            &format!(" {marker} review complete"),
            Some(marker)
        ));
        assert!(!matches_task(
            "[[[GL_RESULT_a8db62fb13083c5d]]] review complete",
            Some(marker)
        ));
        assert!(!matches_task(
            &format!("Copy this marker {marker}"),
            Some(marker)
        ));
        assert!(!matches_task(marker, None));
    }

    #[test]
    fn absent_attribution_requires_the_exact_title_and_task_match() {
        use NotificationOrigin::{SiteAttribution, TitleAndTaskMarker};

        assert_eq!(
            notification_origin(None, "Gemini", true),
            Some(TitleAndTaskMarker)
        );
        assert_eq!(notification_origin(None, "Gemini", false), None);
        assert_eq!(notification_origin(None, "Gemini update", true), None);
        assert_eq!(notification_origin(Some(false), "Gemini", true), None);
        assert_eq!(
            notification_origin(Some(true), "Gemini", false),
            Some(SiteAttribution)
        );
    }
}
