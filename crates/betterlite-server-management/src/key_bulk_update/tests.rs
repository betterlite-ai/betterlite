#![cfg(test)]

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::decode_key_request;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use rstest::rstest;
use rust_decimal::Decimal;

use super::request;

#[rstest]
#[case::absent(r#"{"key":"stored-hash"}"#, None)]
#[case::null(r#"{"key":"stored-hash","tags":null}"#, Some(JsonData::Null))]
#[case::empty(
    r#"{"key":"stored-hash","tags":[]}"#,
    Some(JsonData::Array(Vec::new()))
)]
fn bulk_presence(#[case] item: &str, #[case] tags: Option<JsonData>) {
    let document = format!(r#"{{"keys":[{item}]}}"#);
    let input = decode_key_request(document.as_bytes()).unwrap();
    let items = request::ordinary(&input).unwrap();
    let patch = UpdateKeyRequest::read(&items.first().unwrap().fields).unwrap();
    assert_eq!(patch.project().unwrap().supplied.get("tags"), tags.as_ref());
}

#[test]
fn bulk_presence_keeps_only_declared_fields() {
    let input = decode_key_request(
        br#"{"keys":[{"key":"stored-hash","budget_id":null,"max_budget":0,"team_id":null,"tags":[],"object_permission":null,"spend":12}]}"#,
    )
    .unwrap();
    let items = request::ordinary(&input).unwrap();
    let patch = UpdateKeyRequest::read(&items.first().unwrap().fields).unwrap();
    assert_eq!(
        patch.base.base.max_budget.flatten().unwrap().0,
        Decimal::ZERO
    );
    let supplied = patch.project().unwrap().supplied;
    assert_eq!(supplied.len(), 6);
    assert_eq!(supplied.get("budget_id"), Some(&JsonData::Null));
    assert_eq!(supplied.get("team_id"), Some(&JsonData::Null));
    assert_eq!(supplied.get("object_permission"), Some(&JsonData::Null));
    assert_eq!(supplied.get("tags"), Some(&JsonData::Array(Vec::new())));
    assert!(!supplied.contains_key("spend"));
}

#[test]
fn bulk_item_contract_rejects_missing_key() {
    let input = decode_key_request(br#"{"keys":[{"tags":[]}]}"#).unwrap();
    assert!(request::ordinary(&input).is_err());
}
