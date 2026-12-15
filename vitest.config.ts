// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { defineConfig, mergeConfig } from 'vitest/config';
import preview from './vite.config';

export default mergeConfig(preview, defineConfig({
  test: { root: '.', environment: 'jsdom', include: ['tests/**/*.test.ts', 'tests/**/*.test.tsx'],
    // the shared panel parts import @decky/ui too: through the same alias
    server: { deps: { inline: [/@rayek[\\/]deckykit/] } } },
}));
