// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';
import { readFileSync } from 'node:fs';
import { fileURLToPath, URL } from 'node:url';

// The browser preview and the tests stand in for rollup.config.js: Decky's platform layer, @decky/api, @decky/ui and the build constant.
const { version } = JSON.parse(readFileSync(new URL('./plugin.json', import.meta.url), 'utf8'));
export default defineConfig({
  root: 'preview',
  plugins: [react()],
  define: { __PLUGIN_VERSION__: JSON.stringify(version) },
  resolve: { alias: [
    { find: /^(?:\.\.?\/)+platform$/, replacement: fileURLToPath(new URL('./preview/platform.tsx', import.meta.url)) },
    { find: /^@decky\/api$/, replacement: fileURLToPath(new URL('./preview/decky-api.ts', import.meta.url)) },
    { find: /^@decky\/ui$/, replacement: fileURLToPath(new URL('./preview/decky-ui.tsx', import.meta.url)) },
  ] },
  build: { outDir: '../build/preview', emptyOutDir: true },
  server: { port: 5173, strictPort: true },
});
