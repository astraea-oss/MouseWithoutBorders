<script lang="ts">
  // A two-wide Home card for what's playing on a phone, beside its phone
  // card: caption, one word for the state and the track as the footer, with
  // previous, play/pause and next on the card itself. Without the media grant
  // it offers to allow it, so nothing needs Settings.
  import type { PhoneMediaAction, PhoneState } from './types';

  let {
    phone,
    disabled = false,
    oncontrol,
    onallow
  }: {
    phone: PhoneState;
    disabled?: boolean;
    oncontrol: (playerId: number, action: PhoneMediaAction) => void;
    /** Turn on the phone's media grant. */
    onallow: () => void;
  } = $props();

  const now = $derived(phone.media ? phone.now_playing : null);
  const caption = $derived(now?.app ? `Media · ${now.app}` : 'Phone media');
  const word = $derived(!phone.media ? 'Off' : !now ? 'Quiet' : now.playing ? 'Playing' : 'Paused');
  const foot = $derived(
    !phone.media
      ? 'not allowed on this phone'
      : !now
        ? 'nothing playing on the phone'
        : [now.title || 'Untitled', now.artist].filter(Boolean).join(' · ')
  );
  // Play and Pause are separate commands; the button sends the one it shows.
  const toggle = $derived<PhoneMediaAction | null>(
    !now ? null : now.playing ? (now.can_pause ? 'pause' : null) : now.can_play ? 'play' : null
  );
</script>

<div class="card mediacard" class:idle={!now}>
  <div class="body">
    <span class="label">{caption}</span>
    <span class="display word">{word}</span>
    <span class="label foot" title={foot}>{foot}</span>
  </div>
  <span class="acts">
    {#if !phone.media}
      <button type="button" class="ib sm wide" {disabled} aria-label="Allow media control for {phone.name}" onclick={onallow}>
        Allow
      </button>
    {:else if now}
      <button
        type="button"
        class="ib sm"
        disabled={disabled || !now.can_previous}
        aria-label="Previous track on the phone"
        onclick={() => now && oncontrol(now.player_id, 'previous')}
      >
        <svg width="16" height="16" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 5v14M19 5l-10 7 10 7z" stroke="currentColor" stroke-width="2" fill="currentColor" stroke-linejoin="round" /></svg>
      </button>
      <button
        type="button"
        class="ib sm"
        disabled={disabled || !toggle}
        aria-label={now.playing ? 'Pause on the phone' : 'Play on the phone'}
        onclick={() => now && toggle && oncontrol(now.player_id, toggle)}
      >
        {#if now.playing}
          <svg width="16" height="16" viewBox="0 0 24 24" aria-hidden="true"><path d="M9 6v12M15 6v12" stroke="currentColor" stroke-width="2.4" fill="none" stroke-linecap="square" /></svg>
        {:else}
          <svg width="16" height="16" viewBox="0 0 24 24" aria-hidden="true"><path d="M8 5l11 7-11 7z" fill="currentColor" /></svg>
        {/if}
      </button>
      <button
        type="button"
        class="ib sm"
        disabled={disabled || !now.can_next}
        aria-label="Next track on the phone"
        onclick={() => now && oncontrol(now.player_id, 'next')}
      >
        <svg width="16" height="16" viewBox="0 0 24 24" aria-hidden="true"><path d="M18 5v14M5 5l10 7-10 7z" stroke="currentColor" stroke-width="2" fill="currentColor" stroke-linejoin="round" /></svg>
      </button>
    {/if}
  </span>
</div>

<style>
  .mediacard {
    grid-column: 1 / -1; display: flex; align-items: flex-end; gap: var(--tile-pad, 12px);
    padding: var(--tile-pad, 12px); min-width: 0;
  }
  .body { display: flex; flex-direction: column; gap: 8px; min-width: 0; flex: 1; }
  .body .label { font-size: var(--tile-label, 9px); letter-spacing: .1em; max-width: 100%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .word { font-size: var(--tile-word, 30px); max-width: 100%; overflow: hidden; white-space: nowrap; }
  .idle .word { color: var(--grey); }
  .foot { color: var(--grey); }
  .acts { display: flex; gap: 6px; flex: none; }
  .ib.wide { width: auto; padding: 0 12px; font-size: 11px; letter-spacing: .08em; text-transform: uppercase; }
</style>
