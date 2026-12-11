import { sameCall, type AutomatedCall } from './meeting-automation';

/**
 * Meeting Detection prompts and their native notifications.
 *
 * Each prompt gets an id that travels with its OS notification; the
 * notification's Start recording action sends it back as the payload of
 * `start-recording-from-notification` (Rust `StartRecordingFromNotification`).
 * Resolving that id ties the recording to the call the notification was shown
 * for, not to whichever call was detected last.
 */

/** How the root layout acts on a native Start recording action. */
export type NotificationStart =
  /**
   * A prompt still open: start the recording for its call. `activeMedia`: the
   * call was detected using the microphone or camera, not only running.
   */
  | { kind: 'call'; call: AutomatedCall; activeMedia: boolean }
  /** Not a meeting prompt (Windows puts the button on every toast): start a recording tied to no call. */
  | { kind: 'untagged' }
  /** A prompt that is gone (its call ended, too old, or from an earlier run): ignore it. */
  | { kind: 'expired' };

/** Ids unique across app runs, so a notification left over from an earlier run never matches. */
const RUN = Date.now().toString(36);

export class MeetingPrompts {
  private readonly prompts = new Map<string, { call: AutomatedCall; activeMedia: boolean }>();
  private counter = 0;

  /** At most `limit` prompts stay open; older ones expire. */
  constructor(private readonly limit = 20) {}

  /** A prompt was shown for `call`; returns the id to give its notification. */
  open(call: AutomatedCall, activeMedia: boolean): string {
    const id = `${RUN}-${++this.counter}`;
    this.prompts.set(id, { call: { app: call.app, process: call.process }, activeMedia });
    while (this.prompts.size > this.limit) {
      const oldest = this.prompts.keys().next().value;
      if (oldest === undefined) break;
      this.prompts.delete(oldest);
    }
    return id;
  }

  /**
   * The call `ended` ended: Start on its prompts no longer starts anything.
   * Returns those prompts' ids, so their in-app toasts can be dismissed.
   */
  callEnded(ended: AutomatedCall): string[] {
    const expired = [...this.prompts].filter(([, { call }]) => sameCall(call, ended)).map(([id]) => id);
    for (const id of expired) this.prompts.delete(id);
    return expired;
  }

  /** What a native Start recording action with `payload` should do. */
  resolveStart(payload: unknown): NotificationStart {
    const promptId = payload && typeof payload === 'object'
      ? (payload as { prompt_id?: unknown }).prompt_id
      : undefined;
    if (typeof promptId !== 'string') return { kind: 'untagged' };
    const prompt = this.prompts.get(promptId);
    return prompt ? { kind: 'call', call: { ...prompt.call }, activeMedia: prompt.activeMedia } : { kind: 'expired' };
  }
}
