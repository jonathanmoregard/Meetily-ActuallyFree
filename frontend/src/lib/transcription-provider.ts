/** Live transcription through an OpenAI-compatible server (the saved model is its URL). */
export const OPENAI_COMPATIBLE_PROVIDER = 'openaiCompatible';

export const DEFAULT_TRANSCRIPTION_SERVER_URL = 'http://127.0.0.1:8766/v1/audio/transcriptions';

/** Whether recording has to wait for a downloaded Parakeet or Whisper model. */
export function usesLocalModel(provider: string | undefined): boolean {
  return (provider || '').toLowerCase() !== OPENAI_COMPATIBLE_PROVIDER.toLowerCase();
}

/** The URL to save for a transcription server, or null when it is not an http(s) URL. */
export function parseTranscriptionServerUrl(input: string): string | null {
  const trimmed = input.trim();
  try {
    const url = new URL(trimmed);
    return url.protocol === 'http:' || url.protocol === 'https:' ? trimmed : null;
  } catch {
    return null;
  }
}
