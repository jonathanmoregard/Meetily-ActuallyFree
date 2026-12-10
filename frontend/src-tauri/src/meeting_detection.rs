//! Meeting Detection.
//!
//! A lightweight background monitor that watches the list of running processes
//! and, when it sees a known meeting/conferencing app start (Zoom, Teams,
//! Slack huddles, Webex, …), emits a `meeting-detected` event so the
//! UI can offer a one-click "Start recording". Fully local — no network, no
//! telemetry; just process-name matching via `sysinfo`.
//!
//! Everything is user-configurable and persisted install-locally in
//! `meeting_detection.json`: the poll interval, the list of app keywords to
//! watch, and an "ignored apps" list to suppress false positives.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Runtime};

/// Global run flag for the monitor loop. Setting this to `false` makes the
/// currently-running loop exit on its next tick.
static MONITOR_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Current settings, shared with the running loop so changes apply live.
static SETTINGS: Mutex<Option<MeetingDetectionSettings>> = Mutex::new(None);
/// The monitor's call tracker, `None` until the first scan with a snapshot.
/// Kept here so a monitor restart keeps tracking the calls already prompted
/// for, and so `meeting_call_live` can ask it.
static TRACKER: Mutex<Option<DetectionTracker>> = Mutex::new(None);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MeetingDetectionSettings {
    /// Master on/off switch.
    pub enabled: bool,
    /// How often to scan the process list, in seconds.
    pub interval_secs: u64,
    /// Process-name keywords that indicate a meeting app (matched
    /// case-insensitively as substrings of the executable name).
    pub meeting_apps: Vec<String>,
    /// Process-name keywords to always ignore (suppress false positives).
    pub ignored_apps: Vec<String>,
    /// Also raise a native OS notification (handled on the frontend) in
    /// addition to the in-app prompt.
    pub notify: bool,
}

impl Default for MeetingDetectionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 15,
            meeting_apps: default_meeting_apps(),
            ignored_apps: Vec::new(),
            notify: true,
        }
    }
}

/// Default keyword list. Deliberately excludes bare "meet" to avoid matching
/// this app's own process ("meetily") and unrelated software.
fn default_meeting_apps() -> Vec<String> {
    [
        "zoom",
        "teams",
        "msteams",
        "slack",
        "webex",
        "gotomeeting",
        "bluejeans",
        "chime",
        "skype",
        "ringcentral",
        "whereby",
        "jitsi",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Map a matched keyword to a friendly display name for the notification.
fn friendly_name(keyword: &str) -> String {
    match keyword {
        "zoom" => "Zoom",
        "teams" | "msteams" => "Microsoft Teams",
        "slack" => "Slack",
        "webex" => "Webex",
        "gotomeeting" => "GoToMeeting",
        "bluejeans" => "BlueJeans",
        "chime" => "Amazon Chime",
        "skype" => "Skype",
        "ringcentral" => "RingCentral",
        "whereby" => "Whereby",
        "jitsi" => "Jitsi",
        other => other,
    }
    .to_string()
}

fn config_path() -> std::path::PathBuf {
    crate::paths::install_data_root().join("meeting_detection.json")
}

fn load_settings_from_disk() -> MeetingDetectionSettings {
    let path = config_path();
    if let Ok(bytes) = std::fs::read(&path) {
        if let Ok(mut settings) = serde_json::from_slice::<MeetingDetectionSettings>(&bytes) {
            sanitize_settings(&mut settings);
            return settings;
        }
    }
    MeetingDetectionSettings::default()
}

/// Drop keywords we no longer detect from a loaded config. Discord was removed
/// from the default list, but existing installs may still have it persisted in
/// `meeting_detection.json`; strip it here so it isn't detected anymore.
fn sanitize_settings(settings: &mut MeetingDetectionSettings) {
    settings
        .meeting_apps
        .retain(|k| k.trim().to_lowercase() != "discord");
}

fn save_settings_to_disk(settings: &MeetingDetectionSettings) -> Result<(), String> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let json = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())
}

/// Payload emitted when a meeting app is detected.
#[derive(Clone, Serialize)]
struct MeetingDetectedPayload {
    /// Friendly app name, e.g. "Zoom".
    app: String,
    /// Raw process name that matched, e.g. "zoom.exe".
    process: String,
    /// Whether the user asked for a native notification too.
    notify: bool,
    /// The app is actively using the mic/camera (Windows CapabilityAccessManager
    /// lease), not merely running.
    active_media: bool,
}

#[derive(Clone, Serialize)]
struct MeetingEndedPayload {
    app: String,
    process: String,
}

/// True for our own process — never treat Meetily as a "meeting app".
fn is_self_process(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("meetily") || n.contains("meetily-actually")
}

/// What a scan saw of a meeting app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Evidence {
    /// Its process is running; this platform gave no mic/camera signal.
    Process,
    /// It holds a mic stream that is not capturing (muted). Keeps a call
    /// already detected alive, never starts one.
    #[cfg_attr(not(test), allow(dead_code))]
    MicIdle,
    /// It is capturing from the mic or camera.
    MicActive,
}

/// One meeting app seen by a scan.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Detection {
    /// Friendly name, e.g. "Zoom".
    app: String,
    /// Raw process name that matched, e.g. "zoom.exe".
    process: String,
    evidence: Evidence,
}

impl Detection {
    fn new(app: impl Into<String>, process: impl Into<String>, evidence: Evidence) -> Self {
        Self { app: app.into(), process: process.into(), evidence }
    }

    /// Backed by the mic/camera rather than only a running process.
    fn active_media(&self) -> bool {
        self.evidence != Evidence::Process
    }

    /// Same call: the same app in the same process, whatever the evidence.
    fn same_call(&self, other: &Detection) -> bool {
        self.app == other.app && self.process == other.process
    }
}

/// A `scan_for_meeting_app` result as a detection: an active media lease is
/// mic evidence, otherwise only the process was seen.
fn process_scan_detection((app, process, active_media): (String, String, bool)) -> Detection {
    let evidence = if active_media { Evidence::MicActive } else { Evidence::Process };
    Detection::new(app, process, evidence)
}

/// Every (non-ignored) meeting app present, one entry per call. `None` when
/// the scan got no snapshot.
fn scan_for_meeting_apps(settings: &MeetingDetectionSettings) -> Option<Vec<Detection>> {
    Some(scan_for_meeting_app(settings).map(process_scan_detection).into_iter().collect())
}

/// Scan the process list once and, if a (non-ignored) meeting app is present,
/// return `(friendly_name, process_name)`.
///
/// On Windows, when CapabilityAccessManager reports mic/camera holders, we only
/// alert if a *known* meeting app is among them. We never invent a name from a
/// random exe (that produced the nonsense "Meetily meeting detected" toast when
/// this app itself held the mic).
fn scan_for_meeting_app(settings: &MeetingDetectionSettings) -> Option<(String, String, bool)> {
    use sysinfo::System;

    let mut sys = System::new();
    sys.refresh_processes_specifics(sysinfo::ProcessesToUpdate::All, true, sysinfo::ProcessRefreshKind::new());

    #[cfg(windows)]
    let (media_in_use, browser_meeting_pids) = (windows_media_in_use_exes(), windows_browser_meeting_pids());
    #[cfg(not(windows))]
    let (media_in_use, browser_meeting_pids) = (HashSet::new(), HashSet::<u32>::new());

    select_meeting_app(settings, media_in_use, sys.processes().values().map(|process| {
        let name = process.name().to_string_lossy().to_lowercase();
        let browser_meeting = is_browser(&name) && browser_meeting_pids.contains(&process.pid().as_u32());
        (name, browser_meeting)
    }))
}

fn select_meeting_app(
    settings: &MeetingDetectionSettings,
    mut media_in_use: HashSet<String>,
    processes: impl Iterator<Item = (String, bool)>,
) -> Option<(String, String, bool)> {
    let ignored: Vec<String> = settings
        .ignored_apps
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let is_skipped = |name: &str| -> bool {
        if name.is_empty() || is_self_process(name) {
            return true;
        }
        ignored.iter().any(|ig| name.contains(ig))
    };

    // Ignored leases are not evidence either for or against a call. Remaining
    // leases are normalized executable names (including packaged Teams); only
    // the actual holder may supply active_media to Labs auto-start.
    media_in_use.retain(|name| !is_skipped(name));
    for (name, browser_meeting) in processes {
        let active_media = media_in_use.contains(&name);
        if is_skipped(&name) || (!media_in_use.is_empty() && !active_media) {
            continue;
        }
        if active_media && browser_meeting {
            return Some(("Browser meeting".into(), name, true));
        }
        for keyword in &settings.meeting_apps {
            let kw = keyword.trim().to_lowercase();
            if kw.is_empty() {
                continue;
            }
            if process_matches_keyword(&name, &kw) {
                return Some((friendly_name(&kw), name, active_media));
            }
        }
    }
    None
}

/// Windows: executables currently holding microphone or webcam via
/// CapabilityAccessManager NonPackaged consent-store entries
/// (LastUsedTimeStart > LastUsedTimeStop ⇒ in use).
#[cfg(windows)]
fn windows_media_in_use_exes() -> std::collections::HashSet<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let mut out = std::collections::HashSet::new();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for cap in ["microphone", "webcam"] {
        for suffix in ["NonPackaged", ""] {
            let path = format!(
                "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\{cap}\\{suffix}"
            );
            let Ok(root) = hkcu.open_subkey(&path) else { continue };
            let Ok(keys) = root.enum_keys().collect::<Result<Vec<_>, _>>() else { continue };
            for key_name in keys {
            if key_name.eq_ignore_ascii_case("NonPackaged") { continue; }
            let Ok(sub) = root.open_subkey(&key_name) else {
                continue;
            };
            // Values are FILETIME-like u64; Start > Stop means currently open.
            let start: u64 = sub.get_value("LastUsedTimeStart").unwrap_or(0);
            let stop: u64 = sub.get_value("LastUsedTimeStop").unwrap_or(0);
            if start == 0 {
                continue;
            }
            // 0xFFFFFFFFFFFFFFFF stop means "still in use" on some builds;
            // otherwise start > stop.
            let in_use = stop == u64::MAX || start > stop;
            if !in_use {
                continue;
            }
            // Key names look like C:#Program Files#...#Teams.exe
            let exe = key_name
                .rsplit('#')
                .next()
                .unwrap_or(&key_name)
                .to_lowercase();
            if exe.ends_with(".exe") {
                out.insert(exe);
            } else if key_name.to_lowercase().contains("msteams") {
                // Packaged Teams stores a package family name rather than an exe.
                out.insert("ms-teams.exe".into());
            }
            }
        }
    }
    out
}

fn is_browser(name: &str) -> bool {
    matches!(name, "chrome.exe" | "msedge.exe" | "firefox.exe")
}

#[cfg(windows)]
fn windows_browser_meeting_pids() -> std::collections::HashSet<u32> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible};
    unsafe extern "system" fn visit(hwnd: HWND, state: isize) -> i32 {
        let matches = &mut *(state as *mut std::collections::HashSet<u32>);
        if IsWindowVisible(hwnd) == 0 { return 1; }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 || len > 1024 { return 1; }
        let mut title = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        if copied <= 0 { return 1; }
        let title = String::from_utf16_lossy(&title[..copied as usize]).to_lowercase();
        if browser_title_is_meeting(&title) {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != 0 { matches.insert(pid); }
        }
        1
    }
    let mut matches = std::collections::HashSet::new();
    unsafe { EnumWindows(Some(visit), &mut matches as *mut _ as isize); }
    matches
}

#[cfg(windows)]
fn browser_title_is_meeting(title: &str) -> bool {
    let title = title.to_lowercase();
    ["google meet", "meet.google.com", "zoom meeting", "zoom.us/j/", "meeting | microsoft teams", "teams.microsoft.com", "slack huddle"]
        .iter().any(|needle| title.contains(needle))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TrackerEvent {
    Detected(Detection),
    Ended { app: String, process: String },
}

/// Turns per-tick scan results into prompt/ended events.
///
/// - A mic-backed detection (`active_media`) must persist for `start_dwell`
///   before prompting, so a brief mic test stays silent. An idle mic stream
///   never prompts.
/// - Each prompted call is tracked on its own: it ends only after
///   `end_grace` without being seen, whatever other calls are seen meanwhile,
///   and seeing it again inside the grace restarts its timer. An idle mic
///   stream counts as seen, so a muted call is kept.
/// - A process-only result for the same process does not keep a mic-backed
///   meeting alive once the app releases the mic but stays open.
/// - A call prompted on its process alone is announced once more when it
///   first captures (after the start dwell): auto-start acts on that only.
struct DetectionTracker {
    start_dwell: std::time::Duration,
    end_grace: std::time::Duration,
    /// Calls prompted for and not yet ended.
    alerted: Vec<AlertedCall>,
    /// Mic calls dwelling before their prompt, with when each was first seen.
    pending: Vec<(Detection, std::time::Instant)>,
}

struct AlertedCall {
    detection: Detection,
    /// Seen with mic evidence at some point, so a process-only result no
    /// longer counts for it.
    mic_backed: bool,
    /// Announced as capturing (`Detected` with active media).
    announced_media: bool,
    missing_since: Option<std::time::Instant>,
}

impl DetectionTracker {
    fn new(start_dwell: std::time::Duration, end_grace: std::time::Duration) -> Self {
        Self { start_dwell, end_grace, alerted: Vec::new(), pending: Vec::new() }
    }

    /// The tracker the monitor runs: `START_DWELL` and `END_GRACE`.
    fn for_monitor() -> Self {
        Self::new(START_DWELL, END_GRACE)
    }

    /// One scan's detections (every call seen, once each). Returns the calls
    /// that ended, then the calls to prompt for.
    fn observe(&mut self, scan: &[Detection], now: std::time::Instant) -> Vec<TrackerEvent> {
        let mut events = Vec::new();

        let seen = |call: &AlertedCall| {
            scan.iter()
                .filter(|d| d.same_call(&call.detection))
                .map(|d| d.evidence)
                .max()
                .filter(|evidence| !(call.mic_backed && *evidence == Evidence::Process))
        };
        let end_grace = self.end_grace;
        self.alerted.retain_mut(|call| {
            if let Some(evidence) = seen(call) {
                call.missing_since = None;
                call.mic_backed |= evidence != Evidence::Process;
                return true;
            }
            let since = *call.missing_since.get_or_insert(now);
            if now.duration_since(since) < end_grace {
                return true;
            }
            events.push(TrackerEvent::Ended {
                app: call.detection.app.clone(),
                process: call.detection.process.clone(),
            });
            false
        });

        let mut pending = Vec::new();
        for detection in scan {
            // Calls already prompted for (process-only results of a mic call
            // that ended this tick included), and idle mic streams, never
            // prompt; a prompted call is announced again only when it first
            // captures.
            if detection.evidence == Evidence::MicIdle
                || self.alerted.iter().any(|call| {
                    call.detection.same_call(detection) && (call.announced_media || !detection.active_media())
                })
                || events.iter().any(|event| {
                    matches!(event, TrackerEvent::Ended { app, process }
                        if *app == detection.app && *process == detection.process)
                })
            {
                continue;
            }
            if detection.active_media() && !self.start_dwell.is_zero() {
                let since = self
                    .pending
                    .iter()
                    .find(|(p, _)| p.same_call(detection))
                    .map_or(now, |(_, since)| *since);
                if now.duration_since(since) < self.start_dwell {
                    pending.push((detection.clone(), since));
                    continue;
                }
            }
            match self.alerted.iter_mut().find(|call| call.detection.same_call(detection)) {
                Some(call) => {
                    call.detection = detection.clone();
                    call.announced_media = true;
                }
                None => self.alerted.push(AlertedCall {
                    detection: detection.clone(),
                    mic_backed: detection.active_media(),
                    announced_media: detection.active_media(),
                    missing_since: None,
                }),
            }
            events.push(TrackerEvent::Detected(detection.clone()));
        }
        // A pending call not seen this tick starts its dwell over.
        self.pending = pending;
        events
    }

    /// A scan that got no snapshot. Nothing is known about any call, so no
    /// timer runs across it: pending calls start their dwell over, and alerted
    /// calls (which stay alerted) their end grace.
    fn unknown_scan(&mut self) {
        self.pending.clear();
        for call in &mut self.alerted {
            call.missing_since = None;
        }
    }

    /// The call `app` in `process` was prompted for and has not ended.
    fn is_alerted(&self, app: &str, process: &str) -> bool {
        self.alerted.iter().any(|call| call.detection.app == app && call.detection.process == process)
    }

    /// Time left before a pending mic detection may prompt, so the monitor
    /// can re-scan then instead of waiting a full poll interval.
    fn dwell_remaining(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        self.pending
            .iter()
            .map(|(_, since)| self.start_dwell.saturating_sub(now.duration_since(*since)))
            .min()
    }
}

/// Whether the call `app` in `process` is still going, from the monitor's
/// tracker. Before the first scan with a snapshot (`None`) nothing is known,
/// so every call counts as live.
fn call_live(tracker: Option<&DetectionTracker>, app: &str, process: &str) -> bool {
    tracker.map_or(true, |tracker| tracker.is_alerted(app, process))
}

/// Does a process name match a meeting-app keyword?
///
/// We deliberately do NOT use a raw substring test. Naive `contains("teams")`
/// famously matches `steamservice.exe` (Steam) — `s[teams]ervice` — and reports
/// a phantom "Microsoft Teams meeting." Instead we split the process name into
/// alphanumeric tokens (so `.exe`, `-`, `_`, spaces, and digits are boundaries)
/// and require a *token* to start with the keyword. This keeps forgiving
/// matches that should work — `ms-teams.exe` -> ["ms","teams"], `webexmta.exe`
/// -> ["webexmta"] — while rejecting keywords buried mid-word like the Steam
/// service.
fn process_matches_keyword(process_name: &str, keyword: &str) -> bool {
    process_name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| !token.is_empty() && token.starts_with(keyword))
}

#[cfg(test)]
mod tests {
    use super::{is_self_process, process_matches_keyword};

    #[test]
    fn ignored_holders_do_not_block_a_prompt_or_authorize_auto_start() {
        let mut settings = super::MeetingDetectionSettings::default();
        settings.ignored_apps = vec![" LGHub ".into()];
        let scan = |holders: &[&str]| super::select_meeting_app(
            &settings, holders.iter().map(|s| s.to_string()).collect(),
            ["lghub_agent.exe", "ms-teams.exe"].into_iter().map(|s| (s.into(), false)),
        );
        let teams = |active| Some(("Microsoft Teams".into(), "ms-teams.exe".into(), active));
        assert_eq!(scan(&["lghub_agent.exe", "meetily.exe"]), teams(false));
        assert_eq!(scan(&["lghub_agent.exe", "ms-teams.exe"]), teams(true));
        assert_eq!(scan(&["other-recorder.exe"]), None);
        assert_eq!(scan(&["ms-teams-updater.exe"]), None);
    }

    #[test]
    fn never_treats_meetily_as_a_meeting() {
        assert!(is_self_process("meetily.exe"));
        assert!(is_self_process("Meetily - Actually Free.exe"));
        assert!(!is_self_process("ms-teams.exe"));
    }

    #[test]
    fn matches_real_meeting_apps() {
        assert!(process_matches_keyword("teams.exe", "teams"));
        assert!(process_matches_keyword("ms-teams.exe", "teams"));
        assert!(process_matches_keyword("msteams.exe", "msteams"));
        assert!(process_matches_keyword("zoom.exe", "zoom"));
        assert!(process_matches_keyword("webexmta.exe", "webex"));
        assert!(process_matches_keyword("slack.exe", "slack"));
    }

    #[test]
    fn rejects_mid_word_false_positives() {
        // The reported bug: Steam's service is not a Teams meeting.
        assert!(!process_matches_keyword("steamservice.exe", "teams"));
        assert!(!process_matches_keyword("steam.exe", "teams"));
        assert!(!process_matches_keyword("steamwebhelper.exe", "teams"));
    }

    #[cfg(windows)]
    #[test]
    fn browser_title_requires_meeting_context() {
        assert!(super::browser_title_is_meeting("Google Meet - Project Sync"));
        assert!(super::browser_title_is_meeting("Meeting | Microsoft Teams - Edge"));
        assert!(!super::browser_title_is_meeting("Meetily documentation - Chrome"));
        assert!(!super::browser_title_is_meeting("Microsoft Teams home - Edge"));
    }
}

/// Start dwell and end grace, independent of the platform scan.
#[cfg(test)]
mod tracker_tests {
    use super::{call_live, Detection, DetectionTracker, Evidence, TrackerEvent};
    use std::time::{Duration, Instant};

    fn zoom(evidence: Evidence) -> Detection {
        Detection::new("Zoom", "zoom", evidence)
    }

    fn slack(evidence: Evidence) -> Detection {
        Detection::new("Slack", "slack", evidence)
    }

    fn detected(detection: Detection) -> Vec<TrackerEvent> {
        vec![TrackerEvent::Detected(detection)]
    }

    fn ended(app: &str, process: &str) -> TrackerEvent {
        TrackerEvent::Ended { app: app.to_string(), process: process.to_string() }
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn tracker() -> DetectionTracker {
        DetectionTracker::new(secs(10), secs(45))
    }

    use Evidence::{MicActive, MicIdle, Process};

    #[test]
    fn mic_detection_waits_for_the_start_dwell() {
        let t0 = Instant::now();
        let mut t = tracker();
        assert_eq!(t.observe(&[zoom(MicActive)], t0), vec![]);
        assert_eq!(t.dwell_remaining(t0 + secs(4)), Some(secs(6)));
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(9)), vec![]);
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(10)), detected(zoom(MicActive)));
        assert_eq!(t.dwell_remaining(t0 + secs(10)), None);
        // Prompt once per meeting.
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(25)), vec![]);
    }

    #[test]
    fn brief_mic_test_does_not_prompt() {
        let t0 = Instant::now();
        let mut t = tracker();
        assert_eq!(t.observe(&[zoom(MicActive)], t0), vec![]);
        assert_eq!(t.observe(&[], t0 + secs(5)), vec![]);
        // The mic coming back restarts the dwell rather than resuming it.
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(11)), vec![]);
        assert_eq!(t.dwell_remaining(t0 + secs(11)), Some(secs(10)));
    }

    #[test]
    fn process_only_detection_is_not_delayed() {
        let mut t = tracker();
        assert_eq!(t.observe(&[zoom(Process)], Instant::now()), detected(zoom(Process)));
    }

    #[test]
    fn zero_dwell_alerts_immediately() {
        let mut t = DetectionTracker::new(Duration::ZERO, secs(45));
        assert_eq!(t.observe(&[zoom(MicActive)], Instant::now()), detected(zoom(MicActive)));
    }

    #[test]
    fn meeting_ends_only_after_the_grace_period() {
        let t0 = Instant::now();
        let mut t = DetectionTracker::new(Duration::ZERO, secs(45));
        t.observe(&[zoom(MicActive)], t0);
        assert_eq!(t.observe(&[], t0 + secs(15)), vec![]);
        // A blip inside the grace keeps the meeting alive without re-prompting.
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(30)), vec![]);
        assert_eq!(t.observe(&[], t0 + secs(45)), vec![]);
        assert_eq!(t.observe(&[], t0 + secs(89)), vec![]);
        assert_eq!(t.observe(&[], t0 + secs(90)), vec![ended("Zoom", "zoom")]);
    }

    #[test]
    fn process_only_fallback_does_not_extend_a_mic_meeting() {
        let t0 = Instant::now();
        let mut t = DetectionTracker::new(Duration::ZERO, secs(45));
        t.observe(&[zoom(MicActive)], t0);
        assert_eq!(t.observe(&[zoom(Process)], t0 + secs(15)), vec![]);
        assert_eq!(t.observe(&[zoom(Process)], t0 + secs(60)), vec![ended("Zoom", "zoom")]);
    }

    #[test]
    fn idle_mic_stream_never_starts_a_call() {
        // A stream held but not capturing (PipeWire `idle`) is no evidence
        // of a call: no prompt, no auto-start, however long it stays.
        let t0 = Instant::now();
        let mut t = DetectionTracker::for_monitor();
        for at in [0, 5, 10, 20, 60, 600] {
            assert_eq!(t.observe(&[zoom(MicIdle)], t0 + secs(at)), vec![], "at {at} s");
        }
        assert_eq!(t.dwell_remaining(t0 + secs(600)), None);
    }

    #[test]
    fn muted_call_whose_stream_goes_idle_is_kept() {
        // Chrome's Meet stream goes idle while the user is muted; muting must
        // not end (and so auto-stop) the call.
        let t0 = Instant::now();
        let mut t = DetectionTracker::for_monitor();
        let mut events = Vec::new();
        for at in (0..=30).step_by(5) {
            events.extend(t.observe(&[zoom(MicActive)], t0 + secs(at)));
        }
        assert_eq!(events, detected(zoom(MicActive)));
        for at in (35..=600).step_by(5) {
            assert_eq!(t.observe(&[zoom(MicIdle)], t0 + secs(at)), vec![], "muted, at {at} s");
        }
        // Unmuting is the same call: no second prompt.
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(605)), vec![]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn production_grace_ends_a_call_ten_seconds_after_it_goes() {
        // The monitor's own tracker (START_DWELL, END_GRACE), not test values.
        // Linux only: Windows and macOS keep their 45 s grace and no dwell.
        let t0 = Instant::now();
        let mut t = DetectionTracker::for_monitor();
        let mut events = t.observe(&[zoom(MicActive)], t0);
        let alerted = t0 + t.dwell_remaining(t0).unwrap_or_default();
        events.extend(t.observe(&[zoom(MicActive)], alerted));
        assert_eq!(events, detected(zoom(MicActive)));

        let gone = alerted + secs(30);
        assert_eq!(t.observe(&[], gone), vec![]);
        assert_eq!(t.observe(&[], gone + secs(5)), vec![]);
        assert_eq!(t.observe(&[], gone + Duration::from_millis(9_900)), vec![]);
        assert_eq!(t.observe(&[], gone + secs(10)), vec![ended("Zoom", "zoom")]);
    }

    #[test]
    fn another_call_does_not_cancel_the_alerted_calls_end() {
        // Zoom ends and a Slack huddle starts: Zoom's meeting-ended must still
        // fire, so a recording started for Zoom is stopped.
        let t0 = Instant::now();
        let mut t = DetectionTracker::new(secs(10), secs(10));
        t.observe(&[zoom(MicActive)], t0);
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(10)), detected(zoom(MicActive)));

        assert_eq!(t.observe(&[slack(MicActive)], t0 + secs(15)), vec![]);
        assert_eq!(t.observe(&[slack(MicActive)], t0 + secs(20)), vec![]);
        assert_eq!(
            t.observe(&[slack(MicActive)], t0 + secs(25)),
            vec![ended("Zoom", "zoom"), TrackerEvent::Detected(slack(MicActive))]
        );
        // Slack is tracked on its own from here.
        assert_eq!(t.observe(&[], t0 + secs(30)), vec![]);
        assert_eq!(t.observe(&[], t0 + secs(40)), vec![ended("Slack", "slack")]);
    }

    #[test]
    fn alerted_call_back_within_grace_keeps_its_call_while_another_is_seen() {
        let t0 = Instant::now();
        let mut t = DetectionTracker::new(Duration::ZERO, secs(10));
        assert_eq!(t.observe(&[zoom(MicActive)], t0), detected(zoom(MicActive)));
        // Slack shows up while Zoom drops out for a moment.
        assert_eq!(t.observe(&[slack(MicActive)], t0 + secs(5)), detected(slack(MicActive)));
        assert_eq!(t.observe(&[zoom(MicActive), slack(MicActive)], t0 + secs(12)), vec![]);
        // Zoom's timer restarted at its return: 8 s later it has not ended.
        assert_eq!(t.observe(&[slack(MicActive)], t0 + secs(14)), vec![]);
        assert_eq!(t.observe(&[slack(MicActive)], t0 + secs(23)), vec![]);
        assert_eq!(t.observe(&[slack(MicActive)], t0 + secs(24)), vec![ended("Zoom", "zoom")]);
    }

    #[test]
    fn a_process_only_call_that_gains_the_mic_is_announced_again() {
        // Windows: Zoom in the tray prompts on its process alone. Joining a
        // call must still reach auto-start, which acts on media evidence only.
        let t0 = Instant::now();
        let mut t = DetectionTracker::new(Duration::ZERO, secs(10));
        assert_eq!(t.observe(&[zoom(Process)], t0), detected(zoom(Process)));
        assert_eq!(t.observe(&[zoom(Process)], t0 + secs(5)), vec![]);
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(10)), detected(zoom(MicActive)));
        // Once: further media scans, an idle stream or the process alone stay quiet.
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(15)), vec![]);
        assert_eq!(t.observe(&[zoom(MicIdle)], t0 + secs(20)), vec![]);
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(25)), vec![]);
    }

    #[test]
    fn a_process_only_call_gaining_the_mic_waits_for_the_start_dwell() {
        let t0 = Instant::now();
        let mut t = tracker();
        assert_eq!(t.observe(&[zoom(Process)], t0), detected(zoom(Process)));
        assert_eq!(t.observe(&[zoom(MicIdle)], t0 + secs(2)), vec![]);
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(5)), vec![]);
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(15)), detected(zoom(MicActive)));
    }

    #[test]
    fn an_unknown_scan_does_not_carry_the_start_dwell() {
        let t0 = Instant::now();
        let mut t = tracker();
        assert_eq!(t.observe(&[zoom(MicActive)], t0), vec![]);
        t.unknown_scan();
        // Seen at 0 s and 12 s with nothing known between: not 10 s of call.
        assert_eq!(t.observe(&[zoom(MicActive)], t0 + secs(12)), vec![]);
        assert_eq!(t.dwell_remaining(t0 + secs(12)), Some(secs(10)));
    }

    #[test]
    fn an_unknown_scan_does_not_count_toward_the_end_grace() {
        let t0 = Instant::now();
        let mut t = DetectionTracker::new(Duration::ZERO, secs(10));
        assert_eq!(t.observe(&[zoom(MicActive)], t0), detected(zoom(MicActive)));
        assert_eq!(t.observe(&[], t0 + secs(1)), vec![]);
        t.unknown_scan();
        // Missed at 1 s and 12 s with nothing known between: the grace
        // starts again at 12 s, and the call stays live meanwhile.
        assert_eq!(t.observe(&[], t0 + secs(12)), vec![]);
        assert!(t.is_alerted("Zoom", "zoom"));
        assert_eq!(t.observe(&[], t0 + secs(21)), vec![]);
        assert_eq!(t.observe(&[], t0 + secs(22)), vec![ended("Zoom", "zoom")]);
    }

    #[test]
    fn a_call_is_live_from_its_prompt_until_it_ends() {
        let t0 = Instant::now();
        let mut t = DetectionTracker::new(secs(10), secs(10));
        t.observe(&[zoom(MicActive)], t0);
        assert!(!t.is_alerted("Zoom", "zoom"), "dwelling: not prompted yet");
        t.observe(&[zoom(MicActive)], t0 + secs(10));
        assert!(t.is_alerted("Zoom", "zoom"));
        assert!(!t.is_alerted("Slack", "zoom"), "another app in the same process");
        t.observe(&[], t0 + secs(15));
        assert!(t.is_alerted("Zoom", "zoom"), "inside the end grace");
        t.observe(&[], t0 + secs(25));
        assert!(!t.is_alerted("Zoom", "zoom"), "ended");
    }

    #[test]
    fn before_the_first_snapshot_every_call_counts_as_live() {
        assert!(call_live(None, "Zoom", "zoom"));
        let t = tracker();
        assert!(!call_live(Some(&t), "Zoom", "zoom"));
    }

    #[test]
    fn two_calls_at_once_are_both_prompted_and_kept() {
        let t0 = Instant::now();
        let mut t = DetectionTracker::new(Duration::ZERO, secs(10));
        assert_eq!(t.observe(&[zoom(MicActive)], t0), detected(zoom(MicActive)));
        assert_eq!(
            t.observe(&[zoom(MicActive), slack(MicActive)], t0 + secs(5)),
            detected(slack(MicActive))
        );
        for at in [10, 20, 60] {
            assert_eq!(t.observe(&[slack(MicActive), zoom(MicActive)], t0 + secs(at)), vec![]);
        }
    }

    #[test]
    fn a_process_scan_keeps_its_media_lease_as_evidence() {
        // Labs auto-start acts on active_media only: a Windows lease must
        // reach the tracker as mic evidence, a bare process as process only.
        let teams = |active| ("Microsoft Teams".to_string(), "ms-teams.exe".to_string(), active);
        assert_eq!(
            super::process_scan_detection(teams(true)),
            Detection::new("Microsoft Teams", "ms-teams.exe", MicActive)
        );
        assert_eq!(
            super::process_scan_detection(teams(false)),
            Detection::new("Microsoft Teams", "ms-teams.exe", Process)
        );
    }
}


/// How long the mic must stay held before prompting. Linux only: the other
/// platforms keep their existing immediate prompt.
const START_DWELL: std::time::Duration =
    std::time::Duration::from_secs(if cfg!(target_os = "linux") { 10 } else { 0 });
/// How long a meeting must stay undetected before `meeting-ended`. Checked
/// once per detection interval, so the stop lands within one interval after.
/// Linux sees the mic holder directly (a muted call keeps its stream), so it
/// ends a call sooner than the Windows lease and process checks.
const END_GRACE: std::time::Duration =
    std::time::Duration::from_secs(if cfg!(target_os = "linux") { 10 } else { 45 });

/// Start (or restart) the background monitor with the given settings.
fn start_monitor<R: Runtime>(app: &AppHandle<R>) {
    // A generation token prevents an old sleeping loop from reviving after a restart.
    let generation = MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;

    let settings = {
        let guard = SETTINGS.lock().unwrap();
        guard.clone().unwrap_or_default()
    };
    if !settings.enabled {
        log::info!("Meeting detection disabled; monitor not started");
        return;
    }

    let app = app.clone();

    tauri::async_runtime::spawn(async move {
        log::info!("🔍 Meeting detection monitor started");

        // Give the loop a moment before the first heavy scan.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        while MONITOR_GENERATION.load(Ordering::SeqCst) == generation {
            let current = {
                let guard = SETTINGS.lock().unwrap();
                guard.clone().unwrap_or_default()
            };
            if !current.enabled {
                break;
            }

            let scan_settings = current.clone();
            let scan = match tokio::task::spawn_blocking(move || scan_for_meeting_apps(&scan_settings)).await {
                Ok(scan) => scan,
                Err(error) => { log::warn!("Meeting detection scan failed: {error}"); None }
            };
            if MONITOR_GENERATION.load(Ordering::SeqCst) != generation { break; }
            let now = std::time::Instant::now();
            // Prompts once per meeting rather than every tick (see
            // DetectionTracker). A scan without a snapshot says nothing about
            // any call: it neither starts nor ends one.
            let (events, dwell_remaining) = {
                let mut tracker = TRACKER.lock().unwrap();
                let events = match scan {
                    Some(scan) => tracker.get_or_insert_with(DetectionTracker::for_monitor).observe(&scan, now),
                    None => {
                        if let Some(tracker) = tracker.as_mut() {
                            tracker.unknown_scan();
                        }
                        Vec::new()
                    }
                };
                (events, tracker.as_ref().and_then(|tracker| tracker.dwell_remaining(now)))
            };
            for event in events {
                match event {
                    TrackerEvent::Detected(detection) => {
                        log::info!("🔔 Meeting app detected: {} ({})", detection.app, detection.process);
                        let active_media = detection.active_media();
                        let _ = app.emit(
                            "meeting-detected",
                            MeetingDetectedPayload {
                                app: detection.app,
                                process: detection.process,
                                notify: current.notify,
                                active_media,
                            },
                        );
                    }
                    TrackerEvent::Ended { app: app_name, process } => {
                        log::info!("Meeting app ended: {} ({})", app_name, process);
                        let _ = app.emit("meeting-ended", MeetingEndedPayload { app: app_name, process });
                    }
                }
            }

            // While a mic detection is dwelling, re-check when the dwell is due
            // instead of a full poll interval later.
            let interval = std::time::Duration::from_secs(current.interval_secs.clamp(3, 3600));
            let sleep = dwell_remaining
                .map_or(interval, |remaining| remaining.clamp(std::time::Duration::from_secs(1), interval));
            tokio::time::sleep(sleep).await;
        }

        log::info!("🔍 Meeting detection monitor stopped");
    });
}

/// Called once at app startup to load persisted settings and start the monitor
/// if the user had it enabled.
pub fn initialize<R: Runtime>(app: &AppHandle<R>) {
    let settings = load_settings_from_disk();
    {
        let mut guard = SETTINGS.lock().unwrap();
        *guard = Some(settings.clone());
    }
    if settings.enabled {
        start_monitor(app);
    }
}

// ============================================================================
// Tauri commands
// ============================================================================

#[tauri::command]
pub async fn get_meeting_detection_settings() -> Result<MeetingDetectionSettings, String> {
    let guard = SETTINGS.lock().unwrap();
    Ok(guard.clone().unwrap_or_else(load_settings_from_disk))
}

#[tauri::command]
pub async fn set_meeting_detection_settings<R: Runtime>(
    app: AppHandle<R>,
    settings: MeetingDetectionSettings,
) -> Result<(), String> {
    // Sanity-clamp the interval.
    let mut settings = settings;
    settings.interval_secs = settings.interval_secs.clamp(3, 3600);

    save_settings_to_disk(&settings)?;
    {
        let mut guard = SETTINGS.lock().unwrap();
        *guard = Some(settings.clone());
    }

    // Apply immediately: (re)start or stop the monitor.
    if settings.enabled {
        start_monitor(&app);
    } else {
        MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst);
    }
    Ok(())
}

/// Manually (re)start the monitor using current settings.
#[tauri::command]
pub async fn start_meeting_detection<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    start_monitor(&app);
    Ok(())
}

/// Whether the detected call `app` in `process` is still going: prompted for
/// and not ended. A recording started for a call asks this, so a call that
/// ended before its recording was tied to it is not recorded.
#[tauri::command]
pub async fn meeting_call_live(app: String, process: String) -> Result<bool, String> {
    Ok(call_live(TRACKER.lock().unwrap().as_ref(), &app, &process))
}

/// Manually stop the monitor.
#[tauri::command]
pub async fn stop_meeting_detection() -> Result<(), String> {
    MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst);
    Ok(())
}
