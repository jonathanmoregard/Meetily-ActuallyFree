import React from 'react';
import { act, create } from 'react-test-renderer';
import { expect, mock, test } from 'bun:test';

// The crash dialog shows over the running app. A modal Radix dialog sets
// pointer-events: none on <body>, which would leave the meeting prompt's
// in-app "Start recording" toast unclickable until the report is resolved.

Object.assign(globalThis, { React });
const dialogProps: any[] = [];
const Pass = ({ children }: any) => <>{children}</>;
mock.module('@/components/ui/dialog', () => ({
  Dialog: (props: any) => { dialogProps.push(props); return <>{props.children}</>; },
  DialogContent: Pass, DialogDescription: Pass, DialogHeader: Pass, DialogTitle: Pass,
}));
mock.module('@/components/ui/button', () => ({ Button: (props: any) => <button {...props} /> }));
mock.module('@/components/ui/spinner', () => ({ Spinner: () => null }));
mock.module('lucide-react', () => ({ FileArchive: () => null, Send: () => null, ShieldCheck: () => null }));
mock.module('sonner', () => ({ toast: Object.assign(() => {}, { error() {}, success() {} }) }));
mock.module('@/services/crashReportService', () => ({
  chooseCrashReportDestination: async () => null,
  createCrashReportZip: async () => '',
  dismissCrashReport: async () => {},
  openCrashReportIssue: async () => {},
}));

const { default: CrashReportDialog } = await import('../../src/components/CrashReportDialog');

test('the crash dialog does not lock the app behind it', async () => {
  const report = { reportId: 'r1', crashType: 'unexpected_exit', detectedAt: '2026-12-15T14:03:35Z' } as any;
  let root: any;
  await act(async () => { root = create(<CrashReportDialog report={report} onResolved={() => {}} />); });
  expect(dialogProps.length).toBeGreaterThan(0);
  expect(dialogProps.at(-1).open).toBe(true);
  expect(dialogProps.at(-1).modal).toBe(false);
  await act(async () => root.unmount());
});
