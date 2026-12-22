// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
//! SpotiDeck's compatibility helpers: values checked against Python, plus generated inputs (proptest).

use proptest::prelude::*;
use serde_json::json;

use super::*;

#[test]
fn values_are_written_as_python_writes_them() {
    let value = json!(["a", null, true, 1.5, {"b": [false]}]);
    assert_eq!(str_of(&value), r#"["a", None, True, 1.5, {"b": [False]}]"#);
    assert_eq!(str_of(&json!("a")), "a");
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

proptest! {
    #[test]
    fn values_never_panic_and_equal_themselves(value in crate::sp::tests::any_json()) {
        let _ = (str_of(&value), truthy(&value));
        prop_assert!(eq(&value, &value));
    }

}
