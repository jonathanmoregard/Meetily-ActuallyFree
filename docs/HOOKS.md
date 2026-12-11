# Lifecycle hooks

Meetily can run your own commands when a meeting app is detected or ends and
when a recording starts or stops. Use them to start a screen recorder, mute
notifications, set a chat status, or copy files into the meeting folder. Hooks
are off until you create the file below. There is no settings UI.

## The hooks file

Hooks live in `hooks.json` in Meetily's data root (`src-tauri/src/paths.rs`):

| Platform | Path |
| --- | --- |
| Windows | `<app folder>\data\hooks.json`; if the app folder is not writable, `%APPDATA%\Meetily\hooks.json` |
| Linux standalone build | `<executable directory>/data/hooks.json`; if not writable, `$XDG_DATA_HOME/Meetily/hooks.json` (normally `~/.local/share/Meetily/hooks.json`) |
| Linux AppImage and packaged builds whose install directory is read-only | `$XDG_DATA_HOME/Meetily/hooks.json` |
| macOS | `~/Library/Application Support/Meetily/hooks.json` |

The app log names the data root at startup (`📁 … data root`).

```json
{
  "hooks": {
    "recording_started": [
      { "command": ["/usr/local/bin/my-hook", "start"], "timeout_secs": 30 }
    ],
    "recording_stopped": [
      { "command": ["/usr/local/bin/my-hook", "stop"] }
    ]
  }
}
```

- `hooks` maps an event name to a list of hooks. Every key is optional.
- `command` is the program and its arguments as a list. It is started
  directly, **never through a shell**, so no quoting, globbing, `$VAR`
  expansion or `;` applies. Use an absolute path, or a program on Meetily's
  `PATH`. To use shell features, ask for a shell yourself:
  `["sh", "-c", "…"]` or `["powershell", "-NoProfile", "-File", "hook.ps1"]`.
- `timeout_secs` (optional, default `30`, at least `1`) bounds the hook.

Meetily reads the file again for every event, so edits apply without a
restart. Meetily never writes it. A missing file means no hooks. A file that is
not valid JSON, has an unknown key (for example a misspelt event name), an
empty `command` or a zero timeout is logged as an error and no hooks run until
it is fixed.

## Events

| Event | When | `meeting` | `detection` |
| --- | --- | --- | --- |
| `meeting_detected` | Meeting detection sees a meeting app. A call first seen as a running app alone fires once more when it starts using the microphone. | — | yes |
| `meeting_ended` | The detected meeting app has been gone for the detection grace period. | — | yes |
| `recording_started` | The recording has started and its meeting folder exists. | yes | — |
| `recording_stopped` | Stop was requested, before audio is finalised and saved. | yes | — |

Meeting-detection events need Meeting detection to be enabled in Settings.

## What a hook receives

**Standard input** is one JSON object, then end of file:

```json
{
  "schema_version": 1,
  "event": "recording_started",
  "timestamp": "2026-12-10T09:30:00.123Z",
  "meeting": {
    "title": "Weekly sync",
    "folder": "/home/me/Documents/meetily-recordings/Weekly sync_2026-12-10_09-30-00-120"
  }
}
```

Detection events carry `"detection": {"app": "Zoom", "process": "zoom"}`
instead of `meeting`. `timestamp` is when the event happened (UTC, RFC 3339),
not when the hook ran. `meeting.title` and `meeting.folder` are `null` when
unknown. Fields may be added within a schema version; removing or changing one
increases `schema_version`.

**Environment variables**, for scripts that do not want to parse JSON:

| Variable | Value |
| --- | --- |
| `MEETILY_EVENT` | The event name |
| `MEETILY_HOOK_SCHEMA_VERSION` | `1` |
| `MEETILY_MEETING_DIR` | The meeting folder; only set when there is one |

**Working directory** is the meeting folder when it exists, otherwise
Meetily's own working directory. A recording shorter than ten seconds is
discarded with its folder, possibly before its `recording_stopped` hook runs;
`MEETILY_MEETING_DIR` and `meeting.folder` still name it.

## Ordering, timeouts and failures

- Hooks never block, delay or veto recording. Meetily queues the event and
  carries on.
- All hooks run one at a time from one queue, in the order the events
  happened, and an event's hooks run in the order they are listed. A
  `recording_stopped` hook therefore never starts before the
  `recording_started` hooks of the same recording have finished. A slow hook
  delays later hooks, up to its timeout.
- Quitting Meetily while it records counts as a stop: the recording's
  `recording_stopped` hooks are queued, and Meetily exits only once every
  queued hook has run (each still bounded by its timeout). On Linux and macOS,
  SIGTERM (logging out, `systemctl --user stop`, `kill`) and SIGINT (Ctrl+C)
  count as quitting. A crash or SIGKILL runs no hooks.
- A hook that runs past `timeout_secs` is killed. Processes it started itself
  are not killed; a hook that starts a long-running program should detach it
  and redirect its output (`… >/dev/null 2>&1 &`).
- The app log records each hook's program name, exit status, duration, and
  its standard output and error (up to 16 KiB each). Arguments are not logged,
  so a password passed as an argument does not end up in the log.
- A hook that exits non-zero, is killed at its timeout, or cannot be started
  also raises a desktop notification (subject to the "system errors"
  notification preference). Later hooks still run.

## Security

Hooks run with your user account's permissions. Only `hooks.json` defines
them; nothing in a meeting, a transcript or the network can add or change a
hook. Meeting titles reach a hook only as data (JSON and environment), never as
part of a command line. Protect the file like any other script you run: anyone
who can write it can run commands as you the next time an event fires.

## Example: record the screen with OBS

[obs-cmd](https://github.com/grigio/obs-cmd) controls OBS Studio over its
WebSocket server (enable it in OBS under Tools → WebSocket Server Settings):

```json
{
  "hooks": {
    "recording_started": [
      { "command": ["obs-cmd", "--websocket", "obsws://localhost:4455/secret", "recording", "start"] }
    ],
    "recording_stopped": [
      { "command": ["obs-cmd", "--websocket", "obsws://localhost:4455/secret", "recording", "stop"] }
    ]
  }
}
```

A wrapper script can use `MEETILY_MEETING_DIR` to point OBS's recording
directory at the meeting folder before it starts recording.
