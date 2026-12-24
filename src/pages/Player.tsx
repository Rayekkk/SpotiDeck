// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useEffect, useState } from 'react';
import { Action, Group } from '../platform';
import { FocusTarget } from '../control-types';
import { Icon } from '../icons';
import { Cover, MenuRow } from '../components/media';
import { DeferredRange } from '../components/DeferredRange';
import { useClock } from '../state/hooks';
import type { Run } from '../state/snapshot';
import { common, player, settings } from '../texts';
import type { AudioState, Client, Playback } from '../types';
import { SaveRow } from './ItemActions';

const playbackPosition = (playback: Playback | null, now: number) => Math.min(playback?.track?.duration ?? 0,
  Math.max(0, (playback?.progress ?? 0) + (playback?.playing ? Math.max(0, now - playback.updatedAt) : 0)));

/** The track position, ticking each second while playing and visible; only the player redraws with it. */
function useProgress(playback: Playback | null, visible: boolean) {
  return playbackPosition(playback, useClock(visible && !!playback?.playing, playback));
}

export function Player({ playback, playbackPending, visible, canControl, command, audio, adjustMusic, adjustAudio, busy, onStop, stopTarget }: {
  playback: Playback | null; playbackPending: boolean; visible: boolean; canControl: boolean; command(name: string, value?: unknown): void;
  audio: AudioState; adjustMusic(name: 'seek' | 'volume', value: number): Promise<void>; adjustAudio(action: 'other' | 'balance', value: number): Promise<void>;
  busy: boolean; onStop?(): void; stopTarget: string;
}) {
  const progress = useProgress(playback, visible);
  const track = playback?.track ?? null;
  const canAdjustMusic = canControl && !!playback?.device && !playback.device.restricted;
  const volumeSupported = canAdjustMusic && !!playback?.device?.supportsVolume;
  // Balance changes only music playing on this handheld; elsewhere its slider waits and the device keeps its volume.
  const playsHere = playback?.source === 'soloist' || playback?.source === 'flatpak';
  const balance = audio.mode === 'balance';
  const device = playback?.device;
  const fixedVolume = !!device && (device.restricted || !device.supportsVolume);
  const seekDisabled = !canAdjustMusic || playback?.disallows.seeking;
  return <section className="sp-player" aria-label={player.section}>
    <div className="sp-track">
      <Cover item={track}/>
      <div>
        <h1>{track?.title ?? (playbackPending ? player.gettingReady : player.nothingPlaying)}</h1>
        <p className="sp-muted" role={!track && playbackPending ? 'status' : undefined}>
          {track?.subtitle ?? (playbackPending ? player.connecting : player.chooseMusic)}
        </p>
      </div>
    </div>
    <DeferredRange key={`${playback?.device?.id}:${track?.uri ?? 'no-track'}`} value={progress} max={track?.duration ?? 1} step={1000} dpadStep={10000}
      label={player.position} kind="time" disabled={!canAdjustMusic || !track || playback?.disallows.seeking} change={value => adjustMusic('seek', value)}/>
    <Group flow="row" className="sp-transport">
      <Action label={player.previous} className="sp-transport-button" onClick={() => command('previous')}
        disabled={!canControl || playback?.disallows.skipping_prev}>
        <Icon name="previous" size={24}/>
      </Action>
      <Action label={playback?.playing ? player.pause : player.play} className="sp-transport-button sp-play" preferredFocus
        onClick={() => command(playback?.playing ? 'pause' : 'resume')}
        disabled={!canControl || playback?.disallows[playback.playing ? 'pausing' : 'resuming']}>
        <Icon name={playback?.playing ? 'pause' : 'play'} size={26}/>
      </Action>
      <Action label={player.next} className="sp-transport-button" onClick={() => command('next')}
        disabled={!canControl || playback?.disallows.skipping_next}>
        <Icon name="next" size={24}/>
      </Action>
      {/* Only this handheld's player, so it works also when Spotify does not answer. */}
      {onStop && <FocusTarget.Provider value={stopTarget}>
        <Action label={settings.stopPlayer} className="sp-transport-button" onClick={onStop} disabled={busy}>
          <Icon name="stop" size={24}/>
        </Action>
      </FocusTarget.Provider>}
    </Group>
    {track?.kind === 'episode' && <Group flow="row" className="sp-podcast-skip">
      <Action label={player.rewindLabel} className="sp-secondary" disabled={seekDisabled}
        onClick={() => void adjustMusic('seek', Math.max(0, progress - 15000))}>{player.rewind}</Action>
      <Action label={player.forwardLabel} className="sp-secondary" disabled={seekDisabled}
        onClick={() => void adjustMusic('seek', Math.min(track.duration ?? progress + 15000, progress + 15000))}>{player.forward}</Action>
    </Group>}
    <div className="sp-volume" key={audio.mode}>
      {balance
        ? <DeferredRange key={`balance-${playback?.device?.id ?? 'none'}`} value={audio.balance} max={100} step={5} label={player.balance}
          kind="balance" disabled={!audio.supported || !volumeSupported || !playsHere} change={value => adjustAudio('balance', value)}/>
        : <>
          <DeferredRange key={`music-${playback?.device?.id ?? 'none'}`} value={device?.volume ?? 0} unknown={device?.volume == null} max={100} step={5}
            label={player.music} disabled={!volumeSupported} change={value => adjustMusic('volume', value)}/>
          {fixedVolume && <p className="sp-audio-message">{player.volumeFixed}</p>}
          <DeferredRange value={audio.otherVolume} max={100} step={5} label={player.other}
            disabled={!audio.supported} change={value => adjustAudio('other', value)}/>
        </>}
      {audio.error && <p className="sp-audio-message" role="status">{audio.error}</p>}
      {!audio.supported && !audio.error && <p className="sp-audio-message">{player.otherUnavailable}</p>}
      {balance && !playsHere && <p className="sp-audio-message">{player.balanceHereOnly}</p>}
      {balance && playsHere && audio.supported && !volumeSupported &&<p className="sp-audio-message">{player.balanceNeedsVolume}</p>}
    </div>
  </section>;
}

/** Without an account there is no player page: other apps left quiet can still be made louder. */
export function QuietApps({ audio, adjustAudio }: { audio: AudioState; adjustAudio(action: 'other', value: number): Promise<void> }) {
  const quiet = audio.supported && audio.mode === 'separate' && audio.otherVolume < 100;
  // Once shown it stays, so it does not leave the focus behind at 100%.
  const [shown, setShown] = useState(quiet);
  useEffect(() => { if (quiet) setShown(true); }, [quiet]);
  return shown || quiet ? <div className="sp-volume">
    <DeferredRange value={audio.otherVolume} max={100} step={5} label={player.other} change={value => adjustAudio('other', value)}/>
  </div> : null;
}

export function PlaybackOptions({ playback, canControl, command, client, run, busy }: {
  playback: Playback | null; canControl: boolean; command(name: string, value?: unknown): void; client: Client; run: Run; busy: boolean;
}) {
  if (!playback?.track) return null;
  const repeat = playback.repeat;
  return <section className="sp-options">
    <MenuRow label={player.shuffle} icon="shuffle" value={playback.shuffle ? common.on : common.off} selected={playback.shuffle}
      onClick={() => command('shuffle', !playback.shuffle)} disabled={!canControl || playback.disallows.toggling_shuffle} preferredFocus/>
    <MenuRow label={player.repeat} icon="repeat" value={repeat === 'off' ? common.off : repeat === 'track' ? player.repeatTrack : player.repeatAll}
      selected={repeat !== 'off'} onClick={() => command('repeat', repeat === 'off' ? 'context' : repeat === 'context' ? 'track' : 'off')}
      disabled={!canControl || playback.disallows[repeat === 'context' ? 'toggling_repeat_track' : 'toggling_repeat_context']}/>
    <SaveRow client={client} item={playback.track} run={run} busy={busy}/>
  </section>;
}
