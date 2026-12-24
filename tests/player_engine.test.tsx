// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { cleanup, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { App } from '../src/App';
import { previewClient } from '../preview/fixtures';

afterEach(cleanup);

it('starts the handheld only on request and keeps remote Play separate', async () => {
  const client = previewClient();
  await client.player('stop');
  await client.command('pause');
  client.player = vi.fn(client.player);
  client.command = vi.fn(client.command);
  render(<App client={client}/>);
  await screen.findByRole('button', {name: 'Start player on this handheld'});
  expect(client.player).not.toHaveBeenCalled();
  await userEvent.click(screen.getByRole('button', {name: 'Play'}));
  expect(client.command).toHaveBeenCalledWith('resume', undefined);
  expect(client.player).not.toHaveBeenCalled();
  await userEvent.click(screen.getByRole('button', {name: 'Start player on this handheld'}));
  expect(client.player).toHaveBeenCalledExactlyOnceWith('start');
  expect(screen.queryByRole('button', {name: 'Start player on this handheld'})).toBeNull();
});

it('switches engine setup without exposing or replacing the saved Soloist key', async () => {
  const client = previewClient();
  client.player = vi.fn(client.player);
  render(<App client={client}/>);
  await userEvent.click(await screen.findByRole('button', {name: 'More'}));
  await userEvent.click(await screen.findByRole('button', {name: 'Settings'}));
  expect(screen.getByLabelText('Soloist API key')).toBeTruthy();
  await userEvent.click(screen.getByRole('button', {name: 'Use Spotify (Flatpak)'}));
  expect(client.player).toHaveBeenCalledWith('engine', 'flatpak');
  expect(await screen.findByRole('button', {name: 'Open Spotify app'})).toBeTruthy();
  expect(screen.queryByLabelText('Soloist API key')).toBeNull();
  expect(screen.getByText(/Manage downloads and audio quality/)).toBeTruthy();
  await userEvent.click(screen.getByRole('button', {name: 'Open Spotify app'}));
  expect(client.player).toHaveBeenCalledWith('open');
  // Spotify runs: switching closes it, so the panel asks first (owner's decision, UI.md §6).
  await userEvent.click(screen.getByRole('button', {name: 'Use Soloist'}));
  expect(screen.getByRole('alert').textContent).toContain('Switching to Soloist closes the Spotify app and stops its music.');
  expect(client.player).not.toHaveBeenCalledWith('engine', 'soloist');
  await userEvent.click(screen.getByRole('button', {name: 'Cancel'}));
  expect(screen.queryByRole('button', {name: 'Close Spotify and switch'})).toBeNull();
  await userEvent.click(screen.getByRole('button', {name: 'Use Soloist'}));
  await userEvent.click(screen.getByRole('button', {name: 'Close Spotify and switch'}));
  expect(client.player).toHaveBeenCalledWith('engine', 'soloist');
  expect(await screen.findByLabelText('Soloist API key')).toBeTruthy();
  expect(client.player).not.toHaveBeenCalledWith('key', expect.anything());
});

it('switches from a stopped Spotify app at once', async () => {
  const client = previewClient();
  await client.player('engine', 'flatpak');
  await client.player('stop');
  client.player = vi.fn(client.player);
  render(<App client={client}/>);
  await userEvent.click(await screen.findByRole('button', {name: 'More'}));
  await userEvent.click(await screen.findByRole('button', {name: 'Settings'}));
  await userEvent.click(screen.getByRole('button', {name: 'Use Soloist'}));
  expect(client.player).toHaveBeenCalledWith('engine', 'soloist');
  expect(screen.queryByRole('button', {name: 'Close Spotify and switch'})).toBeNull();
});

describe('Stop on the main page', () => {
  const stop = () => screen.findByRole('button', {name: 'Stop player'});
  const start = () => screen.findByRole('button', {name: 'Start player on this handheld'});
  /** A client whose player stops only when the test says so. */
  const slowStop = () => {
    const client = previewClient();
    const player = client.player;
    let finish = () => {};
    client.player = vi.fn(async (action, value) => {
      if (action === 'stop') await new Promise<void>(resolve => { finish = resolve; });
      return player(action, value);
    });
    return {client, finish: () => finish()};
  };

  it.each(['soloist', 'flatpak'])('stops the running %s player, then Start takes its place and the focus', async engine => {
    const client = previewClient();
    await client.player('engine', engine);
    client.player = vi.fn(client.player);
    render(<App client={client}/>);
    const button = await stop();
    expect([...button.parentElement!.children].map(e => e.getAttribute('aria-label'))).toEqual(['Previous track', 'Pause', 'Next track', 'Stop player']);
    await userEvent.click(button);
    expect(client.player).toHaveBeenCalledExactlyOnceWith('stop');
    expect(document.activeElement).toBe(await start());
    expect(screen.queryByRole('button', {name: 'Stop player'})).toBeNull();
  });

  it('works while Spotify does not answer and waits while busy', async () => {
    const {client, finish} = slowStop();
    const state = await client.snapshot();
    client.snapshot = async () => ({...state, playback: null, playbackError: 'Spotify does not answer.'});
    render(<App client={client}/>);
    const button = await stop() as HTMLButtonElement;
    expect((screen.getByRole('button', {name: 'Play'}) as HTMLButtonElement).disabled).toBe(true);
    expect(button.disabled).toBe(false);
    await userEvent.click(button);
    expect(button.disabled).toBe(true);
    finish();
    await start();
  });

  it('leaves the focus on a control chosen while the player was stopping', async () => {
    const {client, finish} = slowStop();
    render(<App client={client}/>);
    await userEvent.click(await stop());
    const search = screen.getByRole('button', {name: 'Search'});
    search.focus();
    finish();
    await start();
    expect(document.activeElement).toBe(search);
  });

  it('keeps the focus when the player ends by itself, also after a failed stop', async () => {
    const client = previewClient();
    const player = client.player;
    client.player = vi.fn().mockRejectedValue(new Error('Could not stop.'));
    const {rerender} = render(<App client={client}/>);
    await userEvent.click(await stop());
    await screen.findByText('Could not stop.');
    const search = screen.getByRole('button', {name: 'Search'});
    search.focus();
    await player('stop');
    rerender(<App client={client} visible={false}/>);
    rerender(<App client={client}/>);
    await start();
    expect(document.activeElement).toBe(search);
  });

  it('is not shown and takes no focus when the page opens with the player off', async () => {
    const client = previewClient();
    await client.player('stop');
    render(<App client={client}/>);
    const button = await start();
    expect(screen.queryByRole('button', {name: 'Stop player'})).toBeNull();
    expect(document.activeElement).not.toBe(button);
  });
});
