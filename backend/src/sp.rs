// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! What every part of SpotiDeck shares: a refusal the panel shows, with its `code` and `retry_after`, clocks, random
//! tokens, and the forms of addresses and JSON that Spotify and the saved files use.

use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use dk::Error;
use serde_json::Value;

/// A refusal; `code` tells the panel its kind.
pub fn sp(message: impl Into<String>, code: &str) -> Error {
    sp_retry(message, code, 0)
}

/// A refusal that ends in `retry_after` seconds.
pub fn sp_retry(message: impl Into<String>, code: &str, retry_after: i64) -> Error {
    Error::refusal(message)
        .with("code", code)
        .with("retry_after", retry_after)
}

/// A refusal of the most common kind.
pub fn spe(message: impl Into<String>) -> Error {
    sp(message, "spotify_error")
}

/// The refusal's kind; empty for any other error.
pub fn code(e: &Error) -> &str {
    e.extra().get("code").and_then(Value::as_str).unwrap_or("")
}

pub fn retry_after(e: &Error) -> i64 {
    e.extra()
        .get("retry_after")
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

/// Seconds that only grow, for deadlines.
pub fn mono() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    // never near 0, which stands for "already over"
    let now = 1000.0 + START.get_or_init(Instant::now).elapsed().as_secs_f64();
    #[cfg(test)]
    let now = now + tests::PASSED.get().0;
    now
}

/// Seconds since 1970.
pub fn wall() -> f64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default();
    #[cfg(test)]
    let now = now + tests::PASSED.get().1;
    now
}

/// Milliseconds since 1970.
pub fn now_ms() -> i64 {
    (wall() * 1000.0) as i64
}

/// `n` bytes from the system's random source.
pub fn random_bytes(n: usize) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut out = vec![0; n];
        if std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut out))
            .is_ok()
        {
            return out;
        }
    }
    let hex = dk::fs::token(n);
    (0..n)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap_or(0))
        .collect()
}

/// URL-safe base64 without padding.
pub fn b64url(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

/// Standard base64.
pub fn b64std(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// `n` random bytes as URL-safe text.
pub fn token_urlsafe(n: usize) -> String {
    b64url(&random_bytes(n))
}

/// The JSON of another program's or server's answer.
pub fn json_of(body: &[u8]) -> Result<Value, serde_json::Error> {
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    serde_json::from_slice(body).or_else(|_| serde_json::from_slice(&whole_characters(body)))
}

/// The JSON with each half of a character (`"\ud83d"` without its other half: a description cut inside an emoji) as
/// U+FFFD. serde_json refuses such a text, and one description would cost the whole answer.
fn whole_characters(body: &[u8]) -> Vec<u8> {
    let unit = |at: usize| {
        let digits = body.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    };
    let (mut out, mut at) = (Vec::with_capacity(body.len()), 0);
    while at < body.len() {
        let (size, half) = match (unit(at), unit(at + 6)) {
            (Some(0xd800..=0xdbff), Some(0xdc00..=0xdfff)) => (12, false),
            (Some(0xd800..=0xdfff), _) => (6, true),
            _ if body[at] == b'\\' => (2, false),
            _ => (1, false),
        };
        let end = body.len().min(at + size);
        out.extend_from_slice(if half { b"\\ufffd" } else { &body[at..end] });
        at = end;
    }
    out
}

/// JSON with `", "` and `": "`, and `\uXXXX` for what is not ASCII: the form under the saved fingerprints.
pub fn dumps_ascii(value: &Value) -> String {
    let mut out = String::new();
    for c in dk::json::dumps(value, None).chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// `text` in a query: spaces as `+`.
pub fn quote_plus(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// A query of these parameters.
pub fn urlencode(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// `%XX` read as UTF-8; what is no UTF-8 becomes U+FFFD, a broken `%` stays.
pub fn unquote(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

/// The parameters of a query: names in first-seen order, each with its values; blank values left out.
pub fn parse_qs(query: &str) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = vec![];
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let name = unquote(&name.replace('+', " "));
        let value = unquote(&value.replace('+', " "));
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some((_, values)) => values.push(value),
            None => out.push((name, vec![value])),
        }
    }
    out
}

/// The parts of an address: (scheme, netloc, path, query, fragment).
pub fn urlsplit(url: &str) -> (String, String, String, String, String) {
    let url: String = url
        .trim_start_matches(|c: char| (c as u32) <= 32)
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = url.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':') {
        let candidate = &rest[..i];
        if !candidate.is_empty()
            && candidate.as_bytes()[0].is_ascii_alphabetic()
            && candidate
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            scheme = candidate.to_ascii_lowercase();
            rest = &rest[i + 1..];
        }
    }
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = after[..end].to_owned();
        rest = &after[end..];
    }
    let (rest, fragment) = match rest.split_once('#') {
        Some((a, b)) => (a, b.to_owned()),
        None => (rest, String::new()),
    };
    let (path, query) = match rest.split_once('?') {
        Some((a, b)) => (a.to_owned(), b.to_owned()),
        None => (rest.to_owned(), String::new()),
    };
    (scheme, netloc, path, query, fragment)
}

/// The date of a day number, `2026-12-31`.
pub fn iso_date(days: i64) -> String {
    let (y, m, d) = dk::time::civil(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Today in UTC, as a day number.
pub fn today() -> i64 {
    (wall() / 86400.0).floor() as i64
}

/// `text` inside HTML, also in an attribute.
pub fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Whether they are equal, in a time that does not tell where they differ.
pub fn compare_digest(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether `text` has `min` to `max` bytes, all of them `allowed`.
pub fn full_match(text: &str, min: usize, max: usize, allowed: impl Fn(u8) -> bool) -> bool {
    (min..=max).contains(&text.len()) && text.bytes().all(allowed)
}

/// `[a-zA-Z0-9]{22}`: a Spotify ID.
pub fn is_spotify_id(text: &str) -> bool {
    full_match(text, 22, 22, |b| b.is_ascii_alphanumeric())
}

/// `[a-fA-F0-9]{32}`: a Client ID.
pub fn is_client_id(text: &str) -> bool {
    full_match(text, 32, 32, |b| b.is_ascii_hexdigit())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proptest::prelude::*;
    use proptest::sample::Index;
    use proptest::test_runner::RngSeed;
    use serde_json::json;
    use std::cell::Cell;

    thread_local! {
        /// Seconds that `Clock` added to `mono` and to `wall`.
        pub static PASSED: Cell<(f64, f64)> = const { Cell::new((0.0, 0.0)) };
    }

    /// Moves `mono` and `wall` for the test's own thread, until it is dropped.
    pub struct Clock;

    impl Clock {
        pub fn pass(&self, mono: f64, wall: f64) {
            let passed = PASSED.get();
            PASSED.set((passed.0 + mono, passed.1 + wall));
        }
    }

    impl Drop for Clock {
        fn drop(&mut self) {
            PASSED.set((0.0, 0.0));
        }
    }

    #[test]
    fn a_moved_clock_is_right_again_after_the_test() {
        let before = (mono(), wall());
        let clock = Clock;
        clock.pass(1000.0, 2000.0);
        assert!(mono() - before.0 >= 1000.0 && wall() - before.1 >= 1999.0);
        drop(clock);
        assert!(mono() - before.0 < 900.0 && wall() - before.1 < 900.0);
    }

    #[test]
    fn addresses_are_built_and_read() {
        let params = vec![
            ("q", "a b/ć".to_owned()),
            ("limit", "10".to_owned()),
            ("s", "track,episode".to_owned()),
        ];
        assert_eq!(
            urlencode(&params),
            "q=a+b%2F%C4%87&limit=10&s=track%2Cepisode"
        );
        assert_eq!(
            parse_qs("code=a%20b&state=x+y&e=&state=z&flag"),
            vec![
                ("code".into(), vec!["a b".into()]),
                ("state".into(), vec!["x y".into(), "z".into()])
            ]
        );
        assert_eq!(
            urlsplit("http://127.0.0.1:43891/callback?code=1#f"),
            (
                "http".into(),
                "127.0.0.1:43891".into(),
                "/callback".into(),
                "code=1".into(),
                "f".into()
            )
        );
        assert_eq!(unquote("%zz%41"), "%zzA");
    }

    #[test]
    fn errors_carry_code_and_retry_after() {
        let e = sp_retry("Wait", "rate_limit", 5);
        assert_eq!(
            (code(&e), retry_after(&e), e.is_refusal()),
            ("rate_limit", 5, true)
        );
        assert_eq!(code(&Error::other("x")), "");
        assert_eq!(code(&spe("x")), "spotify_error");
    }

    #[test]
    fn random_text_and_saved_json_have_their_form() {
        assert_eq!(token_urlsafe(32).len(), 43);
        assert_eq!(
            dumps_ascii(&json!({"n": "ć😀", "a": [1, 2.5]})),
            r#"{"n": "\u0107\ud83d\ude00", "a": [1, 2.5]}"#
        );
    }

    /// Generated tests give the same inputs on every run, so a failure comes back without a saved seed file;
    /// PROPTEST_CASES=100000 looks further.
    pub fn generated() -> ProptestConfig {
        ProptestConfig {
            rng_seed: RngSeed::Fixed(0),
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    /// For tests that open files or sockets in every case. PROPTEST_CASES counts here too: above about 1000 the socket
    /// tests can run out of free ports (AddrInUse), which is no bug in the plugin.
    pub fn few() -> ProptestConfig {
        ProptestConfig {
            cases: 32,
            ..generated()
        }
    }

    /// The start of a text whose end is missing, never all of it.
    pub fn cut<'a>(text: &'a str, at: &Index) -> &'a str {
        &text[..text.floor_char_boundary(at.index(text.len()))]
    }

    /// Any JSON value a damaged or foreign answer could hold.
    pub fn any_json() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            (-3i64..200).prop_map(|n| json!(n)),
            any::<i64>().prop_map(|n| json!(n)),
            any::<u64>().prop_map(|n| json!(n)),
            any::<f64>()
                .prop_filter("finite", |f| f.is_finite())
                .prop_map(|f| json!(f)),
            any::<String>().prop_map(Value::String),
            "[\\x00-\\x1f\"\\\\]{0,4}".prop_map(Value::String),
        ];
        leaf.prop_recursive(3, 16, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                prop::collection::vec(("\\PC{0,4}", inner), 0..4)
                    .prop_map(|pairs| Value::Object(pairs.into_iter().collect())),
            ]
        })
    }

    /// `good` with one to three of its values, at any depth, replaced by any JSON.
    pub fn odd(good: Value) -> impl Strategy<Value = Value> {
        fn paths(value: &Value, at: &str, found: &mut Vec<String>) {
            let mut inside = |key: &str, v: &Value| {
                let path = format!("{at}/{}", key.replace('~', "~0").replace('/', "~1"));
                paths(v, &path, found);
                found.push(path);
            };
            match value {
                Value::Object(map) => map.iter().for_each(|(k, v)| inside(k, v)),
                Value::Array(list) => {
                    let items = list.iter().enumerate();
                    items.for_each(|(i, v)| inside(&i.to_string(), v));
                }
                _ => {}
            }
        }
        let mut found = vec![];
        paths(&good, "", &mut found);
        let changes = prop::collection::vec((prop::sample::select(found), any_json()), 1..4);
        changes.prop_map(move |changes| {
            let mut value = good.clone();
            for (path, new) in changes {
                if let Some(old) = value.pointer_mut(&path) {
                    *old = new;
                }
            }
            value
        })
    }

    proptest! {
        #![proptest_config(generated())]

        #[test]
        fn a_query_reads_back_next_to_damaged_parts(
            params in prop::collection::vec(("[a-c&=+% ż]{0,2}", "\\PC{1,6}|[&=+%# ]{1,4}"), 0..6),
        ) {
            let mut expected: Vec<(String, Vec<String>)> = vec![];
            for (name, value) in &params {
                match expected.iter_mut().find(|(n, _)| n == name) {
                    Some((_, values)) => values.push(value.clone()),
                    None => expected.push((name.clone(), vec![value.clone()])),
                }
            }
            let params: Vec<_> = params.iter().map(|(n, v)| (n.as_str(), v.clone())).collect();
            let query = format!("flag&&{}&blank=&%zz", urlencode(&params));
            prop_assert_eq!(parse_qs(&query), expected);
        }

        #[test]
        fn escapes_are_read_and_broken_ones_stay(text in any::<String>()) {
            let quoted = quote_plus(&text).replace('+', "%20");
            prop_assert_eq!(unquote(&format!("%zz{quoted}%4")), format!("%zz{text}%4"));
        }

        #[test]
        fn any_address_is_split(
            text in any::<String>(),
            near in "([a-z%:/?#&=+ \t\n]|%[0-9a-fA-F]{2}|ż|http://){0,16}",
        ) {
            for text in [text, near] {
                let (_, netloc, path, query, _) = urlsplit(&text);
                prop_assert!(!netloc.contains(['/', '?', '#']));
                prop_assert!(!path.contains(['?', '#']) && !query.contains('#'));
                for (_, values) in parse_qs(&text) {
                    prop_assert!(!values.is_empty());
                }
            }
        }

        #[test]
        fn a_whole_address_is_split_into_its_parts(
            scheme in "[a-z][a-z0-9+.-]{0,5}",
            netloc in "[a-z0-9.:@ż]{0,9}",
            path in "(/[a-z0-9%:@ż]{0,5}){0,3}",
            query in "[a-z0-9%=&?/:ż]{0,9}",
            fragment in "[a-z0-9%=&?/:#ż]{0,9}",
        ) {
            let url = format!("{}://{netloc}{path}?{query}#{fragment}", scheme.to_uppercase());
            prop_assert_eq!(urlsplit(&url), (scheme, netloc, path, query, fragment));
        }

        #[test]
        fn json_is_read_whole_or_refused(
            value in any_json(),
            at in any::<Index>(),
            bytes in any::<Vec<u8>>(),
        ) {
            let _ = json_of(&bytes);
            let text = json!([value]).to_string();
            prop_assert_eq!(&json_of(text.as_bytes()).unwrap()[0], &value);
            let marked = [b"\xef\xbb\xbf", text.as_bytes()].concat();
            prop_assert_eq!(&json_of(&marked).unwrap()[0], &value);
            prop_assert!(json_of(cut(&text, &at).as_bytes()).is_err());
            let mut broken = text.into_bytes();
            broken.insert(at.index(broken.len()), 0xff);
            prop_assert!(json_of(&broken).is_err());
        }
    }
}
