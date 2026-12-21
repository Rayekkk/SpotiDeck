// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! Paste the Client ID and the Soloist key from a phone: a five-minute page on the handheld's private LAN address
//! (2.x's `phone_paste.py`).
//!
//! The page is plain HTTP, so it never sees a key in clear: the QR's address carries a one-time pad after `#`, which a
//! browser does not send, and the page sends each value XORed with pad bytes no other value or attempt has used.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::sp::{mono, sp};

const LIFETIME: u64 = 300;
/// 144 bytes = 192 base64url characters: the longest address (http://192.168.100.200:65535/<43>#<192>, 265 bytes)
/// still fits QR version 10 at error correction L, which the handheld's screen shows sharply enough to scan.
const PAD_BYTES: usize = 144;
const BODY_LIMIT: usize = 2048;
const ATTEMPTS: u32 = 5;
/// asyncio's stream limit given to 2.x's server: the longest request head.
const HEAD_LIMIT: usize = 16384;
const EXPIRED: &str =
    "This page has expired. Select Paste from phone on your handheld for a new code.";
const INVALID: &str = "The page sent an invalid request. Reload it and try again.";
const NOT_SAVED: &str = "Could not save this on your handheld. Check free space and retry.";
const PAGE: &str = include_str!("paste_page.html");

/// What a paste stores: the Client ID and the key (None when left empty), or a refusal for the phone.
pub type Save =
    Rc<dyn Fn(Option<String>, Option<String>) -> Pin<Box<dyn Future<Output = Result<(), Error>>>>>;

fn private(address: Ipv4Addr) -> bool {
    let [a, b, ..] = address.octets();
    a == 10 || (a == 172 && (16..32).contains(&b)) || (a == 192 && b == 168)
}

/// Ask the routing table for the LAN interface without sending network traffic.
fn lan_address() -> std::io::Result<Ipv4Addr> {
    let mut candidates: Vec<IpAddr> = vec![];
    for destination in ["192.0.2.1", "198.51.100.1"] {
        let probe = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|probe| {
            probe.connect((destination, 9))?;
            probe.local_addr()
        });
        if let Ok(address) = probe {
            candidates.push(address.ip());
        }
    }
    #[cfg(unix)]
    if let Ok(name) = nix::unistd::gethostname() {
        use std::net::ToSocketAddrs;
        if let Ok(found) = (name.to_string_lossy().as_ref(), 0).to_socket_addrs() {
            candidates.extend(found.map(|a| a.ip()).filter(IpAddr::is_ipv4));
        }
    }
    first_private(candidates)
        .ok_or_else(|| std::io::Error::other("No private Wi-Fi or Ethernet address is available."))
}

fn first_private(candidates: Vec<IpAddr>) -> Option<Ipv4Addr> {
    candidates.into_iter().find_map(|a| match a {
        IpAddr::V4(v4) if private(v4) => Some(v4),
        _ => None,
    })
}

/// `base64.urlsafe_b64decode(value + padding)`: lenient as binascii is (other characters skipped, input after a
/// full pad ignored); None where Python raises.
fn unpad(value: &Value) -> Option<Vec<u8>> {
    let text = value.as_str()?;
    if text.chars().count() > BODY_LIMIT || !text.is_ascii() {
        return None;
    }
    let padded = format!("{text}{}", "=".repeat((4 - text.len() % 4) % 4));
    let mut out = vec![];
    let (mut quad, mut pads, mut left) = (0u8, 0u8, 0u32);
    for c in padded.bytes() {
        let c = match c {
            b'-' => b'+',
            b'_' => b'/',
            other => other,
        };
        if c == b'=' {
            pads += 1;
            if quad >= 2 && quad + pads >= 4 {
                return Some(out);
            }
            continue;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        } as u32;
        pads = 0;
        match quad {
            0 => left = v,
            1 => {
                out.push(((left << 2) | (v >> 4)) as u8);
                left = v & 0x0f;
            }
            2 => {
                out.push(((left << 4) | (v >> 2)) as u8);
                left = v & 0x03;
            }
            _ => out.push(((left << 6) | v) as u8),
        }
        quad = (quad + 1) % 4;
    }
    (quad == 0).then_some(out)
}

struct Session {
    host: String,
    path: String,
    pad: Vec<u8>,
    used: Cell<usize>,
    attempts: Cell<u32>,
    deadline: f64,
    expires_at: i64,
}

pub struct PhonePaste {
    save: Save,
    server: RefCell<Option<JoinHandle<()>>>,
    session: RefCell<Option<Rc<Session>>>,
    expiry_task: RefCell<Option<JoinHandle<()>>>,
    tasks: RefCell<Vec<(u64, JoinHandle<()>)>>,
    next: Cell<u64>,
}

impl PhonePaste {
    pub fn new(save: Save) -> Rc<Self> {
        Rc::new(Self {
            save,
            server: RefCell::new(None),
            session: RefCell::new(None),
            expiry_task: RefCell::new(None),
            tasks: RefCell::new(vec![]),
            next: Cell::new(0),
        })
    }

    pub fn status(&self) -> Value {
        match self.session.borrow().as_ref() {
            Some(session) => json!({"expiresAt": session.expires_at}),
            None => Value::Null,
        }
    }

    pub async fn start(self: &Rc<Self>) -> Result<Value, Error> {
        self.cancel();
        let refused = || {
            sp(
                "Connect this handheld to Wi-Fi or Ethernet to paste from your phone.",
                "setup",
            )
        };
        let address = tokio::task::spawn_blocking(lan_address)
            .await
            .map_err(crate::service::panicked)?
            .map_err(|_| refused())?;
        // Port 0: the system picks a free one. The QR carries it, so nothing has to be registered or kept free.
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(address), 0))
            .await
            .map_err(|_| refused())?;
        let port = listener.local_addr()?.port();
        let pad = crate::sp::random_bytes(PAD_BYTES);
        let path = format!("/{}", crate::sp::token_urlsafe(32));
        let session = Rc::new(Session {
            host: format!("{address}:{port}"),
            path: path.clone(),
            pad: pad.clone(),
            used: Cell::new(0),
            attempts: Cell::new(0),
            deadline: mono() + LIFETIME as f64,
            expires_at: crate::sp::now_ms() + LIFETIME as i64 * 1000,
        });
        // Cancel any session started concurrently while we awaited lan_address / bind.
        self.cancel();
        self.serve(listener);
        let expires_at = session.expires_at;
        *self.session.borrow_mut() = Some(session);
        let this = Rc::downgrade(self);
        *self.expiry_task.borrow_mut() = Some(tokio::task::spawn_local(async move {
            tokio::time::sleep(Duration::from_secs(LIFETIME)).await;
            if let Some(paste) = this.upgrade() {
                paste.expiry_task.borrow_mut().take(); // this task ends here: nothing to cancel
                paste.cancel();
            }
        }));
        Ok(
            json!({"url": format!("http://{address}:{port}{path}#{}", crate::sp::b64url(&pad)),
                  "expiresAt": expires_at}),
        )
    }

    /// Answers the connections `listener` takes, at most 16 at once.
    fn serve(self: &Rc<Self>, listener: TcpListener) {
        let this = Rc::downgrade(self);
        *self.server.borrow_mut() = Some(tokio::task::spawn_local(async move {
            loop {
                let stream = match listener.accept().await {
                    Ok((stream, _)) => stream,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let Some(paste) = this.upgrade() else { return };
                if paste.tasks.borrow().len() >= 16 {
                    drop(stream);
                    continue;
                }
                let id = paste.next.get();
                paste.next.set(id + 1);
                let handler = paste.clone();
                let task = tokio::task::spawn_local(async move {
                    handler.handle(stream).await;
                    handler.tasks.borrow_mut().retain(|(n, _)| *n != id);
                });
                paste.tasks.borrow_mut().push((id, task));
            }
        }));
    }

    /// Stop listening now; a request already being answered finishes by itself, without saving.
    pub fn cancel(&self) {
        *self.session.borrow_mut() = None;
        if let Some(server) = self.server.borrow_mut().take() {
            server.abort();
        }
        if let Some(task) = self.expiry_task.borrow_mut().take() {
            task.abort();
        }
    }

    /// `cancel()` and drop open connections at once (the unload).
    pub fn abandon(&self) {
        self.cancel();
        for (_, task) in self.tasks.borrow_mut().drain(..) {
            task.abort();
        }
    }

    async fn handle(&self, mut stream: TcpStream) {
        let (status, kind, body, nonce) = match self.answer(&mut stream).await {
            Ok(answer) => answer,
            Err(()) => ("400 Bad Request", false, Value::String(String::new()), None),
        };
        let body = match (kind, body) {
            (false, Value::String(_)) => json!({"error": INVALID}),
            (_, body) => body,
        };
        let (payload, policy, content) = match kind {
            true => {
                let nonce = nonce.unwrap_or_default();
                (
                    body.as_str().unwrap_or_default().as_bytes().to_vec(),
                    format!(
                        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; connect-src 'self'; \
                         form-action 'none'; base-uri 'none'; frame-ancestors 'none'"
                    ),
                    "text/html; charset=utf-8",
                )
            }
            false => (
                crate::spotify::dumps_ascii(&body).into_bytes(),
                "default-src 'none'; frame-ancestors 'none'".to_owned(),
                "application/json",
            ),
        };
        let mut response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content}\r\nCache-Control: no-store\r\n\
             Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: {policy}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes();
        response.extend_from_slice(&payload);
        let _ = stream.write_all(&response).await;
        let _ = stream.shutdown().await;
    }

    /// The answer: status, HTML (true) or JSON, its body and the page's nonce; Err for 2.x's caught errors and its
    /// unexpected ones alike (both answered with the default 400).
    async fn answer(
        &self,
        stream: &mut TcpStream,
    ) -> Result<(&'static str, bool, Value, Option<String>), ()> {
        let deadline = Duration::from_secs(5);
        let mut buffer: Vec<u8> = vec![];
        let head_end = tokio::time::timeout(deadline, async {
            let mut chunk = [0u8; 4096];
            loop {
                if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    return (at <= HEAD_LIMIT).then_some(at + 4).ok_or(());
                }
                if buffer.len() > HEAD_LIMIT + 3 {
                    return Err(());
                }
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return Err(()),
                    Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                }
            }
        })
        .await
        .map_err(|_| ())??;
        let head = std::str::from_utf8(&buffer[..head_end]).map_err(|_| ())?;
        if !head.is_ascii() {
            return Err(());
        }
        let lines: Vec<&str> = head.split("\r\n").collect();
        let mut first = lines[0].splitn(3, ' ');
        let (Some(method), Some(target), Some(protocol)) =
            (first.next(), first.next(), first.next())
        else {
            return Err(());
        };
        let mut hosts: Vec<&str> = vec![];
        let mut lengths: Vec<&str> = vec![];
        for line in &lines[1..] {
            if let Some((name, value)) = line.split_once(':') {
                match crate::py::strip(name).to_ascii_lowercase().as_str() {
                    "host" => hosts.push(crate::py::strip(value)),
                    "content-length" => lengths.push(crate::py::strip(value)),
                    _ => {}
                }
            }
        }
        let session = self.session.borrow().clone();
        let Some(session) = session.filter(|s| {
            mono() <= s.deadline
                && ["HTTP/1.0", "HTTP/1.1"].contains(&protocol)
                && hosts == [s.host.as_str()]
                && crate::sp::compare_digest(target.as_bytes(), s.path.as_bytes())
        }) else {
            return Ok(("404 Not Found", false, json!({"error": EXPIRED}), None));
        };
        match method {
            "GET" => {
                let nonce = crate::sp::token_urlsafe(18);
                let page = PAGE
                    .replace("{nonce}", &nonce)
                    .replace(
                        "{redirect}",
                        &crate::sp::html_escape(crate::spotify::REDIRECT),
                    )
                    .replace("{used}", &session.used.get().to_string());
                Ok(("200 OK", true, Value::String(page), Some(nonce)))
            }
            "POST" => {
                let length = match lengths.as_slice() {
                    [one] if !one.is_empty() && one.bytes().all(|b| b.is_ascii_digit()) => {
                        one.parse::<usize>().unwrap_or(usize::MAX)
                    }
                    _ => usize::MAX,
                };
                if length > BODY_LIMIT {
                    return Ok((
                        "413 Content Too Large",
                        false,
                        json!({"error": "The page sent too much data."}),
                        None,
                    ));
                }
                let mut raw = buffer[head_end..].to_vec();
                tokio::time::timeout(deadline, async {
                    let mut chunk = [0u8; 4096];
                    while raw.len() < length {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return Err(()),
                            Ok(n) => raw.extend_from_slice(&chunk[..n]),
                        }
                    }
                    Ok(())
                })
                .await
                .map_err(|_| ())??;
                raw.truncate(length);
                let (status, body) = self.submit(&session, &raw).await?;
                Ok((status, false, body, None))
            }
            _ => Ok((
                "405 Method Not Allowed",
                false,
                json!({"error": "Use the page on your phone."}),
                None,
            )),
        }
    }

    async fn submit(&self, session: &Rc<Session>, raw: &[u8]) -> Result<(&'static str, Value), ()> {
        session.attempts.set(session.attempts.get() + 1);
        if session.attempts.get() > ATTEMPTS {
            self.cancel();
            return Ok((
                "429 Too Many Requests",
                json!({"error": "Too many attempts. Select Paste from phone on your handheld for a new code."}),
            ));
        }
        let parsed = crate::sp::loads_bytes(raw).ok().and_then(|data| {
            let data = data.as_object()?.clone();
            let offset = data.get("offset")?.clone();
            let client = unpad(data.get("clientId")?)?;
            let key = unpad(data.get("key")?)?;
            crate::sp::int(&offset).map(|o| (o, client, key))
        });
        let used = session.used.get();
        let Some((offset, client, key)) = parsed else {
            return Ok(("400 Bad Request", json!({"error": INVALID, "offset": used})));
        };
        if offset != used as i64 {
            return Ok((
                "409 Conflict",
                json!({"error": "This page is out of date. Reload it and try again.", "offset": used}),
            ));
        }
        let need = client.len() + key.len();
        if need == 0 {
            return Ok((
                "400 Bad Request",
                json!({"error": "Enter a Client ID, a player key or both.", "offset": offset}),
            ));
        }
        if used + need > session.pad.len() {
            return Ok((
                "400 Bad Request",
                json!({"error": "This is too long for this code. Select Paste from phone on your handheld for a new code.",
                       "offset": offset}),
            ));
        }
        // Spent even if the values are refused: they have crossed the network once.
        session.used.set(used + need);
        let pad = &session.pad[used..used + need];
        let open = |sealed: &[u8], pad: &[u8]| -> Option<Option<String>> {
            let plain: Vec<u8> = sealed.iter().zip(pad).map(|(a, b)| a ^ b).collect();
            let text = String::from_utf8(plain).ok()?;
            let text = crate::py::strip(&text);
            Some((!text.is_empty()).then(|| text.to_owned()))
        };
        let (Some(client_id), Some(key)) = (
            open(&client, &pad[..client.len()]),
            open(&key, &pad[client.len()..]),
        ) else {
            return Ok((
                "400 Bad Request",
                json!({"error": INVALID, "offset": session.used.get()}),
            ));
        };
        let current = |paste: &Self| {
            paste
                .session
                .borrow()
                .as_ref()
                .is_some_and(|s| Rc::ptr_eq(s, session))
        };
        if !current(self) {
            return Ok(("404 Not Found", json!({"error": EXPIRED})));
        }
        let saved = match (&client_id, &key) {
            (Some(_), Some(_)) => "Client ID and player key saved.",
            (Some(_), None) => "Client ID saved.",
            _ => "Player key saved.",
        };
        match (self.save)(client_id, key).await {
            Ok(()) => {}
            Err(e) if crate::sp::is_sp(&e) => {
                return Ok((
                    "400 Bad Request",
                    json!({"error": e.message(), "offset": session.used.get()}),
                ));
            }
            // An unsafe path is refused, not full: free space would not help.
            Err(e) if e.is_os() && e.name() != dk::fs::UNSAFE_PATH => {
                return Ok((
                    "500 Internal Server Error",
                    json!({"error": NOT_SAVED, "offset": session.used.get()}),
                ));
            }
            Err(_) => return Err(()),
        }
        if current(self) {
            self.cancel(); // one successful paste per code
        }
        Ok((
            "200 OK",
            json!({"message": format!("{saved} Return to your handheld.")}),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sp::tests::{any_json, cut, few, generated, odd};
    use proptest::prelude::*;

    #[test]
    fn values_are_decoded_like_binascii() {
        assert_eq!(unpad(&json!("aGk")), Some(b"hi".to_vec()));
        assert_eq!(unpad(&json!("")), Some(vec![]));
        assert_eq!(unpad(&json!("-_-_")), Some(vec![0xfb, 0xff, 0xbf]));
        assert_eq!(unpad(&json!("a")), None);
        assert_eq!(unpad(&json!("aG!k")), None);
        assert_eq!(unpad(&json!("aGk=x")), Some(b"hi".to_vec()));
        assert_eq!(unpad(&json!(5)), None);
        assert_eq!(unpad(&json!("é")), None);
    }

    #[test]
    fn only_private_addresses_are_offered() {
        assert!(private(Ipv4Addr::new(192, 168, 1, 2)));
        assert!(private(Ipv4Addr::new(172, 31, 0, 1)));
        assert!(!private(Ipv4Addr::new(172, 32, 0, 1)));
        assert!(!private(Ipv4Addr::new(8, 8, 8, 8)));
        assert!(!private(Ipv4Addr::new(192, 0, 2, 1)));
        assert!(!private(Ipv4Addr::new(8, 168, 0, 1)));
    }

    #[test]
    fn the_first_private_address_is_taken() {
        let of = |list: &[&str]| first_private(list.iter().map(|a| a.parse().unwrap()).collect());
        let home = Some(Ipv4Addr::new(192, 168, 1, 2));
        assert_eq!(of(&["8.8.8.8", "::1", "192.168.1.2", "10.0.0.1"]), home);
        assert_eq!(of(&["8.8.8.8", "127.0.0.1", "fd00::1"]), None);
        assert_eq!(of(&[]), None);
    }

    #[test]
    fn the_page_has_its_placeholders() {
        assert_eq!(PAGE.matches("{nonce}").count(), 2);
        assert!(PAGE.contains("{redirect}") && PAGE.contains("{used}"));
    }

    #[test]
    fn two_starts_at_once_leave_one_server() {
        if lan_address().is_err() {
            return; // no private network on this computer: nothing can be started
        }
        crate::testing::block_local(async {
            let paste = PhonePaste::new(Rc::new(|_, _| Box::pin(async { Ok(()) })));
            let (a, b) = tokio::join!(paste.start(), paste.start());
            tokio::time::sleep(Duration::from_millis(50)).await; // the cancelled server drops its socket
            let mut open = vec![];
            for started in [a.unwrap(), b.unwrap()] {
                let url = started["url"].as_str().unwrap().to_owned();
                let host = url["http://".len()..].split('/').next().unwrap();
                let tried = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(host));
                if let Ok(Ok(phone)) = tried.await {
                    let path = url.split_once(host).unwrap().1.split('#').next().unwrap();
                    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n");
                    open.push((phone, request, started["expiresAt"].clone()));
                }
            }
            assert_eq!(open.len(), 1);

            // the one left answers for five minutes
            let (mut phone, request, expires) = open.remove(0);
            assert_eq!(paste.status(), json!({"expiresAt": expires}));
            let left = expires.as_i64().unwrap() - crate::sp::now_ms();
            assert!((280_000..=300_000).contains(&left), "{left}");
            let left = paste.session.borrow().as_ref().unwrap().deadline - mono();
            assert!((280.0..=300.0).contains(&left), "{left}");
            phone.write_all(request.as_bytes()).await.unwrap();
            let mut answer = String::new();
            phone.read_to_string(&mut answer).await.unwrap();
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            tokio::time::sleep(Duration::from_millis(50)).await;
            // an answered connection makes room for the next
            assert!(paste.tasks.borrow().is_empty());
            paste.abandon();
        });
    }

    type Saved = Rc<RefCell<Vec<(Option<String>, Option<String>)>>>;

    /// An open page on this computer only, and what it saved ("refused" is refused, as a wrong Client ID is).
    fn open_page() -> (Rc<PhonePaste>, Saved) {
        let saved = Saved::default();
        let log = saved.clone();
        let paste = open_page_with(Rc::new(move |id, key| {
            let log = log.clone();
            Box::pin(async move {
                if id.as_deref() == Some("refused") {
                    return Err(sp("Refused.", "setup"));
                }
                log.borrow_mut().push((id, key));
                Ok(())
            })
        }));
        (paste, saved)
    }

    fn open_page_with(save: Save) -> Rc<PhonePaste> {
        let paste = PhonePaste::new(save);
        *paste.session.borrow_mut() = Some(Rc::new(Session {
            host: "here".into(),
            path: "/secret".into(),
            pad: (1..=PAD_BYTES as u8).collect(),
            used: Cell::new(0),
            attempts: Cell::new(0),
            deadline: mono() + 60.0,
            expires_at: 0,
        }));
        paste
    }

    /// The whole answer to one request.
    async fn ask(paste: &PhonePaste, request: &str) -> String {
        ask_in_parts(paste, &[request]).await
    }

    /// The same for a request that arrives in parts.
    async fn ask_in_parts(paste: &PhonePaste, parts: &[&str]) -> String {
        let (mut phone, page) = crate::testing::connection().await;
        let send = async {
            for (n, part) in parts.iter().enumerate() {
                if n > 0 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                phone.write_all(part.as_bytes()).await.unwrap();
            }
        };
        tokio::join!(send, paste.handle(page));
        let mut answer = String::new();
        phone.read_to_string(&mut answer).await.unwrap();
        answer
    }

    /// What the page sends: the values sealed with the pad from `offset`.
    fn sealed(offset: usize, id: &str, key: &str) -> String {
        let mut pad = (1..=PAD_BYTES as u8).skip(offset);
        let mut seal = |text: &str| -> String {
            let bytes: Vec<u8> = text.bytes().map(|b| b ^ pad.next().unwrap()).collect();
            crate::sp::b64url(&bytes)
        };
        let body = json!({"offset": offset, "clientId": seal(id), "key": seal(key)}).to_string();
        let length = body.len();
        format!("POST /secret HTTP/1.1\r\nHost: here\r\nContent-Length: {length}\r\n\r\n{body}")
    }

    #[test]
    fn an_answered_connection_leaves_the_others_open() {
        crate::testing::block_local(async {
            let (paste, _) = open_page();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            paste.serve(listener);
            let open = async |count: usize| {
                let counted = async {
                    while paste.tasks.borrow().len() != count {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                let waited = tokio::time::timeout(Duration::from_secs(5), counted).await;
                waited.unwrap_or_else(|_| panic!("{} open", paste.tasks.borrow().len()));
            };
            let _silent = TcpStream::connect(address).await.unwrap();
            open(1).await;
            let mut asking = TcpStream::connect(address).await.unwrap();
            open(2).await;
            let request = b"GET /secret HTTP/1.1\r\nHost: here\r\n\r\n";
            asking.write_all(request).await.unwrap();
            let mut answer = String::new();
            asking.read_to_string(&mut answer).await.unwrap();
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            open(1).await; // the silent one is still known, so the unload can end it
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(paste.tasks.borrow().len(), 1);
            paste.abandon();
        });
    }

    #[test]
    fn a_paste_is_saved_once_and_closes_the_page() {
        crate::testing::block_local(async {
            let (paste, saved) = open_page();
            let refused = ask(&paste, &sealed(0, "refused", "")).await;
            assert!(refused.starts_with("HTTP/1.1 400") && refused.contains("Refused."));
            // what crossed the network is spent: the same bytes of the pad are not taken again
            let again = ask(&paste, &sealed(0, "my-id", "my-key")).await;
            assert!(again.starts_with("HTTP/1.1 409"), "{again}");
            let next = sealed("refused".len(), "my-id", "my-key");
            assert!(ask(&paste, &next).await.starts_with("HTTP/1.1 200"));
            assert!(ask(&paste, &next).await.starts_with("HTTP/1.1 404"));
            let values = (Some("my-id".into()), Some("my-key".into()));
            assert_eq!(*saved.borrow(), [values]);
        });
    }

    #[test]
    fn a_full_disk_is_named_and_the_same_page_can_send_again() {
        let dir = crate::testing::Scratch::new();
        let store = Rc::new(crate::store::Store::new(&dir.path().join("settings")).unwrap());
        let target = store.clone();
        let paste = open_page_with(Rc::new(move |id, _| {
            let target = target.clone();
            Box::pin(async move { target.update(&[("setup_client_id", json!(id))]) })
        }));
        let id = "fedcba9876543210fedcba9876543210";
        crate::testing::block_local(async {
            dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
            let full = ask(&paste, &sealed(0, id, "")).await;
            dk::fs::fault::clear();
            let (head, body) = full.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("HTTP/1.1 500"), "{full}");
            // the whole answer: no path, Client ID or key in it
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body, json!({"error": NOT_SAVED, "offset": id.len()}));
            assert_eq!(store.get("setup_client_id"), Value::Null);
            let next = ask(&paste, &sealed(id.len(), id, "")).await;
            assert!(next.starts_with("HTTP/1.1 200"), "{next}");
            assert_eq!(store.get("setup_client_id"), json!(id));
        });
    }

    #[test]
    fn an_error_that_is_not_the_disk_stays_an_invalid_request() {
        crate::testing::block_local(async {
            for name in ["ValueError", dk::fs::UNSAFE_PATH] {
                let paste = open_page_with(Rc::new(move |_, _| {
                    Box::pin(async move { Err(Error::new(name, "/home/deck/private")) })
                }));
                let answer = ask(&paste, &sealed(0, "my-id", "")).await;
                assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
                let body = answer.split_once("\r\n\r\n").unwrap().1;
                let body: Value = serde_json::from_str(body).unwrap();
                assert_eq!(body, json!({"error": INVALID}));
            }
        });
    }

    #[test]
    fn the_page_answers_only_its_own_address_and_a_few_tries() {
        crate::testing::block_local(async {
            let (paste, saved) = open_page();
            let good = sealed(0, "my-id", "");
            for (request, status) in [
                ("GET /secret HTTP/1.1\r\nHost: here\r\n\r\n".into(), 200),
                ("GET / HTTP/1.1\r\nHost: here\r\n\r\n".into(), 404),
                (good.replace("/secret", "/secreT"), 404),
                (good.replace("Host: here", "Host: evil.example"), 404),
                (good.replace("Host: here\r\n", ""), 404),
                (good.replace("POST", "PUT"), 405),
                (
                    good.replace("Content-Length: ", "Content-Length: 9999"),
                    413,
                ),
                (good.replace("Content-Length", "X-Length"), 413),
                ("hello\r\n\r\n".into(), 400),
            ] {
                let answer = ask(&paste, &request).await;
                let expected = format!("HTTP/1.1 {status}");
                assert!(answer.starts_with(&expected), "{request} {answer}");
            }
            assert_eq!(paste.session.borrow().as_ref().unwrap().attempts.get(), 0);
            let junk = "POST /secret HTTP/1.1\r\nHost: here\r\nContent-Length: 2\r\n\r\n{}";
            for _ in 0..ATTEMPTS {
                assert!(ask(&paste, junk).await.starts_with("HTTP/1.1 400"));
            }
            assert!(ask(&paste, &good).await.starts_with("HTTP/1.1 429"));
            assert!(ask(&paste, &good).await.starts_with("HTTP/1.1 404"));
            assert!(saved.borrow().is_empty());
        });
    }

    #[test]
    fn a_request_head_may_fill_its_limit_and_no_more() {
        crate::testing::block_local(async {
            let (paste, _) = open_page();
            let start = "GET /secret HTTP/1.1\r\nHost: here\r\nX: ";
            let longest = format!("{start:x<HEAD_LIMIT$}\r\n\r\n");
            let (most, last) = longest.split_at(longest.len() - 1);
            let answer = ask_in_parts(&paste, &[most, last]).await;
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            // refused at once, not after the five seconds a silent phone gets
            let endless = longest.replace("\r\n\r\n", "xxxx");
            let answer = tokio::time::timeout(Duration::from_secs(3), ask(&paste, &endless));
            assert!(answer.await.unwrap().starts_with("HTTP/1.1 400"));
        });
    }

    #[test]
    fn a_body_may_fill_its_limit_and_follow_the_head() {
        crate::testing::block_local(async {
            let (paste, saved) = open_page();
            let request = sealed(0, "my-id", "");
            let signed = request.replace("Content-Length: ", "Content-Length: +");
            let answer = ask(&paste, &signed).await;
            assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");

            let (_, body) = request.split_once("\r\n\r\n").unwrap();
            let body = format!("{body:<BODY_LIMIT$}");
            let head = format!(
                "POST /secret HTTP/1.1\r\nHost: here\r\nContent-Length: {BODY_LIMIT}\r\n\r\n"
            );
            let answer = ask_in_parts(&paste, &[&head, &body[..9], &body[9..]]).await;
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            assert_eq!(*saved.borrow(), [(Some("my-id".into()), None)]);
        });
    }

    #[test]
    fn values_may_use_the_whole_pad_and_no_more() {
        crate::testing::block_local(async {
            let (id, key) = ("i".repeat(32), "k".repeat(PAD_BYTES - 32));
            for (id, key, said) in [
                (id.as_str(), key.as_str(), "Client ID and player key saved."),
                ("my-id", "", "Client ID saved."),
                ("", "my-key", "Player key saved."),
            ] {
                let (paste, saved) = open_page();
                let long = crate::sp::b64url(&[0; PAD_BYTES + 1]);
                let long = json!({"offset": 0, "clientId": long, "key": ""}).to_string();
                let length = long.len();
                let answer = ask(
                    &paste,
                    &format!("POST /secret HTTP/1.1\r\nHost: here\r\nContent-Length: {length}\r\n\r\n{long}"),
                )
                .await;
                assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
                assert!(answer.contains("too long for this code"), "{answer}");
                assert!(saved.borrow().is_empty());
                // nothing of the pad was spent on it
                let answer = ask(&paste, &sealed(0, id, key)).await;
                assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
                assert!(answer.contains(&format!("\"{said} Return")), "{answer}");
                assert_eq!(saved.borrow().len(), 1);
            }
        });
    }

    #[test]
    fn an_unload_closes_the_page_and_its_open_connections() {
        crate::testing::block_local(async {
            let (paste, _) = open_page();
            assert_eq!(paste.status(), json!({"expiresAt": 0}));
            let (mut phone, page) = crate::testing::connection().await;
            let handler = paste.clone();
            let task = tokio::task::spawn_local(async move { handler.handle(page).await });
            paste.tasks.borrow_mut().push((0, task));
            tokio::time::sleep(Duration::from_millis(50)).await; // it waits for the request

            paste.abandon();
            let ended = phone.read_u8();
            let ended = tokio::time::timeout(Duration::from_secs(3), ended).await;
            assert!(ended.expect("closed at once").is_err());
            assert_eq!(paste.status(), Value::Null);
            let answer = ask(&paste, "GET /secret HTTP/1.1\r\nHost: here\r\n\r\n").await;
            assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
        });
    }

    proptest! {
        #![proptest_config(generated())]

        #[test]
        fn sealed_bytes_are_decoded(bytes in any::<Vec<u8>>(), any in any_json(), text in "[ -~]{0,40}") {
            prop_assert_eq!(unpad(&json!(crate::sp::b64url(&bytes))), Some(bytes));
            let _ = unpad(&any);
            if let Some(read) = unpad(&json!(text)) {
                prop_assert!(read.len() <= text.len() * 3 / 4);
            }
            prop_assert_eq!(unpad(&json!("A".repeat(BODY_LIMIT + 4))), None);
        }

        #[test]
        fn a_damaged_body_saves_nothing_and_the_next_is_read(
            bytes in any::<Vec<u8>>(),
            body in odd(json!({"offset": 0, "clientId": "aGk", "key": "aGk"})),
            at in any::<prop::sample::Index>(),
        ) {
            let whole = json!({"offset": 0, "clientId": "aGk", "key": "aGk"}).to_string();
            let (paste, saved) = open_page();
            let session = paste.session.borrow().clone().unwrap();
            crate::testing::block_local(async {
                for raw in [&bytes, cut(&whole, &at).as_bytes()] {
                    let (status, _) = paste.submit(&session, raw).await.unwrap();
                    prop_assert!(status.starts_with("400"), "{status}");
                }
                prop_assert!(saved.borrow().is_empty() && session.used.get() == 0);
                let (status, _) = paste.submit(&session, body.to_string().as_bytes()).await.unwrap();
                prop_assert!(session.used.get() <= PAD_BYTES);
                prop_assert_eq!(saved.borrow().len(), usize::from(status.starts_with("200")));
                if !status.starts_with("200") && session.used.get() + 5 <= PAD_BYTES {
                    let request = sealed(session.used.get(), "my-id", "");
                    let raw = request.split("\r\n\r\n").nth(1).unwrap();
                    prop_assert_eq!(paste.submit(&session, raw.as_bytes()).await.unwrap().0, "200 OK");
                    prop_assert_eq!(&*saved.borrow(), &[(Some("my-id".into()), None)]);
                }
                Ok(())
            })?;
        }
    }

    proptest! {
        #![proptest_config(few())]

        #[test]
        fn any_two_values_arrive_as_they_were_pasted(id in "\\PC{0,20}", key in "[ -~]{0,64}") {
            let text = |t: &str| Some(crate::py::strip(t).to_owned()).filter(|t| !t.is_empty());
            let (paste, saved) = open_page();
            let answer = crate::testing::block_local(ask(&paste, &sealed(0, &id, &key)));
            if id.is_empty() && key.is_empty() {
                prop_assert!(answer.starts_with("HTTP/1.1 400") && saved.borrow().is_empty());
            } else {
                prop_assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
                prop_assert_eq!(&*saved.borrow(), &[(text(&id), text(&key))]);
            }
        }

        #[test]
        fn any_other_request_is_refused(
            head in "((GET|POST|PUT) /(secret)?( HTTP/1.1)?\r\n)?((Host|Content-Length|ż)[: ]{0,2}(here|-?[0-9]{1,30})?\r\n){0,4}",
            text in any::<String>(),
        ) {
            let (paste, saved) = open_page();
            crate::testing::block_local(async {
                for request in [head, text] {
                    // no body follows, so a POST to the page would wait for it
                    let request = request.replace("POST /secret", "POST /other") + "\r\n\r\n";
                    let answer = ask(&paste, &request).await;
                    let page = request.starts_with("GET /secret HTTP/1.1\r\n") && answer.starts_with("HTTP/1.1 200");
                    prop_assert!(page || answer.starts_with("HTTP/1.1 4"), "{request} {answer}");
                }
                Ok(())
            })?;
            prop_assert!(saved.borrow().is_empty());
            prop_assert_eq!(paste.session.borrow().as_ref().unwrap().attempts.get(), 0);
        }
    }
}
