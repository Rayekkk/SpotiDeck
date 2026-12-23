// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { createContext, useContext, useEffect, useMemo, useRef, useState } from 'react';
import type { LibraryKind, Media, Page } from '../types';
import { useStable } from './hooks';

export type Route = 'main' | 'playlists' | 'albums' | 'search' | 'more' | 'collection' | 'queue' | 'devices' | 'settings'
  | 'library' | 'browse' | 'actions' | 'add-playlist' | 'create-playlist' | 'timer' | 'about';
export interface ItemContext { parent: Media; page: Page }
/** `section: 'player'`: Settings opened to set up the player, focused there. */
export interface Params { collection?: Media; kind?: LibraryKind; item?: Media; context?: ItemContext | null; section?: 'player' }
/** One page on the stack: `focus` is the control to focus when it shows again, `memory` its state while covered. */
export interface Entry { route: Route; focus: string; params: Params; memory: Map<string, unknown> }

const PAGE = 'page:';
const home = (): Entry => ({ route: 'main', focus: '', params: {}, memory: new Map() });

/** The state a page keeps while a subpage covers it, and a way to drop loaded lists after a change. `forgotten` counts
    those changes, for a list that is open again before the change was answered. */
interface Memory { values: Map<string, unknown>; forgotten: number; forget(...lists: string[]): void }
export const PageMemory = createContext<Memory>({ values: new Map(), forgotten: 0, forget() {} });

/** The panel's page stack: going back shows the page as it was left and focuses the control that opened the subpage. */
export function useNavigation() {
  const [stack, setStack] = useState<Entry[]>(() => [home()]);
  const [forgotten, setForgotten] = useState(0);
  const latest = useRef(stack);
  latest.current = stack;
  const entry = stack[stack.length - 1];
  const navigate = useStable((route: Route, from: string = '', params: Params = {}) => setStack(old => [
    ...old.slice(0, -1), { ...old[old.length - 1], focus: from }, { route, focus: '', params, memory: new Map() },
  ]));
  /** One page back; `focus` replaces the control remembered for it. */
  const back = useStable((focus?: string) => setStack(old => {
    if (old.length < 2) return [home()];
    const previous = old[old.length - 2];
    return [...old.slice(0, -2), focus ? { ...previous, focus } : previous];
  }));
  const reset = useStable(() => setStack([home()]));
  // A change made on a subpage makes the lists below it load again: those named, by default all (a playlist edit).
  const forget = useStable((...lists: string[]) => {
    for (const page of latest.current)
      for (const key of [...page.memory.keys()])
        if (key.startsWith(PAGE) && (!lists.length || lists.includes(key.slice(PAGE.length)))) page.memory.delete(key);
    setForgotten(old => old + 1);
  });
  const memory = useMemo(() => ({ values: entry.memory, forgotten, forget }), [entry.memory, forgotten, forget]);
  /** Whether `page` is the one shown: an answer that comes after the user left it must not go back once more. */
  const showing = useStable((page: Entry) => latest.current[latest.current.length - 1].memory === page.memory);
  return { entry, depth: stack.length, navigate, back, reset, showing, memory };
}

/** useState that survives while a subpage covers this page. */
export function useRemembered<T>(key: string, initial: T) {
  const { values } = useContext(PageMemory);
  const state = useState<T>(() => (values.has(key) ? (values.get(key) as T) : initial));
  useEffect(() => { values.set(key, state[0]); }, [values, key, state[0]]);
  return state;
}

export const useForget = () => useContext(PageMemory).forget;

/** A loaded list kept for this page; `forget` drops it. */
export function useListMemory(key: string) {
  const { values, forgotten } = useContext(PageMemory);
  const slot = PAGE + key;
  return {
    forgotten,
    kept: () => values.get(slot) as Page | undefined,
    keep: (page: Page) => values.set(slot, page),
  };
}
