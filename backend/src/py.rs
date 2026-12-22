// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! What SpotiDeck's Python original got from Python itself and no other plugin needs: `str()` of marked JSON values,
//! `==`, truth, spaces, `math.isclose` and `json.loads` ([`json`]).

pub mod json;

use serde_json::Value;

/// `str(value)` of a value read by [`json::loads`]: a non-finite float's marker reads `inf`, `-inf` or `nan`.
pub fn str_of_marked(value: &Value) -> String {
    match value {
        Value::String(s) => marked(s).map_or_else(|| s.clone(), str::to_owned),
        other => repr(other),
    }
}

fn marked(s: &str) -> Option<&'static str> {
    json::non_finite(s)
}

fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => marked(s).map_or_else(|| format!("{s:?}"), str::to_owned),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let items: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{k:?}: {}", repr(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

/// `bool(value)`.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `c.isspace()`.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `text.strip()`.
pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `text[:n]` (by characters).
pub fn head(text: &str, n: usize) -> &str {
    match text.char_indices().nth(n) {
        Some((i, _)) => &text[..i],
        None => text,
    }
}

/// `a == b` as Python compares values read from JSON: `True == 1 == 1.0`, dicts in any order, two ints exactly.
pub fn eq(a: &Value, b: &Value) -> bool {
    let numeric = |v: &Value| match v {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        _ => None,
    };
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| eq(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| eq(v, w)))
        }
        (Value::Bool(_) | Value::Number(_), Value::Bool(_) | Value::Number(_)) => {
            let (x, y) = (numeric(a), numeric(b));
            // an int and a float beyond 2**53 still compare as floats; no port reads such numbers
            match (a.as_i64(), b.as_i64()) {
                (Some(i), Some(j)) => i == j,
                _ => match (a.as_u64(), b.as_u64()) {
                    (Some(i), Some(j)) => i == j,
                    _ => x == y,
                },
            }
        }
        _ => a == b,
    }
}

/// `math.isclose(a, b, rel_tol=rel, abs_tol=abs)`.
pub fn isclose(a: f64, b: f64, rel: f64, abs: f64) -> bool {
    if a == b {
        return true;
    }
    if a.is_infinite() || b.is_infinite() {
        return false;
    }
    let diff = (b - a).abs();
    diff <= (rel * b).abs() || diff <= (rel * a).abs() || diff <= abs
}

#[cfg(test)]
mod tests;
