/**
 * Ties a recording to the detected call it was started for: by the in-app
 * detection prompt, or by Labs "start recording without asking". With Labs
 * "stop recording when the call ends", that recording stops and saves when
 * the call ends. Recordings the user started by hand are never tied to a
 * call, so never stopped.
 *
 * The recorder owns the start and stop sequences, so the hand-off between the
 * detection events (in the root layout) and the recorder goes through
 * sessionStorage, which survives the page change to the recorder.
 */

import { loadLabsPreferences } from '@/lib/labs';

const PENDING_KEY = 'labsAutoStartPending';
const ACTIVE_KEY = 'labsAutoRecordingProcess';
export const AUTOMATION_CHANGED_EVENT = 'meetily-automation-changed';

/** A start request older than this was not picked up and is ignored. */
const PENDING_TTL_MS = 60_000;

export interface AutomatedCall {
  /** Friendly name, e.g. "Zoom". */
  app: string;
  /** Process the detector matched, e.g. "Zoom.exe". */
  process: string;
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
 * Whether Start on the detection prompt ties the recording to its call. Only a
 * call seen using the microphone or camera: process-only detection reports an
 * end whenever another app holds the microphone, which is no sign the call
 * ended. Only while "stop recording when the call ends" is on, since the tie
 * exists for that.
 */
export function promptStartTiesCall(activeMedia: boolean): boolean {
  return activeMedia && loadLabsPreferences().meetingAutoStop;
}

/**
 * The recorder takes the pending request when a start begins. It is cleared
 * whatever happens, so a later manual start is never mistaken for it. A start
 * by hand (the record button) never takes the call.
 */
export function takeAutomatedStart(byHand = false): AutomatedCall | null {
  const value = read(PENDING_KEY);
  writeKey(PENDING_KEY, null);
  if (!value || byHand) return null;
  try {
    const at = Number((JSON.parse(value) as { at?: number }).at ?? 0);
    if (!at || Date.now() - at > PENDING_TTL_MS) return null;
  } catch {
    return null;
  }
  return parse(value);
}

/**
 * A recording for this call has started. It is tied to the call only while
 * "stop recording when the call ends" is on, so turning that on later never
 * stops it without the notice having offered to keep it going. Returns that
 * notice, which shows either way since "start without asking" may have
 * started the recording.
 */
export function recordingStartedFor(call: AutomatedCall) {
  const stopsWithCall = loadLabsPreferences().meetingAutoStop;
  if (stopsWithCall) beginAutomatedRecording(call);
  return {
    title: `Recording your ${call.app} call`,
    description: stopsWithCall ? 'It stops and saves when the call ends.' : 'It keeps recording until you stop it.',
    offerKeepGoing: stopsWithCall,
  };
}

/** The recording now running was started for this call. */
export function beginAutomatedRecording(call: AutomatedCall) {
  writeKey(ACTIVE_KEY, JSON.stringify(call));
  window.dispatchEvent(new Event(AUTOMATION_CHANGED_EVENT));
}

/** The call the running recording stops with, if automation started it. */
export function automatedRecording(): AutomatedCall | null {
  return parse(read(ACTIVE_KEY));
}

/**
 * The recording this call's end stops: the one tied to that call, while Labs
 * "stop recording when the call ends" is on.
 */
export function recordingToStopFor(ended: AutomatedCall): AutomatedCall | null {
  const call = automatedRecording();
  if (!call || call.process !== ended.process || !loadLabsPreferences().meetingAutoStop) return null;
  return call;
}

/** Recording stopped, or the user chose to keep it going after the call. */
export function endAutomatedRecording() {
  if (read(ACTIVE_KEY) === null && read(PENDING_KEY) === null) return;
  writeKey(ACTIVE_KEY, null);
  writeKey(PENDING_KEY, null);
  window.dispatchEvent(new Event(AUTOMATION_CHANGED_EVENT));
}
