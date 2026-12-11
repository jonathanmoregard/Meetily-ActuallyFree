// Run with: pnpm dlx bun@1.3.10 test tests/lib/meeting-automation.test.ts
import { beforeEach, describe, test } from 'node:test';
import assert from 'node:assert/strict';

// The helpers hand off through sessionStorage and announce on window; Labs
// preferences are in localStorage.
const store = new Map<string, string>();
const prefs = new Map<string, string>();
const announced: string[] = [];
const storage = (map: Map<string, string>) => ({
  getItem: (key: string) => map.get(key) ?? null,
  setItem: (key: string, value: string) => void map.set(key, String(value)),
  removeItem: (key: string) => void map.delete(key),
});
Object.assign(globalThis, {
  sessionStorage: storage(store),
  localStorage: storage(prefs),
  window: { dispatchEvent: (event: Event) => announced.push(event.type) },
});

const {
  automatedRecording,
  beginAutomatedRecording,
  endAutomatedRecording,
  markAutomatedStart,
  promptStartTiesCall,
  recordingStartedFor,
  recordingToStopFor,
  takeAutomatedStart,
} = await import('../../src/lib/meeting-automation.ts');
const { defaultLabsPreferences, saveLabsPreferences } = await import('../../src/lib/labs.ts');

const zoom = { app: 'Zoom', process: 'Zoom.exe' };
const teams = { app: 'Teams', process: 'ms-teams.exe' };

function labs(meetingAutoStart: boolean, meetingAutoStop: boolean) {
  saveLabsPreferences({ ...defaultLabsPreferences, meetingAutoStart, meetingAutoStop });
  announced.length = 0;
}

describe('meeting automation hand-off', () => {
  beforeEach(() => {
    store.clear();
    prefs.clear();
    announced.length = 0;
  });

  test('a start request is taken once, by the next start', () => {
    markAutomatedStart(zoom);
    assert.deepEqual(takeAutomatedStart(), zoom);
    assert.equal(takeAutomatedStart(), null);
  });

  test('a stale start request is ignored', () => {
    store.set('labsAutoStartPending', JSON.stringify({ ...zoom, at: Date.now() - 120_000 }));
    assert.equal(takeAutomatedStart(), null);
  });

  test('only the recording automation started is stopped for its call', () => {
    assert.equal(automatedRecording(), null);
    beginAutomatedRecording(zoom);
    assert.deepEqual(automatedRecording(), zoom);
    endAutomatedRecording();
    assert.equal(automatedRecording(), null);
    assert.deepEqual(announced, ['meetily-automation-changed', 'meetily-automation-changed']);
  });

  test('reads the bare process name that #38 stored', () => {
    store.set('labsAutoRecordingProcess', 'Teams.exe');
    assert.deepEqual(automatedRecording(), { app: 'Teams.exe', process: 'Teams.exe' });
  });

  test('ending with nothing running announces nothing', () => {
    endAutomatedRecording();
    assert.deepEqual(announced, []);
  });
});

describe('stop when the call ends', () => {
  beforeEach(() => {
    store.clear();
    prefs.clear();
    announced.length = 0;
  });

  test('stops the recording tied to the call that ended', () => {
    labs(false, true);
    beginAutomatedRecording(zoom);
    assert.deepEqual(recordingToStopFor(zoom), zoom);
  });

  test('leaves the tied recording running while the setting is off', () => {
    labs(true, false);
    beginAutomatedRecording(zoom);
    assert.equal(recordingToStopFor(zoom), null);
  });

  test('a recording started by hand takes no call, even with a start request pending', () => {
    labs(true, true);
    markAutomatedStart(zoom);
    assert.equal(takeAutomatedStart(true), null);
    // The request is used up, so the next start is not tied to the call either.
    assert.equal(takeAutomatedStart(), null);
    assert.equal(recordingToStopFor(zoom), null);
  });

  test('leaves a recording tied to another call running', () => {
    labs(true, true);
    beginAutomatedRecording(teams);
    assert.equal(recordingToStopFor(zoom), null);
  });

  test('a recording started while the setting is off is not tied, so turning it on later does not stop it', () => {
    labs(true, false);
    recordingStartedFor(zoom);
    labs(true, true);
    assert.equal(recordingToStopFor(zoom), null);
  });

  test('a recording started while the setting is on is tied to its call', () => {
    labs(false, true);
    recordingStartedFor(zoom);
    assert.deepEqual(recordingToStopFor(zoom), zoom);
  });
});

describe('the detection prompt', () => {
  beforeEach(() => {
    store.clear();
    prefs.clear();
    announced.length = 0;
  });

  test('ties its Start to a call that is using the microphone or camera', () => {
    labs(false, true);
    assert.equal(promptStartTiesCall(true), true);
  });

  test('does not tie its Start to a call with only the app running', () => {
    // Process-only detection ends whenever another app holds the microphone,
    // which is no sign that the call ended.
    labs(false, true);
    assert.equal(promptStartTiesCall(false), false);
  });

  test('does not tie its Start while stop-at-call-end is off', () => {
    labs(true, false);
    assert.equal(promptStartTiesCall(true), false);
  });
});

describe('the notice for a recording started for a call', () => {
  beforeEach(() => {
    store.clear();
    prefs.clear();
    announced.length = 0;
  });

  test('offers to keep it going when the call ends', () => {
    labs(false, true);
    assert.deepEqual(recordingStartedFor(zoom), {
      title: 'Recording your Zoom call',
      description: 'It stops and saves when the call ends.',
      offerKeepGoing: true,
    });
  });

  test('still shows when the recording will not stop with the call', () => {
    labs(true, false);
    assert.deepEqual(recordingStartedFor(zoom), {
      title: 'Recording your Zoom call',
      description: 'It keeps recording until you stop it.',
      offerKeepGoing: false,
    });
  });
});
