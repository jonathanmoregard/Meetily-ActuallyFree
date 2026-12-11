// Run with: pnpm dlx bun@1.3.10 test tests/lib/labs-preferences.test.ts
import { beforeEach, describe, expect, mock, test } from 'bun:test';

const store = new Map<string, string>();
Object.assign(globalThis, {
  localStorage: {
    getItem: (key: string) => store.get(key) ?? null,
    setItem: (key: string, value: string) => void store.set(key, String(value)),
    removeItem: (key: string) => void store.delete(key),
  },
  window: { dispatchEvent: () => true },
});

// Meeting detection's saved settings, as Rust would keep them.
let detection: Record<string, unknown> = {};
mock.module('@tauri-apps/api/core', () => ({
  invoke: async (command: string, args?: { settings?: Record<string, unknown> }) => {
    if (command === 'get_meeting_detection_settings') return { ...detection };
    if (command === 'set_meeting_detection_settings') {
      detection = { ...args?.settings };
      return undefined;
    }
    throw new Error(`unexpected ${command}`);
  },
}));

const { loadLabsPreferences, saveLabsPreferences } = await import('../../src/lib/labs');
const { setLabsFeature } = await import('../../src/lib/labs-features');

/** Writes raw saved preferences under whatever key labs.ts uses. */
function saved(value: Record<string, unknown>) {
  store.clear();
  saveLabsPreferences(loadLabsPreferences());
  const [key] = [...store.keys()];
  store.set(key, JSON.stringify(value));
}

describe('meeting automation is two Labs settings', () => {
  beforeEach(() => {
    store.clear();
    detection = { enabled: false, interval_secs: 5 };
  });

  test('starting without asking and stopping at call end are both off by default', () => {
    const labs = loadLabsPreferences();
    expect(labs.meetingAutoStart).toBe(false);
    expect(labs.meetingAutoStop).toBe(false);
  });

  test('each setting is saved on its own', async () => {
    await setLabsFeature('meetingAutoStop', true);
    const labs = loadLabsPreferences();
    expect(labs.meetingAutoStop).toBe(true);
    expect(labs.meetingAutoStart).toBe(false);
  });

  test('a saved single meeting automation switch turns on both', () => {
    saved({ meetingAutomation: true });
    const labs = loadLabsPreferences();
    expect(labs.meetingAutoStart).toBe(true);
    expect(labs.meetingAutoStop).toBe(true);
  });

  test('a new setting saved on its own wins over the old switch', () => {
    saved({ meetingAutomation: true, meetingAutoStart: false });
    const labs = loadLabsPreferences();
    expect(labs.meetingAutoStart).toBe(false);
    expect(labs.meetingAutoStop).toBe(true);
  });

  test('the old switch is not kept as a preference', () => {
    saved({ meetingAutomation: true });
    expect('meetingAutomation' in loadLabsPreferences()).toBe(false);
  });

  for (const feature of ['meetingAutoStart', 'meetingAutoStop'] as const) {
    test(`turning on ${feature} turns on meeting detection, keeping its other settings`, async () => {
      await setLabsFeature(feature, true);
      expect(detection).toEqual({ enabled: true, interval_secs: 5 });
    });
  }
});
