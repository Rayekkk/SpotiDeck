import { defineConfig, mergeConfig } from 'vitest/config';
import preview from './vite.config';

export default mergeConfig(preview, defineConfig({
  test: { root: '.', environment: 'jsdom', include: ['tests/**/*.test.ts', 'tests/**/*.test.tsx'] },
}));
