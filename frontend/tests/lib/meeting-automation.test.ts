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

  test('never stops a recording started by hand', () => {
    labs(true, true);
    assert.equal(recordingToStopFor(zoom), null);
  });

  test('leaves a recording tied to another call running', () => {
    labs(true, true);
    beginAutomatedRecording(teams);
    assert.equal(recordingToStopFor(zoom), null);
  });
});
