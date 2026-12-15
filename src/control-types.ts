// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { createContext, useLayoutEffect, useState } from 'react';
import type { ReactNode, RefObject } from 'react';
export const FocusTarget = createContext('');
/** The control a page returns to, or '' when it is gone (signed in, the list changed): then the page's own preferred
 *  control takes the focus. Checked once, before the page is painted. */
export function useReturnTarget(target: string | undefined, root: RefObject<HTMLElement | null>) {
  const [shown, setShown] = useState(target);
  useLayoutEffect(() => {
    const present = !target || [...(root.current?.querySelectorAll('[aria-label]') ?? [])].some(e => e.getAttribute('aria-label') === target);
    setShown(present ? target : '');
  }, [target]);
  return shown;
}
export interface ActionProps { children: ReactNode; label: string; className?: string; onClick(): void; disabled?: boolean; selected?: boolean; preferredFocus?: boolean; onSecondary?(): void; secondaryLabel?: string }
export interface GroupProps { children: ReactNode; className?: string; onBack?(): void; flow?: 'row' | 'column'; focusTarget?: string }
export interface InputProps { value: string; label: string; placeholder?: string; secret?: boolean; onChange(value: string): void; onSubmit?(): void }
/** `dpadStep`: how far one D-pad press moves (default `step`), e.g. 10 s on the track position. */
export interface RangeProps { value: number; max: number; step?: number; dpadStep?: number; label: string; valueLabel?: string; hideLabel?: boolean; edgeLabels?: [string, string]; disabled?: boolean; onChange(value: number): void }
