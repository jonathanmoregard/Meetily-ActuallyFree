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
  test('accepts https URLs and plain http to this computer, trimmed', () => {
    expect(parseTranscriptionServerUrl(` ${DEFAULT_TRANSCRIPTION_SERVER_URL} `))
      .toEqual({ ok: true, url: DEFAULT_TRANSCRIPTION_SERVER_URL });
    for (const url of [
      'https://stt.example/v1/audio/transcriptions',
      'https://192.168.1.10:8766/v1/audio/transcriptions',
      'http://127.1.2.3/v1/audio/transcriptions',
      'http://[::1]:9000/v1/audio/transcriptions',
      'http://localhost:9000/v1/audio/transcriptions',
      'http://LocalHost/v1/audio/transcriptions',
    ]) {
      expect(parseTranscriptionServerUrl(url)).toEqual({ ok: true, url });
    }
  });

  test('plain http to another host is refused with the reason', () => {
    for (const url of [
      'http://192.168.1.10:8766/v1/audio/transcriptions',
      'http://stt.example/v1/audio/transcriptions',
      'http://localhost.stt.example/v1/audio/transcriptions',
      'http://[2001:db8::1]/v1/audio/transcriptions',
    ]) {
      const result = parseTranscriptionServerUrl(url);
      expect(result.ok).toBe(false);
      if (result.ok) continue;
      expect(result.error).toContain('https');
      expect(result.error).toContain('unencrypted');
    }
  });

  test('rejects anything the backend could not POST to', () => {
    for (const input of ['', '127.0.0.1:8766', 'ftp://127.0.0.1/x']) {
      expect(parseTranscriptionServerUrl(input).ok).toBe(false);
    }
  });
});
