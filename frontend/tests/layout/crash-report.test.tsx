import React from 'react';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import { afterEach, beforeEach, expect, mock, test } from 'bun:test';

// A pending crash report must not switch the app off: Meetily runs hidden in
// the tray, so a crash dialog nobody opens would otherwise silence every
// meeting prompt and tray start.

const events = new Map<string, (event: any) => void>();
const calls: string[] = [];
let crashReport: unknown = null;
const storage = new Map<string, string>();
Object.assign(globalThis, {
  React,
  window: Object.assign(globalThis.window ?? {}, {
    location: { pathname: '/' },
    addEventListener() {}, removeEventListener() {}, dispatchEvent() { return true; },
    setTimeout: globalThis.setTimeout, clearTimeout: globalThis.clearTimeout,
  }),
  document: globalThis.document ?? { addEventListener() {}, removeEventListener() {} },
  sessionStorage: { getItem: (k: string) => storage.get(k) ?? null, setItem: (k: string, v: string) => storage.set(k, v) },
  localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
});

const Pass = ({ children }: any) => <>{children}</>;
const Nothing = () => null;
mock.module('@tauri-apps/api/event', () => ({
  // Like Tauri's, an unlisten removes only its own handler.
  listen: async (name: string, fn: any) => {
    events.set(name, fn);
    return () => { if (events.get(name) === fn) events.delete(name); };
  },
}));
mock.module('@tauri-apps/api/core', () => ({
  invoke: async (name: string) => {
    calls.push(name);
    if (name === 'get_onboarding_status') return { completed: true };
    return null;
  },
}));
mock.module('@/services/crashReportService', () => ({ getPendingCrashReport: async () => crashReport }));
const router = { push() {} };
mock.module('next/navigation', () => ({ usePathname: () => '/', useRouter: () => router }));
// The crash dialog stands in for the real one; every other dynamic import renders nothing.
const CrashDialog = ({ report, onResolved }: any) => <dialog id={report.reportId} onClick={onResolved} />;
mock.module('next/dynamic', () => ({
  default: (loader: () => unknown) => (String(loader).includes('CrashReportDialog') ? CrashDialog : Nothing),
}));
const launches: string[] = [];
mock.module('@/lib/recording-launch', () => ({
  launchRecording: () => { launches.push('start'); },
  requestRecordingStop: () => { launches.push('stop'); },
}));
mock.module('sonner', () => ({ toast: Object.assign(() => {}, { error() {}, warning() {}, dismiss() {} }), Toaster: Nothing }));
mock.module('lucide-react', () => ({ X: Nothing }));
mock.module('@/lib/app-theme', () => ({
  applyAppTheme() {}, getSavedAppTheme: () => 'midnight', themeInfo: () => ({}), THEME_BOOT_SCRIPT: '', useAppTheme: () => ['midnight'],
}));
mock.module('@/lib/window-chrome', () => ({ CHROME_BOOT_SCRIPT: '' }));
mock.module('@/lib/labs', () => ({ loadLabsPreferences: () => ({ meetingAutoStart: false, meetingAutoStop: false }) }));
mock.module('@/components/RecordingNotice', () => ({
  RecordingNotice: ({ onAcknowledged }: any) => { React.useEffect(() => onAcknowledged(), [onAcknowledged]); return null; },
}));
for (const [path, name] of [
  ['@/components/Sidebar/SidebarProvider', 'SidebarProvider'], ['@/components/ui/tooltip', 'TooltipProvider'],
  ['@/contexts/RecordingStateContext', 'RecordingStateProvider'], ['@/contexts/OllamaDownloadContext', 'OllamaDownloadProvider'],
  ['@/contexts/TranscriptContext', 'TranscriptProvider'], ['@/contexts/OnboardingContext', 'OnboardingProvider'],
  ['@/contexts/OptionalModelDownloadsContext', 'OptionalModelDownloadsProvider'], ['@/components/UpdateCheckProvider', 'UpdateCheckProvider'],
  ['@/contexts/RecordingPostProcessingProvider', 'RecordingPostProcessingProvider'], ['@/contexts/ImportDialogContext', 'ImportDialogProvider'],
  ['@/contexts/WorkspaceContext', 'WorkspaceProvider'],
] as const) {
  mock.module(path, () => ({ [name]: Pass }));
}
mock.module('@/components/AnalyticsProvider', () => ({ default: Pass }));
mock.module('@/contexts/ConfigContext', () => ({ ConfigProvider: Pass, useConfig: () => ({}) }));
for (const [path, name] of [
  ['@/components/AppTooltipGuard', 'AppTooltipGuard'], ['@/components/shared/DownloadProgressToast', 'DownloadProgressToastProvider'],
  ['@/components/RouteWarmup', 'RouteWarmup'],
  ['@/components/groups/GroupEditor', 'GroupEditorHost'],
] as const) {
  mock.module(path, () => ({ [name]: Nothing }));
}
// The recording pill marks the running app shell.
mock.module('@/components/recording/RecordingPill', () => ({ RecordingPill: () => <aside /> }));
for (const css of ['globals.css', 'icon-motion.css']) mock.module(`../../src/app/${css}`, () => ({}));
mock.module('@fontsource-variable/inter/wght.css', () => ({}));
mock.module('sonner/dist/styles.css', () => ({}));

const { default: RootLayout } = await import('../../src/app/layout');

let root: ReactTestRenderer | undefined;
const boot = async () => {
  await act(async () => { root = create(<RootLayout><main /></RootLayout>); });
  // Startup resolves through a few awaited invokes; let them settle.
  for (let i = 0; i < 5; i += 1) await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
};
const detectMeeting = async () => {
  const handler = events.get('meeting-detected');
  if (!handler) return false;
  await act(async () => handler({ payload: { app: 'Google Meet', process: 'chrome', notify: true, active_media: true } }));
  return true;
};

const pending = { reportId: 'r1', crashType: 'unexpected_exit', detectedAt: '2026-12-15T14:03:35Z' };
const crashDialogs = () => root!.root.findAll((node) => node.type === 'dialog');

beforeEach(() => { events.clear(); calls.length = 0; launches.length = 0; storage.clear(); crashReport = null; });
afterEach(async () => { if (root) await act(async () => root!.unmount()); root = undefined; });

test('a detected meeting prompts when no crash report is pending', async () => {
  await boot();
  expect(crashDialogs()).toHaveLength(0);
  expect(await detectMeeting()).toBe(true);
  expect(calls).toContain('show_meeting_detected_notification');
});

test('a pending crash report does not silence the meeting prompt', async () => {
  crashReport = pending;
  await boot();
  expect(await detectMeeting()).toBe(true);
  expect(calls).toContain('show_meeting_detected_notification');
});

test('a pending crash report does not stop a tray start', async () => {
  crashReport = pending;
  await boot();
  const toggle = events.get('request-recording-toggle');
  expect(toggle).toBeDefined();
  await act(async () => toggle!({ payload: null }));
  expect(launches).toEqual(['start']);
});

test('a pending crash report keeps the route warning and file drop listening', async () => {
  crashReport = pending;
  await boot();
  for (const name of ['recording-audio-route-warning', 'tauri://drag-enter', 'tauri://drag-drop']) {
    expect(events.has(name)).toBe(true);
  }
});

test('the crash report shows over the running app until it is resolved', async () => {
  crashReport = pending;
  await boot();
  const [dialog] = crashDialogs();
  expect(dialog.props.id).toBe('r1');
  expect(root!.root.findAll((node) => node.type === 'aside')).toHaveLength(1);
  await act(async () => dialog.props.onClick());
  expect(crashDialogs()).toHaveLength(0);
  expect(root!.root.findAll((node) => node.type === 'aside')).toHaveLength(1);
});
