// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! What SpotiDeck's Python original got from Python itself and no other plugin needs: `str()` of marked JSON values,
//! `==`, `str.casefold()`, `math.isclose` and `json.loads` ([`json`]).
//!
//! Values and text shared with other ports come from `dk::py`.

pub use dk::py::{head, is_space, splitlines, strip, truthy};

pub mod json;
mod unicode_tables;

use dk::json::{float_repr, py_repr};
use serde_json::Value;
use unicode_tables::CASEFOLD;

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
        Value::Number(n) if n.is_f64() => float_repr(n.as_f64().unwrap_or_default()),
        Value::Number(n) => n.to_string(),
        Value::String(s) => marked(s).map_or_else(|| py_repr(s), str::to_owned),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let items: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr(k), repr(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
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

/// `text.casefold()`.
pub fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match CASEFOLD.binary_search_by_key(&(c as u32), |&(k, _)| k) {
            Ok(i) => out.push_str(CASEFOLD[i].1),
            Err(_) => out.push(c),
        }
    }
    out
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
