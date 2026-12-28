#![cfg(test)]

use betterlite_core::routes::hook_call_type::HookCallType;

use super::output_cap::{explicit_output_cap, is_embedding_request};
use super::support::request;

#[test]
fn unlisted_call_type_with_input_is_not_an_embedding_request() {
    let call_type = HookCallType::Unlisted("alist_skills").name();
    let data = request(r#"{"input":"hello"}"#);
    assert_eq!(call_type, "alist_skills");
    assert!(!is_embedding_request(&data, Some(call_type)));
}

#[test]
fn unlisted_call_type_output_cap_ignores_max_output_tokens() {
    let call_type = HookCallType::Unlisted("alist_skills").name();
    let data = request(r#"{"max_output_tokens":100}"#);
    assert_eq!(explicit_output_cap(&data, Some(call_type)), None);
}

#[test]
fn unlisted_call_type_output_cap_still_reads_max_tokens() {
    let call_type = HookCallType::Unlisted("alist_skills").name();
    let data = request(r#"{"max_tokens":100,"max_output_tokens":300}"#);
    assert_eq!(explicit_output_cap(&data, Some(call_type)), Some(100));
}
