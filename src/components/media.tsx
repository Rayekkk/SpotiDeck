// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useEffect, useState } from 'react';
import type { ReactNode } from 'react';
import { Action, Group } from '../platform';
import { Icon } from '../icons';
import type { IconName } from '../icons';
import type { PageData } from '../state/usePage';
import { common, media } from '../texts';
import type { Media } from '../types';

export const liked: Media = { id: 'liked', uri: '', kind: 'playlist', title: media.likedTitle, subtitle: media.likedSubtitle, image: null };
export const isPlayable = (item: Media) => item.kind === 'track' || item.kind === 'episode';
export const formatTime = (ms: number) => {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
};

export function Cover({ item, className = '', small = false }: { item: Media | null; className?: string; small?: boolean }) {
  const [failed, setFailed] = useState(false);
  useEffect(() => setFailed(false), [item?.image]);
  return <div className={`sp-cover ${small ? 'small' : ''} ${item?.id === 'liked' ? 'liked' : ''} ${className}`}>
    {item?.image && !failed
      ? <img src={item.image} alt="" loading="lazy" onError={() => setFailed(true)}/>
      : <Icon name={item?.id === 'liked' ? 'heart' : 'music'} size={small ? 22 : 40}/>}
  </div>;
}

export function IconButton({ icon, label, onClick, disabled, active, children, preferredFocus }: {
  icon: IconName; label: string; onClick(): void; disabled?: boolean; active?: boolean; children?: ReactNode; preferredFocus?: boolean;
}) {
  return <Action label={label} preferredFocus={preferredFocus} className={`sp-icon-button ${active ? 'is-on' : ''}`}
    disabled={disabled} selected={active} onClick={onClick}>
    <Icon name={icon}/>{children}
  </Action>;
}

export function Empty({ icon = 'music', title, children }: { icon?: IconName; title: string; children: ReactNode }) {
  return <div className="sp-empty"><Icon name={icon} size={38}/><h2>{title}</h2>{children}</div>;
}

export function PageStatus({ data }: { data: PageData }) {
  return <>
    {data.error && <div role="alert" className="sp-message">
      {data.error}
      <Action label={common.tryAgain} className="sp-secondary" onClick={() => void data.load(data.page?.next ?? 0)}>{common.tryAgain}</Action>
    </div>}
    {data.loading && <div role="status" className="sp-loading">{common.loadingMusic}</div>}
    {!data.loading && !data.error && data.page?.next != null
      && <Action label={common.loadMore} className="sp-secondary sp-load-more" onClick={() => void data.load(data.page!.next!)}>{common.loadMore}</Action>}
  </>;
}

/** A song, episode or collection; its Options button only opens a page, so it never waits for a running action. */
export function MediaRow({ item, current, onOpen, onQueue, onOptions, disabled, preferredFocus, label }: {
  item: Media; current?: string; onOpen(): void; onQueue?(): void; onOptions?(): void; disabled?: boolean; preferredFocus?: boolean; label?: string;
}) {
  return <Group flow="row" className="sp-media-row">
    <Action label={label ?? (isPlayable(item) ? media.play(item.title) : media.open(item.title))}
      className={`sp-row ${current === item.uri ? 'current' : ''}`} onClick={onOpen}
      onSecondary={onQueue} secondaryLabel={media.addToQueue} preferredFocus={preferredFocus} disabled={disabled || item.playable === false}>
      <Cover item={item} small/>
      <div className="sp-row-text">
        <strong>{item.title}</strong>
        <span className="sp-muted">{item.explicit && <b className="sp-explicit">{media.explicit}</b>}{item.subtitle}</span>
        {item.kind === 'episode' && (item.fullyPlayed || !!item.resumePosition)
          && <span className="sp-badge">{item.fullyPlayed ? media.played : media.resumeAt(formatTime(item.resumePosition!))}</span>}
      </div>
      {current === item.uri ? <Icon name="volume" size={16}/>
        : item.duration ? <span className="sp-duration">{formatTime(item.duration)}</span>
          : <Icon name="back" size={16} className="sp-chevron"/>}
    </Action>
    {onOptions && <IconButton icon="more" label={media.options(item.title)} onClick={onOptions}/>}
  </Group>;
}

export function MenuRow({ label, icon, onClick, value, disabled, selected, preferredFocus }: {
  label: string; icon: IconName; onClick(): void; value?: string; disabled?: boolean; selected?: boolean; preferredFocus?: boolean;
}) {
  return <Action label={label} className="sp-menu-row" onClick={onClick} disabled={disabled} selected={selected} preferredFocus={preferredFocus}>
    <Icon name={icon} size={20}/><span>{label}</span>{value ? <small>{value}</small> : <Icon name="back" size={16} className="sp-chevron"/>}
  </Action>;
}
