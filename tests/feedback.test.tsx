// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { afterEach, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { App } from '../src/App';
import { previewClient } from '../preview/fixtures';

vi.mock('qrcode', () => ({ default: { toDataURL: vi.fn().mockResolvedValue('data:image/png;base64,cHJldmlldw==') } }));
afterEach(() => { cleanup(); vi.useRealTimers(); });
const click = (name: string) => act(async () => { fireEvent.click(screen.getByRole('button', { name })); });
const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
const enabled = (name: string) => !(screen.getByRole('button', { name }) as HTMLButtonElement).disabled;

it('keeps a failed action in view at the top like a success notice', async () => {
  const client = previewClient();
  client.command = vi.fn().mockRejectedValue(new Error('No active device.'));
  render(<App client={client}/>);
  await userEvent.click(await screen.findByRole('button', { name: 'Pause' }));
  const banner = await screen.findByRole('alert');
  expect(banner.textContent).toContain('No active device.');
  expect(getComputedStyle(banner).position).toBe('sticky');
});

it('shows the text of a refusal that is not an Error', async () => {
  const client = previewClient();
  client.command = vi.fn().mockRejectedValue('Spotify refused this request.');
  render(<App client={client}/>);
  await userEvent.click(await screen.findByRole('button', { name: 'Pause' }));
  expect((await screen.findByRole('alert')).textContent).toContain('Spotify refused this request.');
});

it('blocks only playback while a device connects; albums, artists and Options stay open', async () => {
  const client = previewClient(); const state = await client.snapshot();
  client.snapshot = vi.fn(async () => ({ ...structuredClone(state), deviceSelection: { device: state.playback!.device!, pending: true, error: null } }));
  render(<App client={client}/>);
  await userEvent.click(await screen.findByRole('button', { name: 'Search' }));
  await userEvent.type(screen.getByLabelText('Search Spotify'), 'Night{enter}');
  await screen.findByRole('button', { name: 'Play Midnight City Lights' });
  expect(enabled('Play Midnight City Lights')).toBe(false);
  expect(enabled('Options for Midnight City Lights')).toBe(true);
  await userEvent.click(screen.getByRole('button', { name: 'Albums' }));
  await userEvent.click(await screen.findByRole('button', { name: 'Open Night Drive' }));
  await screen.findByRole('button', { name: 'Play Silver Horizon' });
  expect(enabled('Play Silver Horizon')).toBe(false);
  expect(enabled('Play Night Drive')).toBe(false);
  expect(enabled('Options for Night Drive')).toBe(true);
  expect(enabled('Options for Silver Horizon')).toBe(true);
});

it('stops the sleep timer clock while the panel is hidden', async () => {
  vi.useFakeTimers();
  const client = previewClient();
  const view = render(<App client={client}/>);
  await advance(0);
  await click('More'); await click('Sleep timer'); await click('Pause after 30 minutes');
  const status = () => screen.getByText(/remaining$/).textContent;
  expect(status()).toBe('30:00 remaining');
  view.rerender(<App client={client} visible={false}/>);
  await advance(5000);
  expect(status()).toBe('30:00 remaining');
  view.rerender(<App client={client} visible/>);
  await advance(0);
  expect(status()).toBe('29:55 remaining');
});

it('stops the paste code countdown while the panel is hidden', async () => {
  vi.useFakeTimers();
  const client = previewClient(false);
  const view = render(<App client={client}/>);
  await advance(0);
  await click('Connect Spotify');
  await click('Paste the Client ID from your phone');
  expect(screen.getByText('Code expires in 5:00.')).toBeTruthy();
  view.rerender(<App client={client} visible={false}/>);
  await advance(5000);
  expect(screen.getByText('Code expires in 5:00.')).toBeTruthy();
  view.rerender(<App client={client} visible/>);
  await advance(0);
  expect(screen.getByText('Code expires in 4:55.')).toBeTruthy();
});
