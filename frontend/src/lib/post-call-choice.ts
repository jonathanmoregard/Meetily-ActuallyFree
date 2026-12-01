import { OPENAI_COMPATIBLE_PROVIDER } from './transcription-provider';

/** The cards of Settings → Post-call retranscription. */
export type PostCallCard = 'live' | 'whisper' | 'parakeet';

/**
 * The card shown as selected for the saved post-call provider. 'live' ("Same
 * as live transcription") selects its own card only, never the engine live
 * currently uses: otherwise there is no way back to it once an engine card is
 * clicked. A missing value is the 'live' default.
 */
export function selectedPostCallCard(provider: string | undefined): PostCallCard {
  return provider === 'whisper' || provider === 'parakeet' ? provider : 'live';
}

/** Detail line of the "Same as live transcription" card. */
export function liveRetranscriptionDetail(liveProvider: string | undefined): string {
  return liveProvider === OPENAI_COMPATIBLE_PROVIDER
    ? 'Uses your local transcription server (Swedish/English routing)'
    : 'Uses the live transcription model';
}
