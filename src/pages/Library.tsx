// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { memo, useEffect } from 'react';
import { Action, Group } from '../platform';
import { Icon } from '../icons';
import type { IconName } from '../icons';
import { Cover, MediaRow, MenuRow, PageStatus, isPlayable, liked } from '../components/media';
import type { ItemContext } from '../state/navigation';
import type { Run } from '../state/snapshot';
import { usePage } from '../state/usePage';
import { libraryLabels, library, media } from '../texts';
import type { Client, LibraryKind, Media } from '../types';

// Memoized pages: a status read or the playing track's clock does not redraw a long list.

const libraryIcon = (kind: LibraryKind): IconName => kind === 'pinned' ? 'pin' : kind.includes('artist') ? 'artist'
  : kind === 'shows' || kind === 'episodes' ? 'podcast' : kind === 'recent' ? 'clock' : kind === 'liked' ? 'heart' : 'library';

export function LibraryMenu({ open }: { open(kind: LibraryKind): void }) {
  return <div className="sp-menu">
    {(Object.keys(libraryLabels) as LibraryKind[]).map((kind, i) => <MenuRow key={kind} label={libraryLabels[kind]} icon={libraryIcon(kind)}
      preferredFocus={i === 0} onClick={() => open(kind)}/>)}
  </div>;
}

export const Library = memo(function Library({ client, kind, open, options, queue, current, create }: {
  client: Client; kind: LibraryKind; open(item: Media): void; options(item: Media): void; queue?(item: Media): void; current?: string; create?(): void;
}) {
  const data = usePage(`library-${kind}`, offset => client.library(kind, offset));
  return <>
    <div className="sp-list">
      {kind === 'playlists' && <MediaRow item={liked} onOpen={() => open(liked)} preferredFocus/>}
      {data.page?.items.map((item, i) => <MediaRow key={`${item.id}-${i}`} item={item} current={current}
        onOpen={() => (kind === 'liked' ? open({ ...item, source: 'liked' }) : open(item))}
        onQueue={queue && isPlayable(item) ? () => queue(item) : undefined} onOptions={() => options(item)}
        preferredFocus={kind !== 'playlists' && i === 0}/>)}
    </div>
    {create && <Action label={library.createPlaylist} className="sp-secondary" onClick={create}>
      <Icon name="plus" size={17}/>{library.createPlaylist}
    </Action>}
    {!data.loading && !data.error && data.page?.items.length === 0
      && <p className="sp-message">{kind === 'pinned' ? library.pinnedEmpty : library.empty}</p>}
    <PageStatus data={data}/>
  </>;
});

export const Collection = memo(function Collection({ client, item, play, playQueued, options, command, run, busy, current, playing }: {
  client: Client; item: Media; play(item: Media): void; playQueued(item: Media): void; options(item: Media, context?: ItemContext): void;
  command(name: string, value?: unknown): void; run: Run; busy: boolean; current?: string; playing?: boolean;
}) {
  const data = usePage(`collection-${item.id}`, offset => item.id === 'liked' ? client.library('liked', offset) : client.tracks(item, offset));
  // A playlist Spotify does not list (not the user's own or a collaboration) still plays as a whole.
  const hidden = !!data.page?.restricted;
  const select = (track: Media) => {
    if (!isPlayable(track)) { play(track); return; }
    if (item.id === 'liked') {
      command('play', { uri: track.uri, source: 'liked', position: track.position ?? data.page!.items.indexOf(track) });
      return;
    }
    if (item.kind === 'playlist' || item.kind === 'album') {
      command('play', {
        uri: track.uri, contextUri: track.contextUri ?? data.page?.contextUri ?? item.uri,
        position: track.position ?? data.page!.items.indexOf(track),
      });
      return;
    }
    play(track);
  };
  return <>
    <div className="sp-collection-summary">
      <Cover item={item} small/>
      <div>
        <p>{item.subtitle}</p>
        <span className="sp-muted">{data.page?.total != null ? library.count(data.page.total, item.kind) : ''}</span>
      </div>
    </div>
    {item.uri && <Group flow="row" className="sp-collection-controls">
      {(item.kind === 'album' || item.kind === 'playlist') && <Action label={media.play(item.title)} className="sp-primary sp-play-all"
        onClick={() => command('play', { uri: item.uri })} disabled={busy} preferredFocus>
        <Icon name="play" size={20}/>{library.play}
      </Action>}
      {hidden && <Action label={media.shuffle(item.title)} className="sp-secondary" disabled={busy}
        onClick={() => void run(async () => {
          // Soloist turns shuffle off when it loads a new context: shuffle after it starts, then skip to a random song.
          await client.command('play', { uri: item.uri });
          await client.command('shuffle', true);
          return client.command('next');
        })}>
        <Icon name="shuffle" size={20}/>{library.shuffle}
      </Action>}
      <Action label={media.options(item.title)} className="sp-secondary" onClick={() => options(item)}>
        <Icon name="more" size={20}/>{library.options}
      </Action>
    </Group>}
    {hidden ? <p className="sp-message">{library.tracksHidden}</p> : <p className="sp-hint">{media.hint}</p>}
    {hidden && playing && <UpNext client={client} play={playQueued} busy={busy} current={current}/>}
    <div className="sp-list">
      {data.page?.items.map((track, i) => <MediaRow key={`${track.id}-${i}`} item={{ ...track, image: track.image ?? item.image }}
        current={current} onOpen={() => select(track)} onQueue={isPlayable(track) ? () => command('queue', track.uri) : undefined}
        onOptions={() => options(track, { parent: item, page: data.page! })} disabled={busy && isPlayable(track)}
        preferredFocus={(!item.uri || item.kind === 'artist' || item.kind === 'show') && i === 0}/>)}
    </div>
    <PageStatus data={data}/>
  </>;
});

/** The queue of the playing hidden playlist: Spotify still tells what plays next. */
function UpNext({ client, play, busy, current }: { client: Client; play(item: Media): void; busy: boolean; current?: string }) {
  const data = usePage(`up-next-${current ?? ''}`, async () => ({ items: await client.queue(), next: null, total: null }));
  return <>
    <h3 className="sp-section-heading">{library.upNext}</h3>
    <div className="sp-list">
      {data.page?.items.map((track, i) => <MediaRow key={`${track.id}-${i}`} item={track} onOpen={() => play(track)} disabled={busy}/>)}
    </div>
    {data.page?.items.length === 0 && <p className="sp-message">{library.queueEmpty}</p>}
    <PageStatus data={data}/>
  </>;
}

export const Queue = memo(function Queue({ client, current, play, busy, live, deviceId }: {
  client: Client; current?: Media | null; play(item: Media): void; busy: boolean; live: boolean; deviceId?: string;
}) {
  const data = usePage(`queue-${deviceId ?? ''}`, async () => ({ items: await client.queue(), next: null, total: null }));
  useEffect(() => {
    if (!live) return;
    const timer = setInterval(() => void data.load(0, true), 2000);
    return () => clearInterval(timer);
  }, [client, live]);
  return <>
    {current && <>
      <h3 className="sp-section-heading">{library.nowPlaying}</h3>
      <MediaRow item={current} current={current.uri} onOpen={() => play(current)} disabled={busy}/>
    </>}
    <h3 className="sp-section-heading">{library.nextUp}</h3>
    <div className="sp-list">
      {data.page?.items.map((item, i) => <MediaRow key={`${item.id}-${i}`} item={item} onOpen={() => play(item)} disabled={busy}
        preferredFocus={i === 0}/>)}
    </div>
    {data.page?.items.length === 0 && <p className="sp-message">{library.queueEmpty}</p>}
    <PageStatus data={data}/>
  </>;
});
