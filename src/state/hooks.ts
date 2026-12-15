// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useCallback, useEffect, useRef, useState } from 'react';

/** A function with a fixed identity that always runs the latest render's version, so memoized pages skip renders. */
export function useStable<A extends unknown[], R>(fn: (...args: A) => R): (...args: A) => R {
  const latest = useRef(fn);
  latest.current = fn;
  return useCallback((...args: A) => latest.current(...args), []);
}

/** The current time, ticking every second only while `active`; `reset` changes read the clock again. */
export function useClock(active: boolean, reset?: unknown) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    setNow(Date.now());
    if (!active) return;
    const clock = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(clock);
  }, [active, reset]);
  return now;
}
