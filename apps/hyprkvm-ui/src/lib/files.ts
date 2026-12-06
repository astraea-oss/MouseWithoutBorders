// Helpers for file transfers with phones: sizes, states and per-file
// progress, shared by the phone card, Settings and the Files popup.
import type { FileTransfer } from './types';

export function bytes(n: number): string {
  if (n < 1e6) return `${Math.max(1, Math.ceil(n / 1e3))} KB`;
  if (n < 1e9) return `${(n / 1e6).toFixed(1)} MB`;
  return `${(n / 1e9).toFixed(2)} GB`;
}

export function clock(seconds: number): string {
  const s = Math.max(0, Math.ceil(seconds));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
}

const PHOTO = /\.(jpe?g|png|gif|webp|heic|heif|avif|dng)$/i;

/** "3 photos", "5 files". */
export function headline(names: string[]): string {
  const n = names.length;
  const photos = n > 0 && names.every((name) => PHOTO.test(name));
  return `${n} ${photos ? 'photo' : 'file'}${n === 1 ? '' : 's'}`;
}

/** "PDF", "JPG": the tag shown for a file. */
export function tagOf(name: string): string {
  const dot = name.lastIndexOf('.');
  return dot > 0 && name.length - dot <= 5 ? name.slice(dot + 1).toUpperCase() : 'FILE';
}

export const asking = (t: FileTransfer) => t.state === 'waiting for you';
export const succeeded = (t: FileTransfer) => t.state === 'sent' || t.state.startsWith('saved');
export const finished = (t: FileTransfer) =>
  succeeded(t) || t.state === 'declined' || t.state === 'cancelled' || t.state.startsWith('failed');
/** Moving bytes right now (not queued, not asking). */
export const running = (t: FileTransfer) => t.state === 'sending' || t.state === 'receiving';

export const percent = (t: FileTransfer) => (t.total_bytes ? Math.floor((t.done_bytes / t.total_bytes) * 100) : 0);

/** Bytes done in each file, in order. */
export function perFile(t: FileTransfer): number[] {
  let left = t.done_bytes;
  return t.sizes.map((size) => {
    const done = Math.min(size, Math.max(0, left));
    left -= size;
    return done;
  });
}

/** "Saved 12 · 83 already here" for a finished incoming transfer. */
export function savedLine(t: FileTransfer): string {
  const dupes = t.duplicates ?? 0;
  const fresh = t.files.length - dupes;
  if (!dupes) return `Saved ${headline(t.files)}`;
  if (!fresh) return `All ${t.files.length} already here`;
  return `Saved ${fresh} · ${dupes} already here`;
}

/** The reason in "failed: <why>", or the state itself. */
export const why = (t: FileTransfer) => t.state.replace(/^failed: /, '');

/** Smoothed transfer speed from successive readings. */
export class Speed {
  #last: { id: string; bytes: number; at: number } | null = null;
  rate = 0;

  update(id: string, done: number): number {
    const at = performance.now();
    if (this.#last?.id === id && at > this.#last.at) {
      const sample = ((done - this.#last.bytes) * 1000) / (at - this.#last.at);
      if (sample >= 0) this.rate = this.rate ? this.rate * 0.7 + sample * 0.3 : sample;
    } else if (this.#last?.id !== id) {
      this.rate = 0;
    }
    this.#last = { id, bytes: done, at };
    return this.rate;
  }
}
