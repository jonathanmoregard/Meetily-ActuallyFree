//! Linux desktop notifications with action buttons.
//!
//! `tauri-plugin-notification` cannot attach actions on Linux, so the meeting
//! prompt is raised directly over the freedesktop notification D-Bus API via
//! `notify-rust` (already a dependency of the plugin).
//!
//! - `SystemNotificationHandler::show_notification` routes notifications that
//!   offer Start recording here, after the usual consent/DND checks, and falls
//!   back to the plugin (no buttons) if no notification server answers.
//! - Only the explicit **Start recording** action starts anything. It emits
//!   `start-recording-from-notification`, the same start path as the Windows
//!   toast and the in-app prompt. **Skip**, a body click, expiry or dismissal
//!   do nothing.

use crate::notifications::types::{Notification, START_RECORDING_ACTION};

/// Whether an invoked action id means the user agreed to record.
pub fn is_start_action(action: &str) -> bool {
    action == START_RECORDING_ACTION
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
                let _ = app.emit("start-recording-from-notification", ());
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
    use crate::notifications::types::{SKIP_ACTION, START_RECORDING_ACTION};

    #[test]
    fn only_the_start_button_starts_a_recording() {
        assert!(is_start_action(START_RECORDING_ACTION));
        // Skip, a body click ("default"), dismissal or expiry ("__closed")
        // and unknown ids must never start capture.
        for action in [SKIP_ACTION, "default", "__closed", "", "Start recording"] {
            assert!(!is_start_action(action), "{action:?}");
        }
    }
}
