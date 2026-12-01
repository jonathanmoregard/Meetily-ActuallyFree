import { describe, expect, test } from 'bun:test';
import { liveRetranscriptionDetail, selectedPostCallCard } from '../../src/lib/post-call-choice';

describe('selectedPostCallCard', () => {
  test('"same as live" highlights only its own card, whatever live uses', () => {
    // Before this card existed, 'live' highlighted the Parakeet or Whisper
    // card, so a click there silently replaced the live choice.
    expect(selectedPostCallCard('live')).toBe('live');
  });

  test('an engine choice highlights that engine', () => {
    expect(selectedPostCallCard('whisper')).toBe('whisper');
    expect(selectedPostCallCard('parakeet')).toBe('parakeet');
  });

  test('a missing or unknown value is the live default', () => {
    expect(selectedPostCallCard(undefined)).toBe('live');
    expect(selectedPostCallCard('')).toBe('live');
  });
});

describe('liveRetranscriptionDetail', () => {
  test('names the local transcription server when live uses it', () => {
    expect(liveRetranscriptionDetail('openaiCompatible'))
      .toBe('Uses your local transcription server (Swedish/English routing)');
  });

  test('otherwise names the live model', () => {
    for (const provider of ['parakeet', 'localWhisper', undefined]) {
      expect(liveRetranscriptionDetail(provider)).toBe('Uses the live transcription model');
    }
  });
});
