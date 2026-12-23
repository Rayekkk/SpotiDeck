// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useEffect, useState } from 'react';
import { AboutPage, UpdateSection, UpdateBanner } from '@rayek/deckykit/frontend/about';
import type { UpdateController } from '@rayek/deckykit/frontend/about';
import { ClientError } from './client';
import { Action, Group } from './platform';
import { Icon } from './icons';
import { Empty, IconButton, isPlayable } from './components/media';
import { PageMemory, useNavigation } from './state/navigation';
import type { ItemContext, Params, Route } from './state/navigation';
import { useClock, useStable } from './state/hooks';
import { useSnapshot } from './state/snapshot';
import { styles } from './style';
import { about, common, devices, home, libraryLabels, media, titles } from './texts';
import type { Client, LibraryKind, Media } from './types';
import { Devices } from './pages/Devices';
import { AddToPlaylist, CreatePlaylist, ItemActions } from './pages/ItemActions';
import { Collection, Library, LibraryMenu, Queue } from './pages/Library';
import { Home, More, localPlayerNote } from './pages/Home';
import { QuietApps } from './pages/Player';
import { Search } from './pages/Search';
import { Settings } from './pages/Settings';
import { Timer } from './pages/Timer';

declare const __PLUGIN_VERSION__: string;  // plugin.json's version, put in place by rollup.config.js

const noHistory: string[] = [];
// Errors after which playing a queued song again outside its context cannot help.
const refusals = new Set(['rate_limit', 'restricted', 'auth', 'pending', 'no_device']);

/** `updates`: the plugin instance's updater (About, and the first read's failure); without it About has no Updates. */
export function App({ client, updates, visible = true }: { client: Client; updates?: UpdateController; visible?: boolean }) {
  const { snapshot, snapshotError, retryUntil, error, setError, busy, refresh, run, adjustMusic, adjustAudio, setAudioMode } = useSnapshot(client, visible);
  const { entry, depth, navigate: go, back, reset, showing, memory } = useNavigation();
  const [notice, setNotice] = useState<string | null>(null);
  useEffect(() => {
    if (!notice) return;
    const timer = setTimeout(() => setNotice(null), 3500);
    return () => clearTimeout(timer);
  }, [notice]);
  const { route, params } = entry;
  const navigate = useStable((next: Route, from: string = '', nextParams: Params = {}) => { go(next, from, nextParams); setError(null); });
  const goBack = useStable(() => { back(); setError(null); });
  // Only from the page that asked: the user may have left it before the answer.
  const done = (focus?: string) => { if (showing(entry)) { back(focus); setError(null); } };
  const openMedia = useStable((item: Media) => {
    if (isPlayable(item)) void run(() => client.command('play', {
      uri: item.uri,
      ...(item.source === 'liked' ? { source: 'liked', position: item.position }
        : item.contextUri ? { contextUri: item.contextUri, position: item.position } : {}),
      ...(item.kind === 'episode' && item.resumePosition ? { positionMs: item.resumePosition } : {}),
    }));
    else navigate('collection', media.open(item.title), { collection: item });
  });
  // A queued song plays inside the album or playlist playing now, so the rest of it stays next.
  const playQueued = useStable((item: Media) => {
    const context = snapshot?.playback?.contextUri;
    if (!context || !/^spotify:(album|playlist):/.test(context)) return openMedia(item);
    // A song queued by hand is not in that context: it plays on its own, as before.
    void run(() => client.command('play', { uri: item.uri, contextUri: context }).catch((error: unknown) => {
      // A refusal that is not about the song's place in that context would only repeat and hide its message.
      if (error instanceof ClientError && refusals.has(error.code)) throw error;
      return client.command('play', { uri: item.uri });
    }));
  });
  const showOptions = useStable((item: Media, context: ItemContext | null = null) =>
    navigate('actions', media.options(item.title), { item, context }));
  const command = useStable((name: string, value?: unknown) => void run(() => client.command(name, value), () => {
    if (name === 'queue') setNotice(common.addedToQueue);
  }));
  const addToQueue = useStable((item: Media) => command('queue', item.uri));
  const createPlaylist = useStable(() => navigate('create-playlist', titles['create-playlist']));
  const openLibrary = useStable((kind: LibraryKind) => navigate('browse', libraryLabels[kind], { kind }));
  const playback = snapshot?.playback ?? null;
  const blocked = busy || !!snapshot?.deviceSelection?.pending;
  const canControl = !blocked && !!playback?.device && !playback.device.restricted;
  const current = playback?.track?.uri;
  const message = error || snapshotError || snapshot?.authError;
  // Spotify's rate limit: Try again counts down instead of doing nothing.
  const now = useClock(visible && retryUntil > Date.now(), retryUntil);
  const wait = Math.ceil((retryUntil - now) / 1000);
  const playerNote = snapshot && localPlayerNote(snapshot.player);
  const setup = route === 'settings' || route === 'about';
  const title = route === 'collection' ? params.collection?.title ?? titles.collection
    : route === 'browse' ? libraryLabels[params.kind ?? 'pinned']
      : route === 'actions' ? params.item?.title ?? titles.actions : titles[route];
  const page = (connected: NonNullable<typeof snapshot>) => {
    const pageProps = { client, run, busy };
    switch (route) {
      case 'main': return <Home {...pageProps} snapshot={connected} visible={visible} canControl={canControl} command={command}
        adjustMusic={adjustMusic} adjustAudio={adjustAudio} navigate={navigate}/>;
      case 'playlists': case 'albums': return <Library kind={route} client={client} open={openMedia} options={showOptions} current={current}
        create={route === 'playlists' ? createPlaylist : undefined}/>;
      case 'library': return <LibraryMenu open={openLibrary}/>;
      case 'browse': return <Library kind={params.kind ?? 'pinned'} client={client} open={openMedia} options={showOptions} queue={addToQueue} current={current}/>;
      case 'search': return <Search client={client} open={openMedia} options={showOptions} command={command} busy={blocked} current={current}
        history={connected.searchHistory ?? noHistory} run={run}/>;
      case 'collection': return params.collection ? <Collection client={client} item={params.collection} play={openMedia} playQueued={playQueued} options={showOptions}
        command={command} run={run} busy={blocked} current={current} playing={!!playback?.contextUri && playback.contextUri === params.collection.uri}/> : null;
      case 'queue': return <Queue client={client} current={playback?.track} play={playQueued} busy={blocked}
        live={visible && !!connected.player.wsConnected && !!connected.player.active && !!playback?.playing} deviceId={playback?.device?.id}/>;
      case 'devices': return <Devices {...pageProps} settings={() => navigate('settings', devices.setup, { section: 'player' })} player={connected.player}
        selection={connected.deviceSelection} visible={visible}/>;
      case 'more': return <More {...pageProps} snapshot={connected} canControl={canControl} command={command} navigate={navigate}/>;
      case 'actions': return params.item ? <ItemActions {...pageProps} item={params.item} context={params.context ?? null} snapshot={connected}
        addPlaylist={() => navigate('add-playlist', titles['add-playlist'], { item: params.item })} done={done}/> : null;
      case 'add-playlist': return params.item ? <AddToPlaylist {...pageProps} item={params.item} create={createPlaylist}
        done={() => { memory.forget(); setNotice(common.addedToPlaylist); done(); }}/> : null;
      case 'create-playlist': return <CreatePlaylist {...pageProps}
        done={() => { memory.forget(); setNotice(common.playlistCreated); done(); }}/>;
      case 'timer': return <Timer {...pageProps} snapshot={connected} visible={visible}/>;
      default: return null;
    }
  };
  // Each page mounts fresh (Steam reads preferredFocus on mount); what it showed is restored from its memory.
  return <Group key={`${depth}:${route}`} className="sp-root" focusTarget={entry.focus} onBack={route !== 'main' ? goBack : undefined}>
    <style>{styles}</style>
    {route !== 'main' && <header className="sp-heading">
      <IconButton icon="back" label={common.goBack} onClick={goBack} preferredFocus={['search', 'devices', 'settings', 'about'].includes(route) && !params.section}/>
      <h2>{title}</h2>
    </header>}
    {updates && route === 'main' && <UpdateBanner controller={updates} onOpen={() => navigate('about', titles.about)}/>}
    {message && <div className="sp-banner" role="alert">
      <span>{message}</span>
      {error && <IconButton icon="close" label={common.dismissError} onClick={() => setError(null)}/>}
    </div>}
    {notice && <div className="sp-notice" role="status"><Icon name="check" size={15}/>{notice}</div>}
    <main className="sp-content">
      {!snapshot && !snapshotError && <div role="status" className="sp-loading">{common.loadingPanel}</div>}
      {!snapshot && snapshotError && <>
        <Action className="sp-secondary" label={wait > 0 ? common.tryAgainIn(wait) : common.tryAgain} disabled={wait > 0}
          onClick={() => void refresh()}>{wait > 0 ? common.tryAgainIn(wait) : common.tryAgain}</Action>
        {/* A plugin that cannot start can still be updated (UI.md §3). */}
        {updates && <UpdateSection controller={updates} version={__PLUGIN_VERSION__}/>}
      </>}
      {snapshot && <PageMemory.Provider value={memory}>
        {route === 'settings'
          ? <Settings snapshot={snapshot} client={client} run={run} busy={busy} visible={visible} setAudioMode={setAudioMode} onDisconnect={reset}
            focusPlayer={params.section === 'player'} openAbout={() => navigate('about', titles.about)}/>
          : route === 'about' ? <AboutPage name={about.name} version={__PLUGIN_VERSION__} description={about.description} license={about.license}
            source={about.source} notes={about.notes} credits={about.credits} updates={updates} home={snapshot.home}/>
          : !snapshot.connected ? <Empty icon="spotify" title={home.connect}>
            <p>{home.connectIntro}</p>
            <Action label={home.connect} className="sp-primary" preferredFocus onClick={() => navigate('settings', home.connect)}>{home.connect}</Action>
            <QuietApps audio={snapshot.audio} adjustAudio={adjustAudio}/>
          </Empty>
            : page(snapshot)}
        {snapshot.needsReauthorization && !setup && <div className="sp-message" role="status">
          {home.permissionsNeeded}
          <Action label={home.updatePermissionsLabel} className="sp-secondary"
            onClick={() => navigate('settings', home.updatePermissionsLabel)}>{home.updatePermissions}</Action>
        </div>}
        {route === 'main' && playerNote && <p className="sp-audio-message" role="status">{playerNote}</p>}
        {snapshot.deviceSelection?.error && route !== 'devices' && <p className="sp-message" role="status">{snapshot.deviceSelection.error}</p>}
        {snapshot.playbackError && !setup && <div className="sp-message" role="status">{snapshot.playbackError}</div>}
      </PageMemory.Provider>}
    </main>
  </Group>;
}
