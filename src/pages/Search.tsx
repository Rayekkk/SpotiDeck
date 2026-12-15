// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { memo } from 'react';
import { Action, Group, Input } from '../platform';
import { Empty, IconButton, MediaRow, MenuRow, PageStatus, isPlayable } from '../components/media';
import { useRemembered } from '../state/navigation';
import type { Run } from '../state/snapshot';
import { usePage } from '../state/usePage';
import { media, search } from '../texts';
import type { Client, Media, MediaKind } from '../types';

const filters: MediaKind[][] = [['track', 'playlist', 'album'], ['artist', 'show', 'episode']];

export const Search = memo(function Search({ client, open, options, command, busy, current, history, run }: {
  client: Client; open(item: Media): void; options(item: Media): void; command(name: string, value?: unknown): void; busy: boolean;
  current?: string; history: string[]; run: Run;
}) {
  // Remembered while an album, artist or Options page covers the results.
  const [input, setInput] = useRemembered('search-input', '');
  const [query, setQuery] = useRemembered('search-query', '');
  const [kind, setKind] = useRemembered<MediaKind>('search-kind', 'track');
  const submit = () => setQuery(input.trim());
  const data = usePage(`search-${query}-${kind}`, offset => client.search(query, kind, offset), query.length > 0);
  return <>
    <Group flow="row" className="sp-searchbar">
      <Input value={input} label={search.field} placeholder={search.placeholder} onChange={setInput} onSubmit={submit}/>
      <IconButton icon="search" label={search.find} onClick={submit} disabled={!input.trim()}/>
    </Group>
    {filters.map((row, i) => <Group key={i} flow="row" className="sp-filters">
      {row.map(value => <Action label={search.kinds[value]} className="sp-chip" selected={kind === value} key={value}
        onClick={() => setKind(value)}>{search.kinds[value]}</Action>)}
    </Group>)}
    {!query ? <>
      <p className="sp-message">{search.intro}</p>
      {history.length > 0 && <>
        <h3 className="sp-section-heading">{search.recent}</h3>
        {history.map(value => <MenuRow key={value} label={value} icon="clock"
          onClick={() => { setInput(value); setQuery(value); }}/>)}
        <Action label={search.clearHistory} className="sp-small-link" disabled={busy}
          onClick={() => void run(() => client.preferences('clear_search_history'))}>{search.clearHistory}</Action>
      </>}
    </> : <>
      <p className="sp-hint">{media.hint}</p>
      <div className="sp-list">
        {data.page?.items.map((item, i) => <MediaRow key={`${item.id}-${i}`} item={item} current={current} onOpen={() => open(item)}
          onQueue={isPlayable(item) ? () => command('queue', item.uri) : undefined} onOptions={() => options(item)}
          disabled={busy && isPlayable(item)}/>)}
      </div>
      {data.page?.items.length === 0 && <Empty icon="search" title={search.noResults}><p>{search.noResultsHint}</p></Empty>}
      <PageStatus data={data}/>
    </>}
  </>;
});
