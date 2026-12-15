// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
//
// Stand-in for @decky/api in the browser preview and the tests: the real module connects to Decky when imported.
export const toaster = { toast(toast: { title: string; body: string }) { console.info(toast.title, toast.body); } };
export const callable = (name: string) => () => Promise.reject(new Error(`${name} needs Decky; the preview uses its own client.`));
