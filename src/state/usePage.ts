// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useEffect, useRef, useState } from 'react';
import type { Page, PageOffset } from '../types';
import { useListMemory } from './navigation';
import { failureText } from './snapshot';

/** A paged list: a newer key or an unmount drops older answers; pages loaded before a subpage opened stay. */
export function usePage(key: string, loader: (offset: PageOffset) => Promise<Page>, enabled = true) {
  const memory = useListMemory(key);
  const [page, setPage] = useState<Page | null>(() => memory.kept() ?? null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const generation = useRef(0);
  const pending = useRef(false);
  const currentLoader = useRef(loader);
  currentLoader.current = loader;
  async function load(offset: PageOffset = 0, background = false) {
    if (pending.current) return;
    pending.current = true;
    const current = generation.current;
    if (!background) setLoading(true);
    setError(null);
    try {
      const next = await currentLoader.current(offset);
      if (generation.current === current) setPage(old => {
        const shown = offset ? { ...next, items: [...(old?.items ?? []), ...next.items] } : next;
        memory.keep(shown);
        return shown;
      });
    } catch (failure) {
      if (generation.current !== current) return;
      if (!offset && !memory.kept()) setPage(null);  // forgotten: the next page must not join these outdated rows
      setError(failureText(failure));
    } finally {
      if (generation.current === current) { pending.current = false; setLoading(false); }
    }
  }
  useEffect(() => {
    generation.current++;
    pending.current = false;
    const kept = memory.kept();
    setPage(kept ?? null);
    setError(null);
    setLoading(false);
    if (enabled && !kept) void load();
    return () => { generation.current++; pending.current = false; };
  }, [key, enabled]);
  const forgotten = useRef(memory.forgotten);
  useEffect(() => {
    if (forgotten.current === memory.forgotten) return;
    forgotten.current = memory.forgotten;
    if (!enabled || memory.kept()) return;
    generation.current++;
    pending.current = false;
    void load();
  }, [memory.forgotten]);
  return { page, error, loading, load };
}
export type PageData = ReturnType<typeof usePage>;
