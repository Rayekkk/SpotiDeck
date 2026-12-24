// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useEffect, useRef, useState } from 'react';
import { Action } from '../platform';
import { FocusTarget } from '../control-types';
import { MenuRow } from '../components/media';
import type { Params, Route } from '../state/navigation';
import type { Run } from '../state/snapshot';
import { common, formatDate, home, more, settings } from '../texts';
import type { Client, Playback, Snapshot } from '../types';
import { PlaybackOptions, Player } from './Player';

/** The one thing to say about the player on this handheld, the most useful first; an expired build has its own message. */
export function localPlayerNote(player: Snapshot['player']) {
  if (player.recovering) return home.reconnecting;
  if (player.error && !player.buildExpired) return player.error;
  if (player.running && player.paired === false) return player.engine === 'flatpak' ? settings.linkFlatpak : settings.pair;
  return player.active ? null : player.selectionError;
}

type Navigate = (route: Route, from?: string, params?: Params) => void;

export function Home({ snapshot, client, run, busy, visible, canControl, command, adjustMusic, adjustAudio, navigate }: {
  snapshot: Snapshot; client: Client; run: Run; busy: boolean; visible: boolean; canControl: boolean; command(name: string, value?: unknown): void;
  adjustMusic(name: 'seek' | 'volume', value: number): Promise<void>; adjustAudio(action: 'other' | 'balance', value: number): Promise<void>;
  navigate: Navigate;
}) {
  const { player, deviceSelection } = snapshot;
  const playback = snapshot.playback ?? null;
  const selectingLocal = !!(player.selecting || player.recovering);
  const device = deviceSelection?.pending ? home.deviceConnecting(deviceSelection.device.name)
    : playback?.device?.name ?? (selectingLocal ? home.localConnecting : home.chooseDevice);
  const validUntil = player.buildValidUntil;
  // No player on this handheld yet: the way to set one up (Flatpak needs no key).
  const setUp = player.supported && !(player.installed && (player.engine === 'flatpak' || player.hasKey));
  // Start and Stop replace each other: the one that appears takes the focus the pressed one leaves, once.
  const menu = useRef<HTMLDivElement>(null);
  const [pressed, setPressed] = useState<'start' | 'stop' | null>(null);
  useEffect(() => setPressed(null), [player.running]);
  const press = (action: 'start' | 'stop') => {
    setPressed(null);
    void run(() => client.player(action), () => setPressed(action));
  };
  // Read as they swap, which can be a later read than the answer (Flatpak): a focus moved elsewhere by then stays there.
  const focused = menu.current?.ownerDocument.activeElement;
  const left = !focused || focused === focused.ownerDocument.body
    || focused.getAttribute('aria-label') === (pressed === 'start' ? home.startPlayer : settings.stopPlayer);
  const swapTarget = !pressed || !left ? '' : pressed === 'start' ? settings.stopPlayer : home.startPlayer;
  return <>
    {player.engine !== 'flatpak' && player.installed && player.buildExpiring && <div className="sp-message" role="status">
      <p>{player.buildExpired || !validUntil ? home.buildExpired : home.buildExpires(formatDate(validUntil))}</p>
      <Action label={home.updatePlayer} className="sp-secondary" disabled={busy} onClick={() => void run(() => client.player('update'))}>
        {busy ? home.updating : home.updatePlayer}
      </Action>
      {player.running && <p className="sp-hint">{home.updateRestarts}</p>}
    </div>}
    {!player.running && player.installed && player.supported && player.hasKey && <>
      <FocusTarget.Provider value={swapTarget}>
        <Action label={home.startPlayer} className="sp-primary" disabled={busy} onClick={() => press('start')}>
          {home.startPlayer}
        </Action>
      </FocusTarget.Provider>
      <p className="sp-hint">{home.startPlayerHint}</p>
    </>}
    <Player playback={playback} playbackPending={!!snapshot.playbackPending || (selectingLocal && !playback?.device)} visible={visible}
      canControl={canControl} command={command} audio={snapshot.audio} adjustMusic={adjustMusic} adjustAudio={adjustAudio}
      busy={busy} onStop={player.running ? () => press('stop') : undefined} stopTarget={swapTarget}/>
    <div className="sp-menu" ref={menu}>
      <MenuRow label={home.playlists} icon="library" onClick={() => navigate('playlists', home.playlists)}
        preferredFocus={!playback?.device || playback.device.restricted}/>
      <MenuRow label={home.search} icon="search" onClick={() => navigate('search', home.search)}/>
      <MenuRow label={home.device} icon="device" value={device} onClick={() => navigate('devices', home.device)}/>
      {setUp && <MenuRow label={home.setUp} icon="settings" onClick={() => navigate('settings', home.setUp, { section: 'player' })}/>}
      <MenuRow label={home.more} icon="more" onClick={() => navigate('more', home.more)}/>
    </div>
  </>;
}

export function More({ snapshot, client, run, busy, canControl, command, navigate }: {
  snapshot: Snapshot; client: Client; run: Run; busy: boolean; canControl: boolean; command(name: string, value?: unknown): void;
  navigate: Navigate;
}) {
  const playback: Playback | null = snapshot.playback ?? null;
  const timer = snapshot.sleepTimer;
  return <>
    <PlaybackOptions playback={playback} canControl={canControl} command={command} client={client} run={run} busy={busy}/>
    <div className="sp-menu">
      <MenuRow label={more.queue} preferredFocus={!playback?.track} icon="queue" onClick={() => navigate('queue', more.queue)}/>
      {playback?.track && <MenuRow label={more.trackOptions} icon="more" 
        onClick={() => navigate('actions', more.trackOptions, { item: playback.track!, context: null })}/>}
      <MenuRow label={more.library} icon="library" onClick={() => navigate('library', more.library)}/>
      <MenuRow label={more.albums} icon="music" onClick={() => navigate('albums', more.albums)}/>
      <MenuRow label={more.timer} icon="clock" value={timer?.active ? more.timerMinutes(Math.ceil(timer.remaining / 60)) : common.off}
        onClick={() => navigate('timer', more.timer)}/>
      <MenuRow label={more.settings} icon="settings" onClick={() => navigate('settings', more.settings)}/>
    </div>
  </>;
}
