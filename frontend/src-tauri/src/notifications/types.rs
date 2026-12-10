use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub id: Option<String>,
    pub title: String,
    pub body: String,
    pub notification_type: NotificationType,
    pub priority: NotificationPriority,
    pub timeout: NotificationTimeout,
    pub icon: Option<String>,
    pub sound: bool,
    pub actions: Vec<NotificationAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NotificationType {
    RecordingStarted,
    RecordingStopped,
    RecordingPaused,
    RecordingResumed,
    TranscriptionComplete,
    MeetingReminder(u64), // Duration in minutes
    SystemError(String),
    Test, // For testing notifications
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NotificationPriority {
    Low,
    Normal,
    High,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NotificationTimeout {
    Never,
    Seconds(u64),
    Default,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationAction {
    pub id: String,
    pub title: String,
    pub action_type: NotificationActionType,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NotificationActionType {
    Button,
    Reply,
}

impl Notification {
    pub fn new(title: impl Into<String>, body: impl Into<String>, notification_type: NotificationType) -> Self {
        Self {
            id: None,
            title: title.into(),
            body: body.into(),
            notification_type,
            priority: NotificationPriority::Normal,
            timeout: NotificationTimeout::Default,
            icon: None,
            sound: true,
            actions: vec![],
        }
    }

    pub fn with_priority(mut self, priority: NotificationPriority) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_timeout(mut self, timeout: NotificationTimeout) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_sound(mut self, sound: bool) -> Self {
        self.sound = sound;
        self
    }

    pub fn with_icon(mut self, icon: impl Into<String>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn add_action(mut self, action: NotificationAction) -> Self {
        self.actions.push(action);
        self
    }
}

impl Default for NotificationPriority {
    fn default() -> Self {
        NotificationPriority::Normal
    }
}

impl Default for NotificationTimeout {
    fn default() -> Self {
        NotificationTimeout::Default
    }
}

/// Action id of the meeting prompt's button that starts a recording.
pub const START_RECORDING_ACTION: &str = "start_recording";
/// Action id of the meeting prompt's button that dismisses it.
pub const SKIP_ACTION: &str = "skip";

// Helper functions for creating common notifications
impl Notification {
    /// Meeting Detection's prompt for a detected meeting, with Start recording
    /// and Skip buttons. Linux shows the buttons (see `native_linux`); the
    /// Windows toast adds its own Start recording button; elsewhere the
    /// buttons are dropped. Test type: shown whenever notifications are
    /// allowed at all.
    pub fn meeting_detected(app: &str) -> Self {
        let button = |id: &str, title: &str| NotificationAction {
            id: id.to_string(),
            title: title.to_string(),
            action_type: NotificationActionType::Button,
        };
        Notification::new(format!("{app} meeting detected"), "Start recording this meeting now?", NotificationType::Test)
            .add_action(button(START_RECORDING_ACTION, "Start recording"))
            .add_action(button(SKIP_ACTION, "Skip"))
    }

    /// Whether this notification carries the Start recording button.
    pub fn offers_start_recording(&self) -> bool {
        self.actions.iter().any(|action| action.id == START_RECORDING_ACTION)
    }

    pub fn recording_started(meeting_name: Option<String>) -> Self {
        let body = match meeting_name {
            Some(name) => format!("Recording started for meeting: {}", name),
            None => "Recording has started. Please inform others in the meeting that you are recording.".to_string(),
        };

        Notification::new("Meetily", body, NotificationType::RecordingStarted)
            .with_priority(NotificationPriority::High)
            .with_timeout(NotificationTimeout::Seconds(5))
    }

    pub fn recording_stopped() -> Self {
        Notification::new(
            "Meetily",
            "Recording has been stopped and saved",
            NotificationType::RecordingStopped
        )
        .with_priority(NotificationPriority::Normal)
        .with_timeout(NotificationTimeout::Seconds(3))
    }

    pub fn recording_paused() -> Self {
        Notification::new(
            "Meetily",
            "Recording has been paused",
            NotificationType::RecordingPaused
        )
        .with_priority(NotificationPriority::Normal)
        .with_timeout(NotificationTimeout::Seconds(3))
    }

    pub fn recording_resumed() -> Self {
        Notification::new(
            "Meetily",
            "Recording has been resumed",
            NotificationType::RecordingResumed
        )
        .with_priority(NotificationPriority::Normal)
        .with_timeout(NotificationTimeout::Seconds(3))
    }

    pub fn transcription_complete(file_path: Option<String>) -> Self {
        let body = match file_path {
            Some(path) => format!("Transcription completed and saved to: {}", path),
            None => "Transcription has been completed".to_string(),
        };

        Notification::new("Meetily", body, NotificationType::TranscriptionComplete)
            .with_priority(NotificationPriority::Normal)
            .with_timeout(NotificationTimeout::Seconds(5))
    }

    pub fn meeting_reminder(minutes_until: u64, meeting_title: Option<String>) -> Self {
        let body = match meeting_title {
            Some(title) => format!("Meeting '{}' starts in {} minutes", title, minutes_until),
            None => format!("Meeting starts in {} minutes", minutes_until),
        };

        Notification::new("Meetily", body, NotificationType::MeetingReminder(minutes_until))
            .with_priority(NotificationPriority::High)
            .with_timeout(NotificationTimeout::Seconds(10))
    }

    pub fn system_error(error: impl Into<String>) -> Self {
        let error_string = error.into();
        Notification::new(
            "Meetily Error",
            error_string.clone(),
            NotificationType::SystemError(error_string)
        )
        .with_priority(NotificationPriority::Critical)
        .with_timeout(NotificationTimeout::Never)
    }

    pub fn test_notification() -> Self {
        Notification::new(
            "Meetily",
            "This is a test notification to verify the system is working correctly",
            NotificationType::Test
        )
        .with_priority(NotificationPriority::Normal)
        .with_timeout(NotificationTimeout::Seconds(5))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meeting_prompt_offers_start_recording_and_skip() {
        let n = Notification::meeting_detected("Zoom");
        assert_eq!(n.title, "Zoom meeting detected");
        assert_eq!(n.body, "Start recording this meeting now?");
        let actions: Vec<(&str, &str)> = n.actions.iter().map(|a| (a.id.as_str(), a.title.as_str())).collect();
        assert_eq!(actions, vec![(START_RECORDING_ACTION, "Start recording"), (SKIP_ACTION, "Skip")]);
        assert!(n.offers_start_recording());
    }

    #[test]
    fn other_notifications_offer_no_start() {
        assert!(!Notification::recording_stopped().offers_start_recording());
        let skip_only = Notification::test_notification().add_action(NotificationAction {
            id: SKIP_ACTION.to_string(),
            title: "Skip".to_string(),
            action_type: NotificationActionType::Button,
        });
        assert!(!skip_only.offers_start_recording());
    }
}
