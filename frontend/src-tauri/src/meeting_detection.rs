//! Meeting Detection.
//!
//! A lightweight background monitor that watches the list of running processes
//! and, when it sees a known meeting/conferencing app start (Zoom, Teams,
//! Slack huddles, Webex, …), emits a `meeting-detected` event so the
//! UI can offer a one-click "Start recording". Fully local — no network, no
//! telemetry.
//!
//! Signals per platform:
//! - Windows: CapabilityAccessManager mic/camera holders, browser window titles.
//! - Linux: PipeWire capture streams from `pw-dump` (who holds the mic), with
//!   X11 window titles (`xprop`, else `wmctrl`) to classify browser streams.
//!   Falls back to process names when `pw-dump` is not installed. See
//!   `docs/LINUX_SUPPORT.md`.
//! - Otherwise: process-name matching via `sysinfo`.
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
/// Set once a `pw-dump` snapshot listed an audio node: PipeWire is this
/// session's audio server, so a later failure says nothing about the calls.
#[cfg(target_os = "linux")]
static PIPEWIRE_AUDIO_SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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
    /// lease, Linux PipeWire capture stream), not merely running.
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
    /// It holds a mic stream that is not capturing (PipeWire `idle` or
    /// `suspended`): Chrome's Meet stream goes idle while the user is muted.
    /// Keeps a call already detected alive, never starts one.
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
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
    /// A browser call: the browser process whose window title classified it.
    /// A later mic stream is this call only in that process or below it.
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    browser_pid: Option<u32>,
}

impl Detection {
    fn new(app: impl Into<String>, process: impl Into<String>, evidence: Evidence) -> Self {
        Self { app: app.into(), process: process.into(), evidence, browser_pid: None }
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

/// Add `detection` to `found`, once per call, keeping the strongest evidence.
#[cfg(any(target_os = "linux", test))]
fn push_detection(found: &mut Vec<Detection>, detection: Detection) {
    match found.iter_mut().find(|d| d.same_call(&detection)) {
        Some(existing) => existing.evidence = existing.evidence.max(detection.evidence),
        None => found.push(detection),
    }
}

/// A `scan_for_meeting_app` result as a detection: an active media lease is
/// mic evidence, otherwise only the process was seen.
fn process_scan_detection((app, process, active_media): (String, String, bool)) -> Detection {
    let evidence = if active_media { Evidence::MicActive } else { Evidence::Process };
    Detection::new(app, process, evidence)
}

/// Every (non-ignored) meeting app present, one entry per call. `None` when
/// the scan got no snapshot (Linux: `pw-dump` failed or timed out). `alerted`
/// are the calls already prompted for (Linux: a browser holding the mic for
/// one of them is still that call).
fn scan_for_meeting_apps(settings: &MeetingDetectionSettings, alerted: &[Detection]) -> Option<Vec<Detection>> {
    let sys = process_snapshot();

    // Linux: the PipeWire mic-holder signal is authoritative when available;
    // process names alone fire on idle Zoom in the tray.
    #[cfg(target_os = "linux")]
    match linux_scan(settings, &sys, alerted, &run_with_timeout, &PIPEWIRE_AUDIO_SEEN) {
        Ok(result) => return result,
        Err(error) => {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                log::warn!("Meeting detection: pw-dump unavailable ({error}); using process names only")
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = alerted;

    Some(scan_for_meeting_app(settings, &sys).map(process_scan_detection).into_iter().collect())
}

/// The running processes, names and parents only.
fn process_snapshot() -> sysinfo::System {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes_specifics(sysinfo::ProcessesToUpdate::All, true, sysinfo::ProcessRefreshKind::new());
    sys
}

/// Scan the process list once and, if a (non-ignored) meeting app is present,
/// return `(friendly_name, process_name)`.
///
/// On Windows, when CapabilityAccessManager reports mic/camera holders, we only
/// alert if a *known* meeting app is among them. We never invent a name from a
/// random exe (that produced the nonsense "Meetily meeting detected" toast when
/// this app itself held the mic).
fn scan_for_meeting_app(settings: &MeetingDetectionSettings, sys: &sysinfo::System) -> Option<(String, String, bool)> {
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

#[cfg(any(windows, test))]
fn browser_title_is_meeting(title: &str) -> bool {
    browser_meeting_service(title).is_some()
}

/// Which web meeting service a browser window title belongs to, if any. The
/// browser shows only the active tab's title, so a meeting in a background
/// tab is not seen.
#[cfg(any(windows, target_os = "linux", test))]
fn browser_meeting_service(title: &str) -> Option<&'static str> {
    let title = title.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| title.contains(needle));
    if has(&["google meet", "meet.google.com"]) || is_in_call_google_meet_title(&title) {
        Some("Google Meet")
    } else if has(&["zoom meeting", "zoom.us/j/"]) {
        Some("Zoom")
    } else if has(&["meeting | microsoft teams", "teams.microsoft.com"]) {
        Some("Microsoft Teams")
    } else if has(&["slack huddle"]) {
        Some("Slack")
    } else {
        None
    }
}

/// In a call, Meet titles its tab `Meet - abc-defg-hij` (the meeting code).
/// The separator varies: Chrome on Linux shows an en dash (`Meet – …`).
#[cfg(any(windows, target_os = "linux", test))]
fn is_in_call_google_meet_title(lowercase_title: &str) -> bool {
    let Some(rest) = ["meet - ", "meet – ", "meet — "]
        .iter()
        .find_map(|prefix| lowercase_title.strip_prefix(prefix))
    else {
        return false;
    };
    let code: Vec<&str> = rest.split_whitespace().next().unwrap_or("").split('-').collect();
    code.len() == 3
        && code
            .iter()
            .zip([3, 4, 3])
            .all(|(part, len)| part.len() == len && part.bytes().all(|b| b.is_ascii_lowercase()))
}

// ============================================================================
// Linux: who holds the microphone (PipeWire)
// ============================================================================
//
// Linux has no CapabilityAccessManager, so the equivalent signal is the set of
// PipeWire capture streams (`media.class == "Stream/Input/Audio"`) reported by
// `pw-dump`. A known meeting app holding the mic is a meeting; a browser
// holding it is a meeting only when one of its windows is titled like a
// meeting. The parsing below is pure so it can be tested on fixtures on every
// platform.

/// An application holding a microphone capture stream.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct MicHolder {
    /// Lower-cased `application.process.binary` (may be a wrapper name such
    /// as `electron` or a Nix `.x-wrapped` name).
    binary: String,
    /// Lower-cased `application.name`.
    app_name: String,
    /// `application.process.id` of the stream, else of its client.
    pid: Option<u32>,
    /// The stream node is `running` (capturing). Other states (`idle`,
    /// `suspended`, …) mean the stream is held but not capturing.
    capturing: bool,
}

#[cfg(any(target_os = "linux", test))]
impl MicHolder {
    fn evidence(&self) -> Evidence {
        if self.capturing { Evidence::MicActive } else { Evidence::MicIdle }
    }
}

/// Browser keywords, token-matched like meeting apps.
#[cfg(any(target_os = "linux", test))]
const BROWSER_KEYWORDS: &[&str] = &[
    "firefox", "librewolf", "floorp", "chromium", "chrome", "brave", "msedge", "edge", "vivaldi",
    "opera",
];

#[cfg(any(target_os = "linux", test))]
fn json_prop_str(props: &serde_json::Value, key: &str) -> Option<String> {
    match props.get(key)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
fn json_prop_u32(props: &serde_json::Value, key: &str) -> Option<u32> {
    json_prop_str(props, key)?.trim().parse().ok().filter(|pid| *pid != 0)
}

/// Capture streams that are not a microphone: sink-monitor recordings (screen
/// share audio, Meetily's own system-audio capture, OBS) and volume-meter
/// streams (pavucontrol, desktop applets).
#[cfg(any(target_os = "linux", test))]
fn is_monitor_or_meter_stream(props: &serde_json::Value) -> bool {
    let flag = |key: &str| json_prop_str(props, key).as_deref() == Some("true");
    if flag("stream.monitor") || flag("stream.capture.sink") {
        return true;
    }
    // Whole tokens only: "peak" must not match "speaker".
    ["node.name", "media.name", "target.object", "node.target"].iter().any(|key| {
        json_prop_str(props, key).is_some_and(|v| {
            v.to_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|token| token == "monitor" || token == "peak")
        })
    })
}

/// Whether a `pw-dump` snapshot has any audio node (device or stream), that
/// is, whether PipeWire is the audio server. `None` when it does not parse.
#[cfg(target_os = "linux")]
fn pw_dump_has_audio_node(json: &str) -> Option<bool> {
    let objects: Vec<serde_json::Value> = serde_json::from_str(json).ok()?;
    Some(objects.iter().any(|object| {
        object.get("type").and_then(|t| t.as_str()) == Some("PipeWire:Interface:Node")
            && object
                .get("info")
                .and_then(|info| info.get("props"))
                .and_then(|props| json_prop_str(props, "media.class"))
                .is_some_and(|class| class.split('/').any(|part| part == "Audio"))
    }))
}

/// Parse `pw-dump` output into the applications holding mic capture streams.
/// `None` means the output is not a `pw-dump` object array.
#[cfg(any(target_os = "linux", test))]
fn parse_pw_dump_mic_holders(json: &str) -> Option<Vec<MicHolder>> {
    let objects: Vec<serde_json::Value> = serde_json::from_str(json).ok()?;
    let props_of = |object: &serde_json::Value| object.get("info").and_then(|i| i.get("props")).cloned();
    let clients: std::collections::HashMap<u64, serde_json::Value> = objects
        .iter()
        .filter(|o| o.get("type").and_then(|t| t.as_str()) == Some("PipeWire:Interface:Client"))
        .filter_map(|o| Some((o.get("id")?.as_u64()?, props_of(o)?)))
        .collect();

    let mut holders = Vec::new();
    for object in &objects {
        if object.get("type").and_then(|t| t.as_str()) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(props) = props_of(object) else { continue };
        if json_prop_str(&props, "media.class").as_deref() != Some("Stream/Input/Audio")
            || is_monitor_or_meter_stream(&props)
        {
            continue;
        }
        let state = object.get("info").and_then(|i| i.get("state")).and_then(|s| s.as_str());
        if state == Some("error") {
            continue;
        }
        let client = json_prop_str(&props, "client.id")
            .and_then(|id| id.parse::<u64>().ok())
            .and_then(|id| clients.get(&id));
        let lookup = |key: &str| {
            json_prop_str(&props, key)
                .or_else(|| client.and_then(|c| json_prop_str(c, key)))
                .unwrap_or_default()
                .to_lowercase()
        };
        // Not pipewire.sec.pid: for pulse clients that is the pipewire-pulse
        // server. Flatpak apps report a namespaced PID and will not match a window.
        let pid = json_prop_u32(&props, "application.process.id")
            .or_else(|| client.and_then(|c| json_prop_u32(c, "application.process.id")));
        holders.push(MicHolder {
            binary: lookup("application.process.binary"),
            app_name: lookup("application.name"),
            pid,
            capturing: state == Some("running"),
        });
    }
    Some(holders)
}

/// Meeting detection from a `pw-dump` snapshot: every call holding the mic,
/// empty when none does, `None` when the snapshot does not parse.
///
/// A browser stream in the browser process of a call in `alerted` (the calls
/// already prompted for), or below it, is that call for as long as it lasts.
/// Window titles only classify new browser streams: `window_titles` lists
/// `(pid, title)` of visible windows, is only called when there is one, and
/// when it cannot (`None`) those streams are skipped this scan. `parent_of`
/// walks the process tree (Chrome captures in a child process of the window
/// owner).
#[cfg(any(target_os = "linux", test))]
fn linux_mic_meetings(
    pw_dump_json: &str,
    settings: &MeetingDetectionSettings,
    self_pid: u32,
    parent_of: &dyn Fn(u32) -> Option<u32>,
    alerted: &[Detection],
    window_titles: &mut dyn FnMut() -> Option<Vec<(u32, String)>>,
) -> Option<Vec<Detection>> {
    let holders = parse_pw_dump_mic_holders(pw_dump_json)?;
    let ignored: Vec<String> = settings
        .ignored_apps
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let keywords: Vec<String> = settings
        .meeting_apps
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let candidates: Vec<&MicHolder> = holders
        .iter()
        .filter(|h| h.pid != Some(self_pid))
        .filter(|h| {
            let names = [&h.binary, &h.app_name];
            !names.iter().any(|n| is_self_process(n))
                && !names.iter().any(|n| ignored.iter().any(|ig| n.contains(ig.as_str())))
                && names.iter().any(|n| !n.is_empty())
        })
        .collect();
    let process_name = |h: &MicHolder| if h.binary.is_empty() { h.app_name.clone() } else { h.binary.clone() };

    let mut found = Vec::new();
    let mut new_browsers: Vec<(&MicHolder, Vec<u32>)> = Vec::new();
    for holder in &candidates {
        let matches = |kw: &str| process_matches_keyword(&holder.binary, kw) || process_matches_keyword(&holder.app_name, kw);
        if let Some(kw) = keywords.iter().find(|kw| matches(kw)) {
            push_detection(&mut found, Detection::new(friendly_name(kw), process_name(holder), holder.evidence()));
        } else if BROWSER_KEYWORDS.iter().any(|kw| matches(kw)) {
            // Without a PID the stream cannot be tied to a browser; stay silent.
            let Some(pid) = holder.pid else { continue };
            let mut lineage = vec![pid];
            while lineage.len() < 16 {
                match parent_of(*lineage.last().unwrap()) {
                    Some(parent) if parent > 1 && !lineage.contains(&parent) => lineage.push(parent),
                    _ => break,
                }
            }
            let process = process_name(holder);
            let mut calls = alerted
                .iter()
                .filter(|call| call.process == process && call.browser_pid.is_some_and(|pid| lineage.contains(&pid)))
                .peekable();
            if calls.peek().is_none() {
                new_browsers.push((*holder, lineage));
                continue;
            }
            for call in calls {
                push_detection(&mut found, Detection { evidence: holder.evidence(), ..call.clone() });
            }
        }
    }
    if new_browsers.is_empty() {
        return Some(found);
    }
    let Some(windows) = window_titles() else { return Some(found) };
    for (holder, lineage) in new_browsers {
        if let Some((service, window_pid)) = windows
            .iter()
            .filter(|(window_pid, _)| lineage.contains(window_pid))
            .find_map(|(window_pid, title)| Some((browser_meeting_service(title)?, *window_pid)))
        {
            let detection = Detection::new(service, process_name(holder), holder.evidence());
            push_detection(&mut found, Detection { browser_pid: Some(window_pid), ..detection });
        }
    }
    Some(found)
}

/// Window ids from `xprop -root _NET_CLIENT_LIST`.
#[cfg(any(target_os = "linux", test))]
fn parse_xprop_client_list(out: &str) -> Vec<String> {
    out.split_once('#')
        .map(|(_, ids)| {
            ids.split(',')
                .map(|id| id.trim().to_string())
                .filter(|id| id.starts_with("0x"))
                .collect()
        })
        .unwrap_or_default()
}

/// `(pid, title)` from `xprop -id <w> _NET_WM_PID _NET_WM_NAME`.
#[cfg(any(target_os = "linux", test))]
fn parse_xprop_window(out: &str) -> Option<(u32, String)> {
    let mut pid = None;
    let mut title = None;
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("_NET_WM_PID(CARDINAL) = ") {
            pid = rest.trim().parse::<u32>().ok();
        } else if let Some(rest) = line.strip_prefix("_NET_WM_NAME(UTF8_STRING) = ") {
            let quoted = rest.trim().strip_prefix('"').and_then(|r| r.strip_suffix('"'))?;
            title = Some(unescape_xprop(quoted));
        }
    }
    Some((pid?, title?))
}

/// Undo xprop's quoting of a string value: `\"`, `\\`, `\n`, and `\ooo`
/// octal bytes, which xprop prints for non-ASCII text when the locale is not
/// UTF-8 (for example when the app runs with `LANG` unset).
#[cfg(any(target_os = "linux", test))]
fn unescape_xprop(quoted: &str) -> String {
    let bytes = quoted.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 == bytes.len() {
            out.push(bytes[i]);
            i += 1;
        } else if let Some(octal) = bytes.get(i + 1..i + 4).filter(|d| d.iter().all(|b| (b'0'..=b'7').contains(b))) {
            out.push(octal.iter().fold(0u8, |byte, digit| byte.wrapping_mul(8).wrapping_add(digit - b'0')));
            i += 4;
        } else {
            out.push(if bytes[i + 1] == b'n' { b'\n' } else { bytes[i + 1] });
            i += 2;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `(pid, title)` from `wmctrl -lp` (`<id> <desktop> <pid> <host> <title>`).
#[cfg(any(target_os = "linux", test))]
fn parse_wmctrl_windows(out: &str) -> Vec<(u32, String)> {
    out.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let _id = fields.next()?;
            let _desktop = fields.next()?;
            let pid: u32 = fields.next()?.parse().ok().filter(|pid| *pid != 0)?;
            let _host = fields.next()?;
            let title = fields.collect::<Vec<_>>().join(" ");
            (!title.is_empty()).then_some((pid, title))
        })
        .collect()
}

/// Run a helper binary found on `PATH` with a deadline; a wedged PipeWire or
/// X server must not stall the monitor loop. The deadline covers both the
/// output and the exit: a helper still running at the deadline is killed and
/// reaped, even one that has already closed its stdout. `Ok(None)` when it
/// ran and failed; `Err` of kind `TimedOut` when it ran out of time; any other
/// `Err` when it cannot be spawned (not installed).
#[cfg(target_os = "linux")]
fn run_with_timeout(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> std::io::Result<Option<String>> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = std::time::Instant::now() + timeout;
    let output = rx.recv_timeout(timeout).ok();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if output.is_some() && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            // Past the deadline (or no output by then): kill and reap.
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    match (output, status) {
        (Some(buf), Some(status)) if status.success() => Ok(Some(String::from_utf8_lossy(&buf).into_owned())),
        (Some(_), Some(_)) => Ok(None),
        _ => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{program} ran past {timeout:?}"))),
    }
}

/// Runs a helper binary with a deadline: `run_with_timeout`, or a test's stand-in.
#[cfg(target_os = "linux")]
type RunHelper<'a> = &'a dyn Fn(&str, &[&str], std::time::Duration) -> std::io::Result<Option<String>>;

/// What the X11 window lookup found.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum WindowTitles {
    /// Visible top-level windows as `(pid, title)`.
    Listed(Vec<(u32, String)>),
    /// Neither `xprop` nor `wmctrl` is installed.
    NoHelper,
    /// The helpers ran but no X server answered: a Wayland session without
    /// XWayland, or no `DISPLAY`.
    Unanswered,
    /// The deadline passed: windows left unread prove nothing.
    TimedOut,
}

/// Visible X11 top-level windows, via `xprop`, falling back to `wmctrl -lp`.
/// The whole lookup, the fallback included, has one deadline `budget` from
/// now: an X server that stops answering costs one budget, not one per window.
#[cfg(target_os = "linux")]
fn x11_window_titles(run: RunHelper, budget: std::time::Duration) -> WindowTitles {
    let deadline = std::time::Instant::now() + budget;
    let left = || Some(deadline.saturating_duration_since(std::time::Instant::now())).filter(|d| !d.is_zero());
    let (mut spawned, mut answered) = (false, false);
    let mut lookup = |args: &[&str]| {
        let out = left().and_then(|timeout| match run(args[0], &args[1..], timeout) {
            Ok(out) => {
                spawned = true;
                out
            }
            Err(_) => None,
        });
        answered |= out.is_some();
        out
    };
    let mut windows = Vec::new();
    if let Some(list) = lookup(&["xprop", "-root", "_NET_CLIENT_LIST"]) {
        for id in parse_xprop_client_list(&list) {
            let props = lookup(&["xprop", "-id", &id, "_NET_WM_PID", "_NET_WM_NAME"]);
            windows.extend(props.and_then(|out| parse_xprop_window(&out)));
        }
    }
    if windows.is_empty() {
        if let Some(out) = lookup(&["wmctrl", "-lp"]) {
            windows = parse_wmctrl_windows(&out);
        }
    }
    if left().is_none() {
        WindowTitles::TimedOut
    } else if answered {
        WindowTitles::Listed(windows)
    } else if spawned {
        WindowTitles::Unanswered
    } else {
        WindowTitles::NoHelper
    }
}

/// Linux scan through `run` (`run_with_timeout` in the app). `Ok(None)` when
/// `pw-dump` timed out or printed no snapshot: no evidence either way, so it
/// neither starts nor ends a call. `Err` when PipeWire is not the audio
/// server: `pw-dump` cannot be started (not installed), fails (no PipeWire
/// daemon answers), or lists no audio node (PipeWire running for screen
/// sharing only, beside PulseAudio). The caller then uses process names.
/// Once a snapshot has listed audio (`pipewire_audio_seen`), a failure or an
/// audio-less snapshot is an unknown scan instead (PipeWire restarting).
#[cfg(target_os = "linux")]
fn linux_scan(
    settings: &MeetingDetectionSettings,
    sys: &sysinfo::System,
    alerted: &[Detection],
    run: RunHelper,
    pipewire_audio_seen: &std::sync::atomic::AtomicBool,
) -> std::io::Result<Option<Vec<Detection>>> {
    let not_audio_server = |reason: &str| {
        if pipewire_audio_seen.load(Ordering::SeqCst) {
            Ok(None)
        } else {
            Err(std::io::Error::other(reason.to_string()))
        }
    };
    let json = match run("pw-dump", &[], std::time::Duration::from_secs(5)) {
        Ok(Some(json)) => json,
        Ok(None) => return not_audio_server("pw-dump could not reach PipeWire"),
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return Ok(None),
        Err(error) => return Err(error),
    };
    match pw_dump_has_audio_node(&json) {
        None => return Ok(None),
        Some(false) => return not_audio_server("PipeWire manages no audio"),
        Some(true) => pipewire_audio_seen.store(true, Ordering::SeqCst),
    }
    let parent_of = |pid: u32| {
        sys.process(sysinfo::Pid::from_u32(pid))
            .and_then(|p| p.parent())
            .map(|p| p.as_u32())
    };
    // Without window titles a browser holding the mic is not classified (no
    // browser calls); meeting apps are still detected from their streams.
    let mut window_titles = || match x11_window_titles(run, std::time::Duration::from_secs(2)) {
        WindowTitles::Listed(windows) => Some(windows),
        WindowTitles::TimedOut => None,
        WindowTitles::NoHelper => {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                log::warn!("Meeting detection: neither xprop nor wmctrl is installed; browser meetings are not detected")
            });
            Some(Vec::new())
        }
        WindowTitles::Unanswered => {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                log::warn!("Meeting detection: no X11 window titles (Wayland without XWayland?); browser meetings are not detected")
            });
            Some(Vec::new())
        }
    };
    Ok(linux_mic_meetings(&json, settings, std::process::id(), &parent_of, alerted, &mut window_titles))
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

    /// The calls prompted for and not yet ended.
    fn alerted_calls(&self) -> Vec<Detection> {
        self.alerted.iter().map(|call| call.detection.clone()).collect()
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

    #[test]
    fn browser_title_requires_meeting_context() {
        assert!(super::browser_title_is_meeting("Google Meet - Project Sync"));
        assert!(super::browser_title_is_meeting("Meeting | Microsoft Teams - Edge"));
        assert!(!super::browser_title_is_meeting("Meetily documentation - Chrome"));
        assert!(!super::browser_title_is_meeting("Microsoft Teams home - Edge"));
    }

    #[test]
    fn browser_title_recognizes_in_call_google_meet_code() {
        // While in a call Meet titles the tab "Meet - <code>", not "Google Meet".
        assert!(super::browser_title_is_meeting("Meet - abc-defg-hij — Mozilla Firefox"));
        assert_eq!(
            super::browser_meeting_service("Meet - abc-defg-hij - Google Chrome"),
            Some("Google Meet")
        );
        // Chrome on Linux shows an en dash after "Meet".
        assert_eq!(
            super::browser_meeting_service("Meet – fsn-hkkv-hay - Google Chrome"),
            Some("Google Meet")
        );
        assert!(super::browser_title_is_meeting("Meet — abc-defg-hij — Mozilla Firefox"));
        assert!(!super::browser_title_is_meeting("Meet the team - abc-defg - Chromium"));
        assert!(!super::browser_title_is_meeting("Weekly notes abc-defg-hij - Firefox"));
    }
}

/// Linux PipeWire mic-holder detection. Pure functions only: fixtures stand in
/// for `pw-dump`, the X11 window list and the process tree.
#[cfg(test)]
mod linux_mic_tests {
    use super::{
        linux_mic_meetings, parse_pw_dump_mic_holders, parse_wmctrl_windows,
        parse_xprop_client_list, parse_xprop_window, Detection, Evidence, MeetingDetectionSettings,
        MicHolder,
    };

    const SELF_PID: u32 = 999;

    fn stream(props: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "id": 80,
            "type": "PipeWire:Interface:Node",
            "info": { "state": "running", "props": props }
        })
    }

    fn dump(objects: Vec<serde_json::Value>) -> String {
        serde_json::Value::Array(objects).to_string()
    }

    fn no_parent(_: u32) -> Option<u32> {
        None
    }

    fn detect(json: &str, windows: Vec<(u32, String)>) -> Option<(String, String, bool)> {
        detect_with(json, windows, &no_parent, &MeetingDetectionSettings::default())
    }

    /// The single call detected as `(app, process, active_media)`, if any.
    fn detect_with(
        json: &str,
        windows: Vec<(u32, String)>,
        parent_of: &dyn Fn(u32) -> Option<u32>,
        settings: &MeetingDetectionSettings,
    ) -> Option<(String, String, bool)> {
        let found = detect_all(json, windows, parent_of, settings);
        assert!(found.len() <= 1, "expected at most one call: {found:?}");
        found.into_iter().next().map(|d| {
            let active_media = d.active_media();
            (d.app, d.process, active_media)
        })
    }

    fn detect_all(
        json: &str,
        windows: Vec<(u32, String)>,
        parent_of: &dyn Fn(u32) -> Option<u32>,
        settings: &MeetingDetectionSettings,
    ) -> Vec<Detection> {
        let mut titles = move || Some(windows.clone());
        linux_mic_meetings(json, settings, SELF_PID, parent_of, &[], &mut titles).unwrap_or_default()
    }

    /// Every call detected while `alerted` are the calls already prompted for;
    /// `windows` is `None` when the window list could not be read.
    fn detect_tracked(json: &str, alerted: &[Detection], windows: Option<Vec<(u32, String)>>) -> Vec<Detection> {
        let mut titles = move || windows.clone();
        linux_mic_meetings(json, &MeetingDetectionSettings::default(), SELF_PID, &no_parent, alerted, &mut titles)
            .expect("the snapshot parses")
    }

    fn zoom_dump() -> String {
        // Shape taken from `pw-dump` on PipeWire 1.x with pipewire-pulse: the
        // hardware source is an Audio/Source and must not count as a holder.
        dump(vec![
            serde_json::json!({ "id": 0, "type": "PipeWire:Interface:Core", "info": { "props": {} } }),
            serde_json::json!({
                "id": 52, "type": "PipeWire:Interface:Node",
                "info": { "state": "suspended", "props": {
                    "media.class": "Audio/Source",
                    "node.name": "alsa_input.pci-0000_00_1f.3.analog-stereo"
                }}
            }),
            stream(serde_json::json!({
                "media.class": "Stream/Input/Audio",
                "node.name": "ZOOM VoiceEngine",
                "media.name": "record",
                "application.name": "ZOOM VoiceEngine",
                "application.process.binary": "zoom",
                "application.process.id": 31337
            })),
        ])
    }

    #[test]
    fn meeting_app_holding_mic_is_detected() {
        assert_eq!(
            detect(&zoom_dump(), vec![]),
            Some(("Zoom".to_string(), "zoom".to_string(), true))
        );
    }

    #[test]
    fn electron_meeting_app_is_attributed_by_application_name() {
        // Nix-wrapped Electron apps report a generic binary.
        let json = dump(vec![stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "teams-for-linux",
            "application.name": "teams-for-linux",
            "application.process.binary": "electron",
            "application.process.id": 4000
        }))]);
        assert_eq!(
            detect(&json, vec![]),
            Some(("Microsoft Teams".to_string(), "electron".to_string(), true))
        );
    }

    #[test]
    fn no_mic_holder_means_no_meeting_even_with_meeting_app_running() {
        // Zoom idling in the tray holds no input stream.
        let json = dump(vec![serde_json::json!({
            "id": 52, "type": "PipeWire:Interface:Node",
            "info": { "props": { "media.class": "Audio/Source", "node.name": "alsa_input.usb-mic" } }
        })]);
        assert_eq!(detect(&json, vec![]), None);
    }

    fn firefox_dump(pid: u32) -> String {
        dump(vec![stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "Firefox",
            "media.name": "AudioCallbackDriver",
            "application.name": "Firefox",
            "application.process.binary": "firefox",
            "application.process.id": pid
        }))])
    }

    #[test]
    fn browser_with_meeting_window_title_is_detected() {
        let windows = vec![
            (4242, "Inbox - Mozilla Thunderbird".to_string()),
            (4242, "Meet - abc-defg-hij — Mozilla Firefox".to_string()),
        ];
        assert_eq!(
            detect(&firefox_dump(4242), windows),
            Some(("Google Meet".to_string(), "firefox".to_string(), true))
        );
    }

    #[test]
    fn browser_without_meeting_window_title_is_not_detected() {
        let windows = vec![(4242, "Voice memo recorder — Mozilla Firefox".to_string())];
        assert_eq!(detect(&firefox_dump(4242), windows), None);
    }

    /// A Meet call classified in the browser process 4242.
    fn meet(process: &str, evidence: Evidence) -> Detection {
        Detection { browser_pid: Some(4242), ..Detection::new("Google Meet", process, evidence) }
    }

    #[test]
    fn an_alerted_browser_call_is_kept_while_the_browser_holds_the_mic() {
        // The tab title changed (another tab in front): the mic stream is
        // still the call that was prompted for.
        let windows = vec![(4242, "Inbox - Mozilla Firefox".to_string())];
        let alerted = [meet("firefox", Evidence::MicActive)];
        assert_eq!(
            detect_tracked(&firefox_dump(4242), &alerted, Some(windows)),
            vec![meet("firefox", Evidence::MicActive)]
        );
    }

    #[test]
    fn an_alerted_browser_call_does_not_need_the_window_list() {
        let alerted = [meet("firefox", Evidence::MicActive)];
        let mut titles = || -> Option<Vec<(u32, String)>> { panic!("no new browser stream to classify") };
        let found = linux_mic_meetings(
            &firefox_dump(4242),
            &MeetingDetectionSettings::default(),
            SELF_PID,
            &no_parent,
            &alerted,
            &mut titles,
        );
        assert_eq!(found, Some(vec![meet("firefox", Evidence::MicActive)]));
    }

    #[test]
    fn a_stream_in_a_child_of_the_calls_browser_keeps_the_call() {
        // Chrome captures in a child process of the window owner.
        let parent_of = |pid: u32| (pid == 4243).then_some(4242);
        let alerted = [meet("firefox", Evidence::MicActive)];
        let mut titles = || Some(vec![]);
        let settings = MeetingDetectionSettings::default();
        let found = linux_mic_meetings(&firefox_dump(4243), &settings, SELF_PID, &parent_of, &alerted, &mut titles);
        assert_eq!(found, Some(alerted.to_vec()));
    }

    #[test]
    fn another_instance_of_the_browser_does_not_keep_an_alerted_call() {
        // The call was classified in Firefox 4242; a second Firefox (another
        // profile, 5555) now records a voice memo.
        let windows = vec![(4242, "Meet - abc-defg-hij — Mozilla Firefox".to_string())];
        let alerted = detect_tracked(&firefox_dump(4242), &[], Some(windows));
        assert_eq!(alerted.len(), 1);
        let windows = vec![(5555, "Voice memo recorder — Mozilla Firefox".to_string())];
        assert_eq!(detect_tracked(&firefox_dump(5555), &alerted, Some(windows)), vec![]);
    }

    #[test]
    fn an_alerted_browser_call_ends_when_the_browser_releases_the_mic() {
        let alerted = [meet("firefox", Evidence::MicActive)];
        assert_eq!(detect_tracked(&dump(vec![]), &alerted, None), vec![]);
    }

    #[test]
    fn two_alerted_calls_in_one_browser_are_both_kept() {
        let zoom_web = Detection { app: "Zoom".to_string(), ..meet("firefox", Evidence::MicActive) };
        let alerted = [meet("firefox", Evidence::MicActive), zoom_web.clone()];
        assert_eq!(detect_tracked(&firefox_dump(4242), &alerted, None), alerted.to_vec());
    }

    #[test]
    fn without_the_window_list_new_browser_calls_are_skipped_and_native_calls_kept() {
        let mut objects: Vec<serde_json::Value> = serde_json::from_str(&firefox_dump(4242)).unwrap();
        objects.push(zoom_stream());
        assert_eq!(
            detect_tracked(&dump(objects), &[], None),
            vec![Detection::new("Zoom", "zoom", Evidence::MicActive)]
        );
    }

    #[test]
    fn an_alerted_native_call_does_not_claim_a_browser_stream() {
        let alerted = [Detection::new("Zoom", "zoom", Evidence::MicActive)];
        assert_eq!(detect_tracked(&firefox_dump(4242), &alerted, Some(vec![])), vec![]);
    }

    #[test]
    fn browser_meeting_title_of_another_process_does_not_count() {
        let windows = vec![(7777, "Meet - abc-defg-hij - Google Chrome".to_string())];
        assert_eq!(detect(&firefox_dump(4242), windows), None);
    }

    #[test]
    fn chrome_audio_service_child_is_attributed_to_browser_window() {
        // Chrome records from its audio-service utility process; the X11
        // window belongs to the parent browser process.
        let json = dump(vec![stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "Google Chrome input",
            "application.name": "Google Chrome",
            "application.process.binary": "chrome",
            "application.process.id": 5001
        }))]);
        let parent_of = |pid: u32| match pid {
            5001 => Some(5000),
            5000 => Some(1),
            _ => None,
        };
        let windows = vec![(5000, "Zoom Meeting - Google Chrome".to_string())];
        assert_eq!(
            detect_with(&json, windows, &parent_of, &MeetingDetectionSettings::default()),
            Some(("Zoom".to_string(), "chrome".to_string(), true))
        );
    }

    #[test]
    fn monitor_and_peak_meter_streams_are_ignored() {
        let monitor_flag = dump(vec![stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "zoom",
            "application.process.binary": "zoom",
            "stream.monitor": true
        }))]);
        let monitor_target = dump(vec![stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "zoom-share-audio",
            "target.object": "alsa_output.pci-0000_00_1f.3.analog-stereo.monitor",
            "application.process.binary": "zoom"
        }))]);
        let capture_sink = dump(vec![stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "zoom-loopback",
            "stream.capture.sink": "true",
            "application.process.binary": "zoom"
        }))]);
        let peak_meter = dump(vec![stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "Zoom",
            "media.name": "Peak detect",
            "application.process.binary": "zoom"
        }))]);
        for json in [monitor_flag, monitor_target, capture_sink, peak_meter] {
            assert_eq!(detect(&json, vec![]), None, "{json}");
        }
        let speakerphone = dump(vec![stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "Zoom speakerphone input",
            "application.process.binary": "zoom"
        }))]);
        assert!(detect(&speakerphone, vec![]).is_some());
    }

    #[test]
    fn our_own_capture_stream_is_ignored() {
        let by_pid = dump(vec![stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "Microphone",
            "application.name": "Zoom",
            "application.process.binary": "zoom",
            "application.process.id": SELF_PID
        }))]);
        let by_name = dump(vec![stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "Meetily",
            "application.name": "Meetily",
            "application.process.binary": ".meetily-wrapped",
            "application.process.id": 1234
        }))]);
        assert_eq!(detect(&by_pid, vec![]), None);
        // A user keyword like "meet" would otherwise match ".meetily-wrapped".
        let settings = MeetingDetectionSettings {
            meeting_apps: vec!["meet".to_string()],
            ..MeetingDetectionSettings::default()
        };
        assert_eq!(detect_with(&by_name, vec![], &no_parent, &settings), None);
    }

    #[test]
    fn ignored_apps_are_respected() {
        let settings = MeetingDetectionSettings {
            ignored_apps: vec!["zoom".to_string()],
            ..MeetingDetectionSettings::default()
        };
        assert_eq!(detect_with(&zoom_dump(), vec![], &no_parent, &settings), None);
    }

    #[test]
    fn malformed_pw_dump_yields_no_detection() {
        for json in ["", "not json", "{\"id\": 1}", "[{\"id\": 1,", "[1, \"two\"]"] {
            assert_eq!(detect(json, vec![]), None, "{json:?}");
        }
        assert_eq!(parse_pw_dump_mic_holders("not json"), None);
        assert_eq!(parse_pw_dump_mic_holders("[1, \"two\"]"), Some(vec![]));
    }

    #[test]
    fn holder_attribution_falls_back_to_client_props() {
        // Observed on PipeWire 1.x: ALSA/pulse stream nodes may carry only
        // client.id, with application.* on the client. pipewire.sec.pid there
        // is the pipewire-pulse server's PID, not the app's, so it is unused.
        let json = dump(vec![
            serde_json::json!({
                "id": 75, "type": "PipeWire:Interface:Client",
                "info": { "props": {
                    "application.name": "Slack",
                    "application.process.binary": "slack",
                    "application.process.id": 60606,
                    "pipewire.sec.pid": 4369
                }}
            }),
            stream(serde_json::json!({
                "media.class": "Stream/Input/Audio",
                "node.name": "WEBRTC VoiceEngine",
                "client.id": 75
            })),
        ]);
        assert_eq!(
            parse_pw_dump_mic_holders(&json),
            Some(vec![MicHolder {
                binary: "slack".to_string(),
                app_name: "slack".to_string(),
                pid: Some(60606),
                capturing: true,
            }])
        );
    }

    fn with_state(stream: serde_json::Value, state: &str) -> serde_json::Value {
        let mut stream = stream;
        stream["info"]["state"] = serde_json::json!(state);
        stream
    }

    fn zoom_stream() -> serde_json::Value {
        stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "ZOOM VoiceEngine",
            "application.name": "ZOOM VoiceEngine",
            "application.process.binary": "zoom",
            "application.process.id": 31337
        }))
    }

    #[test]
    fn idle_or_suspended_stream_is_held_but_not_capturing() {
        let settings = MeetingDetectionSettings::default();
        for state in ["idle", "suspended"] {
            let json = dump(vec![with_state(zoom_stream(), state)]);
            assert_eq!(
                detect_all(&json, vec![], &no_parent, &settings),
                vec![Detection::new("Zoom", "zoom", Evidence::MicIdle)],
                "{state}"
            );
        }
        let running = dump(vec![zoom_stream()]);
        assert_eq!(
            detect_all(&running, vec![], &no_parent, &settings),
            vec![Detection::new("Zoom", "zoom", Evidence::MicActive)]
        );
    }

    #[test]
    fn muted_browser_meeting_is_idle_evidence() {
        // Chrome keeps its Meet capture stream but idles it while muted.
        let json = dump(vec![with_state(
            stream(serde_json::json!({
                "media.class": "Stream/Input/Audio",
                "node.name": "Google Chrome input",
                "application.name": "Google Chrome",
                "application.process.binary": "chrome",
                "application.process.id": 5000
            })),
            "idle",
        )]);
        let windows = vec![(5000, "Meet – fsn-hkkv-hay - Google Chrome".to_string())];
        assert_eq!(
            detect_all(&json, windows, &no_parent, &MeetingDetectionSettings::default()),
            vec![Detection { browser_pid: Some(5000), ..Detection::new("Google Meet", "chrome", Evidence::MicIdle) }]
        );
    }

    #[test]
    fn every_call_holding_the_mic_is_reported_once() {
        let slack = stream(serde_json::json!({
            "media.class": "Stream/Input/Audio",
            "node.name": "WEBRTC VoiceEngine",
            "application.name": "Slack",
            "application.process.binary": "slack",
            "application.process.id": 60606
        }));
        // Two Zoom streams, one idle: one Zoom call, capturing.
        let json = dump(vec![with_state(zoom_stream(), "idle"), zoom_stream(), slack]);
        assert_eq!(
            detect_all(&json, vec![], &no_parent, &MeetingDetectionSettings::default()),
            vec![
                Detection::new("Zoom", "zoom", Evidence::MicActive),
                Detection::new("Slack", "slack", Evidence::MicActive),
            ]
        );
    }

    #[test]
    fn parses_xprop_client_list_and_window_properties() {
        assert_eq!(
            parse_xprop_client_list("_NET_CLIENT_LIST(WINDOW): window id # 0x1e00003, 0x2400004\n"),
            vec!["0x1e00003".to_string(), "0x2400004".to_string()]
        );
        assert_eq!(parse_xprop_client_list("_NET_CLIENT_LIST:  not found.\n"), Vec::<String>::new());
        let props = "_NET_WM_PID(CARDINAL) = 4242\n_NET_WM_NAME(UTF8_STRING) = \"Meet - abc-defg-hij \\\"Q4\\\" — Mozilla Firefox\"\n";
        assert_eq!(
            parse_xprop_window(props),
            Some((4242, "Meet - abc-defg-hij \"Q4\" — Mozilla Firefox".to_string()))
        );
        assert_eq!(parse_xprop_window("_NET_WM_PID:  not found.\n_NET_WM_NAME(UTF8_STRING) = \"x\"\n"), None);
    }

    #[test]
    fn xprop_octal_escapes_from_a_non_utf8_locale_are_decoded() {
        // `LC_ALL=C xprop` prints Chrome's in-call title with the en dash as
        // octal bytes (seen against Xvfb with xprop 1.2.8).
        let props = "_NET_WM_PID(CARDINAL) = 4242\n_NET_WM_NAME(UTF8_STRING) = \"Meet \\342\\200\\223 fsn-hkkv-hay \\\\ \\\"x\\\" - Google Chrome\"\n";
        assert_eq!(
            parse_xprop_window(props),
            Some((4242, "Meet – fsn-hkkv-hay \\ \"x\" - Google Chrome".to_string()))
        );
    }

    #[test]
    fn parses_wmctrl_window_list() {
        let out = "0x01e00003  0 4242   host Meet - abc-defg-hij — Mozilla Firefox\n0x02400004 -1 0      host Desktop\nbad line\n";
        assert_eq!(
            parse_wmctrl_windows(out),
            vec![(4242, "Meet - abc-defg-hij — Mozilla Firefox".to_string())]
        );
    }
}

/// The helper deadline, against `sh` standing in for pw-dump/xprop/wmctrl.
#[cfg(all(test, target_os = "linux"))]
mod helper_timeout_tests {
    use super::run_with_timeout;
    use std::time::{Duration, Instant};

    #[test]
    fn helper_output_is_returned() {
        let out = run_with_timeout("sh", &["-c", "echo hello"], Duration::from_secs(5)).unwrap();
        assert_eq!(out.as_deref(), Some("hello\n"));
    }

    #[test]
    fn helper_that_closes_stdout_then_stalls_is_killed_at_the_deadline() {
        let started = Instant::now();
        let out = run_with_timeout("sh", &["-c", "exec >&-; exec sleep 30"], Duration::from_millis(500));
        let elapsed = started.elapsed();
        assert_eq!(out.map_err(|e| e.kind()), Err(std::io::ErrorKind::TimedOut), "a timeout, not a failure");
        assert!(elapsed < Duration::from_secs(5), "returned after {elapsed:?}");
    }

    #[test]
    fn helper_that_holds_stdout_open_is_killed_at_the_deadline() {
        let started = Instant::now();
        let out = run_with_timeout("sh", &["-c", "exec sleep 30"], Duration::from_millis(500));
        assert_eq!(out.map_err(|e| e.kind()), Err(std::io::ErrorKind::TimedOut), "a timeout, not a failure");
        assert!(started.elapsed() < Duration::from_secs(5), "returned after {:?}", started.elapsed());
    }

    #[test]
    fn a_helper_that_fails_gives_no_output() {
        let out = run_with_timeout("sh", &["-c", "echo partial; exit 3"], Duration::from_secs(5)).unwrap();
        assert_eq!(out, None);
    }
}

/// The Linux scan with stand-ins for `pw-dump`, `xprop` and `wmctrl`.
#[cfg(all(test, target_os = "linux"))]
mod linux_scan_tests {
    use super::{linux_scan, x11_window_titles, Detection, Evidence, MeetingDetectionSettings, WindowTitles};
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    /// The scan when `pw-dump` printed `pw_dump`.
    fn scan_with(pw_dump: &'static str) -> Option<Vec<Detection>> {
        let sys = sysinfo::System::new();
        let run = move |program: &str, _: &[&str], _: Duration| -> std::io::Result<Option<String>> {
            assert_eq!(program, "pw-dump", "nothing else runs when no browser holds the mic");
            Ok(Some(pw_dump.to_string()))
        };
        linux_scan(&MeetingDetectionSettings::default(), &sys, &[], &run, &AtomicBool::new(false)).expect("PipeWire is the audio server")
    }

    fn scan_result(pw_dump: std::io::Result<Option<String>>) -> std::io::Result<Option<Vec<Detection>>> {
        let sys = sysinfo::System::new();
        let pw_dump = std::sync::Mutex::new(Some(pw_dump));
        let run = move |_: &str, _: &[&str], _: Duration| -> std::io::Result<Option<String>> {
            pw_dump.lock().unwrap().take().expect("pw-dump runs once")
        };
        linux_scan(&MeetingDetectionSettings::default(), &sys, &[], &run, &AtomicBool::new(false))
    }

    /// `pw-dump` installed but no PipeWire daemon: it exits non-zero at once
    /// (`can't connect: Host is down`, status 255). That is no PipeWire, so
    /// the caller uses process names, not an unknown scan every time.
    #[test]
    fn a_pw_dump_that_ran_and_failed_means_no_pipewire() {
        assert!(scan_result(Ok(None)).is_err());
    }

    #[test]
    fn a_timed_out_pw_dump_is_an_unknown_scan() {
        let timed_out = std::io::Error::new(std::io::ErrorKind::TimedOut, "deadline");
        assert_eq!(scan_result(Err(timed_out)).unwrap(), None);
    }

    /// PipeWire running for screen sharing only, beside PulseAudio: it has no
    /// audio node at all, so it says nothing about who holds the mic.
    #[test]
    fn a_snapshot_without_audio_nodes_means_pipewire_is_not_the_audio_server() {
        let json = serde_json::json!([
            { "id": 0, "type": "PipeWire:Interface:Core", "info": { "props": {} } },
            { "id": 30, "type": "PipeWire:Interface:Client", "info": { "props": { "application.name": "xdg-desktop-portal" } } },
            { "id": 40, "type": "PipeWire:Interface:Node", "info": { "props": { "media.class": "Video/Source", "node.name": "v4l2_input" } } }
        ]);
        assert!(scan_result(Ok(Some(json.to_string()))).is_err());
    }

    /// Once PipeWire has shown audio, a failed `pw-dump` (daemon restarting)
    /// or a snapshot without audio nodes (not set up again yet) is an unknown
    /// scan: falling back to process names would prompt for apps idling in
    /// the tray.
    #[test]
    fn after_pipewire_showed_audio_a_failure_is_an_unknown_scan() {
        let sys = sysinfo::System::new();
        let seen = AtomicBool::new(false);
        let scan = |pw_dump: Option<String>| {
            let run = move |_: &str, _: &[&str], _: Duration| -> std::io::Result<Option<String>> { Ok(pw_dump.clone()) };
            linux_scan(&MeetingDetectionSettings::default(), &sys, &[], &run, &seen).map_err(|e| e.to_string())
        };
        let speakers = r#"[{"id": 50, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink"}}}]"#;
        assert_eq!(scan(Some(speakers.into())), Ok(Some(vec![])));
        assert_eq!(scan(None), Ok(None), "pw-dump failed");
        assert_eq!(scan(Some("[]".into())), Ok(None), "no audio node");
    }

    #[test]
    fn unparseable_pw_dump_output_is_no_snapshot() {
        for out in ["", "not json", "{\"id\": 1}", "[{\"id\": 1,"] {
            assert_eq!(scan_with(out), None, "{out:?}");
        }
    }

    #[test]
    fn a_snapshot_without_mic_holders_is_an_empty_scan() {
        let speakers_only = r#"[{"id": 50, "type": "PipeWire:Interface:Node",
            "info": {"props": {"media.class": "Audio/Sink", "node.name": "alsa_output.pci-0000_00_1f.3.analog-stereo"}}}]"#;
        assert_eq!(scan_with(speakers_only), Some(vec![]));
    }

    /// A browser holding the mic is a call only with a meeting window: when
    /// the window list could not be read in time, a new browser stream is
    /// skipped, and the calls that need no window are still reported.
    #[test]
    fn a_browser_stream_whose_windows_were_not_read_in_time_is_skipped() {
        let streams = serde_json::json!([
            {
                "id": 80,
                "type": "PipeWire:Interface:Node",
                "info": { "state": "running", "props": {
                    "media.class": "Stream/Input/Audio",
                    "application.name": "Firefox",
                    "application.process.binary": "firefox",
                    "application.process.id": 4242
                }}
            },
            {
                "id": 81,
                "type": "PipeWire:Interface:Node",
                "info": { "state": "running", "props": {
                    "media.class": "Stream/Input/Audio",
                    "application.name": "ZOOM VoiceEngine",
                    "application.process.binary": "zoom",
                    "application.process.id": 31337
                }}
            }
        ])
        .to_string();
        let sys = sysinfo::System::new();
        let run = move |program: &str, args: &[&str], timeout: Duration| -> std::io::Result<Option<String>> {
            match (program, args.first().copied()) {
                ("pw-dump", _) => Ok(Some(streams.clone())),
                ("xprop", Some("-root")) => Ok(Some("_NET_CLIENT_LIST(WINDOW): window id # 0x1, 0x2\n".into())),
                // The X server stops answering.
                _ => {
                    std::thread::sleep(timeout);
                    Ok(None)
                }
            }
        };
        let scan = linux_scan(&MeetingDetectionSettings::default(), &sys, &[], &run, &AtomicBool::new(false)).unwrap();
        assert_eq!(scan, Some(vec![Detection::new("Zoom", "zoom", Evidence::MicActive)]));
    }

    #[test]
    fn windows_read_in_time_are_listed() {
        let run = |program: &str, args: &[&str], _: Duration| -> std::io::Result<Option<String>> {
            Ok(match (program, args.first().copied(), args.get(1).copied()) {
                ("xprop", Some("-root"), _) => Some("_NET_CLIENT_LIST(WINDOW): window id # 0x1, 0x2\n".into()),
                ("xprop", _, Some("0x1")) => Some("_NET_WM_PID(CARDINAL) = 7\n_NET_WM_NAME(UTF8_STRING) = \"Meet\"\n".into()),
                // A window closed between the list and its lookup.
                _ => None,
            })
        };
        assert_eq!(
            x11_window_titles(&run, Duration::from_secs(2)),
            WindowTitles::Listed(vec![(7, "Meet".to_string())])
        );
    }

    #[test]
    fn the_window_lookup_has_one_deadline_for_all_windows() {
        let ids: Vec<String> = (1..=20).map(|i| format!("0x{i:x}")).collect();
        let root = format!("_NET_CLIENT_LIST(WINDOW): window id # {}\n", ids.join(", "));
        let run = |program: &str, args: &[&str], timeout: Duration| -> std::io::Result<Option<String>> {
            match (program, args.first().copied()) {
                ("xprop", Some("-root")) => Ok(Some(root.clone())),
                // An X server that stopped answering after the client list:
                // every lookup runs into the deadline it is given.
                _ => {
                    std::thread::sleep(timeout);
                    Ok(None)
                }
            }
        };
        let budget = Duration::from_millis(200);
        let started = Instant::now();
        assert_eq!(x11_window_titles(&run, budget), WindowTitles::TimedOut, "out of time: nothing is known");
        let elapsed = started.elapsed();
        assert!(elapsed < budget * 3, "the lookup took {elapsed:?} on a {budget:?} budget");
    }

    fn firefox_and_zoom_streams() -> String {
        serde_json::json!([
            {
                "id": 80,
                "type": "PipeWire:Interface:Node",
                "info": { "state": "running", "props": {
                    "media.class": "Stream/Input/Audio",
                    "application.name": "Firefox",
                    "application.process.binary": "firefox",
                    "application.process.id": 4242
                }}
            },
            {
                "id": 81,
                "type": "PipeWire:Interface:Node",
                "info": { "state": "running", "props": {
                    "media.class": "Stream/Input/Audio",
                    "application.name": "ZOOM VoiceEngine",
                    "application.process.binary": "zoom",
                    "application.process.id": 31337
                }}
            }
        ])
        .to_string()
    }

    fn not_installed() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::NotFound, "not installed")
    }

    #[test]
    fn without_pw_dump_the_scan_reports_the_error_so_process_names_are_used() {
        let sys = sysinfo::System::new();
        let run = |_: &str, _: &[&str], _: Duration| -> std::io::Result<Option<String>> { Err(not_installed()) };
        assert!(linux_scan(&MeetingDetectionSettings::default(), &sys, &[], &run, &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn without_xprop_or_wmctrl_there_is_no_window_list() {
        let run = |_: &str, _: &[&str], _: Duration| -> std::io::Result<Option<String>> { Err(not_installed()) };
        assert_eq!(x11_window_titles(&run, Duration::from_secs(2)), WindowTitles::NoHelper);
    }

    #[test]
    fn without_an_x_server_answering_there_is_no_window_list() {
        // Wayland without XWayland: the helpers run but cannot open a display.
        let run = |_: &str, _: &[&str], _: Duration| -> std::io::Result<Option<String>> { Ok(None) };
        assert_eq!(x11_window_titles(&run, Duration::from_secs(2)), WindowTitles::Unanswered);
    }

    #[test]
    fn an_x_server_without_windows_is_an_empty_list() {
        let run = |program: &str, _: &[&str], _: Duration| -> std::io::Result<Option<String>> {
            Ok(match program {
                "xprop" => Some("_NET_CLIENT_LIST(WINDOW): window id # \n".into()),
                _ => Some(String::new()),
            })
        };
        assert_eq!(x11_window_titles(&run, Duration::from_secs(2)), WindowTitles::Listed(vec![]));
    }

    /// No window titles (no X11 helpers, or Wayland without XWayland): a
    /// browser holding the mic is not a call, a meeting app still is.
    #[test]
    fn without_window_titles_native_calls_are_still_detected() {
        for helpers_installed in [false, true] {
            let streams = firefox_and_zoom_streams();
            let sys = sysinfo::System::new();
            let run = move |program: &str, _: &[&str], _: Duration| -> std::io::Result<Option<String>> {
                match program {
                    "pw-dump" => Ok(Some(streams.clone())),
                    _ if helpers_installed => Ok(None),
                    _ => Err(not_installed()),
                }
            };
            let scan = linux_scan(&MeetingDetectionSettings::default(), &sys, &[], &run, &AtomicBool::new(false)).unwrap();
            assert_eq!(
                scan,
                Some(vec![Detection::new("Zoom", "zoom", Evidence::MicActive)]),
                "helpers installed: {helpers_installed}"
            );
        }
    }

    #[test]
    fn the_process_snapshot_knows_parents() {
        // Chrome captures in a child of the process that owns the window.
        let sys = super::process_snapshot();
        let parent = sys.process(sysinfo::Pid::from_u32(std::process::id())).and_then(|p| p.parent());
        assert!(parent.is_some(), "the test process has a parent");
    }
}

/// Live checks against the running PipeWire and X11 session. Ignored by
/// default: they need `pw-dump`, `xprop` and a desktop session.
#[cfg(all(test, target_os = "linux"))]
mod linux_live_tests {
    #[test]
    #[ignore]
    fn live_pw_dump_parses() {
        let json = super::run_with_timeout("pw-dump", &[], std::time::Duration::from_secs(5))
            .expect("pw-dump installed")
            .expect("pw-dump succeeded");
        let holders = super::parse_pw_dump_mic_holders(&json).expect("pw-dump output parses");
        eprintln!("live mic holders: {holders:?}");
    }

    #[test]
    #[ignore]
    fn live_x11_window_titles_are_listed() {
        let super::WindowTitles::Listed(windows) =
            super::x11_window_titles(&super::run_with_timeout, std::time::Duration::from_secs(2))
        else {
            panic!("no window list");
        };
        eprintln!("live windows: {}", windows.len());
        assert!(!windows.is_empty(), "expected visible X11 windows with _NET_WM_PID");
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

    /// The only test that touches the monitor's global tracker.
    #[tokio::test]
    async fn stopping_detection_forgets_the_calls_it_prompted_for() {
        let t0 = Instant::now();
        let mut monitor = DetectionTracker::for_monitor();
        assert_eq!(monitor.observe(&[zoom(Process)], t0), detected(zoom(Process)));
        *super::TRACKER.lock().unwrap() = Some(monitor);

        super::stop_meeting_detection().await.unwrap();

        // Re-enabled later while Zoom is in a (new) call: it is prompted for.
        let events = super::TRACKER
            .lock()
            .unwrap()
            .get_or_insert_with(DetectionTracker::for_monitor)
            .observe(&[zoom(Process)], t0 + secs(3600));
        assert_eq!(events, detected(zoom(Process)));
    }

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
            let alerted = TRACKER.lock().unwrap().as_ref().map(DetectionTracker::alerted_calls).unwrap_or_default();
            let scan = match tokio::task::spawn_blocking(move || scan_for_meeting_apps(&scan_settings, &alerted)).await {
                Ok(scan) => scan,
                Err(error) => { log::warn!("Meeting detection scan failed: {error}"); None }
            };
            let now = std::time::Instant::now();
            // Prompts once per meeting rather than every tick (see
            // DetectionTracker). A scan without a snapshot says nothing about
            // any call: it neither starts nor ends one.
            let (events, dwell_remaining) = {
                let mut tracker = TRACKER.lock().unwrap();
                // Checked under the lock: a stopped loop must not refill the
                // tracker that `stop_monitor` cleared.
                if MONITOR_GENERATION.load(Ordering::SeqCst) != generation { break; }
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
        stop_monitor();
    }
    Ok(())
}

/// Stop the monitor and forget the calls it prompted for, so detection turned
/// on again later prompts for the calls it then finds. A restart with new
/// settings (`start_monitor`) keeps them.
fn stop_monitor() {
    let mut tracker = TRACKER.lock().unwrap();
    MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst);
    *tracker = None;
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
    stop_monitor();
    Ok(())
}
