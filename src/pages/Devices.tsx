// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useEffect, useRef, useState } from 'react';
import { Action } from '../platform';
import { Icon } from '../icons';
import { failureText } from '../state/snapshot';
import type { Run } from '../state/snapshot';
import { devices as texts } from '../texts';
import type { Client, Device, Snapshot } from '../types';

export function Devices({ client, run, busy, settings, player, selection, visible }: {
  client: Client; run: Run; busy: boolean; settings(): void; player: Snapshot['player']; selection: Snapshot['deviceSelection']; visible: boolean;
}) {
  const [devices, setDevices] = useState<Device[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const alive = useRef(true);
  const generation = useRef(0);
  async function load() {
    const attempt = ++generation.current;
    try {
      const next = await client.devices();
      if (alive.current && attempt === generation.current) { setDevices(next); setError(null); }
    } catch (failure) {
      if (alive.current && attempt === generation.current) setError(failureText(failure));
    }
  }
  useEffect(() => {
    alive.current = true;
    if (!visible) return () => { alive.current = false; generation.current++; };
    let timer: ReturnType<typeof setTimeout>;
    let stopped = false;
    const poll = async () => {
      await load();
      if (!stopped) timer = setTimeout(() => void poll(), selection?.pending ? 1000 : player.selecting ? 3000 : 10000);
    };
    void poll();
    return () => { stopped = true; alive.current = false; generation.current++; clearTimeout(timer); };
  }, [client, visible, player.selecting, player.active, selection?.device.id, selection?.pending, selection?.error]);
  const select = (device: Device) => {
    generation.current++;
    void run(() => client.command('transfer', device.id), () => void load());
  };
  return <>
    <p className="sp-message">{texts.intro}</p>
    {player.selecting && <p className="sp-status" role="status">{texts.selecting}</p>}
    {player.selectionError && <p className="sp-message" role="status">{player.selectionError}</p>}
    {selection?.error && <p className="sp-message" role="alert">{selection.error}</p>}
    {devices?.map(device => {
      const pending = !!selection?.pending && selection.device.id === device.id;
      const waiting = !!selection?.waitingForTrack && selection.device.id === device.id;
      const active = device.active && !pending;
      return <Action key={device.id} label={texts.listenOn(device.name)} selected={active} className={`sp-device-row ${active ? 'active' : ''}`}
        disabled={busy || device.restricted || pending} onClick={() => select(device)}>
        <Icon name="device" size={26}/>
        <div>
          <strong>{device.name}</strong>
          <p>{pending ? texts.connecting : waiting ? texts.waiting : device.restricted ? texts.restricted : device.active ? texts.current : device.type}</p>
        </div>
        {active && <Icon name="check" size={17}/>}
      </Action>;
    })}
    {devices?.length === 0 && !player.selecting && <p className="sp-message">{texts.none}</p>}
    {error && <p className="sp-message" role="alert">{error}</p>}
    <Action label={texts.refresh} className="sp-secondary" onClick={() => void load()}>{texts.refresh}</Action>
    <div className="sp-divider"/>
    <h3>{texts.handheld}</h3>
    <p className="sp-message">{player.installed ? texts.installed : texts.notInstalled}</p>
    <Action label={texts.setup} className="sp-secondary" onClick={settings}>{texts.setup}</Action>
  </>;
}
