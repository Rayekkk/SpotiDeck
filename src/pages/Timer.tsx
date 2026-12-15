// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useState } from 'react';
import { Action, Input } from '../platform';
import { MenuRow, formatTime } from '../components/media';
import { useClock } from '../state/hooks';
import type { Run } from '../state/snapshot';
import { timer } from '../texts';
import type { Client, Snapshot } from '../types';

export function Timer({ snapshot, client, run, busy, visible }: { snapshot: Snapshot; client: Client; run: Run; busy: boolean; visible: boolean }) {
  const [minutes, setMinutes] = useState('30');
  const now = useClock(visible);
  const state = snapshot.sleepTimer;
  const remaining = state?.endsAt ? Math.max(0, state.endsAt - now) : 0;
  const valid = /^\d+$/.test(minutes) && Number(minutes) >= 1 && Number(minutes) <= 240;
  return <>
    <p className="sp-message">{timer.intro}</p>
    <p className="sp-status" role="status">{state?.active ? timer.remaining(formatTime(remaining)) : timer.off}</p>
    {[15, 30, 45, 60, 90].map((value, i) => <MenuRow key={value} label={timer.pauseAfter(value)} icon="clock" preferredFocus={i === 0}
      disabled={busy} onClick={() => void run(() => client.timer(value))}/>)}
    <div className="sp-settings">
      <label>{timer.customLabel}</label>
      <Input label={timer.customField} value={minutes} onChange={setMinutes}/>
      <Action label={timer.setLabel} className="sp-secondary" disabled={busy || !valid}
        onClick={() => void run(() => client.timer(Number(minutes)))}>{timer.set}</Action>
    </div>
    {state?.active && <Action label={timer.cancelLabel} className="sp-secondary" disabled={busy}
      onClick={() => void run(() => client.timer(0))}>{timer.cancel}</Action>}
    {state?.error && <p className="sp-message" role="alert">{state.error}</p>}
  </>;
}
