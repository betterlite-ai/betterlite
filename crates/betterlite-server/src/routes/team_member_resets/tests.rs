#![cfg(test)]

use axum::body::Bytes;
use rust_decimal::Decimal;

use super::{management_call, spend_target};

#[test]
fn spend_target_decodes_a_number() {
    let body = Bytes::from_static(br#"{"reset_to": 2.5}"#);
    let target = spend_target(&body).expect("a number");
    assert_eq!(target.decimal(), Some("2.5".parse::<Decimal>().unwrap()));
}

#[test]
fn spend_target_rejects_a_boolean() {
    let body = Bytes::from_static(br#"{"reset_to": true}"#);
    drop(spend_target(&body).expect_err("a boolean is rejected"));
}

#[test]
fn management_call_carries_the_function_name() {
    let call = management_call("reset_team_member_spend_fn", None);
    assert_eq!(call.function_name, "reset_team_member_spend_fn");
    assert!(call.user_api_key_dict.is_none());
}
