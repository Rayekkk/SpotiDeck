// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
//
// Panel changes I accepted (2026-12-03): About with the shared updater, queue in context, 10 s seek,
// player setup from the main page, the sign-in QR kept, focus on return, Try again during Spotify's rate limit.
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { App } from '../src/App';
import { ClientError } from '../src/client';
import { Action, Group } from '../preview/platform';
import { UpdateController } from '@rayek/deckykit/frontend/about';
import { previewClient, tracks } from '../preview/fixtures';
import { version } from '../plugin.json';

const { encode } = vi.hoisted(() => ({ encode: vi.fn().mockResolvedValue('data:image/png;base64,cHJldmlldw==') }));
vi.mock('qrcode', () => ({ default: { toDataURL: encode } }));
const sessions: UpdateController[] = [];
afterEach(() => { cleanup(); vi.useRealTimers(); sessions.splice(0).forEach(updates => updates.dispose()); });
const updater = (client: ReturnType<typeof previewClient>) => {
  const updates = new UpdateController({ check: client.updatesCheck, download: client.updatesDownload, channels: true });
  sessions.push(updates);
  return updates;
};
const button = (name: string | RegExp) => screen.getByRole('button', { name });

describe('About', () => {
  it('opens from Settings with the shared page, checks for updates and returns to its row', async () => {
    const client = previewClient();
    client.updatesCheck = vi.fn(client.updatesCheck);
    render(<App client={client} updates={updater(client)}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'More' }));
    await userEvent.click(button('Settings'));
    expect(screen.queryByText(/Installed version/)).toBeNull();  // the updater lives on About now
    await userEvent.click(button('About'));
    expect(screen.getByText(`Version ${version}`)).toBeTruthy();
    expect(screen.getByText(/Rayek · GPL-3.0-or-later · github.com\/Rayekkk\/SpotiDeck/)).toBeTruthy();
    expect(screen.getByText("Rayek's store")).toBeTruthy();
    expect(client.updatesCheck).toHaveBeenCalledOnce();  // the main page's own check
    expect(await screen.findByText('No public release yet')).toBeTruthy();  // its result is the status row
    await userEvent.click(button('Check for updates'));
    expect(client.updatesCheck).toHaveBeenCalledTimes(2);
    expect(await screen.findByText('No public release yet')).toBeTruthy();
    await userEvent.keyboard('{Escape}');
    expect(document.activeElement).toBe(button('About'));
  });

  it('keeps Updates under a failed first read, so a broken plugin can be updated', async () => {
    const client = previewClient();
    client.snapshot = vi.fn().mockRejectedValue(new Error('SpotiDeck could not initialize.'));
    render(<App client={client} updates={updater(client)}/>);
    expect(await screen.findByRole('button', { name: 'Check for updates' })).toBeTruthy();
    expect(button('Try again')).toBeTruthy();
  });
});

describe('Queue', () => {
  const openQueue = async () => {
    await userEvent.click(await screen.findByRole('button', { name: 'More' }));
    await userEvent.click(button('Queue'));
  };

  it('plays a song from Next up inside the playlist playing now', async () => {
    const client = previewClient();
    await client.command('play', { uri: tracks[0].uri, contextUri: 'spotify:playlist:0000000000000000000001', position: 0 });
    client.command = vi.fn(client.command);
    render(<App client={client}/>);
    await openQueue();
    await userEvent.click(await screen.findByRole('button', { name: `Play ${tracks[2].title}` }));
    expect(client.command).toHaveBeenCalledExactlyOnceWith('play', { uri: tracks[2].uri, contextUri: 'spotify:playlist:0000000000000000000001' });
  });

  it('plays a song queued by hand on its own when it is not in that playlist', async () => {
    const client = previewClient();
    await client.command('play', { uri: tracks[0].uri, contextUri: 'spotify:album:0000000000000000000001', position: 0 });
    const play = client.command;
    client.command = vi.fn(async (name: string, value?: unknown) => {
      if ((value as { contextUri?: string } | undefined)?.contextUri) throw new Error('Not in this album.');
      return play(name, value);
    });
    render(<App client={client}/>);
    await openQueue();
    await userEvent.click(await screen.findByRole('button', { name: `Play ${tracks[2].title}` }));
    await waitFor(() => expect(client.command).toHaveBeenLastCalledWith('play', { uri: tracks[2].uri }));
    expect(screen.queryByRole('alert')).toBeNull();
  });

  it('does not play a queued song again when Spotify limits requests', async () => {
    const client = previewClient();
    await client.command('play', { uri: tracks[0].uri, contextUri: 'spotify:album:0000000000000000000001', position: 0 });
    const play = client.command;
    client.command = vi.fn(async (name: string, value?: unknown) => {
      if ((value as { contextUri?: string } | undefined)?.contextUri) throw new ClientError('Spotify is limiting requests.', 'rate_limit', 5);
      return play(name, value);
    });
    render(<App client={client}/>);
    await openQueue();
    await userEvent.click(await screen.findByRole('button', { name: `Play ${tracks[2].title}` }));
    await waitFor(() => expect(screen.getByText('Spotify is limiting requests.')).toBeTruthy());
    expect(client.command).toHaveBeenCalledOnce();
  });
});

it('moves the track position 10 seconds per D-pad press', async () => {
  const client = previewClient();
  await client.command('pause');
  client.command = vi.fn(client.command);
  render(<App client={client}/>);
  const position = await screen.findByLabelText('Track position') as HTMLInputElement;
  const start = Number(position.value);
  fireEvent.keyDown(position, { key: 'ArrowRight' });
  await waitFor(() => expect(client.command).toHaveBeenCalledWith('seek', start + 10000));
});

describe('Player setup from the main page', () => {
  it('offers it while this handheld has no player and focuses the player section', async () => {
    const client = previewClient();
    await client.player('stop');
    const state = await client.snapshot();
    client.snapshot = async () => ({ ...state, player: { ...state.player, installed: false } });
    render(<App client={client}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Set up this handheld as a player' }));
    expect(document.activeElement).toBe(button('Use Soloist'));
    expect(button('Install player from Spotify')).toBeTruthy();
  });

  it('is not shown once a player is ready', async () => {
    render(<App client={previewClient()}/>);
    await screen.findByRole('button', { name: 'Playlists' });
    expect(screen.queryByRole('button', { name: 'Set up this handheld as a player' })).toBeNull();
  });
});

it('keeps the paste-from-phone QR after leaving Settings while the page is open', async () => {
  const client = previewClient(false);
  render(<App client={client}/>);
  await userEvent.click(await screen.findByRole('button', { name: 'Connect Spotify' }));
  await userEvent.click(button('Paste the Client ID from your phone'));
  expect(await screen.findByAltText('Scan with your phone to paste your keys')).toBeTruthy();
  await userEvent.keyboard('{Escape}');
  await userEvent.click(await screen.findByRole('button', { name: 'Connect Spotify' }));
  expect(await screen.findByAltText('Scan with your phone to paste your keys')).toBeTruthy();
  expect(encode).toHaveBeenLastCalledWith(expect.stringMatching(/^http:\/\/192\.168\.100\.200:65535\/.+#.+$/), expect.any(Object));
});

describe('Focus on return', () => {
  it('goes back to Current track options, the row that opened the options', async () => {
    render(<App client={previewClient()}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'More' }));
    await userEvent.click(button('Current track options'));
    await userEvent.click(await screen.findByRole('button', { name: 'Go back' }));
    expect(document.activeElement).toBe(await screen.findByRole('button', { name: 'Current track options' }));
  });

  it("falls back to the page's own control when the one it left is gone", () => {
    // E.g. Connect Spotify after signing in: the main page shows the player instead.
    render(<Group focusTarget="Connect Spotify"><Action label="Playlists" onClick={() => {}}>Playlists</Action>
      <Action label="Pause" preferredFocus onClick={() => {}}>Pause</Action></Group>);
    expect(document.activeElement).toBe(button('Pause'));
  });
});

it('writes counts in the singular for one item', async () => {
  const { library } = await import('../src/texts');
  expect(library.count(1, 'playlist')).toBe('1 song');
  expect(library.count(2, 'artist')).toBe('2 releases');
});
