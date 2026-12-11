# Linux meeting detection

`meeting_detection.rs` feeds the same monitor, `meeting-detected` /
`meeting-ended` events, settings, prompt and Labs automation as Windows. Linux
has no CapabilityAccessManager; its equivalent signal is who holds the
microphone:

- Each scan runs `pw-dump` (PipeWire, found on `PATH`; Ubuntu `pipewire-bin`)
  and keeps capture streams (`Stream/Input/Audio`). Sink-monitor captures
  (screen-share audio, Meetily's own system capture, OBS) and peak meters are
  not microphones. Meetily's own streams and Ignored apps are skipped. A
  `running` stream is active media; an `idle` or `suspended` one (Chrome's Meet
  stream while muted) keeps a call already detected but never starts one.
- A stream whose `application.process.binary` or `application.name` matches a
  watched app is that app's call. Electron apps are matched by
  `application.name` (e.g. `teams-for-linux`), since their binary is generic.
- A browser stream is a call only when the browser process, or a parent up the
  process tree (Chrome captures in a child), owns a visible X11 window titled
  like a meeting (Google Meet, including in-call `Meet – abc-defg-hij`, Zoom,
  Teams, Slack huddle). Titles come from `xprop`, else `wmctrl -lp`, read only
  when an unclassified browser stream exists, within one two-second deadline.
  xprop's octal escapes (non-ASCII titles under a non-UTF-8 locale) are
  decoded.
  Once prompted, a browser call lasts as long as the browser process whose
  window was titled like a meeting, or a child of it, holds the microphone,
  whichever tab is in front; it ends when that process releases it. Another
  instance of the same browser (a second profile) holding the microphone is
  not that call.
- `DetectionTracker` requires a new microphone call to persist 10 seconds
  before prompting, so a microphone test stays silent, and ends a call 10
  seconds after its stream is gone. Several calls are tracked independently.
- With native notifications on, the prompt is also a desktop notification
  with **Start recording** and **Skip** buttons (`notifications/native_linux.rs`,
  freedesktop D-Bus through `notify-rust`), since the Tauri plugin cannot add
  buttons on Linux. Start emits `start-recording-from-notification`, like the
  Windows toast; Skip, a body click or dismissal start nothing. Without a
  notification server it falls back to the plugin's plain notification.

Degradation is logged once per run:

- PipeWire is not the audio server: no `pw-dump` on `PATH`, `pw-dump` exiting
  with an error (no PipeWire daemon answers), or a snapshot with no audio node
  (PipeWire running for screen sharing only, beside PulseAudio). Then
  process-name matching, as before this change, and Labs auto-start has no
  active-media signal.
- `pw-dump` exceeding its five-second deadline or printing no snapshot, or,
  once a snapshot has listed audio this run, failing or listing no audio
  (PipeWire restarting): the scan is unknown. It neither starts nor ends a call, and restarts pending
  dwell and end-grace timers rather than counting time across it.
- No `xprop`/`wmctrl`, or no X server answering (a Wayland session without
  XWayland): browser calls are not detected; meeting apps still are. A window
  lookup past its deadline skips new browser streams for that scan only. X11
  failure never ends a call or drops a native app's detection.

Limits: only the active tab's title is visible, so a meeting in a background
tab is not detected until it is in front. Flatpak apps report a sandbox PID
that matches no window, so Flatpak browsers are not detected; native apps
inside Flatpak are, by name. Native Wayland windows expose no titles to these
tools.

The pure parsing, tracking and scan logic is covered by fixtures modelled on
PipeWire 1.x `pw-dump` output, stand-ins for `xprop`/`wmctrl`, and helper
deadline tests (`cargo test --lib meeting_detection`). Two ignored tests read the
live session (`live_pw_dump_parses`, `live_x11_window_titles_are_listed`).
Outside this repository, Google Meet in Chrome under X11 was exercised by hand
on NixOS (PipeWire 1.x), and a scripted smoke test used a stand-in native app
holding a virtual microphone to drive prompt, auto-start and auto-stop. Real
Zoom, Teams and Slack clients, Firefox, other distributions and desktops, and
Wayland compositors are unqualified.
