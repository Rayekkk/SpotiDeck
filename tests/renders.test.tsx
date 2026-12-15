// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { afterEach, expect, it, vi } from 'vitest';
import { Profiler, createElement } from 'react';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { App } from '../src/App';
import { previewClient } from '../preview/fixtures';
import type { ActionProps } from '../src/control-types';
import type { Snapshot } from '../src/types';

// Counts how often list rows render: every media row is an Action labelled "Open …" or "Play …".
const rows = vi.hoisted(() => ({ renders: 0 }));
vi.mock('../preview/platform', async importOriginal => {
  const actual = await importOriginal<typeof import('../preview/platform')>();
  return { ...actual, Action: (props: ActionProps) => {
    if (/^(Open|Play) /.test(props.label)) rows.renders++;
    return createElement(actual.Action, props);
  } };
});
afterEach(() => { cleanup(); vi.useRealTimers(); });
const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });

it('does not redraw an open list while a track plays and the local player polls every second', async () => {
  vi.useFakeTimers();
  const client = previewClient();
  const base = await client.snapshot();
  base.player = { ...base.player, wsConnected: true, active: true };
  // Each read reports the track a second further on, as the backend does while playing.
  client.snapshot = vi.fn(async (): Promise<Snapshot> => ({
    ...structuredClone(base), playback: { ...structuredClone(base.playback!), progress: base.playback!.progress + 1000, updatedAt: Date.now() },
  }));
  render(<App client={client}/>);
  await advance(0);
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Playlists' })); });
  await advance(0);
  expect(screen.getByRole('button', { name: 'Open Night Drive' })).toBeTruthy();
  rows.renders = 0;
  const reads = vi.mocked(client.snapshot).mock.calls.length;
  for (let second = 0; second < 5; second++) await advance(1000);
  expect(vi.mocked(client.snapshot).mock.calls.length - reads).toBe(5);
  expect(rows.renders).toBe(0);
});

it('does not render the panel again when a status read brings no change', async () => {
  vi.useFakeTimers();
  const client = previewClient();
  const base = await client.snapshot();
  base.refreshing = true;  // keeps the one-second poll
  base.playback!.playing = false;
  client.snapshot = vi.fn(async () => structuredClone(base));
  let commits = 0;
  render(<Profiler id="panel" onRender={() => { commits++; }}><App client={client}/></Profiler>);
  await advance(0);
  commits = 0;
  for (let second = 0; second < 5; second++) await advance(1000);
  expect(vi.mocked(client.snapshot).mock.calls.length).toBe(6);
  expect(commits).toBe(0);
});

it('reads every 5 s while music is paused on this handheld', async () => {
  vi.useFakeTimers();
  const client = previewClient();
  const base = await client.snapshot();
  base.player = { ...base.player, wsConnected: true, active: true };
  base.playback = { ...base.playback!, playing: false };
  client.snapshot = vi.fn(async (): Promise<Snapshot> => structuredClone(base));
  render(<App client={client}/>);
  await advance(0);
  const reads = vi.mocked(client.snapshot).mock.calls.length;
  await advance(4900);
  expect(vi.mocked(client.snapshot).mock.calls.length - reads).toBe(0);
  await advance(100);
  expect(vi.mocked(client.snapshot).mock.calls.length - reads).toBe(1);
});
