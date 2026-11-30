#![cfg(test)]

use serde_json::Value;

use super::EntryPoint;

#[test]
fn sync_serializes_as_sync() {
    let serialized =
        serde_json::to_value(EntryPoint::Sync).expect("the entry point should serialize");
    assert_eq!(serialized, Value::String("sync".to_owned()));
}

#[test]
fn async_serializes_as_async() {
    let serialized =
        serde_json::to_value(EntryPoint::Async).expect("the entry point should serialize");
    assert_eq!(serialized, Value::String("async".to_owned()));
}

#[test]
fn sync_decodes_from_its_wire_name() {
    let entry_point: EntryPoint =
        serde_json::from_value(Value::String("sync".to_owned())).expect("sync should decode");
    assert_eq!(entry_point, EntryPoint::Sync);
}

#[test]
fn async_decodes_from_its_wire_name() {
    let entry_point: EntryPoint =
        serde_json::from_value(Value::String("async".to_owned())).expect("async should decode");
    assert_eq!(entry_point, EntryPoint::Async);
}

#[test]
fn capitalized_sync_is_refused() {
    let decoded: Result<EntryPoint, serde_json::Error> =
        serde_json::from_value(Value::String("Sync".to_owned()));
    decoded.expect_err("a capitalized name is not the wire name");
}

#[test]
fn asynchronous_is_refused() {
    let decoded: Result<EntryPoint, serde_json::Error> =
        serde_json::from_value(Value::String("asynchronous".to_owned()));
    decoded.expect_err("asynchronous is not the wire name");
}

#[test]
fn default_is_sync() {
    assert_eq!(EntryPoint::default(), EntryPoint::Sync);
}
