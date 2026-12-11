# Labs: MacWhisper roadmap features 1, 3, 7, 8, 12

This note reviews the proposed architecture in
`H:/opencode/meetily/CHANGES_0.2.17_AND_MACWHISPER_ROADMAP.md` against this
branch. The attachment is a roadmap and historical inventory, not an
implementation specification or proof that a feature is present in a release.
The current branch already has per-app capture, live/post-call speaker editing,
VAD silence rejection, some Whisper repetition guards, a local-user voiceprint,
recording-relative transcript turn times, and process-based meeting prompts.

## Where each feature lives in the app

All switches are in Settings > Labs, and each feature also shows where it is
used:

- Meeting automation: a switch in Settings > Meeting detection as well. A
  notice says when a call starts a recording (with an option to keep it going
  after the call) and when the call's end stops it. The stop runs the
  recorder's normal stop and save from any page, without reloading.
- Audio and transcript seeking: the meeting player shows the waveform instead
  of a plain track and adds 0.5× and 0.75×. Seeking from a line's timestamp
  and following playback work without Labs.
- Named voice profiles: a Voice panel on each contact's page learns a voice
  from all their recent meetings (up to twelve), updates it the same way so new
  meetings count, or forgets it; the speaker card on a meeting page adds that
  meeting's audio (Remember voice, or Update voice once one exists). A profile
  keeps each meeting's share, so learning from a meeting again replaces its
  share instead of counting it twice; profiles saved before shares were kept
  count as one earlier share. Renaming, merging or deleting a contact updates,
  combines or removes their voice.
- Whisper silence guard and Parakeet GPU: tagged on the engine they change in
  Settings > Transcription.
- Clean transcript: a Clean/Verbatim switch in the meeting player. With Labs
  off the transcript still hides simple fillers, as before.

## Feature 1: meeting automation

`meeting_detection.rs` now includes packaged Teams microphone/camera leases and
Windows browser meeting window titles alongside the existing process and
NonPackaged lease checks. Blocking scans run in `spawn_blocking`, and a monitor
generation prevents duplicate loops after settings changes. The detector emits
`meeting-detected` with `active_media` and `meeting-ended` after 10 seconds of
missing signals. Labs auto-start acts only on an active media signal (Windows
lease, Linux PipeWire mic stream);
process-only detection still prompts. The frontend stores ownership only after
a successful start and runs the usual stop/save workflow only for an owned
recording. Enabling Labs meeting automation also enables the existing Detection
monitor; switching Labs off leaves ordinary detection prompts available.

Start on a detection prompt (in-app, or the native notification whose prompt id
`lib/meeting-prompts.ts` resolves to its call) makes the recording owned by
that call only when `promptStartTiesCall` allows it: the detection had
`active_media` and stop-at-call-end is on. A process-only detection is not
enough: the scan drops it whenever another non-ignored app holds the
microphone, and the resulting `meeting-ended` would stop a call still going. A
recording for a call is owned only if stop-at-call-end is on when it starts
(`recordingStartedFor`), so turning the switch on mid-call never stops a
recording whose notice did not offer to keep it going. That notice ("Recording
your X call") shows for every recording started for a call, with "Don't stop
it" only while stop-at-call-end is on. A start from the record button never
takes the pending call (`takeAutomatedStart(byHand)`).
`tests/lib/meeting-automation.test.ts` and `tests/lib/meeting-prompts.test.ts`
cover these decisions.

The plan's proposal to bind the detected PID directly to per-app capture is not
used. Browser PIDs can contain unrelated tabs, and process capture settings are
independently selected by the user. The detector does not yet meter WASAPI
sessions or distinguish a muted live call from an idle app with an open media
lease. macOS has no active-media automation signal here. A detection
event is not proof a meeting is underway; users should test the Labs action
against their conferencing apps before relying on it.

### Linux: PipeWire mic holders

On Linux the equivalent of the Windows lease is a PipeWire capture stream.
`linux_scan` runs `pw-dump` (5 s deadline) and `parse_pw_dump_mic_holders`
keeps `Stream/Input/Audio` nodes, dropping sink-monitor captures
(`stream.monitor`, `stream.capture.sink`, a `monitor` token in the node, media
or target name) and `peak` meter streams. Each holder is attributed by
`application.process.binary`, `application.name` and `application.process.id`,
read from the node or, when the node carries only `client.id`, from its client.
`pipewire.sec.pid` is not used: for pulse clients it is the pipewire-pulse
server. Holders owned by this process (PID or `meetily` name) and ignored
apps are skipped. A meeting-app keyword match on either name is a meeting. A
browser holding the mic is a meeting only when an X11 window owned by the
stream's PID or one of its ancestors (Chrome captures in a child process) has a
meeting title per `browser_meeting_service`; the titles come from `xprop`, else
`wmctrl -lp`, and are only read for a browser stream not yet tied to a call;
when they cannot be read in time, such a stream is skipped that scan and the
other detections stand. That function is shared with Windows and also
recognizes Meet's in-call `Meet - abc-defg-hij` title. Once a browser call
has been prompted for, a mic stream from the same browser process is that call
whatever the windows say: it ends when the browser releases the mic, not when
the title changes, and two services in one browser process end together.
These results carry `active_media = true`, so Labs automation applies
on Linux too; without it the user gets a prompt.

When `pw-dump` is not installed, Linux falls back to the old process-name
match. When it runs but fails, times out or prints malformed JSON, nothing is
known that scan: no call starts or ends, and no start dwell or end grace runs
across it (calls already prompted for stay so). `DetectionTracker` owns
prompt/end state and outlives a monitor restart; `meeting_call_live` asks it
whether a call is still going, so a recording whose call ended before the
recorder took the start is not started, or is stopped. On Linux a mic detection
must persist for `START_DWELL` (10 s, re-scanned when due rather than after a
full interval) before it prompts, so a short mic test stays silent; other
platforms use a zero dwell and keep their previous timing. The end grace is 10 s
on every platform (was 45 s; pinned by
`production_grace_ends_a_call_ten_seconds_after_it_goes`).

Tests: `meeting_detection::linux_mic_tests` (pw-dump/xprop/wmctrl fixtures)
and `tracker_tests` run on every platform. The ignored
`linux_live_tests` read the live PipeWire graph and X11 window list; on
2026-11-20 they passed on Cinnamon/X11 with PipeWire 1.x, with no mic holder
present. Limits: only the active tab's title is visible, so a meeting in a
background tab is missed; Wayland-only sessions expose no window titles, so
browsers are not detected there; Flatpak apps report a namespaced PID that
matches no window.

The prompt goes through `show_meeting_detected_notification`, which keeps the
previous title/body elsewhere and on Linux builds "<App> meeting detected" /
"Transcribe this meeting?" with **Start recording** and **Skip** buttons
(`notifications/native_linux.rs`). It passes through the notification manager's
consent/DND checks. `notify-rust` raises it over the freedesktop D-Bus API and
a dedicated thread waits for the choice; only the start action emits
`start-recording-from-notification`, the start path the Windows toast uses.
Skip, a body click, dismissal or expiry do nothing. If the notification server
is unreachable, a plain plugin notification is shown and the in-app toast still
offers Start. Recording starts without a click only when Labs meeting
automation is on. The notification server must advertise `actions` (Cinnamon
6.6.9 does); `native_linux::tests` covers the text, the buttons and that only
the start id starts. Clicking the buttons in a live session has not been
exercised.

## Feature 3: audio and transcript seeking

`get_meeting_playback_audio` resolves the saved mixed audio for a meeting.
The asset protocol streams it to an HTML audio element, while a worker streams
8 kHz mono PCM through FFmpeg to compute one approximate peak per second.
One worker owns waveform extraction at a time; additional requests report busy.
The UI tracks recording-relative seconds, seeks from a transcript turn
timestamp or the waveform, highlights the active turn, and supports 0.5–2× playback. The
virtualized transcript keeps turns separate while seeking, since merging them
would erase individual seek positions.

The roadmap's `TokenData` claim does not apply to the current persisted data:
transcript turns have start/end seconds, but no verified per-word timings.
The UI therefore seeks/highlights turns, never invents word offsets. Waveform
extraction is on demand and may take time for a long recording; its peak history
is bounded to 24 hours. No word-level karaoke claim is made.

Windows issue #43: `audio/waveform.rs::extract_peaks` launches FFmpeg with
`CREATE_NO_WINDOW`, matching the other audio decoding paths. Waveform requests
from the meeting player can spawn this process; a title update itself does not.
The launch flag preserves the piped PCM output and existing worker ownership.
Verification uses the native waveform unit test and Windows compilation; the
unit test checks peak binning, not visible console behavior. Installed-GUI
verification still requires opening an uncached waveform on Windows.

## Feature 7: named voice profiles

The existing `voiceprint.rs` belongs to the microphone user only. New
`voice_profiles.rs` stores opt-in WeSpeaker post-LDA embeddings for explicitly
named people, keyed by the existing `people` and `person_speakers` identity.
Enrollment uses the separate system track and, from each meeting, up to twenty
non-overlapping 2–15 second turns bearing that person's saved speaker label,
spread across the meeting. A voice keeps a share per meeting (up to twelve) and
is the mean of all their turns; it requires at least two successful embeddings. The model runs on a blocking worker; capture
does no inference. Profiles are saved in local app data, can be listed and
deleted in Labs, and matching is disabled by default.

On a future Pyannote live session, the remote centroid must clear cosine 0.80
and exceed the next profile by 0.08 before a name is assigned. For Nemotron
live sessions, a separate WeSpeaker matcher compares 2–15 second system-audio
speech turns on the transcription worker and caches a verified name for that
meeting-local channel. Nemotron still owns diarization; its channel number is
never treated as identity. Post-call diarization with either engine compares
at least two clean system-track turns per remote channel against the profiles.
Post-call transcription alone does not run this matching pass. The microphone
still labels `You`. The person link is persisted with the transcript when a
profile name is used. Profiles are a consent-based convenience, not verified
identity. Enrollment and matching need clean turns, a separate system track,
and the WeSpeaker model. Short, overlapping, or uncertain turns stay unnamed.
Profile changes take effect next call for live matching and the next post-call
diarization pass for an existing recording.

Live manual names now create person links when the meeting is saved. For older
meetings whose transcript has a name but lacks that link, enrollment repairs the
link using the saved label. Only generic labels prompt the user to name the
speaker; a named label missing from the saved transcript reports that condition.

## Feature 8: Whisper silence guard

The branch already uses VAD/energy checks, repetition cleanup, Whisper
`set_logprob_thold(-1.0)`, entropy threshold 2.4, and no-speech threshold 0.55.
Labs persists a stricter no-speech threshold of 0.45, read atomically by both
Whisper decode entry points. This may reject quiet speech; it does not imply
confidence calibration. The plan's `compression_ratio_threshold` call is not
available in the pinned whisper-rs API, and token suppression/temperature
fallback claims are not added without verified support.

## Feature 12: clean transcript view

The virtualized view previously stripped some filler words unconditionally.
Labs now provides a reversible clean/verbatim display switch. It removes a
small set of English hesitations and immediate repetitions, then repairs basic
spacing/capitalization. The saved transcript text, speaker, and start/end
times stay verbatim. New summaries use the derived clean text when this Labs
setting is enabled; export paths continue to use the saved raw text. The clean
version is derived at use time, so it does not suppress acoustic tokens,
alter words in other languages, or claim a second timestamp track. More
aggressive phrase removal and LLM rewriting would risk changing meaning.

## Verification and release status

Verification performed on this branch: Next production build, native CPU
`cargo check`, the voice-profile matcher unit test, CUDA native release compile,
and NSIS packaging passed. The CUDA executable imports bundled CUDA 13 cuBLAS,
and the installer SHA-256 matches `dist-labs-cuda-test/SHA256SUMS.txt`.
Earlier targeted meeting detection and waveform tests and frontend Labs tests
also passed before this follow-up. The installed model directory contains the
v3 INT8 ONNX encoder/decoder. An explicitly run ignored DirectML test with
that model and synthetic silence recorded 2,020 encoder node events on
DirectML and 479 on CPU. This establishes mixed-provider execution, not a
real-speech speedup or accuracy result. Real-call qualification remains open.
The installer built with
`frontend/scripts/build-labs-test-windows.ps1` produces an unsigned CPU installer
under `dist-labs-test/`; `-Cuda` produces an unsigned RTX 50-series-capable
Whisper CUDA installer under `dist-labs-cuda-test/`. Both use the same Labs app
identity so an upgrade can retain install-local profiles, models, and meetings.
Nemotron continues using DirectML independently of Whisper's CUDA backend.
The additional Labs Parakeet GPU switch uses DirectML for Parakeet's encoder
while keeping its decoder and preprocessor on CPU. Changing it reloads the
current Parakeet model and reports initialization failure in Settings; real
speech inference on the RTX 5080 still needs installed-app qualification. The
Local stack view now reports the native DirectML setting rather than a fixed
CPU label; it does not claim all encoder operations run on the GPU. The app's
default is `parakeet-tdt-0.6b-v3-int8` from the verified ONNX export. NVIDIA's
upstream NeMo checkpoint and the linked FastAPI project's FP32 CUDA benchmark
are different runtime and precision configurations.
The universal release build is owned by
`frontend/scripts/build-universal-windows.ps1` and must be checked with
`frontend/scripts/verify-windows-release.mjs` when release packaging is
requested. These checks are separate from real-call qualification. No private
recording or biometric profile belongs in the repository. A locally built
installer is not an installed or published release. The attachment's existing
installer path identifies an older build and must not be presented as
containing these Labs changes.
