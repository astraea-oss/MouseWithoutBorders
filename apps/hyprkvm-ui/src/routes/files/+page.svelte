<script lang="ts">
  // Files from a phone: the offer when hyprKvm asks first, then its progress
  // and where it was saved. The backend opens this popup when an offer waits;
  // it floats and never takes focus from what you're typing in.
  import { getCurrentWindow } from '@tauri-apps/api/window';
  import { Card, Label, Pill, StatusDot, Switch } from '@hyprkvm/hypr-ui';
  import { actions, asError, backend } from '../../lib/backend.svelte';
  import { tail } from '../../lib/feedback.svelte';
  import { Speed, asking, bytes, clock, finished, headline, percent, perFile, running, savedLine, succeeded, tagOf, why } from '../../lib/files';
  import type { FileTransfer } from '../../lib/types';

  /** The backend refuses an unanswered offer after two minutes. */
  const ASK_SECONDS = 120;
  const SHOWN = 20;

  let follow = $state<string | null>(null);
  let always = $state(false);
  let busy = $state(false);
  let failure = $state('');
  let now = $state(Date.now());
  /** When each offer was first seen here, for the countdown. */
  const seen = new Map<string, number>();
  const speed = new Speed();
  let rate = $state(0);

  const incoming = $derived(backend.transfers.filter((t) => t.incoming));

  // Follow the newest offer that waits; otherwise keep the one on screen,
  // or pick up whatever is under way.
  $effect(() => {
    const waiting = incoming.find(asking);
    const current = incoming.find((t) => t.id === follow);
    if (waiting && waiting.id !== follow && (!current || finished(current))) {
      follow = waiting.id;
      always = false;
      failure = '';
    } else if (!current) {
      follow = (incoming.find((t) => !finished(t)) ?? incoming[0])?.id ?? null;
    }
  });

  const t = $derived<FileTransfer | null>(incoming.find((x) => x.id === follow) ?? null);
  const phase = $derived(!t ? 'none' : asking(t) ? 'ask' : running(t) ? 'recv' : succeeded(t) ? 'done' : finished(t) ? 'stopped' : 'recv');

  $effect(() => {
    if (t && asking(t) && !seen.has(t.id)) seen.set(t.id, Date.now());
  });

  $effect(() => {
    if (t && running(t)) rate = speed.update(t.id, t.done_bytes);
  });

  $effect(() => {
    const timer = setInterval(() => (now = Date.now()), 1000);
    return () => clearInterval(timer);
  });

  const left = $derived(t && asking(t) ? ASK_SECONDS - (now - (seen.get(t.id) ?? now)) / 1000 : 0);
  const folder = $derived(t?.folder ? tail(t.folder.replace(/^\/home\/[^/]+/, '~'), 30) : 'Downloads/hyprKvm');

  async function act(work: () => Promise<unknown>) {
    busy = true;
    failure = '';
    try {
      await work();
    } catch (error) {
      failure = asError(error).message;
    } finally {
      busy = false;
    }
  }

  const accept = () =>
    act(async () => {
      if (!t) return;
      if (always) await actions.setFilesAutoAccept(true);
      await actions.transferAction(t.id, 'accept');
    });

  const decline = () =>
    act(async () => {
      if (!t) return;
      await actions.transferAction(t.id, 'decline');
      close();
    });

  const cancel = () => act(async () => t && actions.transferAction(t.id, 'cancel'));

  function close() {
    getCurrentWindow().close();
  }

  function keydown(event: KeyboardEvent) {
    if (event.key === 'Escape') close();
  }

  const parts = $derived(t ? perFile(t) : []);
</script>

<svelte:window onkeydown={keydown} />

<div class="fbody" data-tauri-drag-region>
  <div class="phead" data-tauri-drag-region>
    <span class="label who">
      {#if phase === 'ask'}<StatusDot state="live" />{:else if phase === 'recv'}<StatusDot state="blink" />{/if}
      {t ? `Files from ${t.phone_name}` : 'Files from phones'}
    </span>
    <button class="ib small" aria-label="Close" onclick={close}>✕</button>
  </div>

  {#if !t}
    <Card dots class="hcard">
      <span class="display big">Quiet</span>
      <span class="label">Nothing is waiting</span>
    </Card>
    <div class="btnrow"><Pill onclick={close}>Close</Pill></div>
  {:else if phase === 'ask'}
    <Card dots class="hcard">
      <span class="label">{t.phone_name} wants to send</span>
      <span class="display big">{String(t.files.length).padStart(2, '0')}</span>
      <span class="label">{headline(t.files)} · {bytes(t.total_bytes)}</span>
    </Card>
    <div class="list">
      {#each t.files.slice(0, SHOWN) as name, i (i)}
        <div class="row"><span class="tag">{tagOf(name)}</span><span class="fn">{name}</span><span class="label sz">{bytes(t.sizes[i] ?? 0)}</span></div>
      {/each}
      {#if t.files.length > SHOWN}<div class="label more">+{t.files.length - SHOWN} more</div>{/if}
    </div>
    <div class="opt"><span>Save to</span><span class="path">{folder}</span></div>
    <div class="opt">
      <span>Don't ask again</span>
      <Switch label="Accept files from phones without asking" checked={always} onchange={(value) => (always = value)} />
    </div>
    <div class="drain" aria-hidden="true"><i style:width="{Math.max(0, (left / ASK_SECONDS) * 100)}%"></i></div>
    <div class="btnrow">
      <span class="label small">Declines itself in {clock(left)}</span>
      <Pill variant="ghost" disabled={busy} onclick={decline}>Decline</Pill>
      <Pill disabled={busy} onclick={accept}>Accept</Pill>
    </div>
  {:else}
    <Card dots class="hcard">
      {#if phase === 'recv'}
        <span class="label">Receiving · {headline(t.files)}</span>
        <span class="display big">{percent(t)}%</span>
        <div class="bar"><i class="run" style:width="{percent(t)}%"></i></div>
        <span class="label meta"><b>{bytes(t.done_bytes)} / {bytes(t.total_bytes)}</b><span>{rate > 0 ? `${bytes(rate)}/s` : '–'}</span><span>{rate > 0 ? `${clock((t.total_bytes - t.done_bytes) / rate)} left` : '–'}</span></span>
      {:else if phase === 'done'}
        <span class="label"><StatusDot state="on" /> Saved to {folder}</span>
        <span class="display big">{t.duplicates && t.duplicates === t.files.length ? 'Already' : 'Saved'}</span>
        <span class="label">{savedLine(t)} · {bytes(t.total_bytes)}</span>
      {:else}
        <span class="label">{t.phone_name}</span>
        <span class="display big">{t.state === 'declined' ? 'Declined' : t.state === 'cancelled' ? 'Stopped' : 'Failed'}</span>
        <span class="label">{t.state === 'declined' || t.state === 'cancelled' ? 'Nothing more was saved' : why(t)}</span>
      {/if}
    </Card>
    <div class="list">
      {#each t.files.slice(0, SHOWN) as name, i (i)}
        {@const size = t.sizes[i] ?? 0}
        {@const got = parts[i] ?? 0}
        {@const ok = size > 0 ? got >= size : phase === 'done'}
        <div class="row" class:q={!ok && got === 0 && phase === 'recv'}>
          <span class="tag">{tagOf(name)}</span>
          <span class="fm">
            <span class="fn">{name}</span>
            {#if !ok && phase === 'recv'}<span class="bar sm"><i class:run={got > 0} style:width="{size ? (got / size) * 100 : 0}%"></i></span>{/if}
          </span>
          {#if phase === 'done'}
            <button class="open" onclick={() => act(() => actions.openReceived(t.id, i))}>Open</button>
          {:else if ok}
            <span class="ck" aria-label="Saved">✓</span>
          {:else}
            <span class="label sz">{got > 0 ? `${Math.floor((got / size) * 100)}%` : bytes(size)}</span>
          {/if}
        </div>
      {/each}
      {#if t.files.length > SHOWN}<div class="label more">+{t.files.length - SHOWN} more</div>{/if}
    </div>
    <div class="btnrow">
      {#if phase === 'recv'}
        <Pill variant="danger" disabled={busy} onclick={cancel}>Cancel</Pill>
        <Pill variant="ghost" onclick={close}>Hide</Pill>
      {:else if phase === 'done'}
        <Pill variant="ghost" onclick={() => act(() => actions.openReceived(t.id))}>Show in folder</Pill>
        <Pill onclick={close}>Close</Pill>
      {:else}
        <Pill onclick={close}>Close</Pill>
      {/if}
    </div>
  {/if}
  {#if failure}<p class="err">{failure}</p>{/if}
</div>

<style>
  .fbody { height: 100vh; padding: 18px 18px 16px; display: flex; flex-direction: column; gap: 12px; overflow: hidden; }
  .phead { display: flex; justify-content: space-between; align-items: center; gap: 10px; }
  .who { display: flex; align-items: center; gap: 8px; color: var(--white); min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .ib.small { width: 32px; height: 32px; flex: none; }
  :global(.hcard) { display: flex; flex-direction: column; gap: 8px; padding: 16px 18px; flex: none; animation: pop .3s cubic-bezier(.2, .8, .2, 1); }
  .big { font-size: 52px; line-height: .9; font-variant-numeric: tabular-nums; }
  .meta { display: flex; justify-content: space-between; gap: 8px; font-size: 10px; white-space: nowrap; }
  .meta b { color: var(--white); font-weight: 400; }
  .list { flex: 1; min-height: 0; overflow: auto; scrollbar-width: none; display: grid; align-content: start; }
  .row { display: grid; grid-template-columns: 38px minmax(0, 1fr) auto; gap: 10px; align-items: center; padding: 7px 0; border-top: 1px solid var(--line); transition: opacity .3s; }
  .row:first-child { border-top: none; }
  .row.q { opacity: .45; }
  .tag { height: 26px; border: 1px solid var(--line); border-radius: 8px; display: grid; place-items: center; font: 8px var(--mono); letter-spacing: .06em; color: var(--grey); }
  .fm { display: grid; gap: 5px; min-width: 0; }
  .fn { font-size: 13px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .sz { font-size: 10px; font-variant-numeric: tabular-nums; }
  .more { padding: 8px 0 2px; }
  .ck { width: 22px; height: 22px; border-radius: 50%; border: 1px solid var(--grey-dim); display: grid; place-items: center; font-size: 11px; animation: pop .3s cubic-bezier(.2, .8, .2, 1); }
  .open { background: none; border: none; color: var(--white); font: 10px var(--mono); letter-spacing: .12em; text-transform: uppercase; text-decoration: underline; text-underline-offset: 3px; padding: 4px 0; }
  .opt { display: flex; justify-content: space-between; align-items: center; gap: 12px; font-size: 13px; color: var(--grey); flex: none; }
  .path { font: 11px var(--mono); color: var(--white); min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .bar { height: 6px; border-radius: 99px; background: var(--surface-raised); overflow: hidden; position: relative; display: block; }
  .bar.sm { height: 3px; }
  .bar i { position: absolute; inset: 0 auto 0 0; background: var(--white); border-radius: inherit; transition: width .4s linear; }
  .bar i.run { background: linear-gradient(90deg, #fff 0 35%, #9a9a9a 50%, #fff 65% 100%); background-size: 220px 100%; animation: shimmer 1.4s linear infinite; }
  .drain { height: 2px; background: var(--line); border-radius: 2px; overflow: hidden; flex: none; }
  .drain i { display: block; height: 100%; background: var(--red); transition: width 1s linear; }
  .btnrow { display: flex; justify-content: flex-end; align-items: center; gap: 8px; flex: none; }
  .btnrow .small { margin-right: auto; font-size: 10px; }
  .err { margin: 0; color: var(--red); font-size: 12px; }
  @keyframes shimmer { from { background-position: 220px 0; } to { background-position: -220px 0; } }
  @keyframes pop { from { opacity: 0; transform: scale(.96); } }
  @media (prefers-reduced-motion: reduce) { .bar i.run, :global(.hcard), .ck { animation: none; } }
</style>
