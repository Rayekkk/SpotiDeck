import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { App } from '../src/App';
import { playlists, previewClient, tracks } from '../preview/fixtures';
import type { Snapshot } from '../src/types';

afterEach(() => { cleanup(); vi.useRealTimers(); });

async function withState(change: (state: Snapshot) => void) {
  const client = previewClient();
  const state = await client.snapshot();
  change(state);
  client.snapshot = vi.fn().mockResolvedValue(state);
  return client;
}

describe('Balance only on this handheld', () => {
  it('offers the device volume instead of the balance while Spotify plays elsewhere', async () => {
    const client = await withState(state => {
      state.audio.mode = 'balance';
      state.playback!.device = { id: 'speakers', name: 'Living room', type: 'Speaker', active: true, restricted: false, volume: 35, supportsVolume: true };
      delete state.playback!.source;
    });
    const command = vi.spyOn(client, 'command');
    const audio = vi.spyOn(client, 'audio');
    render(<App client={client}/>);
    expect(await screen.findByText('Balance works when Spotify plays on this handheld.')).toBeTruthy();
    expect(screen.queryByRole('slider', { name: 'Game / Spotify balance' })).toBeNull();
    expect(screen.queryByRole('slider', { name: 'Other audio' })).toBeNull();
    const music = screen.getByRole('slider', { name: 'Music volume' }) as HTMLInputElement;
    expect(music.value).toBe('35');
    fireEvent.change(music, { target: { value: '60' } });
    await waitFor(() => expect(command).toHaveBeenCalledWith('volume', 60));
    expect(audio).not.toHaveBeenCalled();
  });

  it('keeps the balance slider while Spotify plays on this handheld', async () => {
    const client = await withState(state => { state.audio.mode = 'balance'; });
    render(<App client={client}/>);
    expect(await screen.findByRole('slider', { name: 'Game / Spotify balance' })).toBeTruthy();
    expect(screen.queryByText('Balance works when Spotify plays on this handheld.')).toBeNull();
  });
});

describe('Playlists Spotify does not list', () => {
  const followed = { ...playlists[1], editable: false };

  async function open(client: ReturnType<typeof previewClient>) {
    client.library = vi.fn().mockResolvedValue({ items: [followed], next: null, total: 1 });
    render(<App client={client}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Playlists' }));
    await userEvent.click(await screen.findByRole('button', { name: `Open ${followed.title}` }));
    await screen.findByText('Spotify shows songs only for playlists you own or collaborate on.');
  }

  it('plays or shuffles the whole playlist and explains why no songs are listed', async () => {
    const client = previewClient();
    const command = vi.spyOn(client, 'command');
    const queue = vi.spyOn(client, 'queue');
    await open(client);
    expect(screen.queryByText('Up next')).toBeNull();
    expect(queue).not.toHaveBeenCalled();
    await userEvent.click(screen.getByRole('button', { name: `Shuffle ${followed.title}` }));
    await waitFor(() => expect(command).toHaveBeenCalledTimes(3));
    expect(command.mock.calls).toEqual([['play', { uri: followed.uri }], ['shuffle', true], ['next']]);
    await userEvent.click(screen.getByRole('button', { name: `Play ${followed.title}` }));
    await waitFor(() => expect(command).toHaveBeenLastCalledWith('play', { uri: followed.uri }));
  });

  it('shows what plays next while this playlist plays', async () => {
    const client = await withState(state => { state.playback!.contextUri = followed.uri; });
    client.queue = vi.fn().mockResolvedValue([tracks[3]]);
    await open(client);
    expect(await screen.findByText('Up next')).toBeTruthy();
    expect(await screen.findByRole('button', { name: `Play ${tracks[3].title}` })).toBeTruthy();
  });

  it('lists the songs of an own playlist as before', async () => {
    render(<App client={previewClient()}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Playlists' }));
    await userEvent.click(await screen.findByRole('button', { name: 'Open Night Drive' }));
    await screen.findByRole('button', { name: 'Play Silver Horizon' });
    expect(screen.queryByText('Spotify shows songs only for playlists you own or collaborate on.')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Shuffle Night Drive' })).toBeNull();
  });
});

describe('Soloist build expiry', () => {
  it('warns before the build expires and updates the player, saying it restarts', async () => {
    const client = await withState(state => Object.assign(state.player, { buildValidUntil: '2027-02-18', buildExpiring: true, buildExpired: false }));
    const player = vi.spyOn(client, 'player');
    render(<App client={client}/>);
    expect(await screen.findByText('This player build expires on Feb 18, 2027. Update it to keep listening on this handheld.')).toBeTruthy();
    expect(screen.getByText('The player stops for a moment and starts again.')).toBeTruthy();
    await userEvent.click(screen.getByRole('button', { name: 'Update player' }));
    await waitFor(() => expect(player).toHaveBeenCalledWith('update'));
  });

  it('says the build expired after the player stopped with its expiry code', async () => {
    const client = await withState(state => Object.assign(state.player, { running: false, buildValidUntil: null, buildExpiring: true, buildExpired: true }));
    render(<App client={client}/>);
    expect(await screen.findByText('This player build has expired. Update it to keep listening on this handheld.')).toBeTruthy();
    expect(screen.queryByText('The player stops for a moment and starts again.')).toBeNull();
  });

  it('shows no warning for a valid build or the Flatpak player', async () => {
    for (const change of [
      (state: Snapshot) => Object.assign(state.player, { buildValidUntil: '2027-02-18', buildExpiring: false }),
      (state: Snapshot) => Object.assign(state.player, { engine: 'flatpak', buildExpiring: true }),
    ]) {
      render(<App client={await withState(change)}/>);
      await screen.findByRole('button', { name: 'Pause' });
      expect(screen.queryByRole('button', { name: 'Update player' })).toBeNull();
      cleanup();
    }
  });

  it('shows the validity in player settings, where Update player also restarts a running player', async () => {
    const client = await withState(state => Object.assign(state.player, { buildValidUntil: '2027-02-18', buildExpiring: false }));
    const player = vi.spyOn(client, 'player');
    render(<App client={client}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'More' }));
    await userEvent.click(screen.getByRole('button', { name: 'Settings' }));
    expect(screen.getByText('Player build valid until Feb 18, 2027')).toBeTruthy();
    const update = screen.getByRole('button', { name: 'Update player from Spotify' }) as HTMLButtonElement;
    expect(update.disabled).toBe(false);
    await userEvent.click(update);
    await waitFor(() => expect(player).toHaveBeenCalledWith('update'));
  });
});
