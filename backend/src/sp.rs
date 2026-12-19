// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! What every part of SpotiDeck shares: `SpotifyError` (a refusal the panel shows, with its `code` and
//! `retry_after`), Python's clocks, random tokens and the few Python behaviours of JSON values the methods rely on.

use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use dk::Error;
use serde_json::{Map, Value};

pub const SPOTIFY_ERROR: &str = "SpotifyError";

/// `SpotifyError(message, code)`.
pub fn sp(message: impl Into<String>, code: &str) -> Error {
    sp_retry(message, code, 0)
}

/// `SpotifyError(message, code, retry_after)`.
pub fn sp_retry(message: impl Into<String>, code: &str, retry_after: i64) -> Error {
    Error::new(SPOTIFY_ERROR, message)
        .into_refusal()
        .with("code", code)
        .with("retry_after", retry_after)
}

/// `SpotifyError(message)`: the default code.
pub fn spe(message: impl Into<String>) -> Error {
    sp(message, "spotify_error")
}

/// `isinstance(e, SpotifyError)`.
pub fn is_sp(e: &Error) -> bool {
    e.name() == SPOTIFY_ERROR
}

/// `getattr(e, "code", "")`.
pub fn code(e: &Error) -> &str {
    match is_sp(e) {
        true => e.extra().get("code").and_then(Value::as_str).unwrap_or(""),
        false => "",
    }
}

/// `getattr(e, "retry_after", 0)`.
pub fn retry_after(e: &Error) -> i64 {
    match is_sp(e) {
        true => e
            .extra()
            .get("retry_after")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        false => 0,
    }
}

/// A `TypeError` with Python's text.
/// Whether Python would catch this as a `ValueError` (its JSON and Unicode subclasses too).
pub fn is_value_error(e: &Error) -> bool {
    [
        "ValueError",
        "JSONDecodeError",
        "UnicodeError",
        "UnicodeDecodeError",
        "UnicodeEncodeError",
    ]
    .contains(&e.name())
}

pub fn type_error(message: impl Into<String>) -> Error {
    Error::new("TypeError", message)
}

/// `time.monotonic()`.
pub fn mono() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    // offset like Python's (seconds since boot, never near 0): `0 < deadline` checks behave the same
    1000.0 + START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// `time.time()`.
pub fn wall() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

/// `int(time.time() * 1000)`.
pub fn now_ms() -> i64 {
    (wall() * 1000.0) as i64
}

/// `n` bytes from the system's random source (`os.urandom`).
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

/// `base64.urlsafe_b64encode(data).rstrip(b"=")`.
pub fn b64url(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

/// `base64.b64encode(data)`.
pub fn b64std(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// `secrets.token_urlsafe(n)`.
pub fn token_urlsafe(n: usize) -> String {
    b64url(&random_bytes(n))
}

/// `data.get(key)` of a dict, `None` (null) when absent.
pub fn get<'a>(map: &'a Value, key: &str) -> &'a Value {
    static NULL: Value = Value::Null;
    map.get(key).unwrap_or(&NULL)
}

/// `(data or {})`: the object, or an empty one for anything falsy; `None` for a truthy non-object (Python would fail
/// on `.get`), which callers treat as Python's AttributeError.
pub fn or_empty(value: &Value) -> Option<&Map<String, Value>> {
    static EMPTY: OnceLock<Map<String, Value>> = OnceLock::new();
    match value {
        Value::Object(map) => Some(map),
        v if !crate::py::truthy(v) => Some(EMPTY.get_or_init(Map::new)),
        _ => None,
    }
}

/// `(value or {}).get(key)`: a truthy non-object has no `.get`, which Python reports as an AttributeError.
pub fn oget<'a>(value: &'a Value, key: &str) -> Result<&'a Value, Error> {
    static NULL: Value = Value::Null;
    match or_empty(value) {
        Some(map) => Ok(map.get(key).unwrap_or(&NULL)),
        None => Err(attribute_error(value, "get")),
    }
}

/// `AttributeError: '<type>' object has no attribute '<name>'`.
pub fn attribute_error(value: &Value, name: &str) -> Error {
    Error::new(
        "AttributeError",
        format!("'{}' object has no attribute '{name}'", type_name(value)),
    )
}

/// `type(value).__name__`.
pub fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(s) if crate::pyjson::non_finite(s).is_some() => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// A dict or set lookup of `value`: lists and dicts cannot be keys (`TypeError: unhashable type`).
pub fn hashable(value: &Value) -> Result<(), Error> {
    match value {
        Value::Array(_) | Value::Object(_) => Err(type_error(format!(
            "unhashable type: '{}'",
            type_name(value)
        ))),
        _ => Ok(()),
    }
}

/// `value in ("a", "b")`: only an equal str matches.
pub fn one_of(value: &Value, options: &[&str]) -> bool {
    value.as_str().is_some_and(|s| options.contains(&s))
}

/// `type(value) is int` (not bool), as an i64 (Python's ints beyond 64 bits are refused here: every bound checked
/// with this is far smaller).
pub fn int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) if !n.is_f64() => n.as_i64(),
        _ => None,
    }
}

/// `isinstance(value, (int, float)) and not isinstance(value, bool)` as f64, with Python's non-finite floats.
pub fn real(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => match crate::pyjson::non_finite(s) {
            Some("inf") => Some(f64::INFINITY),
            Some("-inf") => Some(f64::NEG_INFINITY),
            Some(_) => Some(f64::NAN),
            None => None,
        },
        _ => None,
    }
}

/// `int(x)` of a Python int or float (truncated toward zero), for values already checked to be in range.
pub fn trunc(value: &Value) -> i64 {
    match value {
        Value::Number(n) if !n.is_f64() => n.as_i64().unwrap_or(0),
        Value::Bool(b) => i64::from(*b),
        other => real(other).map_or(0, |f| f.trunc() as i64),
    }
}

/// A float as Python holds it (`1.0` stays a float).
pub fn num_f(f: f64) -> Value {
    serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
}

/// `json.loads(raw)` of bytes as Python decodes them (UTF-8, a UTF-8 BOM skipped): the value, or `ValueError`'s text.
pub fn loads_bytes(raw: &[u8]) -> Result<Value, String> {
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    let text = std::str::from_utf8(raw).map_err(|e| e.to_string())?;
    crate::pyjson::loads(text).map_err(|f| f.text())
}

/// `bytes.strip()`: ASCII whitespace.
pub fn strip_bytes(raw: &[u8]) -> &[u8] {
    let ws = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c);
    let start = raw.iter().position(|b| !ws(b)).unwrap_or(raw.len());
    let end = raw.iter().rposition(|b| !ws(b)).map_or(start, |i| i + 1);
    &raw[start..end]
}

/// `urllib.parse.quote_plus(text)`: `safe=''`, spaces as `+`.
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

/// `urllib.parse.urlencode(params)`: each value as `str(value)`.
pub fn urlencode(params: &[(String, Value)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(&crate::py::str_of(v))))
        .collect::<Vec<_>>()
        .join("&")
}

/// `urllib.parse.unquote(text)` (UTF-8, undecodable bytes replaced).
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

/// `urllib.parse.parse_qs(query)`: names in first-seen order, each with its values; blank values left out.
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

/// `urllib.parse.urlsplit(url)`: (scheme, netloc, path, query, fragment).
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

/// Days since 1970-01-01 of a date (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// The date of a day number: `date.isoformat()`.
pub fn iso_date(days: i64) -> String {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Today in UTC, as a day number.
pub fn today() -> i64 {
    (wall() / 86400.0).floor() as i64
}

/// `html.escape(text)` (quotes too).
pub fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// `hmac.compare_digest` / `secrets.compare_digest` of two byte strings.
pub fn compare_digest(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `re.fullmatch(r"[chars]{min,max}", text)` for a set of ASCII bytes.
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

    #[test]
    fn urls_are_built_and_read_like_pythons() {
        let params = vec![
            ("q".to_owned(), json!("a b/ć")),
            ("limit".to_owned(), json!(10)),
            ("s".to_owned(), json!("track,episode")),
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
        assert_eq!(code(&Error::new("ValueError", "x")), "");
        assert_eq!(code(&spe("x")), "spotify_error");
    }

    #[test]
    fn values_behave_like_pythons() {
        assert_eq!(int(&json!(true)), None);
        assert_eq!(int(&json!(3)), Some(3));
        assert!(hashable(&json!([1])).is_err());
        assert_eq!(
            oget(&json!(5), "a").unwrap_err().message(),
            "'int' object has no attribute 'get'"
        );
        assert_eq!(oget(&json!(null), "a").unwrap(), &Value::Null);
        assert_eq!(strip_bytes(b" \n{}\t"), b"{}");
        assert_eq!(token_urlsafe(32).len(), 43);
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
            let params: Vec<_> = params.into_iter().map(|(n, v)| (n, json!(v))).collect();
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
            let _ = loads_bytes(&bytes);
            let text = json!([value]).to_string();
            prop_assert_eq!(&loads_bytes(text.as_bytes()).unwrap()[0], &value);
            let marked = [b"\xef\xbb\xbf", text.as_bytes()].concat();
            prop_assert_eq!(&loads_bytes(&marked).unwrap()[0], &value);
            prop_assert!(loads_bytes(cut(&text, &at).as_bytes()).is_err());
            let mut broken = text.into_bytes();
            broken.insert(at.index(broken.len()), 0xff);
            prop_assert!(loads_bytes(&broken).is_err());
        }
    }
}
