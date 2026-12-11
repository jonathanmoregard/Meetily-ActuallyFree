import { describe, expect, test } from 'bun:test';
import { MeetingPrompts } from '../../src/lib/meeting-prompts';

const zoom = { app: 'Zoom', process: 'zoom' };
const teams = { app: 'Microsoft Teams', process: 'teams-for-linux' };

describe('MeetingPrompts.resolveStart', () => {
  test('a native Start starts the call its own prompt was shown for', () => {
    const prompts = new MeetingPrompts();
    const zoomPrompt = prompts.open(zoom, true);
    // Teams is detected while the Zoom notification is still on screen.
    const teamsPrompt = prompts.open(teams, true);
    expect(prompts.resolveStart({ prompt_id: zoomPrompt })).toEqual({ kind: 'call', call: zoom, activeMedia: true });
    expect(prompts.resolveStart({ prompt_id: teamsPrompt })).toEqual({ kind: 'call', call: teams, activeMedia: true });
  });

  test('a native Start knows whether its call was using the microphone or camera', () => {
    const prompts = new MeetingPrompts();
    const media = prompts.open(zoom, true);
    const processOnly = prompts.open(teams, false);
    expect(prompts.resolveStart({ prompt_id: media })).toEqual({ kind: 'call', call: zoom, activeMedia: true });
    expect(prompts.resolveStart({ prompt_id: processOnly })).toEqual({ kind: 'call', call: teams, activeMedia: false });
  });

  test('the prompt of a call that has ended is expired', () => {
    const prompts = new MeetingPrompts();
    const zoomPrompt = prompts.open(zoom, true);
    const teamsPrompt = prompts.open(teams, true);
    expect(prompts.callEnded(zoom)).toEqual([zoomPrompt]);
    expect(prompts.resolveStart({ prompt_id: zoomPrompt })).toEqual({ kind: 'expired' });
    expect(prompts.resolveStart({ prompt_id: teamsPrompt })).toEqual({ kind: 'call', call: teams, activeMedia: true });
  });

  test('ending one call keeps the prompt of another call in the same process', () => {
    // Linux reports Electron apps by the process name "electron".
    const electronTeams = { app: 'Microsoft Teams', process: 'electron' };
    const electronSlack = { app: 'Slack', process: 'electron' };
    const prompts = new MeetingPrompts();
    const teamsPrompt = prompts.open(electronTeams, true);
    const slackPrompt = prompts.open(electronSlack, true);
    expect(prompts.callEnded(electronSlack)).toEqual([slackPrompt]);
    expect(prompts.resolveStart({ prompt_id: teamsPrompt })).toEqual({ kind: 'call', call: electronTeams, activeMedia: true });
    expect(prompts.resolveStart({ prompt_id: slackPrompt })).toEqual({ kind: 'expired' });
  });

  test('a prompt this session never opened is expired', () => {
    const prompts = new MeetingPrompts();
    prompts.open(zoom, true);
    expect(prompts.resolveStart({ prompt_id: 'from-an-earlier-run' })).toEqual({ kind: 'expired' });
  });

  test('a notification that is no meeting prompt starts a recording tied to no call', () => {
    const prompts = new MeetingPrompts();
    prompts.open(zoom, true);
    for (const payload of [{ prompt_id: null }, {}, null, undefined]) {
      expect(prompts.resolveStart(payload)).toEqual({ kind: 'untagged' });
    }
  });

  test('only the most recent prompts stay open', () => {
    const prompts = new MeetingPrompts(2);
    const first = prompts.open(zoom, true);
    const second = prompts.open(teams, true);
    const third = prompts.open(zoom, true);
    expect(prompts.resolveStart({ prompt_id: first })).toEqual({ kind: 'expired' });
    expect(prompts.resolveStart({ prompt_id: second })).toEqual({ kind: 'call', call: teams, activeMedia: true });
    expect(prompts.resolveStart({ prompt_id: third })).toEqual({ kind: 'call', call: zoom, activeMedia: true });
  });

  test('every prompt gets its own id', () => {
    const prompts = new MeetingPrompts();
    const ids = new Set([prompts.open(zoom, true), prompts.open(zoom, true), prompts.open(teams, true)]);
    expect(ids.size).toBe(3);
  });
});
