import { describe, expect, test } from 'bun:test';
import {
  DEFAULT_TRANSCRIPTION_SERVER_URL,
  parseTranscriptionServerUrl,
  usesLocalModel,
} from '../../src/lib/transcription-provider';

describe('usesLocalModel', () => {
  test('a transcription server needs no downloaded model', () => {
    expect(usesLocalModel('openaiCompatible')).toBe(false);
    // useRecordingStart lowercases the provider before checking it.
    expect(usesLocalModel('openaicompatible')).toBe(false);
  });

  test('local engines, and the parakeet default, need a downloaded model', () => {
    expect(usesLocalModel('parakeet')).toBe(true);
    expect(usesLocalModel('localWhisper')).toBe(true);
    expect(usesLocalModel(undefined)).toBe(true);
  });
});

describe('parseTranscriptionServerUrl', () => {
  test('accepts http and https URLs, trimmed', () => {
    expect(parseTranscriptionServerUrl(` ${DEFAULT_TRANSCRIPTION_SERVER_URL} `))
      .toBe(DEFAULT_TRANSCRIPTION_SERVER_URL);
    expect(parseTranscriptionServerUrl('https://stt.example/v1/audio/transcriptions'))
      .toBe('https://stt.example/v1/audio/transcriptions');
  });

  test('rejects anything the backend could not POST to', () => {
    expect(parseTranscriptionServerUrl('')).toBeNull();
    expect(parseTranscriptionServerUrl('127.0.0.1:8766')).toBeNull();
    expect(parseTranscriptionServerUrl('ftp://127.0.0.1/x')).toBeNull();
  });
});
