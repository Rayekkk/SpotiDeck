// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! Spotify's Web API and sign-in: PKCE in the handheld's browser with the callback on
//! `http://127.0.0.1:43891/callback`, the refresh token kept in the account file, a shared 429 back-off, and every
//! Spotify error as a sentence for the panel. Nothing of a token, a callback or a response body reaches a log.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use dk::net::{NetError, Options, Redirects, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::media::Maybe;
use crate::sp::{code, mono, now_ms, retry_after, sp, sp_retry, spe, urlencode, wall};
use crate::store::{Store, not_saved};

pub const API: &str = "https://api.spotify.com/v1";
const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const HOSTS: &[&str] = &["api.spotify.com", "accounts.spotify.com"];
const REFRESH_FAILURE_COOLDOWN: f64 = 2.0;
/// The pause after a refresh that Spotify refused without saying that the sign-in has ended: it may last.
const REFRESH_REFUSED_SECONDS: i64 = 15;
pub const REDIRECT: &str = "http://127.0.0.1:43891/callback";
const REDIRECT_HOST: &str = "127.0.0.1:43891";
const SIGN_IN_SECONDS: u64 = 300;
const BODY_LIMIT: usize = 8 * 1024 * 1024;
pub const SCOPES: &str = "user-read-private user-read-playback-state user-modify-playback-state \
user-read-currently-playing playlist-read-private playlist-read-collaborative user-library-read user-library-modify \
user-follow-read user-follow-modify user-read-recently-played user-top-read user-read-playback-position \
playlist-modify-public playlist-modify-private";

/// A sentence for the `error` Spotify sends back to the redirect URI instead of a code.
pub fn callback_error(code: &str) -> &'static str {
    match code {
        "access_denied" => {
            "Spotify sign-in was cancelled. Select Connect to Spotify and choose Agree on Spotify's page."
        }
        _ => {
            "Spotify refused this sign-in. Check that your app uses Web API, then select Connect to Spotify again."
        }
    }
}

/// A sentence for a refused code exchange, from the OAuth error code only (the description can echo values).
pub fn token_error(data: &Value) -> &'static str {
    match data["error"].as_str() {
        Some("invalid_client") => {
            "Spotify does not recognize this Client ID. Copy it again from your app in the Spotify dashboard."
        }
        Some("invalid_grant") => {
            "This sign-in expired or was already used. Select Connect to Spotify to try again."
        }
        _ => "Spotify could not complete sign-in. Check the Client ID and redirect URI.",
    }
}

/// A sentence for a Web API 403, or None: Premium for playback, the app's user list in Development mode,
/// a command that does not fit what is playing.
pub fn denial(data: &Value) -> Option<&'static str> {
    let error = &data["error"];
    if error["reason"] == "PREMIUM_REQUIRED" {
        return Some("Spotify Premium is required to control playback.");
    }
    let message = error["message"].as_str()?.to_lowercase();
    // "User not registered in the Developer Dashboard", earlier "... the user may not be registered."
    if message.contains("not registered") || message.contains("not be registered") {
        return Some(
            "Add your Spotify account under User Management in your app's settings on the Spotify dashboard, then try again.",
        );
    }
    // "Player command failed: Restriction violated", for example a pause while nothing plays; `reason` varies.
    if message.contains("restriction violated") {
        return Some("Spotify cannot do this right now. Check what is playing and try again.");
    }
    None
}

/// An answer of the Web API as `T`, or None for an empty one (204 while nothing plays). A `T` made of `Maybe` fields
/// takes every object, whatever Spotify leaves out or adds.
pub fn read<T: DeserializeOwned>(data: Value) -> Result<Option<T>, Error> {
    match data {
        Value::Null => Ok(None),
        Value::Object(map) if map.is_empty() => Ok(None),
        // serde would also fill a struct from an array, by position
        Value::Object(_) => serde_json::from_value(data)
            .map(Some)
            .map_err(|_| invalid_answer()),
        _ => Err(invalid_answer()),
    }
}

fn invalid_answer() -> Error {
    spe("Spotify returned an invalid response. Please try again.")
}

/// The answer of the transport: status, headers and the JSON (null for none or for a Web API write).
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub data: Value,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// One request: a refusal of the server is an answer, an error only what brings none. Never a body, token or URL in a
/// log.
pub async fn http(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    payload: Option<&[u8]>,
) -> Result<Answer, Error> {
    #[cfg(test)]
    if let Some(fake) = tests::FAKE.with_borrow(Clone::clone) {
        return fake.answer(method, url, payload).await;
    }
    let response =
        dk::net::request(method, url, payload.unwrap_or_default(), &options(headers)).await;
    read_answer(method, url, response)
}

/// Only Spotify's hosts, never a redirect, and one byte more than the largest body read.
fn options(headers: &[(&str, &str)]) -> Options<'static> {
    Options {
        redirects: Redirects::Never,
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        limit: BODY_LIMIT + 1,
        ..Options::hosts(HOSTS)
    }
}

/// What the server's answer to this request, or its failure, means.
fn read_answer(
    method: &str,
    url: &str,
    response: Result<Response, NetError>,
) -> Result<Answer, Error> {
    let response = match response {
        Ok(response) => response,
        Err(e) if e.kind == dk::net::TOO_LARGE => {
            return Err(spe("Spotify returned too much data."));
        }
        Err(e) if dk::net::is_certificate_error(&e) => {
            return Err(sp(
                "Spotify's secure connection could not be verified. Check your handheld's date and system certificates.",
                "tls",
            ));
        }
        Err(e) if e.message.contains("redirected") => {
            // dk has no kind for it, only this text
            return Ok(Answer {
                status: e.status.unwrap_or(302),
                headers: vec![],
                data: json!({}),
            });
        }
        Err(_) => {
            return Err(sp(
                "Cannot reach Spotify. Check your internet connection.",
                "offline",
            ));
        }
    };
    let status = response.status;
    let headers = response.headers.clone();
    if !(200..300).contains(&status) {
        // Error bodies can echo OAuth values, so only the machine-readable code is kept.
        let raw = &response.body[..response.body.len().min(8192)];
        let data = crate::sp::json_of(raw).unwrap_or_else(|_| json!({}));
        return Ok(Answer {
            status,
            headers,
            data,
        });
    }
    if response.body.len() > BODY_LIMIT {
        return Err(spe("Spotify returned too much data."));
    }
    // Web API writes are commands: their status is the acknowledgement (Spotify also answers 200 with plain text).
    let path = crate::sp::urlsplit(url).2;
    let json_write = path == "/v1/me/playlists"
        || path
            .strip_prefix("/v1/playlists/")
            .and_then(|p| p.strip_suffix("/items"))
            .is_some_and(crate::sp::is_spotify_id);
    if url.starts_with(&format!("{API}/"))
        && matches!(method, "PUT" | "POST" | "DELETE")
        && !json_write
    {
        return Ok(Answer {
            status,
            headers,
            data: Value::Null,
        });
    }
    let data = match response.body.trim_ascii().is_empty() {
        true => Value::Null,
        false => crate::sp::json_of(&response.body).map_err(|_| invalid_answer())?,
    };
    Ok(Answer {
        status,
        headers,
        data,
    })
}

/// What the sign-in server sends for a code or a refresh token. No Debug here and below: no token gets into a log.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Tokens {
    access_token: Maybe<String>,
    refresh_token: Maybe<String>,
    expires_in: Maybe<f64>,
    scope: Maybe<String>,
}

impl Tokens {
    /// Those of an accepted request; any other answer holds none.
    fn read(answer: &Answer) -> Self {
        let data = answer.data.clone();
        let accepted = (200..300).contains(&answer.status);
        let tokens = accepted.then(|| read(data).ok().flatten());
        tokens.flatten().unwrap_or_default()
    }

    /// When the access token ends: in an hour if the answer does not say.
    fn expires_at(&self) -> Value {
        json!(wall() + self.expires_in.unwrap_or(3600.0))
    }
}

/// The signed-in account: what a refresh of its access token needs.
#[derive(Clone, PartialEq)]
struct Account {
    client_id: String,
    refresh_token: String,
}

/// The sign-in the handheld's browser opens. No `Debug`: the address holds its one-time state.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    url: String,
    redirect: &'static str,
    expires_at: i64,
}

struct Pending {
    state: String,
    verifier: String,
    client_id: String,
    expires: f64,
    epoch: u64,
}

/// The last refresh that failed; it counts only for the account and epoch it was made with.
struct RefreshFailure {
    identity: (u64, Account),
    until: f64,
    error: Error,
}

fn account_changed() -> Error {
    sp("Your account changed. Please try again.", "auth")
}

/// One request to the sign-in server.
async fn ask_tokens(form: &[(&str, String)]) -> Result<Answer, Error> {
    let headers = [("Content-Type", "application/x-www-form-urlencoded")];
    http(
        "POST",
        TOKEN_URL,
        &headers,
        Some(urlencode(form).as_bytes()),
    )
    .await
}

pub struct Spotify {
    me: std::rc::Weak<Self>,
    pub store: Rc<Store>,
    /// Held during a refresh, until its answer is saved.
    token_lock: Mutex<()>,
    /// The plugin is being unloaded: no new refresh.
    closing: Cell<bool>,
    auth_lock: Mutex<()>,
    epoch: Cell<u64>,
    pending: RefCell<Option<Pending>>,
    server: RefCell<Option<JoinHandle<()>>>,
    expiry: RefCell<Option<JoinHandle<()>>>,
    pub auth_error: RefCell<Option<String>>,
    backoff_until: Cell<f64>,
    refresh_failure: RefCell<Option<RefreshFailure>>,
    /// Open callback connections: (id, task).
    callbacks: RefCell<Vec<(u64, JoinHandle<()>)>>,
    next_callback: Cell<u64>,
}

impl Spotify {
    pub fn new(store: Rc<Store>) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            store,
            token_lock: Mutex::new(()),
            closing: Cell::new(false),
            auth_lock: Mutex::new(()),
            epoch: Cell::new(0),
            pending: RefCell::new(None),
            server: RefCell::new(None),
            expiry: RefCell::new(None),
            auth_error: RefCell::new(None),
            backoff_until: Cell::new(0.0),
            refresh_failure: RefCell::new(None),
            callbacks: RefCell::new(vec![]),
            next_callback: Cell::new(0),
        })
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.get()
    }

    pub fn backoff_until(&self) -> f64 {
        self.backoff_until.get()
    }

    /// A sign-in is open.
    pub fn pending(&self) -> bool {
        self.pending.borrow().is_some()
    }

    fn account(&self) -> Option<Account> {
        Some(Account {
            client_id: self.store.text("client_id")?,
            refresh_token: self.store.text("refresh_token")?,
        })
    }

    pub fn connected(&self) -> bool {
        self.account().is_some()
    }

    pub fn needs_reauthorization(&self) -> bool {
        let granted = self.store.text("granted_scopes").unwrap_or_default();
        let granted: Vec<&str> = granted.split_whitespace().collect();
        self.connected() && !SCOPES.split(' ').all(|s| granted.contains(&s))
    }

    pub async fn begin_auth(self: &Rc<Self>, client_id: &str) -> Result<Connection, Error> {
        let client_id = client_id.trim().to_owned();
        if !crate::sp::is_client_id(&client_id) {
            return Err(sp(
                "Enter the Client ID from your Spotify developer app.",
                "setup",
            ));
        }
        let _auth = self.auth_lock.lock().await;
        self.cancel_auth().await;
        self.epoch.set(self.epoch.get() + 1);
        let verifier = crate::sp::token_urlsafe(64);
        let state = crate::sp::token_urlsafe(32);
        *self.pending.borrow_mut() = Some(Pending {
            state: state.clone(),
            verifier: verifier.clone(),
            client_id: client_id.clone(),
            expires: mono() + SIGN_IN_SECONDS as f64,
            epoch: self.epoch.get(),
        });
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:43891").await {
            Ok(listener) => listener,
            Err(_) => {
                *self.pending.borrow_mut() = None;
                return Err(sp(
                    "The sign-in port is busy. Close the other sign-in session and retry.",
                    "setup",
                ));
            }
        };
        let this = self.clone();
        *self.server.borrow_mut() = Some(tokio::task::spawn_local(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => this.serve(stream),
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        }));
        let this = self.clone();
        *self.expiry.borrow_mut() = Some(tokio::task::spawn_local(async move {
            tokio::time::sleep(Duration::from_secs(SIGN_IN_SECONDS)).await;
            *this.pending.borrow_mut() = None;
            *this.auth_error.borrow_mut() = Some(
                "Sign-in expired after five minutes. Select Connect to Spotify to try again."
                    .into(),
            );
            this.close_server();
        }));
        *self.auth_error.borrow_mut() = None;
        use sha2::Digest;
        let challenge = crate::sp::b64url(&sha2::Sha256::digest(verifier.as_bytes()));
        let params = [
            ("response_type", "code".to_owned()),
            ("client_id", client_id),
            ("redirect_uri", REDIRECT.to_owned()),
            ("scope", SCOPES.to_owned()),
            ("state", state),
            ("code_challenge_method", "S256".to_owned()),
            ("code_challenge", challenge),
        ];
        Ok(Connection {
            url: format!(
                "https://accounts.spotify.com/authorize?{}",
                urlencode(&params)
            ),
            redirect: REDIRECT,
            expires_at: now_ms() + 300_000,
        })
    }

    fn close_server(&self) {
        if let Some(server) = self.server.borrow_mut().take() {
            server.abort(); // stops listening; connections already accepted finish by themselves
        }
    }

    pub async fn cancel_auth(&self) {
        *self.pending.borrow_mut() = None;
        let expiry = self.expiry.borrow_mut().take();
        if let Some(expiry) = expiry {
            expiry.abort();
            let _ = expiry.await;
        }
        // Awaited: the aborted task drops its listener before a new sign-in binds the same port again.
        let server = self.server.borrow_mut().take();
        if let Some(server) = server {
            server.abort();
            let _ = server.await;
        }
    }

    /// Close owned callback connections and the server during unload.
    pub async fn close(&self) {
        self.epoch.set(self.epoch.get() + 1);
        self.cancel_auth().await;
        let tasks: Vec<_> = self.callbacks.borrow_mut().drain(..).collect();
        for (_, task) in tasks {
            task.abort();
            let _ = task.await;
        }
    }

    /// `close()` without awaiting, for Decky's unload: the sign-in server stops listening now.
    pub fn abandon(&self) {
        self.closing.set(true);
        self.store.close();
        self.epoch.set(self.epoch.get() + 1);
        *self.pending.borrow_mut() = None;
        self.close_server();
        for (_, task) in self.callbacks.borrow_mut().drain(..) {
            task.abort();
        }
        if let Some(expiry) = self.expiry.borrow_mut().take() {
            expiry.abort();
        }
    }

    /// Waits, for `seconds` at most, until a refresh in progress has saved its answer: a new refresh token has ended the
    /// one in the file, and without it the next start would be signed out.
    pub async fn finish_refresh(&self, seconds: f64) {
        let most = Duration::from_secs_f64(seconds.max(0.0));
        let _ = tokio::time::timeout(most, self.token_lock.lock()).await;
    }

    fn serve(self: &Rc<Self>, stream: tokio::net::TcpStream) {
        let id = self.next_callback.get();
        self.next_callback.set(id + 1);
        let this = self.clone();
        let task = tokio::task::spawn_local(async move {
            this.callback(stream).await;
            this.callbacks.borrow_mut().retain(|(i, _)| *i != id);
        });
        self.callbacks.borrow_mut().push((id, task));
    }

    async fn callback(self: &Rc<Self>, mut stream: tokio::net::TcpStream) {
        let mut status = "400 Bad Request";
        let mut message =
            "Unable to complete Spotify sign-in. Return to Decky and retry.".to_owned();
        let head =
            tokio::time::timeout(Duration::from_secs(5), read_head(&mut stream, 16384)).await;
        if let Ok(Some(raw)) = head {
            match self.answer_callback(&raw).await {
                Ok(true) => {
                    status = "200 OK";
                    message =
                        "Connected to Spotify. You can close this page and return to Decky.".into();
                }
                Ok(false) => {}
                Err(e) if e.is_refusal() => {
                    message = e.message().to_owned();
                    *self.auth_error.borrow_mut() = Some(message.clone());
                }
                Err(_) => {} // a bug: the generic page
            }
        }
        let body = format!(
            "<!doctype html><meta charset='utf-8'><meta name='viewport' content='width=device-width,initial-scale=1'>\
<title>SpotiDeck</title><style>body{{font:18px system-ui;background:#121212;color:white;padding:24px;max-width:600px;margin:auto}}</style>\
<h1>SpotiDeck</h1><p>{}</p>",
            crate::sp::html_escape(&message)
        );
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\
Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'\r\n\
Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream
            .write_all(&[head.as_bytes(), body.as_bytes()].concat())
            .await;
        let _ = stream.shutdown().await;
    }

    /// The request head of a callback: true when it completed the sign-in.
    async fn answer_callback(self: &Rc<Self>, raw: &[u8]) -> Result<bool, Error> {
        let Ok(text) = std::str::from_utf8(raw) else {
            return Ok(false);
        };
        if !text.is_ascii() {
            return Ok(false);
        }
        let mut lines = text.split("\r\n");
        let first = lines.next().unwrap_or("");
        let mut parts = first.splitn(3, ' ');
        let (Some(method), Some(target), Some(protocol)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Ok(false);
        };
        let hosts: Vec<&str> = lines
            .filter_map(|line| line.split_once(':'))
            .filter(|(name, _)| name.eq_ignore_ascii_case("host"))
            .map(|(_, value)| value.trim())
            .collect();
        let valid = method == "GET"
            && matches!(protocol, "HTTP/1.0" | "HTTP/1.1")
            && hosts == [REDIRECT_HOST]
            && self
                .pending
                .borrow()
                .as_ref()
                .is_some_and(|p| mono() <= p.expires);
        if valid && target.starts_with("/callback?") {
            self.finish_auth(&format!("http://{REDIRECT_HOST}{target}"))
                .await?;
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn finish_auth(&self, url: &str) -> Result<(), Error> {
        let invalid = || sp("Invalid sign-in callback.", "auth");
        if url.chars().count() > 8192 {
            return Err(invalid());
        }
        let (scheme, netloc, path, query, fragment) = crate::sp::urlsplit(url);
        let params = crate::sp::parse_qs(&query);
        let value = |name: &str| {
            let (_, values) = params.iter().find(|(n, _)| n == name)?;
            values.first().map(String::as_str)
        };
        let _auth = self.auth_lock.lock().await;
        if (scheme.as_str(), netloc.as_str(), path.as_str()) != ("http", REDIRECT_HOST, "/callback")
            || !fragment.is_empty()
        {
            return Err(invalid());
        }
        let state = value("state").unwrap_or_default();
        let fits = self.pending.borrow().as_ref().is_some_and(|p| {
            mono() <= p.expires && crate::sp::compare_digest(state.as_bytes(), p.state.as_bytes())
        });
        if !fits {
            return Err(sp(
                "This sign-in request is invalid or has expired.",
                "auth",
            ));
        }
        if params.iter().any(|(_, values)| values.len() != 1) {
            return Err(invalid());
        }
        let pending = self.pending.borrow_mut().take().expect("checked above"); // one use, also when refused
        self.cancel_auth().await;
        let refused = |why: &str| {
            *self.auth_error.borrow_mut() = Some(why.to_owned());
            sp(why, "auth")
        };
        let code = match (value("code"), value("error")) {
            (Some(code), None) => code.to_owned(),
            (_, error) => return Err(refused(callback_error(error.unwrap_or_default()))),
        };
        let answer = ask_tokens(&[
            ("grant_type", "authorization_code".into()),
            ("code", code),
            ("redirect_uri", REDIRECT.into()),
            ("client_id", pending.client_id.clone()),
            ("code_verifier", pending.verifier),
        ])
        .await?;
        let tokens = Tokens::read(&answer);
        let (Some(access), Some(refresh)) =
            (tokens.access_token.text(), tokens.refresh_token.text())
        else {
            return Err(refused(token_error(&answer.data)));
        };
        if self.epoch.get() != pending.epoch {
            return Err(sp("This sign-in session was cancelled.", "auth"));
        }
        let saved = self.store.update(&[
            ("client_id", json!(pending.client_id)),
            ("access_token", json!(access)),
            ("refresh_token", json!(refresh)),
            ("expires_at", tokens.expires_at()),
            (
                "granted_scopes",
                json!(tokens.scope.as_deref().unwrap_or(SCOPES)),
            ),
            ("setup_client_id", Value::Null),
        ]);
        saved.map_err(not_saved)?;
        // Reads made with the previous account while the sign-in was open must not fill the new account's caches.
        self.epoch.set(self.epoch.get() + 1);
        *self.auth_error.borrow_mut() = None;
        self.backoff_until.set(0.0);
        Ok(())
    }

    pub async fn disconnect(&self) -> Result<(), Error> {
        self.epoch.set(self.epoch.get() + 1);
        self.cancel_auth().await;
        {
            let _token = self.token_lock.lock().await;
            self.store.update(&[
                ("access_token", Value::Null),
                ("refresh_token", Value::Null),
                ("expires_at", json!(0)),
                ("granted_scopes", Value::Null),
            ])?;
        }
        *self.auth_error.borrow_mut() = None;
        self.backoff_until.set(0.0);
        Ok(())
    }

    /// The access token, refreshed when it runs out. In a task of its own: a caller that gives up must not lose the
    /// answer to a refresh, which may hold a new refresh token and have ended the old one.
    async fn token(&self) -> Result<String, Error> {
        let this = self.me.upgrade().expect("called on a live Spotify");
        tokio::task::spawn_local(async move { this.token_steps().await })
            .await
            .unwrap_or_else(|_| Err(dk::panicked()))
    }

    async fn token_steps(&self) -> Result<String, Error> {
        let _token = self.token_lock.lock().await;
        if self.closing.get() {
            return Err(account_changed()); // it waited behind a refresh that the unload waits for too
        }
        let Some(account) = self.account() else {
            return Err(sp("Connect your Spotify account to continue.", "auth"));
        };
        // A refresh before this one can set Retry-After while this caller waited for the lock.
        self.check_backoff()?;
        let expires_at = Maybe::<f64>::read(self.store.get("expires_at"));
        if let Some(access) = self.store.text("access_token")
            && expires_at.is_some_and(|at| at > wall() + 45.0)
        {
            return Ok(access);
        }
        let epoch = self.epoch.get();
        let identity = (epoch, account);
        if let Some(failure) = self.refresh_failure.borrow().as_ref()
            && failure.identity == identity
            && mono() < failure.until
        {
            return Err(failure.error.clone());
        }
        let result = self.refresh(epoch, &identity.1).await;
        if let Err(error) = &result
            && code(error) != "rate_limit"
            && epoch == self.epoch.get()
            && let Some(account) = self.account()
        {
            // Waiting reads share one failed attempt; later reads retry after a short pause.
            *self.refresh_failure.borrow_mut() = Some(RefreshFailure {
                identity: (epoch, account),
                until: mono() + REFRESH_FAILURE_COOLDOWN.max(retry_after(error) as f64),
                error: error.clone(),
            });
        }
        result
    }

    /// A new access token, kept before anyone uses it.
    async fn refresh(&self, epoch: u64, account: &Account) -> Result<String, Error> {
        let answer = ask_tokens(&[
            ("grant_type", "refresh_token".into()),
            ("refresh_token", account.refresh_token.clone()),
            ("client_id", account.client_id.clone()),
        ])
        .await;
        let tokens = answer.as_ref().map(Tokens::read).unwrap_or_default();
        // First of all, whatever else is wrong with the answer: a new refresh token has ended the old one. Also when a
        // sign-in was opened meanwhile: it may still be cancelled, and the account then goes on.
        if self.account().as_ref() == Some(account) {
            self.keep_tokens(&tokens);
        }
        if epoch != self.epoch.get() {
            return Err(account_changed());
        }
        let answer = answer?;
        if answer.status == 400 || answer.status == 401 {
            let ended = match answer.data["error"].as_str() {
                Some("invalid_client") => {
                    "Spotify no longer accepts this app's Client ID. Check the app in the Spotify dashboard, then connect again."
                }
                // Spotify ends a sign-in after six months, or the account removed the app's access.
                Some("invalid_grant") => {
                    "Your Spotify sign-in expired or was revoked. Connect again in Settings."
                }
                // deliberate: anything else may pass, so the account stays
                _ => {
                    return Err(sp_retry(
                        "Spotify could not renew your sign-in. Please try again in a moment.",
                        "spotify_error",
                        REFRESH_REFUSED_SECONDS,
                    ));
                }
            };
            self.store.keep(&[
                ("access_token", Value::Null),
                ("refresh_token", Value::Null),
                ("expires_at", json!(0)),
            ]);
            return Err(sp(ended, "auth"));
        }
        self.check(&answer)?;
        let access = tokens.access_token.text().map(str::to_owned);
        access.ok_or_else(|| sp("Spotify returned an invalid sign-in response.", "auth"))
    }

    /// Without a new refresh token the old one goes on.
    fn keep_tokens(&self, tokens: &Tokens) {
        let mut new = vec![];
        if let Some(refresh) = tokens.refresh_token.text() {
            new.push(("refresh_token", json!(refresh)));
        }
        if let Some(access) = tokens.access_token.text() {
            new.push(("access_token", json!(access)));
            new.push(("expires_at", tokens.expires_at()));
        }
        if !new.is_empty() {
            self.store.keep(&new);
        }
    }

    fn check_backoff(&self) -> Result<(), Error> {
        let remaining = self.backoff_until.get() - mono();
        if remaining > 0.0 {
            return Err(sp_retry(
                "Spotify is limiting requests. Please wait before retrying.",
                "rate_limit",
                remaining as i64 + 1,
            ));
        }
        Ok(())
    }

    fn check(&self, answer: &Answer) -> Result<(), Error> {
        match answer.status {
            429 => {
                let delay = answer.header("retry-after");
                let delay = delay.and_then(|d| d.trim().parse().ok());
                let delay: i64 = delay.unwrap_or(60).clamp(1, 86400);
                self.backoff_until.set(mono() + delay as f64);
                Err(sp_retry(
                    format!("Spotify's request limit was reached. Try again in {delay} seconds."),
                    "rate_limit",
                    delay,
                ))
            }
            403 => {
                if let Some(detail) = denial(&answer.data) {
                    return Err(sp(detail, "restricted"));
                }
                if self.needs_reauthorization() {
                    return Err(sp(
                        "Reconnect Spotify in Settings to grant access to the new library features.",
                        "restricted",
                    ));
                }
                Err(sp(
                    "Spotify denied access. Check Premium, app access and whether this playlist is yours or collaborative.",
                    "restricted",
                ))
            }
            404 => Err(sp(
                "Spotify could not find this item or an active playback device. Check Playback device.",
                "not_found",
            )),
            401 => Err(sp("Please reconnect your Spotify account.", "auth")),
            s if !(200..300).contains(&s) => Err(sp(
                "Spotify could not complete this request. Please try again.",
                "spotify_error",
            )),
            _ => Ok(()),
        }
    }

    /// What the Web API has at `path`, or None for an empty answer.
    pub async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<Option<T>, Error> {
        read(self.request("GET", path, params, None).await?)
    }

    /// One request of the Web API and its JSON answer.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        params: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value, Error> {
        if !path.starts_with('/') || path.contains('?') || path.contains("..") {
            return Err(Error::other("Invalid API path"));
        }
        self.check_backoff()?;
        let epoch = self.epoch.get();
        let url = match params.is_empty() {
            true => format!("{API}{path}"),
            false => format!("{API}{path}?{}", urlencode(params)),
        };
        let payload = body.map(Value::to_string);
        for attempt in 0..2 {
            let token = self.token().await?;
            let authorization = format!("Bearer {token}");
            let answer = http(
                method,
                &url,
                &[
                    ("Authorization", authorization.as_str()),
                    ("Content-Type", "application/json"),
                ],
                payload.as_deref().map(str::as_bytes),
            )
            .await?;
            if epoch != self.epoch.get() {
                return Err(account_changed());
            }
            if answer.status == 401 && attempt == 0 {
                self.store.keep(&[("expires_at", json!(0))]);
                continue;
            }
            self.check(&answer)?;
            return Ok(answer.data);
        }
        unreachable!("the second attempt returns")
    }
}

/// The request head (up to and with the blank line), or None for a read error, an early end or a head longer than
/// `limit`.
async fn read_head(stream: &mut tokio::net::TcpStream, limit: usize) -> Option<Vec<u8>> {
    let mut data = vec![];
    let mut buf = [0u8; 4096];
    loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            if at > limit {
                return None;
            }
            data.truncate(at + 4);
            return Some(data);
        }
        if data.len() > limit + 3 {
            return None;
        }
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sp::tests::{any_json, few, generated, odd};
    use proptest::prelude::*;

    /// Spotify for a test: its answers in order, each given once `gate` lets it through. `sent` holds what it was
    /// asked: the form of a token request, "METHOD /path?query body" of the Web API.
    pub struct Fake {
        pub answers: RefCell<std::collections::VecDeque<(u16, Value)>>,
        pub gate: tokio::sync::Semaphore,
        pub sent: RefCell<Vec<String>>,
        pub asked: tokio::sync::Notify,
    }

    thread_local! {
        pub static FAKE: RefCell<Option<Rc<Fake>>> = const { RefCell::new(None) };
    }

    impl Fake {
        pub async fn answer(
            &self,
            method: &str,
            url: &str,
            payload: Option<&[u8]>,
        ) -> Result<Answer, Error> {
            let body = String::from_utf8(payload.unwrap_or_default().to_vec()).unwrap();
            self.sent.borrow_mut().push(match url.strip_prefix(API) {
                Some(path) => format!("{method} {path} {body}").trim_end().to_owned(),
                None => {
                    assert_eq!(url, TOKEN_URL);
                    body
                }
            });
            self.asked.notify_one();
            self.gate.acquire().await.unwrap().forget();
            let (status, data) = self
                .answers
                .borrow_mut()
                .pop_front()
                .expect("an answer left");
            assert_ne!(status, PANIC, "on trial");
            Ok(Answer {
                status,
                headers: match status {
                    429 => vec![("Retry-After".into(), "7".into())],
                    _ => vec![],
                },
                data,
            })
        }

        /// The Web API requests that change something.
        pub fn writes(&self) -> Vec<String> {
            let sent = self.sent.borrow();
            let changes = sent.iter().filter(|s| {
                ["PUT ", "POST ", "DELETE "]
                    .iter()
                    .any(|m| s.starts_with(m))
            });
            changes.cloned().collect()
        }
    }

    /// A status for `Fake::answers`: a bug where the answer is awaited.
    pub const PANIC: u16 = 0;

    /// Held by a test that opens a sign-in, which has only one port.
    pub static SIGN_IN_PORT: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const ID: &str = "0123456789abcdef0123456789abcdef";

    /// Signed in with the refresh token "old" and an access token that ran out; `answers` follow.
    pub fn signed_in(
        dir: &std::path::Path,
        open: usize,
        answers: &[(u16, Value)],
    ) -> (Rc<Spotify>, Rc<Fake>) {
        let store = Store::new(&dir.join("settings")).unwrap();
        store
            .update(&[
                ("client_id", json!(ID)),
                ("access_token", json!("gone")),
                ("refresh_token", json!("old")),
                ("expires_at", json!(0)),
            ])
            .unwrap();
        let fake = Rc::new(Fake {
            answers: RefCell::new(answers.iter().cloned().collect()),
            gate: tokio::sync::Semaphore::new(open),
            sent: RefCell::new(vec![]),
            asked: tokio::sync::Notify::new(),
        });
        FAKE.set(Some(fake.clone()));
        (Spotify::new(store), fake)
    }

    /// Signed in with an access token that still works and every permission granted.
    pub fn online(dir: &std::path::Path, answers: &[(u16, Value)]) -> (Rc<Spotify>, Rc<Fake>) {
        let (spotify, fake) = signed_in(dir, 99, answers);
        spotify
            .store
            .update(&[
                ("access_token", json!("access")),
                ("expires_at", json!(wall() + 3600.0)),
                ("granted_scopes", json!(SCOPES)),
            ])
            .unwrap();
        (spotify, fake)
    }

    pub fn rotated() -> (u16, Value) {
        (
            200,
            json!({"access_token": "a1", "refresh_token": "new", "expires_in": 3600}),
        )
    }

    /// Spotify asked for a pause that ends in `seconds`.
    pub fn limited(spotify: &Spotify, seconds: f64) {
        spotify.backoff_until.set(mono() + seconds);
    }

    /// What a restart would read.
    pub fn on_disk(dir: &std::path::Path) -> Value {
        Store::new(&dir.join("settings"))
            .unwrap()
            .get("refresh_token")
    }

    #[test]
    fn a_new_refresh_token_is_used_and_saved_later_when_the_disk_is_full() {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = signed_in(
            dir.path(),
            9,
            &[
                rotated(),
                (200, json!({"access_token": "a2", "expires_in": 3600})),
            ],
        );
        crate::testing::block_local(async {
            dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
            assert_eq!(spotify.token().await.unwrap(), "a1");
            assert_eq!(spotify.token().await.unwrap(), "a1");
            dk::fs::fault::clear();
            assert_eq!(on_disk(dir.path()), json!("old"));
            // The next refresh sends the new one, and its save writes both.
            spotify.store.keep(&[("expires_at", json!(0))]);
            assert_eq!(on_disk(dir.path()), json!("new"));
            assert_eq!(spotify.token().await.unwrap(), "a2");
        });
        assert!(
            fake.sent.borrow()[1].contains("refresh_token=new"),
            "{:?}",
            fake.sent
        );
        assert_eq!(on_disk(dir.path()), json!("new"));
    }

    #[test]
    fn what_could_not_be_saved_is_written_at_the_unload() {
        let dir = crate::testing::Scratch::new();
        let (spotify, _) = signed_in(dir.path(), 9, &[rotated()]);
        crate::testing::block_local(async {
            dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
            spotify.token().await.unwrap();
            dk::fs::fault::clear();
            assert_eq!(on_disk(dir.path()), json!("old"));
            spotify.abandon();
        });
        assert_eq!(on_disk(dir.path()), json!("new"));
    }

    #[test]
    fn the_unload_sends_no_refresh_of_a_waiting_read() {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = signed_in(dir.path(), 0, &[(500, json!({}))]);
        crate::testing::block_local(async {
            let read = || {
                let this = spotify.clone();
                tokio::task::spawn_local(async move { this.token().await })
            };
            let (first, second) = (read(), read());
            fake.asked.notified().await;
            spotify.abandon();
            fake.gate.add_permits(9);
            spotify.finish_refresh(5.0).await;
            first.await.unwrap().unwrap_err();
            second.await.unwrap().unwrap_err();
        });
        assert_eq!(fake.sent.borrow().len(), 1);
        assert_eq!(on_disk(dir.path()), json!("old"));
    }

    #[test]
    fn a_sign_in_opened_during_a_refresh_keeps_the_new_token() {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = signed_in(dir.path(), 0, &[rotated()]);
        crate::testing::block_local(async {
            let this = spotify.clone();
            let read = tokio::task::spawn_local(async move { this.token().await });
            fake.asked.notified().await;
            spotify.epoch.set(spotify.epoch.get() + 1); // as begin_auth does
            fake.gate.add_permits(1);
            let e = read.await.unwrap().unwrap_err();
            assert_eq!(e.message(), "Your account changed. Please try again.");
            assert_eq!(on_disk(dir.path()), json!("new"));
            assert_eq!(spotify.token().await.unwrap(), "a1");
        });
    }

    #[test]
    fn a_refresh_for_an_account_that_was_replaced_changes_nothing() {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = signed_in(dir.path(), 0, &[rotated()]);
        crate::testing::block_local(async {
            let this = spotify.clone();
            let read = tokio::task::spawn_local(async move { this.token().await });
            fake.asked.notified().await;
            spotify
                .store
                .update(&[("refresh_token", json!("other account"))])
                .unwrap();
            spotify.epoch.set(spotify.epoch.get() + 1);
            fake.gate.add_permits(1);
            read.await.unwrap().unwrap_err();
        });
        assert_eq!(on_disk(dir.path()), json!("other account"));
    }

    #[test]
    fn a_caller_that_gives_up_does_not_lose_the_new_token() {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = signed_in(dir.path(), 0, &[rotated()]);
        crate::testing::block_local(async {
            let this = spotify.clone();
            let read = tokio::task::spawn_local(async move { this.token().await });
            fake.asked.notified().await;
            read.abort();
            let _ = read.await;
            fake.gate.add_permits(1);
            assert_eq!(spotify.token().await.unwrap(), "a1");
        });
        assert_eq!(fake.sent.borrow().len(), 1);
        assert_eq!(on_disk(dir.path()), json!("new"));
    }

    #[test]
    fn a_second_sign_in_replaces_the_open_one() {
        let dir = crate::testing::Scratch::new();
        let store = crate::store::Store::new(&dir.path().join("settings")).unwrap();
        let spotify = Spotify::new(store.clone());
        let id = "0123456789abcdef0123456789abcdef";
        let _port = SIGN_IN_PORT.lock().unwrap_or_else(|e| e.into_inner());
        crate::testing::block_local(async {
            let e = spotify.begin_auth("my-id").await.err().unwrap();
            assert_eq!(crate::sp::code(&e), "setup");
            assert!(!spotify.pending());

            let before = spotify.epoch();
            spotify.begin_auth(id).await.unwrap();
            assert_ne!(spotify.epoch(), before); // reads of the account before it do not count
            let shown = spotify.begin_auth(id).await.unwrap().expires_at - now_ms();
            assert!((280_000..=300_000).contains(&shown), "{shown}");
            let left = spotify.pending.borrow().as_ref().unwrap().expires - mono();
            assert!((280.0..=300.0).contains(&left), "{left}");

            // the unload frees the port for the plugin's next start
            spotify.abandon();
            assert!(!spotify.pending());
            tokio::time::sleep(Duration::from_millis(50)).await;
            let next = Spotify::new(store);
            next.begin_auth(id).await.unwrap();
            next.close().await;
        });
    }

    #[test]
    fn a_refusal_is_a_sentence() {
        assert_eq!(
            denial(&json!({"error": {"reason": "PREMIUM_REQUIRED"}})),
            Some("Spotify Premium is required to control playback.")
        );
        assert!(
            denial(
                &json!({"error": {"message": "User not registered in the Developer Dashboard"}})
            )
            .is_some()
        );
        assert!(
            denial(
                &json!({"error": {"message": "Check settings, the user may NOT BE registered."}})
            )
            .is_some()
        );
        assert_eq!(denial(&json!({"error": "x"})), None);
        assert_eq!(
            token_error(&json!({"error": "invalid_grant"}))
                .split('.')
                .next(),
            Some("This sign-in expired or was already used")
        );
    }

    /// How many seconds the saved access token still works.
    fn token_lasts(spotify: &Spotify) -> f64 {
        spotify.store.get("expires_at").as_f64().unwrap() - wall()
    }

    fn open_sign_in(spotify: &Spotify) {
        *spotify.pending.borrow_mut() = Some(Pending {
            state: "the-state".into(),
            verifier: "the-verifier".into(),
            client_id: ID.into(),
            expires: mono() + 60.0,
            epoch: spotify.epoch(),
        });
    }

    #[test]
    fn a_sign_in_takes_only_its_own_callback_and_only_once() {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = signed_in(dir.path(), 9, &[rotated()]);
        let callback = |query: &str| format!("http://{REDIRECT_HOST}/callback?{query}");
        // the longest address that is read
        let good = format!("{:c<8192}", callback("state=the-state&code=the-code"));
        crate::testing::block_local(async {
            open_sign_in(&spotify);
            for wrong in [
                callback("code=c&state=other"),
                callback("code=c"),
                callback("code=c&code=d&state=the-state"),
                "http://evil.example/callback?code=c&state=the-state".into(),
                format!("{good}c"),
            ] {
                assert!(spotify.finish_auth(&wrong).await.is_err(), "{wrong}");
                assert!(spotify.pending(), "{wrong}");
            }
            let page = b"GET /callback?code=c&state=the-state HTTP/1.1\r\nHost: evil\r\n\r\n";
            assert!(!spotify.answer_callback(page).await.unwrap());
            assert!(fake.sent.borrow().is_empty());

            spotify.finish_auth(&good).await.unwrap();
            assert!(spotify.finish_auth(&good).await.is_err());
        });
        let sent = fake.sent.borrow();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("code=the-code") && sent[0].contains("the-verifier"));
        assert_eq!(on_disk(dir.path()), json!("new"));
    }

    #[test]
    fn a_refused_sign_in_keeps_the_account_and_says_why() {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = signed_in(dir.path(), 9, &[]);
        crate::testing::block_local(async {
            for (query, why) in [
                ("error=access_denied", "Spotify sign-in was cancelled."),
                (
                    "error=access_denied&code=c",
                    "Spotify sign-in was cancelled.",
                ),
                ("error=server_error", "Spotify refused this sign-in."),
                ("other=1", "Spotify refused this sign-in."),
            ] {
                open_sign_in(&spotify);
                let url = format!("http://{REDIRECT_HOST}/callback?{query}&state=the-state");
                let e = spotify.finish_auth(&url).await.unwrap_err();
                assert!(e.message().starts_with(why), "{query} {}", e.message());
                assert_eq!(spotify.auth_error.borrow().as_deref(), Some(e.message()));
                assert!(!spotify.pending() && fake.sent.borrow().is_empty());
            }
        });
        assert_eq!(on_disk(dir.path()), json!("old"));
    }

    #[test]
    fn only_a_whole_answer_to_the_code_replaces_the_account() {
        let dir = crate::testing::Scratch::new();
        let answers = [
            (400, rotated().1),
            (200, json!({"access_token": "a1"})),
            (200, json!({"refresh_token": "new"})),
            (200, json!(["access_token", "refresh_token"])),
            (400, json!({"error": "invalid_client"})),
        ];
        let (spotify, _) = signed_in(dir.path(), 9, &answers);
        let url = format!("http://{REDIRECT_HOST}/callback?code=c&state=the-state");
        crate::testing::block_local(async {
            for (status, answer) in &answers {
                open_sign_in(&spotify);
                let e = spotify.finish_auth(&url).await.unwrap_err();
                let why = match answer.get("error") {
                    Some(_) => "Spotify does not recognize this Client ID.",
                    None => "Spotify could not complete sign-in.",
                };
                assert!(e.message().starts_with(why), "{status} {answer}");
                assert_eq!(spotify.auth_error.borrow().as_deref(), Some(e.message()));
                assert_eq!(on_disk(dir.path()), json!("old"), "{status} {answer}");
            }
        });
    }

    /// The whole page the browser gets for one request to the sign-in server.
    async fn visit(spotify: &Rc<Spotify>, query: &str) -> String {
        let (mut browser, stream) = crate::testing::connection().await;
        spotify.serve(stream);
        let request = format!("GET /callback?{query} HTTP/1.1\r\nHost: {REDIRECT_HOST}\r\n\r\n");
        browser.write_all(request.as_bytes()).await.unwrap();
        let mut page = String::new();
        browser.read_to_string(&mut page).await.unwrap();
        page
    }

    #[test]
    fn the_browser_shows_how_the_sign_in_ended() {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = signed_in(dir.path(), 9, &[rotated(), rotated()]);
        let good = "code=c&state=the-state";
        crate::testing::block_local(async {
            open_sign_in(&spotify);
            spotify.pending.borrow_mut().as_mut().unwrap().expires = mono() - 1.0;
            let page = visit(&spotify, good).await;
            assert!(page.starts_with("HTTP/1.1 400"), "{page}");
            assert!(fake.sent.borrow().is_empty());

            open_sign_in(&spotify);
            let page = visit(&spotify, "code=c&state=other").await;
            let why = "This sign-in request is invalid or has expired.";
            assert!(page.starts_with("HTTP/1.1 400") && page.contains(why));
            assert_eq!(spotify.auth_error.borrow().as_deref(), Some(why));

            // the browser and the panel say why, without the path in the error
            dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
            let page = visit(&spotify, good).await;
            dk::fs::fault::clear();
            assert!(page.starts_with("HTTP/1.1 400"), "{page}");
            assert!(page.contains(crate::store::NOT_SAVED), "{page}");
            assert_eq!(
                spotify.auth_error.borrow().as_deref(),
                Some(crate::store::NOT_SAVED)
            );
            assert_eq!(on_disk(dir.path()), json!("old"));

            open_sign_in(&spotify);
            let before = spotify.epoch();
            let page = visit(&spotify, good).await;
            assert!(page.starts_with("HTTP/1.1 200"), "{page}");
            assert!(page.contains("Connected to Spotify."), "{page}");
            assert_eq!(on_disk(dir.path()), json!("new"));
            assert_eq!(*spotify.auth_error.borrow(), None);
            assert_ne!(spotify.epoch(), before); // reads of the previous account do not count
            assert!((3500.0..=3600.0).contains(&token_lasts(&spotify)));
        });
    }

    #[test]
    fn a_sign_in_that_ends_in_a_bug_shows_no_details() {
        let dir = crate::testing::Scratch::new();
        let (_, mut answer) = rotated();
        answer["refresh_token"] = json!("x".repeat(65536)); // more than the account file may hold
        let (spotify, _) = signed_in(dir.path(), 9, &[(200, answer)]);
        crate::testing::block_local(async {
            open_sign_in(&spotify);
            let page = visit(&spotify, "code=c&state=the-state").await;
            assert!(page.starts_with("HTTP/1.1 400"), "{page}");
            assert!(
                page.contains("Unable to complete Spotify sign-in."),
                "{page}"
            );
            assert_eq!(*spotify.auth_error.borrow(), None);
            assert_eq!(on_disk(dir.path()), json!("old"));
        });
    }

    #[test]
    fn an_unload_drops_a_silent_browser_after_another_was_answered() {
        let dir = crate::testing::Scratch::new();
        let (spotify, _) = signed_in(dir.path(), 9, &[]);
        crate::testing::block_local(async {
            let (mut silent, stream) = crate::testing::connection().await;
            spotify.serve(stream);
            let page = visit(&spotify, "code=c&state=other").await;
            assert!(page.starts_with("HTTP/1.1 400"), "{page}");
            spotify.abandon();
            let ended = tokio::time::timeout(Duration::from_secs(3), silent.read_u8()).await;
            assert!(ended.expect("closed at once").is_err());
        });
    }

    #[test]
    fn an_answer_that_comes_after_the_account_was_left_is_dropped() {
        for unload in [true, false] {
            let dir = crate::testing::Scratch::new();
            let (spotify, fake) = online(dir.path(), &[(200, json!({"id": "me"}))]);
            fake.gate.forget_permits(99);
            crate::testing::block_local(async {
                let this = spotify.clone();
                let read = async move { this.request("GET", "/me", &[], None).await };
                let read = tokio::task::spawn_local(read);
                fake.asked.notified().await;
                match unload {
                    true => spotify.abandon(),
                    false => spotify.disconnect().await.unwrap(),
                }
                fake.gate.add_permits(1);
                let e = read.await.unwrap().unwrap_err();
                assert_eq!(e.message(), "Your account changed. Please try again.");
            });
            assert_eq!(spotify.connected(), unload);
        }
    }

    #[test]
    fn a_rate_limit_stops_every_request_until_it_ends() {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = online(dir.path(), &[(429, json!({})), (200, json!({}))]);
        crate::testing::block_local(async {
            let e = spotify.request("GET", "/me", &[], None).await.unwrap_err();
            assert_eq!(crate::sp::code(&e), "rate_limit");
            assert_eq!(crate::sp::retry_after(&e), 7);
            let until = spotify.backoff_until();
            assert!((1.0..=7.0).contains(&(until - mono())), "{until}");
            let e = spotify.request("GET", "/me", &[], None).await.unwrap_err();
            assert_eq!(crate::sp::code(&e), "rate_limit");
            assert_eq!(fake.sent.borrow().len(), 1);

            // whole seconds, never shorter than what is left
            let until = mono() + 10.9;
            spotify.backoff_until.set(until);
            let e = spotify.request("GET", "/me", &[], None).await.unwrap_err();
            let wait = crate::sp::retry_after(&e);
            assert!(wait as f64 > until - mono() && wait <= 11, "{wait}");

            spotify.backoff_until.set(mono() - 1.0);
            spotify.request("GET", "/me", &[], None).await.unwrap();
        });
    }

    #[test]
    fn a_rate_limited_refresh_is_tried_again_when_the_limit_ends() {
        let dir = crate::testing::Scratch::new();
        let (spotify, _) = signed_in(dir.path(), 9, &[(429, json!({})), rotated()]);
        crate::testing::block_local(async {
            let e = spotify.token().await.unwrap_err();
            assert_eq!(crate::sp::code(&e), "rate_limit");
            spotify.backoff_until.set(mono() - 1.0);
            assert_eq!(spotify.token().await.unwrap(), "a1");
        });
    }

    #[test]
    fn a_token_about_to_run_out_is_replaced_and_a_new_refresh_token_is_never_lost() {
        let dir = crate::testing::Scratch::new();
        let answers = [(200, json!({"refresh_token": "half"})), rotated()];
        let (spotify, fake) = online(dir.path(), &answers);
        let soon = json!(wall() + 20.0);
        spotify.store.update(&[("expires_at", soon)]).unwrap();
        crate::testing::block_local(async {
            let e = spotify.token().await.unwrap_err();
            assert_eq!(crate::sp::code(&e), "auth");
            assert_eq!(on_disk(dir.path()), json!("half")); // the old one may have ended
            assert!(spotify.token().await.is_err()); // the same failure: nothing is asked again
            assert_eq!(fake.sent.borrow().len(), 1);
            *spotify.refresh_failure.borrow_mut() = None; // its pause is over
            assert_eq!(spotify.token().await.unwrap(), "a1");
        });
        assert!(fake.sent.borrow()[1].contains("refresh_token=half"));
        assert!((3500.0..=3600.0).contains(&token_lasts(&spotify)));
    }

    #[test]
    fn an_odd_answer_to_a_refresh_never_signs_out() {
        let whole = json!({"access_token": "a1", "expires_in": 60});
        let with = |key: &str, value: &Value| {
            let mut answer = whole.clone();
            answer[key] = value.clone();
            answer
        };
        let odd = [json!(null), json!(""), json!(5), json!({"a": 1}), json!([])];
        for value in &odd {
            for (answer, lasts, good) in [
                (with("refresh_token", value), 60.0, true),
                (
                    with("expires_in", value),
                    if value == 5 { 5.0 } else { 3600.0 },
                    true,
                ),
                (with("access_token", value), 0.0, false),
                (value.clone(), 0.0, false),
            ] {
                let dir = crate::testing::Scratch::new();
                let (spotify, _) = signed_in(dir.path(), 9, &[(200, answer.clone())]);
                let read = crate::testing::block_local(async { spotify.token().await });
                assert_eq!(read.is_ok(), good, "{answer}");
                assert!(spotify.connected(), "{answer}");
                assert_eq!(on_disk(dir.path()), json!("old"), "{answer}");
                if good {
                    let left = token_lasts(&spotify);
                    assert!((lasts - 5.0..=lasts).contains(&left), "{answer} {left}");
                }
            }
        }
    }

    #[test]
    fn a_damaged_field_of_the_account_costs_a_refresh_and_not_the_sign_in() {
        for (field, value) in [
            ("access_token", json!(5)),
            ("access_token", Value::Null),
            ("expires_at", Value::Null),
            ("expires_at", json!("soon")),
            ("expires_at", json!([1])),
        ] {
            let dir = crate::testing::Scratch::new();
            let (spotify, fake) = online(dir.path(), &[rotated()]);
            spotify.store.update(&[(field, value.clone())]).unwrap();
            crate::testing::block_local(async {
                assert_eq!(spotify.token().await.unwrap(), "a1", "{field} {value}");
            });
            assert_eq!(fake.sent.borrow().len(), 1);
            assert_eq!(on_disk(dir.path()), json!("new"));
        }
        // half of an account is none, and what is left of it stays
        for field in ["client_id", "refresh_token"] {
            for value in [Value::Null, json!(5), json!("")] {
                let dir = crate::testing::Scratch::new();
                let (spotify, fake) = online(dir.path(), &[]);
                spotify.store.update(&[(field, value.clone())]).unwrap();
                assert!(!spotify.connected() && !spotify.needs_reauthorization());
                let read = crate::testing::block_local(async { spotify.token().await });
                let e = read.unwrap_err();
                assert_eq!(e.message(), "Connect your Spotify account to continue.");
                assert!(fake.sent.borrow().is_empty());
                assert_eq!(spotify.store.text("access_token"), Some("access".into()));
            }
        }
    }

    #[test]
    fn a_missing_item_is_told_from_other_errors() {
        let dir = crate::testing::Scratch::new();
        let (spotify, _) = online(dir.path(), &[(404, json!({})), (500, json!({}))]);
        crate::testing::block_local(async {
            for code in ["not_found", "spotify_error"] {
                let e = spotify.request("GET", "/me", &[], None).await.unwrap_err();
                assert_eq!(crate::sp::code(&e), code);
            }
        });
    }

    #[test]
    fn a_request_is_bounded_and_never_redirected() {
        let options = options(&[("Authorization", "Bearer x"), ("Accept", "y")]);
        assert_eq!(options.hosts, Some(HOSTS));
        assert_eq!(options.redirects, Redirects::Never);
        assert_eq!(options.limit, 8_388_609);
        let header = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        let headers = [header("Authorization", "Bearer x"), header("Accept", "y")];
        assert_eq!(options.headers, headers);
    }

    /// What an answer with this status and body to this request gives.
    fn read(
        method: &str,
        path: &str,
        status: u16,
        body: impl Into<Vec<u8>>,
    ) -> Result<Answer, Error> {
        let headers = vec![("retry-after".to_owned(), "7".to_owned())];
        let body = body.into();
        let response = Response {
            status,
            headers,
            body,
        };
        read_answer(method, &format!("{API}{path}"), Ok(response))
    }

    #[test]
    fn an_empty_answer_is_no_state() {
        let state =
            |data| super::read::<crate::media::PlayerState>(data).map(|state| state.is_some());
        for (data, some) in [
            (Value::Null, false),
            (json!({}), false),
            (json!({"new": 1}), true),
        ] {
            assert_eq!(state(data.clone()).unwrap(), some, "{data}");
        }
        assert!(state(json!([])).is_err());
    }

    #[test]
    fn a_failed_request_says_why() {
        let failed = |kind, message: &str, status, tls| {
            let message = message.into();
            read_answer(
                "GET",
                API,
                Err(NetError {
                    kind,
                    message,
                    status,
                    tls,
                }),
            )
        };
        let error = |kind, message, tls| failed(kind, message, None, tls).err().unwrap();
        let size = error(dk::net::TOO_LARGE, "the answer is too large", false);
        assert_eq!(size.message(), "Spotify returned too much data.");
        assert_eq!(
            crate::sp::code(&error(dk::net::NET_ERROR, "could not connect", true)),
            "tls"
        );
        assert_eq!(
            crate::sp::code(&error(dk::net::NET_ERROR, "could not connect", false)),
            "offline"
        );
        let redirect = "the server redirected the request, which is not allowed here";
        let answer = failed(dk::net::NET_ERROR, redirect, Some(307), false).unwrap();
        assert_eq!((answer.status, answer.data), (307, json!({})));
    }

    #[test]
    fn an_answer_is_read_by_its_status() {
        let answer = read("GET", "/me", 200, r#"{"id": "me"}"#).unwrap();
        assert_eq!((answer.status, &answer.data), (200, &json!({"id": "me"})));
        assert_eq!(answer.header("Retry-After"), Some("7"));
        assert_eq!(read("GET", "/me", 204, " \n").unwrap().data, Value::Null);
        assert!(read("GET", "/me", 200, "<html>").is_err());
        for status in [199, 300, 429, 500] {
            let refused = read("GET", "/me", status, r#"{"error": "x"}"#).unwrap();
            assert_eq!(
                (refused.status, &refused.data),
                (status, &json!({"error": "x"}))
            );
            assert_eq!(refused.header("Retry-After"), Some("7"));
            let page = read("GET", "/me", status, "<html>").unwrap();
            assert_eq!((page.status, page.data), (status, json!({})));
        }
    }

    #[test]
    fn half_of_a_character_costs_only_itself() {
        let body = r#"{"a": "x\ud83d", "b": "\ude00\\ud83d", "c": "\ud83d\ude00\ud83dz", "d": "ż\n\u0107"}"#;
        assert_eq!(
            read("GET", "/me", 200, body).unwrap().data,
            json!({"a": "x\u{fffd}", "b": "\u{fffd}\\ud83d", "c": "😀\u{fffd}z", "d": "ż\nć"})
        );
        for broken in [
            r#"{"a": "\ud83"#,
            r#"{"a": "\ud83d"#,
            r#"{"a": "\"#,
            r#"["\uzzzz"]"#,
        ] {
            assert!(read("GET", "/me", 200, broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn a_body_of_exactly_the_limit_is_read_and_one_byte_more_is_not() {
        let body = |size: usize| format!("\"{}\"", "x".repeat(size - 2));
        assert!(read("GET", "/me", 200, body(BODY_LIMIT)).is_ok());
        let error = read("GET", "/me", 200, body(BODY_LIMIT + 1)).err().unwrap();
        assert_eq!(error.message(), "Spotify returned too much data.");
    }

    #[test]
    fn a_command_needs_no_json_but_a_playlist_change_does() {
        for method in ["PUT", "POST", "DELETE"] {
            let answer = read(method, "/me/player/pause", 200, "done").unwrap();
            assert_eq!((answer.status, answer.data), (200, Value::Null));
        }
        let items = "/playlists/37i9dQZF1DXcBWIGoYBM5M/items";
        for path in ["/me/playlists", items] {
            let answer = read("POST", path, 201, r#"{"id": "p"}"#).unwrap();
            assert_eq!(answer.data, json!({"id": "p"}), "{path}");
            assert!(read("POST", path, 201, "done").is_err(), "{path}");
        }
        // a read, and a request to another place than the Web API, are never taken without their JSON
        assert!(read("GET", "/me/player", 200, "done").is_err());
        let (status, headers, body) = (200, vec![], b"done".to_vec());
        let token = Response {
            status,
            headers,
            body,
        };
        assert!(read_answer("POST", TOKEN_URL, Ok(token)).is_err());
    }

    #[test]
    fn a_request_goes_only_to_a_plain_path_of_spotify() {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = online(dir.path(), &[]);
        crate::testing::block_local(async {
            for path in ["me", "/me?market=PL", "/playlists/../me"] {
                let e = spotify.request("GET", path, &[], None).await.unwrap_err();
                assert_eq!(e.message(), "Invalid API path", "{path}");
            }
            assert!(fake.sent.borrow().is_empty());

            // refused before anything is sent: no connection is made
            FAKE.set(None);
            for url in [
                "https://example.invalid/v1/me",
                "http://api.spotify.com/v1/me",
            ] {
                let refused = http("GET", url, &[], None).await;
                assert_eq!(crate::sp::code(&refused.err().unwrap()), "offline", "{url}");
            }
        });
    }

    #[test]
    fn a_command_spotify_cannot_do_now_does_not_blame_the_account() {
        let refused = |reason: &str, message: &str| {
            let error = json!({"status": 403, "message": message, "reason": reason});
            (403, json!({"error": error}))
        };
        let dir = crate::testing::Scratch::new();
        let answers = [
            refused("UNKNOWN", "Player command failed: Restriction violated"),
            refused("UNKNOWN", "Player command failed: RESTRICTION VIOLATED"),
            refused("PREMIUM_REQUIRED", "Restriction violated"),
            refused("UNKNOWN", "Forbidden"),
        ];
        let (spotify, _fake) = online(dir.path(), &answers);
        let now = "Spotify cannot do this right now. Check what is playing and try again.";
        crate::testing::block_local(async {
            let pause = async || {
                let path = "/me/player/pause";
                let e = spotify.request("PUT", path, &[], None).await.unwrap_err();
                assert_eq!(crate::sp::code(&e), "restricted");
                e.message().to_owned()
            };
            assert_eq!(pause().await, now);
            // also while the account lacks a newer permission
            spotify
                .store
                .update(&[("granted_scopes", json!(""))])
                .unwrap();
            assert!(spotify.needs_reauthorization());
            assert_eq!(pause().await, now);
            assert!(pause().await.starts_with("Spotify Premium is required"));
            assert!(pause().await.starts_with("Reconnect Spotify"));
        });
    }

    #[test]
    fn a_refused_access_token_is_renewed_once() {
        let dir = crate::testing::Scratch::new();
        let no = || (401, json!({}));
        let me = (200, json!({"id": "me"}));
        let (spotify, fake) = online(dir.path(), &[no(), rotated(), me, no(), rotated(), no()]);
        crate::testing::block_local(async {
            let me = spotify.request("GET", "/me", &[], None).await.unwrap();
            assert_eq!(me, json!({"id": "me"}));
            let e = spotify.request("GET", "/me", &[], None).await.unwrap_err();
            assert_eq!(crate::sp::code(&e), "auth");
        });
        assert_eq!(fake.sent.borrow().len(), 6);
    }

    #[test]
    fn a_revoked_sign_in_signs_out_and_an_outage_does_not() {
        let dir = crate::testing::Scratch::new();
        let answers = [(500, json!({})), (400, json!({"error": "invalid_grant"}))];
        let (spotify, fake) = signed_in(dir.path(), 9, &answers);
        crate::testing::block_local(async {
            // reads that fail together share one attempt
            let (a, b) = tokio::join!(spotify.token(), spotify.token());
            assert_eq!(crate::sp::code(&a.unwrap_err()), "spotify_error");
            assert_eq!(crate::sp::code(&b.unwrap_err()), "spotify_error");
            assert_eq!(fake.sent.borrow().len(), 1);
            assert!(spotify.connected());
            let pause = spotify.refresh_failure.borrow().as_ref().unwrap().until - mono();
            assert!(pause <= 2.0, "{pause}");

            *spotify.refresh_failure.borrow_mut() = None; // its pause is over
            let e = spotify.token().await.unwrap_err();
            assert!(e.message().contains("expired or was revoked"));
        });
        assert!(!spotify.connected());
        assert_eq!(on_disk(dir.path()), Value::Null);
    }

    #[test]
    fn only_a_sign_in_that_spotify_calls_invalid_signs_out() {
        let refused = |status, body: &str| {
            let response = Response {
                status,
                headers: vec![],
                body: body.into(),
            };
            let answer = read_answer("POST", TOKEN_URL, Ok(response)).unwrap();
            (answer.status, answer.data)
        };
        for (status, body, why) in [
            (
                400,
                r#"{"error": "invalid_grant"}"#,
                "expired or was revoked",
            ),
            (
                401,
                r#"{"error": "invalid_grant"}"#,
                "expired or was revoked",
            ),
            (
                400,
                r#"{"error": "invalid_client"}"#,
                "this app's Client ID",
            ),
            (
                401,
                r#"{"error": "invalid_client"}"#,
                "this app's Client ID",
            ),
        ] {
            let dir = crate::testing::Scratch::new();
            let (spotify, _) = signed_in(dir.path(), 9, &[refused(status, body)]);
            crate::testing::block_local(async {
                let e = spotify.token().await.unwrap_err();
                assert!(e.message().contains(why), "{status} {body}");
                assert_eq!(crate::sp::code(&e), "auth");
            });
            assert!(!spotify.connected(), "{status} {body}");
            assert_eq!(on_disk(dir.path()), Value::Null, "{status} {body}");
        }
        for (status, body) in [
            (400, r#"{"error": "invalid_request"}"#),
            (400, r#"{"error": {"message": "invalid_grant"}}"#),
            (400, "{}"),
            (400, "[]"),
            (401, ""),
            (400, "<html>invalid_grant</html>"),
            (401, r#"{"error": "invalid_gr"#),
        ] {
            let dir = crate::testing::Scratch::new();
            let answers = [refused(status, body), rotated()];
            let (spotify, fake) = signed_in(dir.path(), 9, &answers);
            crate::testing::block_local(async {
                for _ in 0..3 {
                    let e = spotify.token().await.unwrap_err();
                    assert!(e.message().contains("could not renew"), "{status} {body}");
                    assert_eq!(crate::sp::code(&e), "spotify_error");
                }
                // one attempt, and the next one after a pause
                assert_eq!(fake.sent.borrow().len(), 1);
                let pause = spotify.refresh_failure.borrow().as_ref().unwrap().until - mono();
                assert!((14.0..=15.0).contains(&pause), "{pause}");
                assert!(spotify.connected(), "{status} {body}");
                assert_eq!(on_disk(dir.path()), json!("old"), "{status} {body}");

                *spotify.refresh_failure.borrow_mut() = None; // the pause is over
                assert_eq!(spotify.token().await.unwrap(), "a1", "{status} {body}");
            });
        }
    }

    #[test]
    fn a_callback_head_may_fill_its_limit_and_no_more() {
        crate::testing::block_local(async {
            let whole = format!("{:x<100}\r\n\r\n", "");
            let (mut browser, mut stream) = crate::testing::connection().await;
            let send = async {
                browser.write_all(&whole.as_bytes()[..103]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                browser.write_all(&whole.as_bytes()[103..]).await.unwrap();
            };
            let (read, ()) = tokio::join!(read_head(&mut stream, 100), send);
            assert_eq!(read.as_deref(), Some(whole.as_bytes()));

            let (mut browser, mut stream) = crate::testing::connection().await;
            browser.write_all(&[b'x'; 104]).await.unwrap();
            let read = read_head(&mut stream, 100);
            let read = tokio::time::timeout(Duration::from_secs(3), read).await;
            assert_eq!(read.expect("refused without waiting for more"), None);
        });
    }

    proptest! {
        #![proptest_config(generated())]

        #[test]
        fn a_refusal_is_explained_whatever_else_it_holds(any in any_json()) {
            let _ = (denial(&any), denial(&json!({"error": any})), token_error(&any));
            let premium = json!({"error": {"reason": "PREMIUM_REQUIRED", "message": any}});
            let unlisted = json!({"error": {"reason": any, "message": "User not registered"}});
            prop_assert!(denial(&premium).is_some() && denial(&unlisted).is_some());
        }
    }

    proptest! {
        #![proptest_config(few())]

        #[test]
        fn a_request_head_is_read_to_its_blank_line(
            head in prop::collection::vec("[ -~ż]{1,40}", 1..5),
            rest in any::<Vec<u8>>(),
            limit in 0usize..200,
        ) {
            let head = head.join("\r\n");
            let whole = format!("{head}\r\n\r\n").into_bytes();
            let read = |bytes: Vec<u8>, limit: usize| crate::testing::block_local(async move {
                let (mut browser, mut stream) = crate::testing::connection().await;
                browser.write_all(&bytes).await.unwrap();
                browser.shutdown().await.unwrap();
                read_head(&mut stream, limit).await
            });
            let sent = [whole.clone(), rest].concat();
            prop_assert_eq!(read(sent, limit), (head.len() <= limit).then_some(whole));
            prop_assert_eq!(read(head.into_bytes(), 16384), None); // ended early
        }

        #[test]
        fn any_other_callback_leaves_the_sign_in_open(
            bytes in any::<Vec<u8>>(),
            query in "(code=[a-z%&+]{0,3}&|state=[a-z%]{0,4}&|error=x&|[&=#%]){0,5}",
            url in any::<String>(),
        ) {
            let dir = crate::testing::Scratch::new();
            let (spotify, fake) = signed_in(dir.path(), 9, &[]);
            crate::testing::block_local(async {
                open_sign_in(&spotify);
                prop_assert!(!spotify.answer_callback(&bytes).await.unwrap());
                let page = format!("GET /callback?{query} HTTP/1.1\r\nHost: {REDIRECT_HOST}\r\n\r\n");
                prop_assert!(spotify.answer_callback(page.as_bytes()).await.is_err());
                prop_assert!(spotify.finish_auth(&url).await.is_err());
                Ok(())
            })?;
            prop_assert!(spotify.pending() && fake.sent.borrow().is_empty());
        }

        #[test]
        fn any_code_is_passed_on_and_an_odd_answer_keeps_the_account(
            code in "\\PC{1,12}",
            answer in prop_oneof![odd(rotated().1), any_json()],
        ) {
            let dir = crate::testing::Scratch::new();
            let (spotify, fake) = signed_in(dir.path(), 9, &[(200, answer.clone())]);
            let url = format!("http://{REDIRECT_HOST}/callback?state=the-state&code={}", crate::sp::quote_plus(&code));
            let finished = crate::testing::block_local(async {
                open_sign_in(&spotify);
                spotify.finish_auth(&url).await
            });
            let sent = crate::sp::parse_qs(&fake.sent.borrow()[0]);
            prop_assert!(sent.contains(&("code".into(), vec![code])));
            match finished {
                Ok(()) => {
                    prop_assert!(answer["access_token"].is_string());
                    prop_assert_eq!(&on_disk(dir.path()), &answer["refresh_token"]);
                }
                Err(_) => prop_assert_eq!(on_disk(dir.path()), json!("old")),
            }
        }
    }
}
