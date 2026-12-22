// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { callable } from '@decky/api';
import type { UpdateChannel, UpdateCheck, UpdateDownload } from '@rayek/deckykit/frontend/about';
import { settle, type Result } from '@rayek/deckykit/frontend/result';
import { common } from './texts';
import type { Client, Connection, Device, LibraryKind, Media, MediaKind, Page, PageOffset, PasteSession, PlaylistMutation, Snapshot } from './types';

/** A backend answer (DeckyKit D2): a refusal also has a code and, for Spotify's rate limit, retry_after seconds. */
type Answer<T = object> = Result<Snapshot> & { code?: string; retry_after?: number } & Partial<T>;
export class ClientError extends Error {
  constructor(message: string, readonly code: string, readonly retryAfter: number, readonly state?: Snapshot) {
    super(message);
    this.name = 'ClientError';
  }
}
/** A state read that has not answered by then fails, so the panel offers Try again instead of loading forever. */
export const STATE_TIMEOUT = 20000;

const getState = callable<[], Answer>('get_state');
const library = callable<[kind: LibraryKind, offset: PageOffset], Answer<{ page: Page }>>('library');
const search = callable<[query: string, kind: MediaKind, offset: PageOffset], Answer<{ page: Page }>>('search');
const tracks = callable<[kind: MediaKind, id: string, offset: PageOffset], Answer<{ page: Page }>>('tracks');
const devices = callable<[], Answer<{ devices: Device[] }>>('devices');
const queue = callable<[], Answer<{ items: Media[] }>>('queue');
const libraryState = callable<[uris: string[]], Answer<{ states: Record<string, boolean> }>>('library_state');
const pin = callable<[action: string, value: Media], Answer>('pin');
const playlist = callable<[action: string, value: PlaylistMutation], Answer>('playlist');
const timer = callable<[minutes: number], Answer>('timer');
const preferences = callable<[action: string], Answer>('preferences');
const command = callable<[command: string, value?: unknown], Answer>('command');
const audio = callable<[action: string, value: string | number], Answer>('audio');
const connect = callable<[clientId: string], Answer<{ connection: Connection }>>('connect');
const cancelConnect = callable<[], Answer>('cancel_connect');
const pasteStart = callable<[], Answer<{ paste: PasteSession }>>('paste_start');
const pasteCancel = callable<[], Answer>('paste_cancel');
const disconnect = callable<[], Answer>('disconnect');
const player = callable<[action: string, key?: string], Answer>('player');
const updatesCheck = callable<[channel?: UpdateChannel], UpdateCheck>('updates_check');
const updatesDownload = callable<[version: string, channel?: UpdateChannel], UpdateDownload>('updates_download');

async function answer<T>(call: Promise<Answer<T>>): Promise<Answer<T>> {
  const result = await settle(call);
  if (!result.ok) throw new ClientError(result.error || 'Unknown error', result.code ?? 'internal', result.retry_after ?? 0, result.state);
  return result;
}
async function state(call: Promise<Answer>): Promise<Snapshot> {
  const result = await answer(call);
  if (!result.state) throw new ClientError(common.noState, 'internal', 0);
  return result.state;
}
function timed<T>(call: Promise<T>, ms: number): Promise<T> {
  let expiry: ReturnType<typeof setTimeout> | undefined;
  const expired = new Promise<never>((_, reject) => {
    expiry = setTimeout(() => reject(new ClientError(common.noAnswer, 'timeout', 0)), ms);
  });
  return Promise.race([call, expired]).finally(() => clearTimeout(expiry));
}

export const client: Client = {
  updatesCheck: channel => settle(updatesCheck(channel)),
  updatesDownload: (version, channel) => settle(updatesDownload(version, channel)),
  snapshot: () => timed(state(getState()), STATE_TIMEOUT),
  library: async (kind, offset = 0) => (await answer(library(kind, offset))).page!,
  search: async (query, kind, offset = 0) => (await answer(search(query, kind, offset))).page!,
  tracks: async (item, offset = 0) => (await answer(tracks(item.kind, item.id, offset))).page!,
  libraryState: async uris => ({ states: (await answer(libraryState(uris))).states ?? {} }),
  pin: (action, value) => state(pin(action, value)),
  playlist: (action, value) => state(playlist(action, value)),
  timer: minutes => state(timer(minutes)),
  preferences: action => state(preferences(action)),
  devices: async () => (await answer(devices())).devices ?? [],
  queue: async () => (await answer(queue())).items ?? [],
  command: (name, value) => state(command(name, value)),
  connect: async clientId => {
    const result = await answer(connect(clientId));
    return { connection: result.connection!, state: result.state! };
  },
  cancelConnect: () => state(cancelConnect()),
  pasteStart: async () => {
    const result = await answer(pasteStart());
    return { paste: result.paste!, state: result.state! };
  },
  pasteCancel: () => state(pasteCancel()),
  disconnect: () => state(disconnect()),
  player: (action, key) => state(player(action, key)),
  audio: (action, value) => state(audio(action, value)),
};
