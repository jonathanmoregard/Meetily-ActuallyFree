import { describe, expect, test } from 'bun:test';
import { MeetingPrompts } from '../../src/lib/meeting-prompts';

const zoom = { app: 'Zoom', process: 'zoom' };
const teams = { app: 'Microsoft Teams', process: 'teams-for-linux' };

describe('MeetingPrompts.resolveStart', () => {
  test('a native Start starts the call its own prompt was shown for', () => {
    const prompts = new MeetingPrompts();
    const zoomPrompt = prompts.open(zoom);
    // Teams is detected while the Zoom notification is still on screen.
    const teamsPrompt = prompts.open(teams);
    expect(prompts.resolveStart({ prompt_id: zoomPrompt })).toEqual({ kind: 'call', call: zoom });
    expect(prompts.resolveStart({ prompt_id: teamsPrompt })).toEqual({ kind: 'call', call: teams });
  });

  test('the prompt of a call that has ended is expired', () => {
    const prompts = new MeetingPrompts();
    const zoomPrompt = prompts.open(zoom);
    const teamsPrompt = prompts.open(teams);
    prompts.callEnded(zoom.process);
    expect(prompts.resolveStart({ prompt_id: zoomPrompt })).toEqual({ kind: 'expired' });
    expect(prompts.resolveStart({ prompt_id: teamsPrompt })).toEqual({ kind: 'call', call: teams });
  });

  test('a prompt this session never opened is expired', () => {
    const prompts = new MeetingPrompts();
    prompts.open(zoom);
    expect(prompts.resolveStart({ prompt_id: 'from-an-earlier-run' })).toEqual({ kind: 'expired' });
  });

  test('a notification that is no meeting prompt starts a recording tied to no call', () => {
    const prompts = new MeetingPrompts();
    prompts.open(zoom);
    for (const payload of [{ prompt_id: null }, {}, null, undefined]) {
      expect(prompts.resolveStart(payload)).toEqual({ kind: 'untagged' });
    }
  });

  test('only the most recent prompts stay open', () => {
    const prompts = new MeetingPrompts(2);
    const first = prompts.open(zoom);
    const second = prompts.open(teams);
    const third = prompts.open(zoom);
    expect(prompts.resolveStart({ prompt_id: first })).toEqual({ kind: 'expired' });
    expect(prompts.resolveStart({ prompt_id: second })).toEqual({ kind: 'call', call: teams });
    expect(prompts.resolveStart({ prompt_id: third })).toEqual({ kind: 'call', call: zoom });
  });

  test('every prompt gets its own id', () => {
    const prompts = new MeetingPrompts();
    const ids = new Set([prompts.open(zoom), prompts.open(zoom), prompts.open(teams)]);
    expect(ids.size).toBe(3);
  });
});
