/** Live transcription through an OpenAI-compatible server (the saved model is its URL). */
export const OPENAI_COMPATIBLE_PROVIDER = 'openaiCompatible';

export const DEFAULT_TRANSCRIPTION_SERVER_URL = 'http://127.0.0.1:8766/v1/audio/transcriptions';

/** Whether recording has to wait for a downloaded Parakeet or Whisper model. */
export function usesLocalModel(provider: string | undefined): boolean {
  return (provider || '').toLowerCase() !== OPENAI_COMPATIBLE_PROVIDER.toLowerCase();
}

export type TranscriptionServerUrl = { ok: true; url: string } | { ok: false; error: string };

/** Whether `url` names this computer: 127.0.0.0/8, ::1 or localhost. */
function isLoopback(url: URL): boolean {
  // URL lower-cases host names, writes IPv4 as a dotted quad and IPv6 in brackets.
  return url.hostname === 'localhost' || url.hostname === '[::1]' || /^127\.\d+\.\d+\.\d+$/.test(url.hostname);
}

/**
 * The URL to save for a transcription server, or why it cannot be used.
 * Same rule as the backend's `parse_endpoint`: https, or plain http to this
 * computer only, since each request carries meeting audio and the vocabulary.
 */
export function parseTranscriptionServerUrl(input: string): TranscriptionServerUrl {
  const trimmed = input.trim();
  let url: URL;
  try {
    url = new URL(trimmed);
  } catch {
    return { ok: false, error: `Enter an http or https URL, for example ${DEFAULT_TRANSCRIPTION_SERVER_URL}` };
  }
  if (url.protocol === 'https:' || (url.protocol === 'http:' && isLoopback(url))) {
    return { ok: true, url: trimmed };
  }
  if (url.protocol === 'http:') {
    return {
      ok: false,
      error: 'Use https for a server on another computer: plain http is only allowed for this computer '
        + '(localhost, 127.0.0.1 or ::1), because meeting audio would otherwise cross the network unencrypted.',
    };
  }
  return { ok: false, error: `Enter an http or https URL, for example ${DEFAULT_TRANSCRIPTION_SERVER_URL}` };
}
