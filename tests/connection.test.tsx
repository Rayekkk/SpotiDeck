// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { App } from '../src/App';
import { previewClient } from '../preview/fixtures';

const { encode } = vi.hoisted(() => ({ encode: vi.fn().mockResolvedValue('data:image/png;base64,cHJldmlldw==') }));
vi.mock('qrcode', () => ({ default: { toDataURL: encode } }));
afterEach(() => { cleanup(); vi.useRealTimers(); encode.mockClear(); });

it('accepts clipboard paste in the visible Soloist key field and clears it after saving', async () => {
  const user = userEvent.setup();
  const client = previewClient(false);
  client.player = vi.fn().mockResolvedValue(undefined);
  render(<App client={client}/>);
  await user.click(await screen.findByRole('button', { name: 'Connect Spotify' }));
  const field = screen.getByRole('textbox', { name: 'Soloist API key' }) as HTMLInputElement;
  expect(field.type).toBe('text');
  expect(field.value).toBe('');
  await user.click(field);
  await user.paste('  demo-player-key-for-paste  ');
  expect(field.value).toBe('  demo-player-key-for-paste  ');
  await user.click(screen.getByRole('button', { name: 'Save key' }));
  expect(client.player).toHaveBeenCalledExactlyOnceWith('key', 'demo-player-key-for-paste');
  expect(field.value).toBe('');
});

const QR = 'Scan with your phone to paste your keys';
const PASTE_URL = 'http://192.0.2.1:49152/test-only-path#test-only-pad';

describe('Sign-in steps', () => {
  it('lists the steps in order and signs in only in the browser on this handheld', async () => {
    const client = previewClient(false); const state = await client.snapshot();
    client.snapshot = async () => ({ ...state });
    client.connect = vi.fn().mockImplementation(async () => {
      state.connecting = true;
      return { connection: { url: 'https://accounts.spotify.com/authorize?test-only', redirect: 'http://127.0.0.1:43891/callback', expiresAt: Date.now() + 300000 }, state: { ...state } };
    });
    client.cancelConnect = vi.fn().mockImplementation(async () => { state.connecting = false; return { ...state }; });
    const browser = vi.spyOn(window, 'open').mockReturnValue(null);
    const { container } = render(<App client={client}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Connect Spotify' }));
    const steps = [...container.querySelectorAll('h4')].map(step => step.textContent);
    expect(steps).toEqual(['1. Create a Spotify app', '2. Add the redirect URI', '3. Enter the Client ID', '4. Connect']);
    expect(screen.getByText('http://127.0.0.1:43891/callback')).toBeTruthy();
    expect(screen.getByText('If Spotify shows “Invalid redirect URI”, the address in your app does not match this one exactly.')).toBeTruthy();
    expect(screen.queryByRole('button', { name: /phone QR|This handheld/ })).toBeNull();
    expect(screen.queryByText(/certificate/i)).toBeNull();
    await userEvent.type(screen.getByLabelText('Spotify Client ID'), 'a'.repeat(32));
    await userEvent.click(screen.getByRole('button', { name: 'Connect to Spotify' }));
    expect(client.connect).toHaveBeenCalledExactlyOnceWith('a'.repeat(32));
    expect(browser).toHaveBeenCalledWith('https://accounts.spotify.com/authorize?test-only', expect.anything(), expect.anything());
    browser.mockRestore();
    expect(screen.getByText('Finish signing in in the browser on this handheld. Your account will connect automatically.')).toBeTruthy();
    expect(screen.queryByAltText(QR)).toBeNull();
    await userEvent.click(screen.getByRole('button', { name: 'Cancel Spotify sign-in' }));
    expect(client.cancelConnect).toHaveBeenCalledOnce();
  });

  it('says in one sentence why Connect is unavailable', async () => {
    render(<App client={previewClient(false)}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Connect Spotify' }));
    const connect = () => screen.getByRole('button', { name: 'Connect to Spotify' }) as HTMLButtonElement;
    expect(connect().disabled).toBe(true);
    expect(screen.getByText('Enter the Client ID from step 3 to connect.')).toBeTruthy();
    await userEvent.type(screen.getByLabelText('Spotify Client ID'), 'a'.repeat(31));
    expect(connect().disabled).toBe(true);
    expect(screen.getByText('A Client ID has 32 letters and digits. Check that you copied all of it.')).toBeTruthy();
    await userEvent.type(screen.getByLabelText('Spotify Client ID'), 'b');
    expect(connect().disabled).toBe(false);
    expect(screen.queryByText(/to connect\.|copied all of it/)).toBeNull();
  });
});

describe('Paste from phone', () => {
  it('shows a local QR code with a countdown, then fills the Client ID the phone sent', async () => {
    const client = previewClient(false); const state = await client.snapshot();
    client.snapshot = async () => ({ ...state });
    client.pasteStart = vi.fn().mockImplementation(async () => {
      state.pasting = { expiresAt: Date.now() + 300000 };
      return { paste: { url: PASTE_URL, expiresAt: state.pasting.expiresAt }, state: { ...state } };
    });
    render(<App client={client}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Connect Spotify' }));
    await userEvent.click(screen.getByRole('button', { name: 'Paste the Client ID from your phone' }));
    expect(client.pasteStart).toHaveBeenCalledOnce();
    expect(await screen.findByAltText(QR)).toBeTruthy();
    expect(encode).toHaveBeenCalledWith(PASTE_URL, expect.objectContaining({ errorCorrectionLevel: 'L' }));
    expect(screen.getByText(/^Code expires in [45]:\d\d\.$/)).toBeTruthy();
    state.pasting = null; state.clientId = 'c'.repeat(32);  // what the backend shows once the phone has sent it
    await waitFor(() => expect(screen.queryByAltText(QR)).toBeNull(), { timeout: 3500 });  // the 2 s poll while pasting
    expect((screen.getByLabelText('Spotify Client ID') as HTMLInputElement).value).toBe('c'.repeat(32));
    expect((screen.getByRole('button', { name: 'Connect to Spotify' }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('opens the same page from the player key section and cancels it there', async () => {
    const client = previewClient(false);
    client.pasteCancel = vi.fn(client.pasteCancel);
    render(<App client={client}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Connect Spotify' }));
    await userEvent.click(screen.getByRole('button', { name: 'Paste the player key from your phone' }));
    expect(await screen.findByAltText(QR)).toBeTruthy();
    await userEvent.click(screen.getByRole('button', { name: 'Cancel paste from phone' }));
    expect(client.pasteCancel).toHaveBeenCalledOnce();
    expect(screen.queryByAltText(QR)).toBeNull();
  });

  it('says when the code has expired', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const client = previewClient(false);
    render(<App client={client}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Connect Spotify' }));
    await userEvent.click(screen.getByRole('button', { name: 'Paste the Client ID from your phone' }));
    expect(await screen.findByAltText(QR)).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(301000); });
    expect(screen.getByText('This code expired. Select Paste from phone for a new code.')).toBeTruthy();
    expect(screen.queryByAltText(QR)).toBeNull();
  });
});
