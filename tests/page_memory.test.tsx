// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { App } from '../src/App';
import { playlists, previewClient } from '../preview/fixtures';
import type { Page } from '../src/types';

afterEach(cleanup);
const pressed = (name: string) => screen.getByRole('button', { name }).getAttribute('aria-pressed');

describe('Returning from a subpage', () => {
  it('keeps the search phrase, filter and results, and focuses the album it opened', async () => {
    const client = previewClient(); const search = vi.spyOn(client, 'search');
    render(<App client={client}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Search' }));
    await userEvent.type(screen.getByLabelText('Search Spotify'), 'Night{enter}');
    await userEvent.click(screen.getByRole('button', { name: 'Albums' }));
    await userEvent.click(await screen.findByRole('button', { name: 'Open Night Drive' }));
    await screen.findByRole('button', { name: 'Play Silver Horizon' });
    await userEvent.keyboard('{Escape}');
    const album = await screen.findByRole('button', { name: 'Open Night Drive' });
    expect((screen.getByLabelText('Search Spotify') as HTMLInputElement).value).toBe('Night');
    expect(pressed('Albums')).toBe('true');
    expect(document.activeElement).toBe(album);
    expect(search).toHaveBeenCalledTimes(2);  // Songs, then Albums; nothing again on return
  });

  it('focuses the Options button it came from', async () => {
    render(<App client={previewClient()}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Search' }));
    await userEvent.type(screen.getByLabelText('Search Spotify'), 'Silver{enter}');
    await userEvent.click(await screen.findByRole('button', { name: 'Options for Silver Horizon' }));
    await userEvent.click(await screen.findByRole('button', { name: 'Go back' }));
    expect(document.activeElement).toBe(await screen.findByRole('button', { name: 'Options for Silver Horizon' }));
    expect(screen.getByRole('button', { name: 'Play Silver Horizon' })).toBeTruthy();
  });

  it('keeps every loaded page of a list and focuses the playlist it opened', async () => {
    const client = previewClient();
    client.library = vi.fn(async (_kind, offset = 0): Promise<Page> => {
      const start = Number(offset);
      return { items: structuredClone(playlists.slice(start, start + 2)), total: playlists.length, next: start + 2 < playlists.length ? start + 2 : null };
    });
    render(<App client={client}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'Playlists' }));
    await userEvent.click(await screen.findByRole('button', { name: 'Load more' }));
    await userEvent.click(await screen.findByRole('button', { name: 'Load more' }));
    await userEvent.click(await screen.findByRole('button', { name: 'Open On Repeat' }));
    await screen.findByRole('button', { name: 'Play Silver Horizon' });
    await userEvent.keyboard('{Escape}');
    const last = await screen.findByRole('button', { name: 'Open On Repeat' });
    expect(screen.getByRole('button', { name: 'Open Night Drive' })).toBeTruthy();
    expect(document.activeElement).toBe(last);
    expect(client.library).toHaveBeenCalledTimes(3);
  });

  it('reloads a list after a change made on its subpage', async () => {
    const client = previewClient(); await client.pin('add', playlists[0]);
    render(<App client={client}/>);
    await userEvent.click(await screen.findByRole('button', { name: 'More' }));
    await userEvent.click(screen.getByRole('button', { name: 'Your library' }));
    await userEvent.click(screen.getByRole('button', { name: 'Pinned collections' }));
    await userEvent.click(await screen.findByRole('button', { name: 'Options for Night Drive' }));
    await userEvent.click(screen.getByRole('button', { name: 'Unpin collection' }));
    await screen.findByRole('button', { name: 'Pin collection' });
    await userEvent.click(screen.getByRole('button', { name: 'Go back' }));
    await screen.findByText("Open a collection's Options and choose Pin collection to keep it here.");
    expect(screen.queryByRole('button', { name: 'Open Night Drive' })).toBeNull();
  });
});
