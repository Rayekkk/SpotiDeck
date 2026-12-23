// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useEffect, useRef, useState } from 'react';
import { balanceVolumes } from '../audio';
import { Range } from '../platform';
import { player } from '../texts';
import { formatTime } from './media';

/** `unknown`: the value is not known, so none is shown until the user sets one.
 * A slider that sends its last value 350 ms after movement stops, one change at a time, and then follows the state. */
export function DeferredRange({ value, max, step, dpadStep, label, disabled, unknown, change, kind = 'percent' }: {
  value: number; max: number; step?: number; dpadStep?: number; label: string; disabled?: boolean; unknown?: boolean; change(value: number): Promise<void>;
  kind?: 'percent' | 'time' | 'balance';
}) {
  const [draft, setDraft] = useState(value);
  const [settled, setSettled] = useState(0);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const desired = useRef<number | null>(null);
  const sending = useRef(false);
  const alive = useRef(true);
  const current = useRef({ change, disabled });
  current.current = { change, disabled };
  useEffect(() => {
    if (!timer.current && !sending.current && desired.current === null) setDraft(value);
  }, [value, settled]);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      desired.current = null;
      if (timer.current) clearTimeout(timer.current);
    };
  }, []);
  useEffect(() => {
    if (!disabled) return;
    if (timer.current) clearTimeout(timer.current);
    timer.current = null;
    desired.current = null;
    setDraft(value);
  }, [disabled]);
  async function flush() {
    if (sending.current || !alive.current || current.current.disabled || desired.current === null) return;
    const next = desired.current;
    desired.current = null;
    sending.current = true;
    try {
      await current.current.change(next);
    } finally {
      sending.current = false;
      if (alive.current) {
        if (desired.current !== null && !timer.current) void flush();
        else setSettled(old => old + 1);
      }
    }
  }
  const volumes = balanceVolumes(draft);
  return <Range value={draft} max={Math.max(1, max)} step={step} dpadStep={dpadStep} label={label} disabled={disabled}
    hideLabel={kind === 'time'} valueLabel={kind !== 'percent' ? undefined : unknown && draft === value ? player.unknown : player.percent(Math.round(draft))}
    edgeLabels={kind === 'time' ? [formatTime(draft), formatTime(max)]
      : kind === 'balance' ? [player.game(Math.round(volumes.other)), player.spotify(Math.round(volumes.spotify))] : undefined}
    onChange={next => {
      setDraft(next);
      desired.current = next;
      if (timer.current) clearTimeout(timer.current);
      timer.current = setTimeout(() => { timer.current = null; void flush(); }, 350);
    }}/>;
}
