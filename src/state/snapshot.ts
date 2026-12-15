// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useEffect, useRef, useState } from 'react';
import { balanceVolumes } from '../audio';
import { errorText } from '@rayek/deckykit/frontend/result';
import { common } from '../texts';
import type { AudioState, Client, Snapshot } from '../types';
import { useStable } from './hooks';

// A task answers with the new state when it changed something; that state replaces a second status read.
export type Run = (task: () => Promise<Snapshot | void>, done?: () => void) => Promise<void>;

/** The message of a failed call, also when Decky rejects with a plain string. */
export const failureText = (failure: unknown) => errorText(failure, common.failed);
const refusedState = (failure: unknown) => (failure as { state?: Snapshot } | null)?.state;  // ClientError's
const retryMilliseconds = (seconds: unknown) =>
  typeof seconds === 'number' && Number.isFinite(seconds) ? Math.max(0, seconds * 1000) : 0;

/** `next` with every part equal to `old` replaced by old's object: unchanged data keeps its identity. */
export function reuse<T>(old: T, next: T): T {
  if (Object.is(old, next) || !old || !next || typeof old !== 'object' || typeof next !== 'object') return next;
  if (Array.isArray(old) !== Array.isArray(next)) return next;
  const before = old as Record<string, unknown>;
  const after = next as Record<string, unknown>;
  const keys = Object.keys(after);
  let same = keys.length === Object.keys(before).length;
  const merged: Record<string, unknown> = Array.isArray(next) ? ([] as unknown as Record<string, unknown>) : {};
  for (const key of keys) {
    merged[key] = reuse(before[key], after[key]);
    if (merged[key] !== before[key] || !(key in before)) same = false;
  }
  return same ? old : (merged as T);
}

/** The backend state shown by the panel: reads, polling, retry limits, and the changes that answer with a state. */
export function useSnapshot(client: Client, visible: boolean) {
  const [snapshot, setSnapshot] = useState<Snapshot | null>(null);
  const [snapshotError, setSnapshotError] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // When a failed first read may be tried again (Spotify's rate limit); 0 at once.
  const [retryUntil, setRetryUntil] = useState(0);
  const shown = useRef<Snapshot | null>(null);
  const failed = useRef(false);
  const mounted = useRef(true);
  const operation = useRef(false);
  const sliderOperations = useRef(0);
  const revision = useRef(0);
  const read = useRef<Promise<void> | null>(null);
  const pollDelay = useRef(15000);
  const retryAt = useRef(0);
  const schedulePoll = useRef<(() => void) | null>(null);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; revision.current++; };
  }, []);

  // A read that changed nothing renders nothing; a change keeps the identity of the parts it did not touch.
  function put(update: (old: Snapshot | null) => Snapshot | null) {
    const next = reuse(shown.current, update(shown.current));
    if (next === shown.current) return;
    shown.current = next;
    setSnapshot(next);
  }
  function apply(next: Snapshot) {
    // Pending and failed reads cannot erase known, acknowledged playback.
    put(old => next.connected && !next.deviceSelection?.pending && (next.playbackPending || next.playbackError) && !next.playback
      ? { ...next, playback: old?.playback ?? null } : next);
    if (failed.current) { failed.current = false; setSnapshotError(null); setRetryUntil(0); }
    // Provider backoff is enforced by the backend; local playback events remain available.
    const cooldown = (next.player.wsConnected && next.player.active) || next.player.selecting || next.deviceSelection?.pending
      ? 0 : retryMilliseconds(next.retryAfter);
    retryAt.current = Date.now() + cooldown;
    const local = next.player.wsConnected && next.player.active;
    // Paused on this handheld nothing moves, so 1 s reads are for playing music only.
    pollDelay.current = cooldown ? Math.max(1000, cooldown)
      : next.refreshing || next.playbackPending || (local && next.playback?.playing) || next.player.recovering
        || next.player.selecting || next.deviceSelection?.pending ? 1000
        : next.connecting || next.pasting ? 2000 : local ? 5000 : 15000;
  }
  // The state a change answered with, or a status read when it brought none (no read runs while sliders move).
  function settleWith(next: Snapshot | void) {
    if (!next || operation.current || sliderOperations.current || !mounted.current) return void refresh();
    apply(next);
    schedulePoll.current?.();
  }
  async function refresh() {
    if (operation.current || sliderOperations.current || !mounted.current) return;
    if (read.current) return read.current;
    if (Date.now() < retryAt.current) { schedulePoll.current?.(); return; }
    const rev = revision.current;
    const request = (async () => {
      try {
        const next = await client.snapshot();
        if (mounted.current && rev === revision.current) apply(next);
      } catch (failure) {
        if (mounted.current && rev === revision.current) {
          failed.current = true;
          setSnapshotError(failureText(failure));
          const details = failure as { code?: unknown; retryAfter?: unknown } | null;
          const cooldown = retryMilliseconds(details?.retryAfter);
          retryAt.current = Date.now() + cooldown;
          setRetryUntil(cooldown ? retryAt.current : 0);
          pollDelay.current = cooldown ? Math.max(1000, cooldown) : details?.code === 'startup' ? 1000 : 15000;
        }
      }
    })();
    read.current = request;
    try {
      await request;
    } finally {
      if (read.current === request) { read.current = null; schedulePoll.current?.(); }
    }
  }
  useEffect(() => {
    if (!visible) return;
    let timer: ReturnType<typeof setTimeout>;
    const schedule = () => {
      clearTimeout(timer);
      const remaining = retryAt.current - Date.now();
      timer = setTimeout(() => void refresh(), remaining > 0 ? Math.max(1000, remaining) : pollDelay.current);
    };
    schedulePoll.current = schedule;
    void refresh();
    return () => {
      if (schedulePoll.current === schedule) schedulePoll.current = null;
      clearTimeout(timer);
    };
  }, [client, visible]);

  const run: Run = async (task, done) => {
    if (operation.current) return;
    operation.current = true;
    setBusy(true);
    setError(null);
    // Detach pre-command reads: neither their result nor their latency may hold up controls.
    revision.current++;
    read.current = null;
    let next: Snapshot | void = undefined;
    try {
      next = await task();
      if (mounted.current) done?.();
    } catch (failure) {
      if (mounted.current) setError(failureText(failure));
      next = refusedState(failure);  // a refusal shows the real state beside it
    } finally {
      revision.current++;
      operation.current = false;
      if (mounted.current) { setBusy(false); settleWith(next); }
    }
  };
  // Sliders retain navigation and coalesce their own changes while an RPC is in flight.
  // Their acknowledgement updates known values before any slower playback read.
  const adjust = async (task: () => Promise<Snapshot>, acknowledge: (old: Snapshot) => Snapshot) => {
    sliderOperations.current++;
    revision.current++;
    read.current = null;
    setError(null);
    let next: Snapshot | void = undefined;
    try {
      next = await task();
      if (mounted.current) put(old => (old ? acknowledge(old) : old));
    } catch (failure) {
      if (mounted.current) setError(failureText(failure));
      next = refusedState(failure);
    } finally {
      sliderOperations.current--;
      revision.current++;
      if (mounted.current) settleWith(next);
    }
  };
  const playback = snapshot?.playback ?? null;
  const adjustMusic = (name: 'seek' | 'volume', value: number) => adjust(() => client.command(name, value), old => {
    if (!old.playback || old.playback.device?.id !== playback?.device?.id
      || (name === 'seek' && old.playback.track?.uri !== playback?.track?.uri)) return old;
    const nextPlayback = name === 'seek'
      ? { ...old.playback, progress: value, updatedAt: Date.now() }
      : { ...old.playback, device: old.playback.device ? { ...old.playback.device, volume: value } : null };
    return { ...old, playback: nextPlayback };
  });
  const adjustAudio = (action: 'other' | 'balance', value: number) => adjust(() => client.audio(action, value), old => ({
    ...old,
    audio: {
      ...old.audio,
      error: null,
      ...(action === 'other' ? { otherVolume: value } : { balance: value, otherVolume: balanceVolumes(value).other }),
    },
    playback: action === 'balance' && old.playback?.device && old.playback.device.id === playback?.device?.id
      ? { ...old.playback, device: { ...old.playback.device, volume: balanceVolumes(value).spotify } }
      : old.playback,
  }));
  const setAudioMode = (mode: AudioState['mode']) => void run(() => client.audio('mode', mode));

  return {
    snapshot,
    snapshotError,
    retryUntil,
    error,
    setError,
    busy,
    refresh: useStable(refresh),
    run: useStable(run),
    adjustMusic: useStable(adjustMusic),
    adjustAudio: useStable(adjustAudio),
    setAudioMode: useStable(setAudioMode),
  };
}
