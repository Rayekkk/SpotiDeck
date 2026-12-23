// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import type { UpdateChannel, UpdateCheck, UpdateDownload } from '@rayek/deckykit/frontend/about';

export type MediaKind = 'track' | 'playlist' | 'album' | 'artist' | 'show' | 'episode';
export type LibraryKind = 'playlists' | 'albums' | 'liked' | 'artists' | 'shows' | 'episodes' | 'recent' | 'top_tracks' | 'top_artists' | 'pinned';
export type PageOffset = number | string;
export interface Media {
  id: string; uri: string; kind: MediaKind;
  title: string; subtitle: string; image: string | null;
  duration?: number; total?: number | null; explicit?: boolean; playable?: boolean;
  saved?: boolean; editable?: boolean; position?: number; contextUri?: string;
  resumePosition?: number; fullyPlayed?: boolean; playedAt?: string;
  source?: 'liked';
}
/** restricted: Spotify does not list this playlist's items (not the user's own or a collaboration); it still plays. */
export interface Page { items: Media[]; next: PageOffset | null; total: number | null; snapshotId?: string; editable?: boolean; contextUri?: string; restricted?: boolean }
interface SleepTimer { active: boolean; endsAt: number | null; remaining: number; error: string | null }
export interface PlaylistMutation { name?: string; description?: string; public?: boolean; id?: string; uris?: string[]; uri?: string; position?: number; insertBefore?: number; snapshotId?: string }
export interface Connection { url: string; redirect: string; expiresAt?: number }
/** The phone page for the Client ID and the player key: its address (with the one-time pad after #) is the QR code. */
export interface PasteSession { url: string; expiresAt: number }
export interface Device { id: string; name: string; type: string; active: boolean; restricted: boolean; volume: number | null; supportsVolume: boolean }
interface DeviceSelection { device: Device; pending: boolean; error: string | null; waitingForTrack?: boolean }
export interface Playback {
  track: Media | null; playing: boolean; progress: number; shuffle: boolean;
  repeat: 'off' | 'context' | 'track'; device: Device | null;
  disallows: Record<string, boolean>; updatedAt: number;
  sourceTimestamp?: number | null;
  /** Where the music plays: this handheld's player (soloist, flatpak), a chosen idle device, else a Connect device. */
  source?: 'soloist' | 'flatpak' | 'selection';
  contextUri?: string | null;
}
export interface AudioState {
  mode: 'separate' | 'balance'; otherVolume: number; balance: number;
  supported: boolean; otherStreams: number; error: string | null;
}
export interface Snapshot {
  connected: boolean; connecting: boolean; authError: string | null;
  clientId: string; profile: { name: string; image: string | null } | null;
  /** The phone page is open until then; never its address. */
  pasting?: { expiresAt: number } | null;
  playback: Playback | null; playbackError: string | null;
  refreshing?: boolean; playbackPending?: boolean; retryAfter?: number;
  deviceSelection?: DeviceSelection | null;
  player: { engine?: 'soloist' | 'flatpak'; linked?: boolean; paired?: boolean; installed: boolean; running: boolean; hasKey: boolean; error: string | null; supported: boolean; wsConnected?: boolean; ready?: boolean; active?: boolean; recovering?: boolean; selecting?: boolean; selectionError?: string | null;
    buildValidUntil?: string | null; buildExpired?: boolean; buildExpiring?: boolean };
  audio: AudioState;
  pins?: string[]; searchHistory?: string[]; sleepTimer?: SleepTimer; needsReauthorization?: boolean;
  /** The user's home folder: About shows a downloaded update inside it as ~/…. */
  home?: string;
}
/** The panel's view of the backend. A change answers with the new state, which replaces the shown one. */
export interface Client {
  updatesCheck(channel?: UpdateChannel): Promise<UpdateCheck>;
  updatesDownload(version: string, channel?: UpdateChannel): Promise<UpdateDownload>;
  snapshot(): Promise<Snapshot>;
  library(kind: LibraryKind, offset?: PageOffset): Promise<Page>;
  search(query: string, kind: MediaKind, offset?: PageOffset): Promise<Page>;
  tracks(item: Media, offset?: PageOffset): Promise<Page>;
  libraryState(uris: string[]): Promise<{ states: Record<string, boolean> }>;
  pin(action: 'add' | 'remove', value: Media): Promise<Snapshot>;
  playlist(action: 'create' | 'add' | 'remove' | 'reorder', value: PlaylistMutation): Promise<Snapshot>;
  timer(minutes: number): Promise<Snapshot>;
  preferences(action: 'clear_search_history'): Promise<Snapshot>;
  devices(): Promise<Device[]>;
  queue(): Promise<Media[]>;
  command(command: string, value?: unknown): Promise<Snapshot>;
  connect(clientId: string): Promise<{ connection: Connection; state: Snapshot }>;
  cancelConnect(): Promise<Snapshot>;
  pasteStart(): Promise<{ paste: PasteSession; state: Snapshot }>;
  pasteCancel(): Promise<Snapshot>;
  disconnect(): Promise<Snapshot>;
  player(action: 'install' | 'update' | 'start' | 'stop' | 'key' | 'engine' | 'open', key?: string): Promise<Snapshot>;
  audio(action: 'mode' | 'other' | 'balance', value: string | number): Promise<Snapshot>;
}

