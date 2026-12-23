// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { App } from '../src/App';
import { episodes, playlists, previewClient, tracks } from '../preview/fixtures';
import type { Media, Page, Snapshot } from '../src/types';

afterEach(() => { cleanup(); vi.useRealTimers(); });

async function withState(change: (state: Snapshot) => void) {
  const client = previewClient();
  const state = await client.snapshot();
  change(state);
  client.snapshot = vi.fn().mockResolvedValue(state);
  return client;
}
const press = async (...names: string[]) => {
  for (const name of names) await userEvent.click(await screen.findByRole('button', { name }));
};

describe('Sign out', () => {
  it('says what it removes and can be cancelled', async () => {
    const client = previewClient();
    client.disconnect = vi.fn(client.disconnect);
    render(<App client={client}/>);
    await press('More', 'Settings');
    expect(screen.queryByText(/This also removes your player key/)).toBeNull();
    await press('Sign out');
    expect(screen.getByText(/player key, its pairing, pinned collections and recent searches/)).toBeTruthy();
    await press('Cancel');
    expect(screen.queryByText(/This also removes your player key/)).toBeNull();
    expect(client.disconnect).not.toHaveBeenCalled();
    await press('Sign out', 'Confirm sign out');
    expect(client.disconnect).toHaveBeenCalledOnce();
  });
});

describe('Leaving a page before its change is answered', () => {
  /** The answer to `call` waits until the returned function is called. */
  const held = <T,>(call: () => Promise<T>) => {
    let answer = () => {};
    const wait = new Promise<void>(resolve => { answer = resolve; });
    return { call: vi.fn(async () => { await wait; return call(); }), answer: () => act(async () => { answer(); }) };
  };

  it('does not let a running sign-out look cancelled', async () => {
    const client = previewClient();
    client.disconnect = vi.fn(() => new Promise<Snapshot>(() => {}));
    render(<App client={client}/>);
    await press('More', 'Settings', 'Sign out', 'Confirm sign out');
    expect((screen.getByRole('button', { name: 'Cancel' }) as HTMLButtonElement).disabled).toBe(true);
  });

  it('loads the shown list again after an unpin, and no other list', async () => {
    const client = previewClient();
    await client.pin('add', playlists[0]);
    const unpin = held(() => previewClient().snapshot());
    client.pin = unpin.call;
    const library = client.library = vi.fn(client.library.bind(client));
    render(<App client={client}/>);
    await press('More', 'Your library', 'Pinned collections', 'Options for Night Drive', 'Unpin collection', 'Go back');
    await screen.findByRole('button', { name: 'Open Night Drive' });
    expect(library).toHaveBeenCalledTimes(1);
    await unpin.answer();
    await waitFor(() => expect(library).toHaveBeenCalledTimes(2));
    cleanup();

    const other = previewClient();
    const pin = held(() => previewClient().snapshot());
    other.pin = pin.call;
    const playlistsRead = other.library = vi.fn(other.library.bind(other));
    render(<App client={other}/>);
    await press('Playlists', 'Options for Night Drive', 'Pin collection', 'Go back');
    await pin.answer();
    await screen.findByRole('button', { name: 'Open Night Drive' });
    expect(playlistsRead).toHaveBeenCalledTimes(1);
  });

  it('starts a list again from its first page when loading it after the change failed', async () => {
    const client = previewClient();
    const removal = held(() => previewClient().snapshot());
    client.command = removal.call;
    client.libraryState = async uris => ({ states: Object.fromEntries(uris.map(uri => [uri, true])) });
    let songs = tracks.slice(0, 4);
    const read = vi.fn(async (_kind: unknown, offset: number | string = 0): Promise<Page> => {
      const start = Number(offset);
      return { items: structuredClone(songs.slice(start, start + 2)), total: songs.length, next: start + 2 < songs.length ? start + 2 : null };
    });
    client.library = read;
    render(<App client={client}/>);
    await press('More', 'Your library', 'Liked Songs', `Options for ${tracks[0].title}`, 'Remove from Liked Songs', 'Go back');
    await screen.findByRole('button', { name: `Play ${tracks[0].title}` });
    songs = tracks.slice(1, 4);
    read.mockRejectedValueOnce(new Error('offline'));
    await removal.answer();
    await press('Try again');
    await screen.findByRole('button', { name: `Play ${tracks[1].title}` });
    expect(read.mock.calls.map(call => call[1] ?? 0)).toEqual([0, 0, 0]);
    expect(screen.queryByRole('button', { name: `Play ${tracks[0].title}` })).toBeNull();
    expect(screen.getByRole('button', { name: `Play ${tracks[2].title}` })).toBeTruthy();
  });

  it('loads a playlist again after a removal and stays on it', async () => {
    const client = previewClient();
    const removal = held(async () => (await previewClient().snapshot()) as never);
    client.playlist = removal.call as never;
    const read = client.tracks = vi.fn(client.tracks.bind(client));
    render(<App client={client}/>);
    await press('Playlists', 'Open Night Drive', 'Options for Silver Horizon', 'Remove from playlist', 'Confirm remove from playlist', 'Go back');
    await screen.findByRole('button', { name: 'Play Silver Horizon' });
    expect(read).toHaveBeenCalledTimes(1);
    await removal.answer();
    await waitFor(() => expect(read).toHaveBeenCalledTimes(2));
    expect(await screen.findByRole('button', { name: 'Play Silver Horizon' })).toBeTruthy();
  });
});

describe('Other audio without an account', () => {
  const signedOut = (change: Partial<Snapshot['audio']>) => withState(state => {
    state.connected = false;
    state.playback = null;
    Object.assign(state.audio, change);
  });

  it('can be made louder while it is lowered, and the slider stays until the page closes', async () => {
    vi.useFakeTimers();
    const client = await signedOut({ otherVolume: 30 });
    const state = await client.snapshot();
    client.audio = vi.fn(async (_action, value) => ({ ...state, audio: { ...state.audio, otherVolume: Number(value) } }));
    render(<App client={client}/>);
    await act(async () => {});
    fireEvent.change(screen.getByRole('slider', { name: 'Other audio' }), { target: { value: '100' } });
    await act(async () => { await vi.advanceTimersByTimeAsync(350); });
    expect(client.audio).toHaveBeenCalledExactlyOnceWith('other', 100);
    expect((screen.getByRole('slider', { name: 'Other audio' }) as HTMLInputElement).value).toBe('100');
  });

  it('is not shown when there is nothing to undo', async () => {
    for (const change of [{ otherVolume: 100 }, { otherVolume: 30, supported: false }, { otherVolume: 30, mode: 'balance' as const }]) {
      render(<App client={await signedOut(change)}/>);
      await screen.findByRole('button', { name: 'Connect Spotify' });
      expect(screen.queryByRole('slider')).toBeNull();
      cleanup();
    }
  });
});

describe('The player on this handheld, on the main page', () => {
  const stopped = 'The local player stopped. Check your key and update the player in Settings.';
  const late = 'The local player is still connecting. Check your internet connection, or stop the player in Settings and start it again.';
  const notes = [stopped, late, 'Reconnecting the local player…', /Select “SpotiDeck” in the Spotify app once to pair/, /choose this computer in Spotify/];

  it.each<[string, Partial<Snapshot['player']>, string | RegExp | null]>([
    ['why it stopped', { running: false, error: stopped, selectionError: late }, stopped],
    ['only that it reconnects', { running: false, error: stopped, recovering: true }, notes[2]],
    ['how to pair it', { running: true, paired: false, selectionError: late }, notes[3]],
    ['how to link the Spotify app', { engine: 'flatpak', running: true, paired: false }, notes[4]],
    ['that it did not connect', { running: true, paired: true, selectionError: late }, late],
    ['nothing once it is connected', { running: true, paired: true, active: true, selectionError: late }, null],
    ['nothing more about an expired build', { running: false, error: stopped, buildExpiring: true, buildExpired: true }, null],
  ])('says %s', async (_what, player, said) => {
    render(<App client={await withState(state => Object.assign(state.player, player))}/>);
    await screen.findByRole('button', { name: 'More' });
    for (const note of notes) expect(!!screen.queryByText(note), String(note)).toBe(note === said);
  });
});

describe('Up next of a playlist Spotify does not list', () => {
  it('plays a song inside the playlist, so the rest of it stays next', async () => {
    const followed = { ...playlists[1], editable: false };
    const client = await withState(state => { state.playback!.contextUri = followed.uri; });
    client.queue = vi.fn().mockResolvedValue([tracks[3]]);
    client.library = vi.fn().mockResolvedValue({ items: [followed], next: null, total: 1 });
    const command = vi.spyOn(client, 'command');
    render(<App client={client}/>);
    await press('Playlists', `Open ${followed.title}`, `Play ${tracks[3].title}`);
    expect(command).toHaveBeenCalledExactlyOnceWith('play', { uri: tracks[3].uri, contextUri: followed.uri });
  });
});

describe('X in Your library', () => {
  it.each([['Recently played', tracks[1]], ['Your top songs', tracks[1]], ['Liked Songs', tracks[1]], ['Saved episodes', episodes[1]]])(
    'adds an item of %s to the queue', async (list, item) => {
      const client = previewClient();
      const command = vi.spyOn(client, 'command');
      render(<App client={client}/>);
      await press('More', 'Your library', list);
      fireEvent.keyDown(await screen.findByRole('button', { name: `Play ${item.title}` }), { key: 'x' });
      await waitFor(() => expect(command).toHaveBeenCalledExactlyOnceWith('queue', item.uri));
      expect(await screen.findByText('Added to queue')).toBeTruthy();
    });
});

describe('Saving and pinning from a long list', () => {
  /** Two items a page. */
  const paged = (all: Media[]) => vi.fn(async (_: unknown, offset: number | string = 0): Promise<Page> => {
    const start = Number(offset);
    return { items: structuredClone(all.slice(start, start + 2)), total: all.length, next: start + 2 < all.length ? start + 2 : null };
  });

  it('keeps the loaded pages of a playlist and loads Liked Songs again', async () => {
    const client = previewClient();
    client.tracks = paged(tracks.slice(0, 4));
    const liked = paged(tracks.slice(0, 4));
    client.library = vi.fn((kind, offset) => kind === 'liked' ? liked(kind, offset) : previewClient().library(kind, offset));
    render(<App client={client}/>);
    const save = async () => {
      await press('Load more', 'Options for Low Tide', 'Save to Liked Songs');
      await screen.findByRole('button', { name: 'Remove from Liked Songs' });
      await press('Go back');
    };
    await press('Playlists', 'Open Night Drive');
    await save();
    expect(screen.getByRole('button', { name: 'Play Low Tide' })).toBeTruthy();
    expect(client.tracks).toHaveBeenCalledTimes(2);

    await press('Go back', 'Open Liked Songs', 'Load more', 'Options for Low Tide', 'Remove from Liked Songs');
    await screen.findByRole('button', { name: 'Save to Liked Songs' });
    await press('Go back');
    await screen.findByRole('button', { name: 'Play Silver Horizon' });
    expect(screen.queryByRole('button', { name: 'Play Low Tide' })).toBeNull();
    expect(liked).toHaveBeenCalledTimes(3);
  });

  it('keeps the loaded playlists when one is pinned', async () => {
    const client = previewClient();
    client.library = paged(playlists.slice(0, 4));
    render(<App client={client}/>);
    await press('Playlists', 'Load more', 'Options for Golden Hour', 'Pin collection');
    await screen.findByRole('button', { name: 'Unpin collection' });
    await press('Go back');
    expect(screen.getByRole('button', { name: 'Open Golden Hour' })).toBeTruthy();
    expect(client.library).toHaveBeenCalledTimes(2);
  });
});

describe('Music volume', () => {
  const said = 'This device does not allow volume control from here.';

  it('says why it cannot be moved and shows no made-up value', async () => {
    const client = await withState(state => { Object.assign(state.playback!.device!, { volume: null, supportsVolume: false }); });
    render(<App client={client}/>);
    expect(await screen.findByText(said)).toBeTruthy();
    expect(screen.getByText('—')).toBeTruthy();
    expect(screen.queryByText('50%')).toBeNull();
  });

  it('gives no reason while nothing is chosen or another action runs', async () => {
    render(<App client={await withState(state => { state.playback = null; })}/>);
    expect(await screen.findByText('—')).toBeTruthy();
    expect(screen.queryByText(said)).toBeNull();
    cleanup();
    const client = previewClient();
    client.command = vi.fn(() => new Promise<Snapshot>(() => {}));
    render(<App client={client}/>);
    await press('Pause');
    expect((screen.getByRole('slider', { name: 'Music volume' }) as HTMLInputElement).disabled).toBe(true);
    expect(screen.queryByText(said)).toBeNull();
  });
});
