/**
 * Ties a recording to the detected call it was started for: by the consent
 * prompt, or by Labs "start without asking". With Labs "stop when the call
 * ends", that recording stops and saves when the call ends. Recordings the
 * user started by hand are never tied to a call, so never stopped.
 *
 * The recorder owns the start and stop sequences, so the hand-off between the
 * detection events (in the root layout) and the recorder goes through
 * sessionStorage, which survives the page change to the recorder.
 */

const PENDING_KEY = 'labsAutoStartPending';
const ACTIVE_KEY = 'labsAutoRecordingProcess';
/** The call whose recording is starting (taken, not yet begun), and whether it ended meanwhile. */
const STARTING_KEY = 'labsAutoStartStarting';
export const AUTOMATION_CHANGED_EVENT = 'meetily-automation-changed';
/** Its call ended while its recording was starting; `detail` is the call. */
export const AUTOMATED_CALL_ENDED_EVENT = 'meetily-automated-call-ended';

/** A start request older than this was not picked up and is ignored. */
const PENDING_TTL_MS = 60_000;

export interface AutomatedCall {
  /** Friendly name, e.g. "Zoom". */
  app: string;
  /** Process the detector matched, e.g. "Zoom.exe". */
  process: string;
}

/**
 * One detected call: the same app in the same process, as the detector
 * tracks it. The process alone is not enough: Linux reports Electron apps
 * (Teams, Slack) by the same process name.
 */
export function sameCall(a: AutomatedCall, b: AutomatedCall): boolean {
  return a.app === b.app && a.process === b.process;
}

function read(key: string): string | null {
  try {
    return sessionStorage.getItem(key);
  } catch {
    return null;
  }
}

function writeKey(key: string, value: string | null) {
  try {
    if (value === null) sessionStorage.removeItem(key);
    else sessionStorage.setItem(key, value);
  } catch {
    // Without storage, automation still starts recordings but cannot stop them.
  }
}

function parse(value: string | null): AutomatedCall | null {
  if (!value) return null;
  try {
    const parsed = JSON.parse(value) as Partial<AutomatedCall>;
    if (typeof parsed.process === 'string' && parsed.process) {
      return { app: typeof parsed.app === 'string' && parsed.app ? parsed.app : parsed.process, process: parsed.process };
    }
  } catch {
    // Written by #38 as the bare process name.
    return { app: value, process: value };
  }
  return null;
}

/** Called right before the recorder is asked to start for a detected call. */
export function markAutomatedStart(call: AutomatedCall) {
  writeKey(PENDING_KEY, JSON.stringify({ ...call, at: Date.now() }));
}

/**
 * The recorder takes the pending request when a start begins. It is cleared
 * whatever happens, so a later manual start is never mistaken for it.
 */
export function takeAutomatedStart(): AutomatedCall | null {
  const call = takePending();
  writeKey(STARTING_KEY, call ? JSON.stringify(call) : null);
  return call;
}

function takePending(): AutomatedCall | null {
  const value = read(PENDING_KEY);
  writeKey(PENDING_KEY, null);
  if (!value) return null;
  try {
    const at = Number((JSON.parse(value) as { at?: number }).at ?? 0);
    if (!at || Date.now() - at > PENDING_TTL_MS) return null;
  } catch {
    return null;
  }
  return parse(value);
}

/**
 * The recording now running was started for this call. Returns true when
 * the call ended while the recording was starting: no `meeting-ended` will
 * come for it, so the caller stops the recording as that event would have.
 */
export function beginAutomatedRecording(call: AutomatedCall): boolean {
  const starting = read(STARTING_KEY);
  writeKey(STARTING_KEY, null);
  writeKey(ACTIVE_KEY, JSON.stringify(call));
  window.dispatchEvent(new Event(AUTOMATION_CHANGED_EVENT));
  const started = parse(starting);
  return started !== null && sameCall(started, call) && endedMark(starting);
}

function endedMark(value: string | null): boolean {
  try {
    return (JSON.parse(value ?? '{}') as { ended?: unknown }).ended === true;
  } catch {
    return false;
  }
}

/**
 * Detection reports `ended` as over. Returns the call whose recording
 * automation should stop now, or null. A call whose recording is still
 * starting is noted, so beginAutomatedRecording reports it.
 */
export function automatedCallEnded(ended: AutomatedCall): AutomatedCall | null {
  const active = automatedRecording();
  if (active && sameCall(active, ended)) return active;
  const starting = parse(read(STARTING_KEY));
  if (starting && sameCall(starting, ended)) writeKey(STARTING_KEY, JSON.stringify({ ...starting, ended: true }));
  return null;
}

/** The call the running recording stops with, if automation started it. */
export function automatedRecording(): AutomatedCall | null {
  return parse(read(ACTIVE_KEY));
}

/** Recording stopped, or the user chose to keep it going after the call. */
export function endAutomatedRecording() {
  writeKey(STARTING_KEY, null);
  if (read(ACTIVE_KEY) === null && read(PENDING_KEY) === null) return;
  writeKey(ACTIVE_KEY, null);
  writeKey(PENDING_KEY, null);
  window.dispatchEvent(new Event(AUTOMATION_CHANGED_EVENT));
}
