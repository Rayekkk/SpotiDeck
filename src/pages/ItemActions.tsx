// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useEffect, useState } from 'react';
import { Action, Input, openExternal } from '../platform';
import { Cover, MediaRow, MenuRow, PageStatus, isPlayable } from '../components/media';
import { useForget } from '../state/navigation';
import type { ItemContext } from '../state/navigation';
import { failureText } from '../state/snapshot';
import type { Run } from '../state/snapshot';
import { usePage } from '../state/usePage';
import { actions, common, media } from '../texts';
import type { Client, Media, MediaKind, Snapshot } from '../types';

/** The lists an item enters or leaves when it is saved. The others keep the pages already loaded. */
const savedLists: Record<MediaKind, string[]> = {
  track: ['library-liked', 'collection-liked'], album: ['library-albums'], playlist: ['library-playlists'],
  artist: ['library-artists'], show: ['library-shows'], episode: ['library-episodes'],
};

export function SaveRow({ client, item, run, busy }: { client: Client; item: Media; run: Run; busy: boolean }) {
  const [saved, setSaved] = useState<boolean | null>(null);
  const [failure, setFailure] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const forget = useForget();
  useEffect(() => {
    let alive = true;
    setSaved(null);
    setFailure(null);
    void client.libraryState([item.uri]).then(
      result => { if (alive) setSaved(result.states[item.uri] ?? false); },
      error => { if (alive) setFailure(failureText(error)); });
    return () => { alive = false; };
  }, [client, item.uri, attempt]);
  const target = actions.saveTarget(item.kind);
  return <>
    <MenuRow label={saved ? actions.remove(target) : actions.save(target)} icon={saved ? 'check' : 'heart'}
      value={saved === null ? actions.checking : saved ? actions.saved : common.add} disabled={busy || saved === null}
      onClick={() => void run(() => client.command(saved ? 'unsave' : 'save', item.uri), () => { forget(...savedLists[item.kind]); setSaved(!saved); })}/>
    {failure && <div className="sp-message" role="alert">
      {failure}
      <Action label={actions.retrySaved} className="sp-small-link" onClick={() => setAttempt(value => value + 1)}>{actions.checkAgain}</Action>
    </div>}
  </>;
}

export function ItemActions({ client, item, context, snapshot, run, busy, addPlaylist, done }: {
  client: Client; item: Media; context: ItemContext | null; snapshot: Snapshot; run: Run; busy: boolean; addPlaylist(): void;
  done(focus?: string): void;
}) {
  const [confirmRemove, setConfirmRemove] = useState(false);
  const forget = useForget();
  const pinned = snapshot.pins?.includes(item.uri) ?? false;
  const editable = context?.parent.kind === 'playlist' && context.parent.id !== 'liked' && context.page.editable === true;
  const position = item.position;
  const canEdit = editable && position !== undefined && !!context.page.snapshotId;
  const modify = (action: 'remove' | 'reorder', insertBefore?: number) => void run(() => client.playlist(action, {
    id: context!.parent.id, uri: item.uri, position, snapshotId: context!.page.snapshotId,
    ...(insertBefore !== undefined ? { insertBefore } : {}),
  }), () => { forget(); done(action === 'remove' ? media.play(context!.parent.title) : undefined); });
  return <>
    <div className="sp-collection-summary">
      <Cover item={item} small/>
      <div><p>{item.title}</p><span className="sp-muted">{item.subtitle}</span></div>
    </div>
    <SaveRow client={client} item={item} run={run} busy={busy}/>
    {!isPlayable(item) && <MenuRow label={pinned ? actions.unpin : actions.pin} icon="pin" value={pinned ? actions.pinned : common.add}
      disabled={busy} onClick={() => void run(() => client.pin(pinned ? 'remove' : 'add', item), () => forget('library-pinned'))}/>}
    {isPlayable(item) && <>
      <MenuRow label={actions.addToQueue} icon="queue" disabled={busy} onClick={() => void run(() => client.command('queue', item.uri), done)}/>
      <MenuRow label={actions.addToPlaylist} icon="plus" disabled={busy} onClick={addPlaylist}/>
    </>}
    {item.kind === 'episode' && <MenuRow label={actions.playFromStart} icon="play" disabled={busy}
      onClick={() => void run(() => client.command('play', { uri: item.uri, positionMs: 0 }), done)}/>}
    {canEdit && <>
      <div className="sp-divider"/>
      <h3 className="sp-section-heading">{actions.inPlaylist(context.parent.title)}</h3>
      <MenuRow label={actions.moveUp} icon="up" disabled={busy || position === 0} onClick={() => modify('reorder', position! - 1)}/>
      <MenuRow label={actions.moveDown} icon="down" disabled={busy || context.page.total == null || position! >= context.page.total - 1}
        onClick={() => modify('reorder', position! + 2)}/>
      <MenuRow label={confirmRemove ? actions.confirmRemove : actions.removeFromPlaylist} icon="close" disabled={busy}
        onClick={() => (confirmRemove ? modify('remove') : setConfirmRemove(true))}/>
    </>}
    <Action label={actions.openInSpotifyLabel} className="sp-small-link"
      onClick={() => openExternal(`https://open.spotify.com/${item.kind}/${item.id}`)}>{actions.openInSpotify}</Action>
  </>;
}

export function AddToPlaylist({ client, item, run, busy, create, done }: {
  client: Client; item: Media; run: Run; busy: boolean; create(): void; done(): void;
}) {
  const data = usePage('editable-playlists', offset => client.library('playlists', offset));
  const available = data.page?.items.filter(playlist => playlist.editable === true) ?? [];
  return <>
    <p className="sp-message">{actions.choosePlaylist(item.title)}</p>
    <div className="sp-list">
      {available.map((playlist, index) => <MediaRow key={playlist.uri} item={playlist} label={actions.addTo(playlist.title)}
        onOpen={() => void run(() => client.playlist('add', { id: playlist.id, uris: [item.uri] }), done)}
        disabled={busy} preferredFocus={index === 0}/>)}
    </div>
    {!data.loading && available.length === 0 && <p className="sp-message">{actions.noEditable}</p>}
    <PageStatus data={data}/>
    <Action label={actions.createPlaylist} className="sp-secondary" onClick={create}>{actions.createPlaylist}</Action>
  </>;
}

export function CreatePlaylist({ client, run, busy, done }: { client: Client; run: Run; busy: boolean; done(): void }) {
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const [isPublic, setPublic] = useState(false);
  const create = () => {
    if (name.trim()) void run(() => client.playlist('create', { name: name.trim(), description: description.trim(), public: isPublic }), done);
  };
  return <div className="sp-settings">
    <label>{actions.nameLabel}</label>
    <Input label={actions.nameLabel} value={name} onChange={setName} placeholder={actions.namePlaceholder} onSubmit={create}/>
    <label>{actions.descriptionLabel}</label>
    <Input label={actions.descriptionField} value={description} onChange={setDescription}/>
    <MenuRow label={actions.public} icon="library" value={isPublic ? common.on : common.off} selected={isPublic} disabled={busy}
      onClick={() => setPublic(!isPublic)}/>
    <Action label={actions.createLabel} className="sp-primary sp-play-all" disabled={busy || !name.trim()} onClick={create}>
      {actions.createPlaylist}
    </Action>
  </div>;
}
