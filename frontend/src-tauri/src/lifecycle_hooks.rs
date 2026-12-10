//! User-configured lifecycle hooks.
//!
//! The user lists commands in `hooks.json` in the data root (`paths.rs`), and
//! Meetily runs them when a meeting app is detected or ends and when a
//! recording starts or stops. docs/HOOKS.md is the user-facing contract.
//!
//! Ownership and ordering: callers only enqueue an event. One worker task owns
//! the queue and runs hooks one at a time, in event order and then config
//! order, so a `recording_stopped` hook never overtakes the `recording_started`
//! hook of the same recording. A slow, failing or hanging hook therefore never
//! delays, blocks or vetoes recording; each one is bounded by its timeout.
//!
//! A hook is an argv list started without a shell, so configured arguments and
//! meeting titles are never shell-interpreted. The file is re-read for each
//! event and never written by the app.

use crate::notifications::commands::NotificationManagerState;
use serde::{Deserialize, Serialize, Serializer};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, Runtime};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub const SCHEMA_VERSION: u32 = 1;
const HOOKS_FILE: &str = "hooks.json";
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Output kept per stream for the log. Reading continues past it so a chatty
/// hook never blocks on a full pipe.
const OUTPUT_LIMIT: usize = 16 * 1024;
/// How long to keep reading output after the hook exits. A process the hook
/// started in the background can inherit the pipes and hold them open.
const OUTPUT_GRACE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    MeetingDetected,
    MeetingEnded,
    RecordingStarted,
    RecordingStopped,
}

impl HookEvent {
    fn as_str(self) -> &'static str {
        match self {
            Self::MeetingDetected => "meeting_detected",
            Self::MeetingEnded => "meeting_ended",
            Self::RecordingStarted => "recording_started",
            Self::RecordingStopped => "recording_stopped",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct MeetingInfo {
    pub title: Option<String>,
    #[serde(serialize_with = "lossy_path")]
    pub folder: Option<PathBuf>,
}

fn lossy_path<S: Serializer>(path: &Option<PathBuf>, serializer: S) -> Result<S::Ok, S::Error> {
    path.as_ref().map(|path| path.to_string_lossy()).serialize(serializer)
}

#[derive(Clone, Debug, Serialize)]
pub struct DetectionInfo {
    pub app: String,
    pub process: String,
}

/// The JSON object a hook reads on stdin. Fields may be added within a schema
/// version; removing or changing one requires a new `SCHEMA_VERSION`.
#[derive(Clone, Debug, Serialize)]
pub struct HookPayload {
    schema_version: u32,
    event: HookEvent,
    /// When the event happened, not when its hooks ran.
    timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    meeting: Option<MeetingInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detection: Option<DetectionInfo>,
}

impl HookPayload {
    pub fn new(event: HookEvent, meeting: Option<MeetingInfo>, detection: Option<DetectionInfo>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            event,
            timestamp: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            meeting,
            detection,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct HooksFile {
    #[serde(default)]
    hooks: HookTable,
}

/// One list per event. Unknown keys are rejected so a misspelt event name is
/// reported instead of silently never running.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct HookTable {
    #[serde(default)]
    meeting_detected: Vec<HookCommand>,
    #[serde(default)]
    meeting_ended: Vec<HookCommand>,
    #[serde(default)]
    recording_started: Vec<HookCommand>,
    #[serde(default)]
    recording_stopped: Vec<HookCommand>,
}

impl HookTable {
    fn into_event(self, event: HookEvent) -> Vec<HookCommand> {
        match event {
            HookEvent::MeetingDetected => self.meeting_detected,
            HookEvent::MeetingEnded => self.meeting_ended,
            HookEvent::RecordingStarted => self.recording_started,
            HookEvent::RecordingStopped => self.recording_stopped,
        }
    }

    fn validate(&self) -> Result<(), String> {
        let lists = [
            (HookEvent::MeetingDetected, &self.meeting_detected),
            (HookEvent::MeetingEnded, &self.meeting_ended),
            (HookEvent::RecordingStarted, &self.recording_started),
            (HookEvent::RecordingStopped, &self.recording_stopped),
        ];
        for (event, hooks) in lists {
            for (index, hook) in hooks.iter().enumerate() {
                if hook.command.first().map_or(true, |program| program.is_empty()) {
                    return Err(format!("hooks.{}[{index}].command must name a program", event.as_str()));
                }
                if hook.timeout_secs == 0 {
                    return Err(format!("hooks.{}[{index}].timeout_secs must be at least 1", event.as_str()));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookCommand {
    /// Program and arguments, started without a shell.
    pub command: Vec<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

pub fn hooks_file_path() -> PathBuf {
    crate::paths::install_data_root().join(HOOKS_FILE)
}

/// The hooks configured for `event`. A missing file means no hooks; an
/// unreadable or invalid file is an error, so that no hook runs from it.
pub fn load_hooks(path: &Path, event: HookEvent) -> Result<Vec<HookCommand>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let file: HooksFile =
        serde_json::from_slice(&bytes).map_err(|error| format!("{} is invalid: {error}", path.display()))?;
    file.hooks.validate().map_err(|error| format!("{} is invalid: {error}", path.display()))?;
    Ok(file.hooks.into_event(event))
}

#[derive(Debug, PartialEq)]
pub enum HookOutcome {
    /// `code` is `None` when a signal ended the process.
    Exited { code: Option<i32>, success: bool },
    TimedOut,
    /// The hook could not be started or waited for.
    Error(String),
}

#[derive(Debug)]
pub struct HookRun {
    pub outcome: HookOutcome,
    pub duration: Duration,
    pub stdout: String,
    pub stderr: String,
}

/// Run one hook to completion or its timeout, killing it at the timeout.
pub async fn run_hook(hook: &HookCommand, payload: &HookPayload) -> HookRun {
    let started = Instant::now();
    let input = serde_json::to_vec(payload).expect("hook payload has only string and number fields");

    let mut command = tokio::process::Command::new(&hook.command[0]);
    command
        .args(&hook.command[1..])
        .env("MEETILY_EVENT", payload.event.as_str())
        .env("MEETILY_HOOK_SCHEMA_VERSION", SCHEMA_VERSION.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(folder) = payload.meeting.as_ref().and_then(|meeting| meeting.folder.as_ref()) {
        command.env("MEETILY_MEETING_DIR", folder);
        // A discarded short take has no folder any more; the hook still runs.
        if folder.is_dir() {
            command.current_dir(folder);
        }
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return HookRun {
                outcome: HookOutcome::Error(error.to_string()),
                duration: started.elapsed(),
                stdout: String::new(),
                stderr: String::new(),
            }
        }
    };
    let stdout = capture(child.stdout.take());
    let stderr = capture(child.stderr.take());
    let stdin = child.stdin.take();

    let finished = tokio::time::timeout(Duration::from_secs(hook.timeout_secs), async {
        if let Some(mut stdin) = stdin {
            // A hook may exit without reading its input; that is not a failure.
            let _ = stdin.write_all(&input).await;
        }
        child.wait().await
    })
    .await;
    let outcome = match finished {
        Ok(Ok(status)) => HookOutcome::Exited { code: status.code(), success: status.success() },
        Ok(Err(error)) => HookOutcome::Error(error.to_string()),
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            HookOutcome::TimedOut
        }
    };
    let duration = started.elapsed();
    HookRun { outcome, duration, stdout: collect_output(stdout).await, stderr: collect_output(stderr).await }
}

/// One output stream of a hook, read in the background into `kept`.
struct Capture {
    kept: Arc<Mutex<Vec<u8>>>,
    reader: JoinHandle<()>,
}

fn capture<R: AsyncRead + Unpin + Send + 'static>(pipe: Option<R>) -> Capture {
    let kept = Arc::new(Mutex::new(Vec::new()));
    let reader = tokio::spawn(read_capped(pipe, kept.clone()));
    Capture { kept, reader }
}

async fn read_capped<R: AsyncRead + Unpin>(pipe: Option<R>, kept: Arc<Mutex<Vec<u8>>>) {
    let Some(mut pipe) = pipe else { return };
    let mut buffer = [0u8; 4096];
    while let Ok(read) = pipe.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        let mut kept = kept.lock().unwrap();
        let room = OUTPUT_LIMIT.saturating_sub(kept.len());
        kept.extend_from_slice(&buffer[..read.min(room)]);
    }
}

/// What the hook wrote. The reader gets `OUTPUT_GRACE` to reach end of file;
/// if a process the hook started still holds the pipe, the reader is stopped
/// and what it read so far is kept.
async fn collect_output(mut capture: Capture) -> String {
    if tokio::time::timeout(OUTPUT_GRACE, &mut capture.reader).await.is_err() {
        capture.reader.abort();
    }
    let kept = capture.kept.lock().unwrap();
    String::from_utf8_lossy(&kept).into_owned()
}

/// Run `payload.event`'s hooks in config order, logging each run and passing a
/// message to `on_failure` for each one that fails.
pub async fn run_event(config: &Path, payload: &HookPayload, on_failure: &(dyn Fn(String) + Send + Sync)) {
    let event = payload.event.as_str();
    let hooks = match load_hooks(config, payload.event) {
        Ok(hooks) => hooks,
        Err(error) => {
            log::error!("Lifecycle hooks not run for {event}: {error}");
            return;
        }
    };
    for hook in &hooks {
        // Only the program is logged: arguments may carry credentials.
        let program = &hook.command[0];
        let run = run_hook(hook, payload).await;
        let failure = match &run.outcome {
            HookOutcome::Exited { success: true, .. } => None,
            HookOutcome::Exited { code: Some(code), .. } => Some(format!("exited with status {code}")),
            HookOutcome::Exited { code: None, .. } => Some("was ended by a signal".to_string()),
            HookOutcome::TimedOut => Some(format!("timed out after {} s and was stopped", hook.timeout_secs)),
            HookOutcome::Error(error) => Some(format!("could not run: {error}")),
        };
        log::info!(
            "Lifecycle hook {event} `{program}` {} in {} ms",
            failure.as_deref().unwrap_or("succeeded"),
            run.duration.as_millis()
        );
        for (stream, output) in [("stdout", &run.stdout), ("stderr", &run.stderr)] {
            if !output.trim().is_empty() {
                log::info!("Lifecycle hook {event} `{program}` {stream}: {}", output.trim_end());
            }
        }
        if let Some(failure) = failure {
            let message = format!("The {event} hook `{program}` {failure}.");
            log::warn!("{message}");
            on_failure(message);
        }
    }
}

/// What the queue holds: an event's hooks to run, or a caller waiting for
/// everything queued before it to have run.
enum Job {
    Event(HookPayload),
    Finished(oneshot::Sender<()>),
}

struct Dispatcher {
    sender: mpsc::UnboundedSender<Job>,
}

impl Dispatcher {
    fn spawn(config: PathBuf, on_failure: Box<dyn Fn(String) + Send + Sync>) -> Self {
        let (sender, mut receiver) = mpsc::unbounded_channel::<Job>();
        tauri::async_runtime::spawn(async move {
            while let Some(job) = receiver.recv().await {
                match job {
                    Job::Event(payload) => run_event(&config, &payload, on_failure.as_ref()).await,
                    Job::Finished(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self { sender }
    }

    fn send(&self, payload: HookPayload) {
        let _ = self.sender.send(Job::Event(payload));
    }

    /// Returns once every hook queued so far has run (each is bounded by its
    /// timeout).
    async fn finish(&self) {
        let (done, finished) = oneshot::channel();
        if self.sender.send(Job::Finished(done)).is_ok() {
            let _ = finished.await;
        }
    }
}

static DISPATCHER: OnceLock<Dispatcher> = OnceLock::new();

/// Queue `event`'s hooks and return at once. Never fails and never blocks.
pub fn fire<R: Runtime>(
    app: &AppHandle<R>,
    event: HookEvent,
    meeting: Option<MeetingInfo>,
    detection: Option<DetectionInfo>,
) {
    let payload = HookPayload::new(event, meeting, detection);
    DISPATCHER
        .get_or_init(|| Dispatcher::spawn(hooks_file_path(), Box::new(notify_failure(app.clone()))))
        .send(payload);
}

/// For app exit: wait until the hooks already queued have run, so quitting
/// never drops one (a `recording_stopped` hook that stops an external
/// recorder, for one).
pub async fn finish_queued() {
    if let Some(dispatcher) = DISPATCHER.get() {
        dispatcher.finish().await;
    }
}

/// A failed hook raises the app's system-error notification, which honours the
/// user's "system errors" notification preference.
fn notify_failure<R: Runtime>(app: AppHandle<R>) -> impl Fn(String) + Send + Sync + 'static {
    move |message| {
        let Some(state) = app.try_state::<NotificationManagerState<R>>() else { return };
        let state = state.inner().clone();
        tauri::async_runtime::spawn(async move {
            if let Some(manager) = state.read().await.as_ref() {
                if let Err(error) = manager.show_system_error(message).await {
                    log::warn!("Could not show the lifecycle hook failure notification: {error}");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn write_config(dir: &Path, json: &str) -> PathBuf {
        let path = dir.join("hooks.json");
        std::fs::write(&path, json).unwrap();
        path
    }

    fn hook(command: &[&str], timeout_secs: u64) -> HookCommand {
        HookCommand { command: command.iter().map(|s| s.to_string()).collect(), timeout_secs }
    }

    fn recording_payload(folder: &Path, title: &str) -> HookPayload {
        HookPayload::new(
            HookEvent::RecordingStarted,
            Some(MeetingInfo { title: Some(title.into()), folder: Some(folder.to_path_buf()) }),
            None,
        )
    }

    #[test]
    fn a_missing_file_means_no_hooks() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_hooks(&dir.path().join("hooks.json"), HookEvent::RecordingStarted), Ok(vec![]));
    }

    #[test]
    fn an_invalid_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        for json in [
            "{not json",
            r#"{"hooks": {"recording_start": [{"command": ["true"]}]}}"#,
            r#"{"hooks": {"recording_started": [{"command": []}]}}"#,
            r#"{"hooks": {"recording_started": [{"command": [""]}]}}"#,
            r#"{"hooks": {"recording_started": [{"command": ["true"], "timeout_secs": 0}]}}"#,
            r#"{"hooks": {"recording_started": [{"command": ["true"], "shell": true}]}}"#,
        ] {
            let path = write_config(dir.path(), json);
            assert!(load_hooks(&path, HookEvent::RecordingStarted).is_err(), "accepted {json}");
        }
    }

    #[test]
    fn a_valid_file_lists_the_event_hooks_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            dir.path(),
            r#"{"hooks": {
                "recording_started": [{"command": ["a", "1"]}, {"command": ["b"], "timeout_secs": 5}],
                "meeting_ended": [{"command": ["c"]}]
            }}"#,
        );
        assert_eq!(
            load_hooks(&path, HookEvent::RecordingStarted),
            Ok(vec![hook(&["a", "1"], 30), hook(&["b"], 5)])
        );
        assert_eq!(load_hooks(&path, HookEvent::MeetingEnded), Ok(vec![hook(&["c"], 30)]));
        assert_eq!(load_hooks(&path, HookEvent::RecordingStopped), Ok(vec![]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_payload_arrives_on_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("stdin.json");
        let payload = recording_payload(dir.path(), "Weekly sync");
        let run = run_hook(&hook(&["sh", "-c", "cat > \"$1\"", "sh", out.to_str().unwrap()], 10), &payload).await;
        assert_eq!(run.outcome, HookOutcome::Exited { code: Some(0), success: true });

        let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["event"], "recording_started");
        assert_eq!(json["meeting"]["title"], "Weekly sync");
        assert_eq!(json["meeting"]["folder"], dir.path().to_str().unwrap());
        assert!(json.get("detection").is_none());
        assert!(chrono::DateTime::parse_from_rfc3339(json["timestamp"].as_str().unwrap()).is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detection_payload_and_env_carry_no_meeting() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let script = r#"cat > "$1.json"; printf '%s|%s|%s' "$MEETILY_EVENT" "$MEETILY_HOOK_SCHEMA_VERSION" "${MEETILY_MEETING_DIR-unset}" > "$1""#;
        let payload = HookPayload::new(
            HookEvent::MeetingDetected,
            None,
            Some(DetectionInfo { app: "Zoom".into(), process: "zoom".into() }),
        );
        run_hook(&hook(&["sh", "-c", script, "sh", out.to_str().unwrap()], 10), &payload).await;

        assert_eq!(std::fs::read_to_string(&out).unwrap(), "meeting_detected|1|unset");
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("out.json")).unwrap()).unwrap();
        assert_eq!(json["detection"]["app"], "Zoom");
        assert_eq!(json["detection"]["process"], "zoom");
        assert!(json.get("meeting").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn env_names_the_event_and_meeting_folder() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("env");
        let script = r#"printf '%s|%s|%s' "$MEETILY_EVENT" "$MEETILY_HOOK_SCHEMA_VERSION" "$MEETILY_MEETING_DIR" > "$1""#;
        run_hook(&hook(&["sh", "-c", script, "sh", out.to_str().unwrap()], 10), &recording_payload(dir.path(), "t")).await;
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            format!("recording_started|1|{}", dir.path().display())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_working_directory_is_the_meeting_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Weekly sync_2026");
        std::fs::create_dir(&folder).unwrap();
        let run = run_hook(&hook(&["pwd", "-P"], 10), &recording_payload(&folder, "t")).await;
        assert_eq!(run.stdout.trim(), folder.canonicalize().unwrap().to_str().unwrap());
    }

    /// A take under ten seconds is discarded, folder included, possibly
    /// before its queued `recording_stopped` hook starts. That hook still runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_runs_when_the_meeting_folder_is_already_gone() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("Short take_2026");
        let run = run_hook(
            &hook(&["sh", "-c", "printf %s \"$MEETILY_MEETING_DIR\""], 10),
            &recording_payload(&gone, "t"),
        )
        .await;
        assert_eq!(run.outcome, HookOutcome::Exited { code: Some(0), success: true });
        assert_eq!(run.stdout, gone.to_str().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn arguments_and_titles_are_never_shell_interpreted() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let hostile = format!("$(touch {m}); touch {m}; `touch {m}`", m = marker.display());

        // Configured arguments reach the program verbatim.
        let run = run_hook(&hook(&["printf", "%s", &hostile], 10), &recording_payload(dir.path(), "t")).await;
        assert_eq!(run.stdout, hostile);

        // A hostile meeting title reaches the hook as data.
        let out = dir.path().join("stdin.json");
        run_hook(
            &hook(&["sh", "-c", "cat > \"$1\"", "sh", out.to_str().unwrap()], 10),
            &recording_payload(dir.path(), &hostile),
        )
        .await;
        let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(json["meeting"]["title"], hostile.as_str());
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_is_killed_at_its_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let started = Instant::now();
        let run = run_hook(
            &hook(&["sh", "-c", "echo $$ > \"$1\"; exec sleep 30", "sh", pid_file.to_str().unwrap()], 1),
            &recording_payload(dir.path(), "t"),
        )
        .await;
        assert_eq!(run.outcome, HookOutcome::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));

        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let alive = std::process::Command::new("kill").args(["-0", pid.trim()]).status().unwrap();
        assert!(!alive.success(), "hook process {pid} survived its timeout");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_child_holding_output_does_not_delay_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let run = run_hook(&hook(&["sh", "-c", "sleep 20 & echo launched"], 10), &recording_payload(dir.path(), "t")).await;
        assert_eq!(run.outcome, HookOutcome::Exited { code: Some(0), success: true });
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_written_before_a_background_child_holds_the_pipe_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let run = run_hook(
            &hook(&["sh", "-c", "echo launched; echo warned >&2; sleep 20 &"], 10),
            &recording_payload(dir.path(), "t"),
        )
        .await;
        assert_eq!((run.stdout.as_str(), run.stderr.as_str()), ("launched\n", "warned\n"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hooks_for_one_event_run_one_after_another_in_config_order() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("order");
        let log_arg = log.to_str().unwrap();
        let config = write_config(
            dir.path(),
            &serde_json::json!({"hooks": {"recording_started": [
                {"command": ["sh", "-c", "sleep 0.5; echo first >> \"$1\"", "sh", log_arg]},
                {"command": ["sh", "-c", "echo second >> \"$1\"", "sh", log_arg]},
            ]}})
            .to_string(),
        );
        run_event(&config, &recording_payload(dir.path(), "t"), &|_| {}).await;
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "first\nsecond\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failures_notify_and_do_not_stop_later_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let done = dir.path().join("done");
        let config = write_config(
            dir.path(),
            &serde_json::json!({"hooks": {"recording_started": [
                {"command": ["sh", "-c", "exit 3"]},
                {"command": ["sleep", "30"], "timeout_secs": 1},
                {"command": ["/nonexistent/meetily-hook"]},
                {"command": ["touch", done.to_str().unwrap()]},
            ]}})
            .to_string(),
        );
        let failures = std::sync::Mutex::new(Vec::new());
        run_event(&config, &recording_payload(dir.path(), "t"), &|message| failures.lock().unwrap().push(message))
            .await;
        let failures = failures.into_inner().unwrap();
        assert_eq!(failures.len(), 3, "{failures:?}");
        assert!(failures[0].contains("exit"), "{failures:?}");
        assert!(failures[1].contains("timed out"), "{failures:?}");
        assert!(failures[2].contains("/nonexistent/meetily-hook"), "{failures:?}");
        assert!(done.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dispatch_returns_at_once_and_runs_events_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("order");
        let log_arg = log.to_str().unwrap();
        let config = write_config(
            dir.path(),
            &serde_json::json!({"hooks": {
                "recording_started": [{"command": ["sh", "-c", "sleep 1; echo started >> \"$1\"", "sh", log_arg]}],
                "recording_stopped": [{"command": ["sh", "-c", "echo stopped >> \"$1\"", "sh", log_arg]}],
            }})
            .to_string(),
        );
        let dispatcher = Dispatcher::spawn(config, Box::new(|_| {}));
        let started = Instant::now();
        dispatcher.send(recording_payload(dir.path(), "t"));
        dispatcher.send(HookPayload::new(
            HookEvent::RecordingStopped,
            Some(MeetingInfo { title: None, folder: Some(dir.path().to_path_buf()) }),
            None,
        ));
        assert!(started.elapsed() < Duration::from_millis(200), "dispatch blocked the caller");

        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read_to_string(&log).unwrap_or_default().lines().count() < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // A stop hook never overtakes the start hook of the same recording.
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "started\nstopped\n");
    }

    /// Quitting waits for the queue: a recording_stopped hook queued behind a
    /// slow hook still runs before the app exits.
    #[cfg(unix)]
    #[tokio::test]
    async fn finish_returns_once_every_queued_hook_has_run() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("order");
        let log_arg = log.to_str().unwrap();
        let config = write_config(
            dir.path(),
            &serde_json::json!({"hooks": {
                "recording_started": [{"command": ["sh", "-c", "sleep 1; echo started >> \"$1\"", "sh", log_arg]}],
                "recording_stopped": [{"command": ["sh", "-c", "echo stopped >> \"$1\"", "sh", log_arg]}],
            }})
            .to_string(),
        );
        let dispatcher = Dispatcher::spawn(config, Box::new(|_| {}));
        dispatcher.send(recording_payload(dir.path(), "t"));
        dispatcher.send(HookPayload::new(
            HookEvent::RecordingStopped,
            Some(MeetingInfo { title: None, folder: Some(dir.path().to_path_buf()) }),
            None,
        ));
        dispatcher.finish().await;
        assert_eq!(std::fs::read_to_string(&log).unwrap_or_default(), "started\nstopped\n");
    }
}
