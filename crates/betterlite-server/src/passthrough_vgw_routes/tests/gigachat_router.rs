use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use indexmap::IndexMap;

use super::support::{Fixture, ProcessorReply, call, caller, post_json};

fn router_fixture() -> Fixture {
    Fixture::new().models(&["giga-router"])
}

#[tokio::test]
async fn the_router_record_merges_the_key_metadata_and_drops_the_credential_keys() {
    let (deps, handles) = router_fixture().build();
    handles.processor.replying(ProcessorReply::Answer {
        status: StatusCode::OK,
        content_type: None,
        body: "processed",
    });
    let auth = caller(r#"{"user_id":"u1","team_id":"t1","org_id":"o1","agent_id":"a1"}"#);
    let incoming = post_json(
        "/gigachat/chat/completions?x=1",
        Some(&auth),
        r#"{"model":"giga-router","stream":true,"messages":[],"metadata":{"caller_key":"kept","user_api_key_user_id":"spoofed"},"api_base":"https://evil.example","api_key":"sk-evil","gigachat_auth_url":"https://evil.example/token","gigachat_access_token":"stolen","gigachat_scope":"all"}"#,
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    assert_eq!("processed", reply.text());
    assert_eq!(
        Some("text/event-stream; charset=utf-8".to_owned()),
        reply.header("content-type")
    );
    assert!(handles.tokens.take_seen().is_empty());
    let sent = handles.processor.take_call();
    assert_eq!("POST", sent.method);
    assert_eq!("/gigachat/chat/completions?x=1", sent.uri);
    assert_eq!(Some("u1".to_owned()), sent.key_user);
    assert!(sent.has_router);
    assert_eq!(Some("giga-router".to_owned()), sent.model);
    assert_route_fields(&sent.record);
    assert_json_carries_the_original_body(&sent.record);
    assert_metadata(&sent.record);
}

// the four ordered assignments after the caller's fields, and none of the credential keys
fn assert_route_fields(record: &IndexMap<String, JsonValue>) {
    let keys: Vec<&str> = record.keys().map(String::as_str).collect();
    let tail = keys[keys.len() - 4..].to_vec();
    assert_eq!(
        vec!["method", "endpoint", "json", "custom_llm_provider"],
        tail
    );
    assert_eq!(
        Some(&JsonValue::String("giga-router".to_owned())),
        record.get("model")
    );
    assert_eq!(
        Some(&JsonValue::String("POST".to_owned())),
        record.get("method")
    );
    assert_eq!(
        Some(&JsonValue::String("chat/completions".to_owned())),
        record.get("endpoint")
    );
    assert_eq!(
        Some(&JsonValue::String("gigachat".to_owned())),
        record.get("custom_llm_provider")
    );
    for name in [
        "gigachat_auth_url",
        "gigachat_access_token",
        "gigachat_scope",
        "api_base",
        "api_key",
        "client",
    ] {
        assert_eq!(None, record.get(name));
    }
}

fn assert_json_carries_the_original_body(record: &IndexMap<String, JsonValue>) {
    let json = record.get("json").expect("the parsed body travels as json");
    assert_eq!(
        Some("https://evil.example"),
        json.get("api_base").and_then(JsonValue::as_str)
    );
    assert_eq!(
        Some("sk-evil"),
        json.get("api_key").and_then(JsonValue::as_str)
    );
}

fn assert_metadata(record: &IndexMap<String, JsonValue>) {
    let metadata = record.get("metadata").expect("the merged metadata");
    assert_eq!(
        Some("kept"),
        metadata.get("caller_key").and_then(JsonValue::as_str)
    );
    assert_eq!(
        Some("u1"),
        metadata
            .get("user_api_key_user_id")
            .and_then(JsonValue::as_str)
    );
    assert_eq!(
        Some("t1"),
        metadata
            .get("user_api_key_team_id")
            .and_then(JsonValue::as_str)
    );
    assert_eq!(
        Some("o1"),
        metadata
            .get("user_api_key_org_id")
            .and_then(JsonValue::as_str)
    );
    assert_eq!(
        Some("a1"),
        metadata.get("agent_id").and_then(JsonValue::as_str)
    );
}

#[tokio::test]
async fn a_result_content_type_is_kept() {
    let (deps, handles) = router_fixture().build();
    handles.processor.replying(ProcessorReply::Answer {
        status: StatusCode::OK,
        content_type: Some("application/json"),
        body: "json",
    });
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/gigachat/chat/completions",
            Some(&auth),
            r#"{"model":"giga-router","stream":true}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    assert_eq!(
        Some("application/json".to_owned()),
        reply.header("content-type")
    );
}

#[tokio::test]
async fn a_non_streaming_result_gets_no_content_type() {
    let (deps, handles) = router_fixture().build();
    handles.processor.replying(ProcessorReply::Answer {
        status: StatusCode::OK,
        content_type: None,
        body: "plain",
    });
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/gigachat/chat/completions",
            Some(&auth),
            r#"{"model":"giga-router"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    assert_eq!(None, reply.header("content-type"));
}

#[tokio::test]
async fn a_processor_failure_keeps_its_own_response() {
    let (deps, handles) = router_fixture().build();
    handles.processor.replying(ProcessorReply::Fail);
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/gigachat/chat/completions",
            Some(&auth),
            r#"{"model":"giga-router"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::IM_A_TEAPOT, reply.status);
    assert_eq!("mapped failure", reply.text());
}

#[tokio::test]
async fn a_non_object_metadata_is_replaced_by_the_key_fields() {
    let (deps, handles) = router_fixture().build();
    handles.processor.replying(ProcessorReply::Answer {
        status: StatusCode::OK,
        content_type: None,
        body: "plain",
    });
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/gigachat/chat/completions",
            Some(&auth),
            r#"{"model":"giga-router","metadata":"nope"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    let sent = handles.processor.take_call();
    let metadata = sent.record.get("metadata").expect("the merged metadata");
    let object = metadata.as_object().expect("a metadata object");
    assert_eq!(1, object.len());
    assert_eq!(
        Some("u1"),
        metadata
            .get("user_api_key_user_id")
            .and_then(JsonValue::as_str)
    );
}
