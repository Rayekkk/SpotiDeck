// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { afterEach, expect, it, vi } from 'vitest';

const { dispatch } = vi.hoisted(() => ({ dispatch: vi.fn() }));
vi.mock('@decky/api', () => ({ callable: () => dispatch }));
import { client, STATE_TIMEOUT } from '../src/client';

afterEach(() => { vi.useRealTimers(); dispatch.mockReset(); });

it('preserves the backend retry contract for startup and provider rate limits', async () => {
  dispatch.mockResolvedValueOnce({ ok: false, error: 'Starting.', code: 'startup', retry_after: 0 })
    .mockResolvedValueOnce({ ok: false, error: 'Please wait.', code: 'rate_limit', retry_after: 37 });
  await expect(client.snapshot()).rejects.toMatchObject({ message: 'Starting.', code: 'startup', retryAfter: 0 });
  await expect(client.snapshot()).rejects.toMatchObject({ message: 'Please wait.', code: 'rate_limit', retryAfter: 37 });
});

it('answers a change with its state, and a refusal with the state beside the reason', async () => {
  const state = { connected: true };
  dispatch.mockResolvedValueOnce({ ok: true, state }).mockResolvedValueOnce({ ok: false, error: 'No device.', state });
  await expect(client.command('pause')).resolves.toBe(state);
  await expect(client.command('pause')).rejects.toMatchObject({ message: 'No device.', code: 'internal', state });
  dispatch.mockRejectedValueOnce(new Error('Backend gone.'));
  await expect(client.player('start')).rejects.toMatchObject({ message: 'Backend gone.' });
});

it('gives up on a state read that never answers, so the panel can offer Try again', async () => {
  vi.useFakeTimers();
  dispatch.mockReturnValueOnce(new Promise(() => {}));
  const read = client.snapshot();
  const outcome = expect(read).rejects.toMatchObject({ code: 'timeout', message: 'SpotiDeck did not answer. Try again.' });
  await vi.advanceTimersByTimeAsync(STATE_TIMEOUT);
  await outcome;
});
