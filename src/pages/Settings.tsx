// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { useEffect, useState } from 'react';
import QRCode from 'qrcode';
import { Action, Group, Input, openExternal } from '../platform';
import { formatTime, MenuRow } from '../components/media';
import { useClock } from '../state/hooks';
import type { Run } from '../state/snapshot';
import { common, formatDate, settings as texts, titles } from '../texts';
import type { AudioState, Client, PasteSession, Snapshot } from '../types';

declare const __PLUGIN_VERSION__: string;  // plugin.json's version, put in place by rollup.config.js

/** `from`: the section whose Paste from phone opened it, where the QR code shows. */
type Paste = PasteSession & { from: 'account' | 'player' };
// A paste code outlives this page: leaving Settings (B, the QAM closing) keeps its QR code until it ends.
const pastes = new WeakMap<Client, Paste | null>();
const CLIENT_ID = /^[a-fA-F0-9]{32}$/;

/** `focusPlayer`: opened to set up the player, so the player section takes the focus instead of Go back. */
export function Settings({ snapshot, client, run, busy, visible, onDisconnect, setAudioMode, focusPlayer = false, openAbout }: {
  snapshot: Snapshot; client: Client; run: Run; busy: boolean; visible: boolean; onDisconnect(): void; setAudioMode(mode: AudioState['mode']): void;
  focusPlayer?: boolean; openAbout(): void;
}) {
  const [clientId, setClientId] = useState(snapshot.clientId);
  const [key, setKey] = useState('');
  const [confirmSignOut, setConfirmSignOut] = useState(false);
  const [paste, setPaste] = useState<Paste | null>(() => pastes.get(client) ?? null);
  const [closing, setClosing] = useState(false);
  useEffect(() => { pastes.set(client, paste); }, [client, paste]);
  const [qr, setQr] = useState('');
  const [qrError, setQrError] = useState<string | null>(null);
  const now = useClock(visible && !!paste, paste);
  const { audio, player } = snapshot;
  // A Client ID sent from the phone fills the field.
  useEffect(() => setClientId(snapshot.clientId), [snapshot.clientId]);
  // Sent from the phone or cancelled: the backend has closed the page (an expired code stays to say so).
  useEffect(() => { if (!snapshot.pasting) setPaste(old => (old && Date.now() >= old.expiresAt ? old : null)); }, [snapshot.pasting]);
  useEffect(() => {
    let alive = true;
    setQr('');
    setQrError(null);
    // About 265 characters: QR version 10 at level L, the densest the handheld's screen shows sharply enough to scan.
    if (paste) void QRCode.toDataURL(paste.url, { width: 360, margin: 2, errorCorrectionLevel: 'L' })
      .then(value => { if (alive) setQr(value); }, () => { if (alive) setQrError(texts.qrFailed); });
    return () => { alive = false; };
  }, [paste?.url]);
  const pasteExpired = !!paste && now >= paste.expiresAt;
  const startPaste = (from: Paste['from']) => void run(async () => {
    const result = await client.pasteStart();
    setPaste({ ...result.paste, from });
    return result.state;
  });
  const pasteCode = (from: Paste['from']) => paste?.from === from && <div className="sp-paste">
    {pasteExpired ? <p role="status">{texts.pasteExpired}</p> : <>
      {qr && <img className="sp-qr" src={qr} alt={texts.pasteQr}/>}
      <p>{texts.pasteIntro}</p>
      <p role="status">{texts.expiresIn(formatTime(paste.expiresAt - now))}</p>
      <Action label={texts.pasteCancelLabel} className="sp-secondary" disabled={busy}
        onClick={() => void run(() => client.pasteCancel(), () => setPaste(null))}>{common.cancel}</Action>
    </>}
    {qrError && <p role="alert">{qrError}</p>}
  </div>;
  const id = clientId.trim();
  const connectReason = !id ? texts.needClientId : !CLIENT_ID.test(id) ? texts.badClientId : null;
  const begin = () => void run(async () => {
    const result = await client.connect(id);
    openExternal(result.connection.url);
    return result.state;
  });
  const connectText = snapshot.connecting ? texts.restart : snapshot.needsReauthorization ? texts.updatePermissions : texts.connect;
  const toggle = () => void run(() => client.player(player.running ? 'stop' : 'start'));
  // Switching away from a running Spotify app closes it (UI.md §6): asked first, inline like Sign out.
  const closesSpotify = player.engine === 'flatpak' && !!player.running;
  const useEngine = (engine: 'soloist' | 'flatpak') => { setClosing(false); void run(() => client.player('engine', engine)); };
  return <div className="sp-settings">
    <section>
      <h3>{texts.sliders}</h3>
      <Group flow="row" className="sp-filters">
        <Action label={texts.separateLabel} className="sp-chip" selected={audio.mode === 'separate'} disabled={busy || !audio.supported}
          onClick={() => setAudioMode('separate')}>{texts.separate}</Action>
        <Action label={texts.balanceLabel} className="sp-chip" selected={audio.mode === 'balance'} disabled={busy || !audio.supported}
          onClick={() => setAudioMode('balance')}>{texts.balance}</Action>
      </Group>
      <p>{audio.mode === 'separate' ? texts.separateHint : texts.balanceHint}</p>
    </section>
    <div className="sp-divider"/>
    <section>
      <h3>{texts.account}</h3>
      {snapshot.connected && <>
        <div className="sp-status">{texts.connectedAs(snapshot.profile?.name ?? texts.listener)}</div>
        <Action label={confirmSignOut ? texts.confirmSignOut : texts.signOut} className="sp-secondary" disabled={busy}
          onClick={() => (confirmSignOut ? void run(() => client.disconnect(), onDisconnect) : setConfirmSignOut(true))}>
          {confirmSignOut ? texts.confirmSignOut : texts.signOut}
        </Action>
        {confirmSignOut && <>
          <p role="status">{texts.signOutRemoves}</p>
          <Action label={common.cancel} className="sp-secondary" disabled={busy} onClick={() => setConfirmSignOut(false)}>{common.cancel}</Action>
        </>}
      </>}
      {(!snapshot.connected || snapshot.needsReauthorization) && <>
        {snapshot.needsReauthorization && <p role="status">{texts.reauthorize}</p>}
        <h4>{texts.stepApp}</h4>
        <p>{texts.stepAppText}</p>
        <Action label={texts.dashboardLabel} className="sp-secondary"
          onClick={() => openExternal('https://developer.spotify.com/dashboard')}>{texts.dashboard}</Action>
        <h4>{texts.stepRedirect}</h4>
        <p>{texts.stepRedirectText}</p>
        <code>{texts.redirect}</code>
        <p>{texts.redirectHint}</p>
        <h4>{texts.stepClientId}</h4>
        <Input label={texts.clientIdField} value={clientId} placeholder={texts.clientIdPlaceholder} onChange={setClientId}/>
        <Action label={texts.pasteClientIdLabel} className="sp-secondary" disabled={busy} onClick={() => startPaste('account')}>
          {texts.pasteFromPhone}
        </Action>
        {pasteCode('account')}
        <h4>{texts.stepConnect}</h4>
        <Action label={connectText} className="sp-primary" disabled={busy || !!connectReason} onClick={begin}>
          {connectText}
        </Action>
        {connectReason && <p>{connectReason}</p>}
        {snapshot.connecting && <>
          <p role="status">{texts.finishInBrowser}</p>
          <Action label={texts.cancelLabel} className="sp-secondary" disabled={busy}
            onClick={() => void run(() => client.cancelConnect())}>{texts.cancel}</Action>
        </>}
        <p>{texts.premium}</p>
      </>}
    </section>
    <div className="sp-divider"/>
    <section>
      <h3>{texts.listenHere}</h3>
      <p>{texts.listenHereIntro}</p>
      <Group flow="row" className="sp-filters">
        <Action label={texts.soloistLabel} className="sp-chip" selected={player.engine !== 'flatpak'} disabled={busy}
          preferredFocus={focusPlayer && player.engine !== 'flatpak'}
          onClick={() => (closesSpotify ? setClosing(true) : useEngine('soloist'))}>{texts.soloist}</Action>
        <Action label={texts.flatpakLabel} className="sp-chip" selected={player.engine === 'flatpak'} disabled={busy}
          preferredFocus={focusPlayer && player.engine === 'flatpak'}
          onClick={() => useEngine('flatpak')}>{texts.flatpak}</Action>
      </Group>
      {closing && closesSpotify && <div className="sp-message" role="alert">
        <p>{texts.closeSpotify}</p>
        <Action label={texts.confirmClose} className="sp-primary" disabled={busy} preferredFocus onClick={() => useEngine('soloist')}>
          {texts.confirmClose}
        </Action>
        <Action label={common.cancel} className="sp-secondary" onClick={() => setClosing(false)}>{common.cancel}</Action>
      </div>}
      <p>{texts.engines}</p>
      {!player.supported ? <p>{texts.unsupported}</p> : player.engine === 'flatpak' ? <>
        <p>{texts.flatpakIntro}</p>
        {!player.installed ? <>
          <p>{texts.installFlatpak}</p>
          <Action label={texts.startSpotify} className="sp-secondary" disabled={busy}
            onClick={() => void run(() => client.player('start'))}>{texts.startSpotify}</Action>
        </> : <>
          <Action label={texts.openAppLabel} className="sp-primary" disabled={busy} onClick={() => void run(() => client.player('open'))}>
            {texts.openApp}
          </Action>
          <Action label={player.running ? texts.stopSpotify : texts.startSpotify} className="sp-secondary" disabled={busy} onClick={toggle}>
            {player.running ? texts.stopSpotify : texts.startSpotify}
          </Action>
          {!player.linked && <p>{texts.linkFlatpak}</p>}
          {player.linked && <p className="sp-status">{texts.linked}</p>}
          <p>{texts.offline}</p>
          <p>{texts.keepsRunning}</p>
        </>}
      </> : <>
        <Action label={texts.aboutSoloistLabel} className="sp-small-link"
          onClick={() => openExternal('https://developer.spotify.com/documentation/soloist')}>{texts.aboutSoloist}</Action>
        {!player.installed
          ? <Action label={texts.install} className="sp-secondary" disabled={busy} onClick={() => void run(() => client.player('install'))}>
            {busy ? texts.working : texts.install}
          </Action>
          : <div className="sp-status">{texts.installed}</div>}
        {player.installed && player.buildValidUntil && <div className="sp-status">{texts.validUntil(formatDate(player.buildValidUntil))}</div>}
        <p>{texts.keyIntro}</p>
        <Action label={texts.keyDocs} className="sp-small-link"
          onClick={() => openExternal('https://developer.spotify.com/documentation/soloist/concepts/authentication')}>{texts.keyDocs}</Action>
        <label>{player.hasKey ? texts.replaceKey : texts.key}</label>
        <Input label={texts.keyField} value={key} placeholder={player.hasKey ? texts.keySaved : texts.keyPlaceholder} onChange={setKey}/>
        <Action label={texts.saveKey} className="sp-secondary" disabled={busy || !key.trim()}
          onClick={() => void run(() => client.player('key', key.trim()), () => setKey(''))}>{texts.saveKey}</Action>
        <Action label={texts.pasteKeyLabel} className="sp-secondary" disabled={busy} onClick={() => startPaste('player')}>
          {texts.pasteFromPhone}
        </Action>
        {pasteCode('player')}
        {player.installed && <Action label={player.running ? texts.stopPlayer : texts.startPlayer} className="sp-primary"
          disabled={busy || !player.hasKey} onClick={toggle}>{player.running ? texts.stopPlayer : texts.startPlayer}</Action>}
        {player.running && <p>{texts.pair}</p>}
        {player.installed && <Action label={texts.update} className="sp-small-link" disabled={busy}
          onClick={() => void run(() => client.player('update'))}>{texts.update}</Action>}
        <p>{texts.expiry}</p>
      </>}
      {player.error && <p role="alert">{player.error}</p>}
    </section>
    <div className="sp-menu">
      <MenuRow label={titles.about} icon="more" value={texts.aboutRow(__PLUGIN_VERSION__)} onClick={openAbout}/>
    </div>
  </div>;
}
