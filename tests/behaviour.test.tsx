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

