// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { definePlugin, useQuickAccessVisible } from '@decky/api';
import { staticClasses } from '@decky/ui';
import { UpdateController } from '@rayek/deckykit/frontend/about';
import { App } from './App';
import { client } from './client';
import { SpotiDeckIcon } from './SpotiDeckIcon';
export default definePlugin(() => {
  // One updater per plugin instance: leaving About or closing the QAM keeps its progress.
  const updates = new UpdateController({ check: client.updatesCheck, download: client.updatesDownload, channels: true }, 'spotideck');
  updates.watch();
  function Content() { const visible = useQuickAccessVisible(); return <App client={client} updates={updates} visible={visible}/>; }
  return {
    name: 'SpotiDeck',
    titleView: <div className={staticClasses.Title}>SpotiDeck</div>,
    content: <Content/>, icon: <SpotiDeckIcon/>,
    alwaysRender: true,
    onDismount() { updates.dispose(); },
  };
});
