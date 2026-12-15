// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { cleanup, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, expect, it, vi } from 'vitest';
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
