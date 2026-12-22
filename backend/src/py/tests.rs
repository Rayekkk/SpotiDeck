// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
//! SpotiDeck's compatibility helpers: values checked against Python, plus generated inputs (proptest).

use proptest::prelude::*;
use serde_json::json;

use super::*;
use dk::py::{str_of, truthy};

#[test]
fn markers_read_as_python_floats_only_when_asked() {
    let value = json::loads("[1e999, -Infinity, NaN]").unwrap();
    assert_eq!(str_of_marked(&value), "[inf, -inf, nan]");
    assert_eq!(str_of_marked(&json::loads("1e999").unwrap()), "inf");
}

#[test]
fn equality_as_python() {
    assert!(eq(&json!(1), &json!(1.0)) && eq(&json!(true), &json!(1)));
    assert!(eq(&json!(2.0), &json!(2)) && !eq(&json!(""), &json!(0)));
    assert!(eq(
        &json!({"a": 1, "b": [2.0]}),
        &json!({"b": [2], "a": 1.0})
    ));
    assert!(eq(&json!({"a": [1]}), &json!({"a": [1.0]})));
    assert!(!eq(&json!("1"), &json!(1)) && !eq(&json!(null), &json!(false)));
    assert!(!eq(&json!(null), &json!(0)) && eq(&json!(null), &json!(null)));
    assert!(!eq(&json!([]), &json!({})));
    // python3.14: 9007199254740993 == 9007199254740992 is False
    let (a, b) = (
        json!(9_007_199_254_740_993_i64),
        json!(9_007_199_254_740_992_i64),
    );
    assert!(!eq(&a, &b));
    let (a, b) = (json!(u64::MAX), json!(u64::MAX - 1));
    assert!(!eq(&a, &b));
}

#[test]
fn isclose_as_python() {
    assert!(isclose(1.0, 1.00001, 0.0001, 0.00001) && !isclose(1.0, 1.1, 0.0001, 0.00001));
    assert!(isclose(0.0, 0.000001, 0.0001, 0.00001) && !isclose(f64::INFINITY, 1.0, 0.1, 0.1));
    // python3.14: math.isclose(a, b, rel_tol=..., abs_tol=...)
    assert!(isclose(1.0, 1.0001, 1e-4, 0.0));
    assert!(!isclose(0.0, 1e-10, 1e-9, 0.0));
    assert!(!isclose(1e308, -1e308, 1.0, 0.0));
    assert!(isclose(100.0, 101.0, 0.0, 1.0));
    assert!(isclose(f64::INFINITY, f64::INFINITY, 0.0, 0.0));
}

proptest! {
    #[test]
    fn values_never_panic_and_equal_themselves(text in "[\\[\\]{}\":,0-9eE.+\\-a-zA-Z ]{0,32}") {
        if let Ok(value) = json::loads(&text) {
            let _ = (str_of(&value), str_of_marked(&value), truthy(&value));
            // a marked NaN equals itself here as text; Python's nan does not
            prop_assert!(eq(&value, &value));
        }
    }

    #[test]
    fn isclose_is_symmetric(a in any::<f64>(), b in any::<f64>(), rel in 0.0f64..1.0, abs in 0.0f64..1.0) {
        prop_assert_eq!(isclose(a, b, rel, abs), isclose(b, a, rel, abs));
    }
}
