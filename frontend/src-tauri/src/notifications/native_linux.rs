//! Linux desktop notifications with action buttons.
//!
//! `tauri-plugin-notification` cannot attach actions on Linux, so the meeting
//! consent prompt is raised directly over the freedesktop notification D-Bus
//! API via `notify-rust` (already a transitive dependency of the plugin).
//!
//! ## How it connects
//! - `meeting_detected_notification()` builds the prompt; the
//!   `show_meeting_detected_notification` command sends it through the
//!   `NotificationManager`, so consent/DND settings gate it like any other.
//! - `SystemNotificationHandler::show_notification` routes notifications that
//!   carry the start action here and falls back to the plugin (no buttons) if
//!   the notification server is unreachable.
//! - Only the explicit **Start recording** action starts anything. It emits
//!   `start-recording-from-notification` with the prompt's id (see
//!   `StartRecordingFromNotification`), the same start path as the Windows
//!   toast and the in-app toast. **Skip**, a body click, expiry or dismissal
//!   do nothing.

use crate::notifications::types::{Notification, NotificationAction, NotificationActionType, NotificationType};

/// Action id of the button that starts a recording.
pub const START_RECORDING_ACTION: &str = "start_recording";
/// Action id of the button that dismisses the prompt.
pub const SKIP_ACTION: &str = "skip";

/// The consent prompt for a detected meeting: "<App> meeting detected" /
/// "Transcribe this meeting?" with Start recording and Skip buttons.
pub fn meeting_detected_notification(app: &str, prompt_id: Option<String>) -> Notification {
    let button = |id: &str, title: &str| NotificationAction {
        id: id.to_string(),
        title: title.to_string(),
        action_type: NotificationActionType::Button,
    };
    // Test type: shown whenever notifications are allowed at all, like the
    // plain prompt this replaces.
    Notification::new(format!("{app} meeting detected"), "Transcribe this meeting?", NotificationType::Test)
        .add_action(button(START_RECORDING_ACTION, "Start recording"))
        .add_action(button(SKIP_ACTION, "Skip"))
        .with_prompt_id(prompt_id)
}

/// Whether an invoked action id means the user agreed to record.
pub fn is_start_action(action: &str) -> bool {
    action == START_RECORDING_ACTION
}

/// Whether a notification should be raised here (it has a start action).
pub fn wants_actions(notification: &Notification) -> bool {
    notification.actions.iter().any(|a| a.id == START_RECORDING_ACTION)
}

/// Raise `notification` with its action buttons. The D-Bus call is made
/// synchronously so a missing notification server is reported to the caller;
/// waiting for the user's choice happens on a dedicated thread, which ends
/// when the notification is acted on, dismissed or expires.
pub fn show_with_actions<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    notification: &Notification,
) -> Result<(), String> {
    let mut native = notify_rust::Notification::new();
    native
        .appname(&app.package_info().name)
        .summary(&notification.title)
        .body(&notification.body)
        .auto_icon();
    for action in &notification.actions {
        native.action(&action.id, &action.title);
    }
    let handle = native.show().map_err(|e| format!("desktop notification failed: {e}"))?;

    let app = app.clone();
    let payload = notification.start_recording_payload();
    std::thread::Builder::new()
        .name("meeting-prompt-notification".into())
        .spawn(move || {
            handle.wait_for_action(|action| {
                if !is_start_action(action) {
                    log::info!("Meeting prompt closed without starting ({action})");
                    return;
                }
                log::info!("Meeting prompt: Start recording pressed");
                use tauri::{Emitter, Manager};
                // Bring the app forward, then ask the frontend to start.
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.unminimize();
                    let _ = win.show();
                    let _ = win.set_focus();
                }
                // Names the prompt, so the start is for the call it was shown for.
                let _ = app.emit("start-recording-from-notification", payload);
            });
        })
        .map(|_| ())
        // Already shown: report Ok so the caller does not show a duplicate.
        .or_else(|e| {
            log::warn!("Meeting prompt shown but its buttons will not respond: {e}");
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meeting_prompt_asks_to_transcribe_with_start_and_skip() {
        let n = meeting_detected_notification("Zoom", None);
        assert_eq!(n.title, "Zoom meeting detected");
        assert_eq!(n.body, "Transcribe this meeting?");
        let actions: Vec<(&str, &str)> =
            n.actions.iter().map(|a| (a.id.as_str(), a.title.as_str())).collect();
        assert_eq!(actions, vec![(START_RECORDING_ACTION, "Start recording"), (SKIP_ACTION, "Skip")]);
    }

    #[test]
    fn start_action_names_the_prompt_it_was_shown_for() {
        let zoom = meeting_detected_notification("Zoom", Some("prompt-zoom".to_string()));
        let teams = meeting_detected_notification("Microsoft Teams", Some("prompt-teams".to_string()));
        assert_eq!(
            serde_json::to_value(zoom.start_recording_payload()).unwrap(),
            serde_json::json!({ "prompt_id": "prompt-zoom" })
        );
        assert_eq!(
            serde_json::to_value(teams.start_recording_payload()).unwrap(),
            serde_json::json!({ "prompt_id": "prompt-teams" })
        );
    }

    #[test]
    fn a_notification_that_is_no_prompt_names_none() {
        let plain = Notification::new("Recording saved", "", NotificationType::Test);
        assert_eq!(
            serde_json::to_value(plain.start_recording_payload()).unwrap(),
            serde_json::json!({ "prompt_id": null })
        );
    }

    #[test]
    fn only_the_start_button_starts_a_recording() {
        assert!(is_start_action(START_RECORDING_ACTION));
        // Skip, body click ("default"), dismissal/expiry ("__closed") and
        // unknown ids must never start capture.
        for action in [SKIP_ACTION, "default", "__closed", "", "Start recording"] {
            assert!(!is_start_action(action), "{action:?}");
        }
    }
}
