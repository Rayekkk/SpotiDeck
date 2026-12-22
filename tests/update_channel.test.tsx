// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
//
// The plugin as Decky starts it, down to the calls it sends: TypeScript does not notice an argument a wrapper loses.
import type { ReactElement } from 'react';
import { afterEach, expect, it, vi } from 'vitest';
import { cleanup, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

const { rpc } = vi.hoisted(() => ({ rpc: vi.fn() }));
vi.mock('@decky/api', () => ({
  callable: (name: string) => (...args: unknown[]) => rpc(name, ...args),
  definePlugin: (plugin: unknown) => plugin,
  useQuickAccessVisible: () => true,
  toaster: { toast() {} },
}));
import factory from '../src/index';
import { previewClient } from '../preview/fixtures';

afterEach(cleanup);

it('sends the update channel chosen in About with every check and download', async () => {
  const state = await previewClient().snapshot();
  rpc.mockImplementation(async (name: string, ...args: string[]) => {
    if (name === 'updates_check') {
      const latest_version = args[0] === 'beta' ? '9.1.0-pre.1' : '9.0.0';
      return { ok: true, current_version: '3.0.0', latest_version, update_available: true, download_available: true };
    }
    return name === 'updates_download' ? { ok: false, error: 'The disk is full.' } : { ok: true, state };
  });
  const args = (name: string) => rpc.mock.calls.filter(call => call[0] === name).map(call => call.slice(1));
  const plugin = (factory as unknown as () => { content: ReactElement; onDismount(): void })();
  render(plugin.content);
  await userEvent.click(await screen.findByRole('button', { name: 'More' }));
  await userEvent.click(screen.getByRole('button', { name: 'Settings' }));
  await userEvent.click(screen.getByRole('button', { name: 'About' }));
  await userEvent.click(await screen.findByRole('button', { name: 'Update to 9.0.0' }));
  await userEvent.selectOptions(screen.getByRole('combobox', { name: 'Update channel' }), 'beta');
  await userEvent.click(await screen.findByRole('button', { name: 'Update to 9.1.0-pre.1' }));
  expect(args('updates_check')).toEqual([['stable'], ['beta']]);
  expect(args('updates_download')).toEqual([['9.0.0', 'stable'], ['9.1.0-pre.1', 'beta']]);
  plugin.onDismount();
});
