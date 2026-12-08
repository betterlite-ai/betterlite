#![cfg(test)]

mod call;
mod details;
mod discover;
mod fake;
mod listings;

use std::collections::BTreeMap;

use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::wire_compat::contracts::AuthorizedToolCall;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};

use self::fake::Progress;
use super::context::{PrepareInput, prepare_context};
use super::operation::AuthorizedCall;
use crate::mcp::upstream_auth::Headers;

fn full_prepare_input() -> (PrepareInput, String) {
    let auth = fake::auth(r#"{"token":"key"}"#);
    let expected_auth = serde_json::to_string(&auth).unwrap();
    let per_server = ServerAuthHeaders::from([(
        "srv".to_owned(),
        BTreeMap::from([("X-Key".to_owned(), SecretString::from("per-server"))]),
    )]);
    let oauth = Headers::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer oauth"),
    )]);
    let raw = BTreeMap::from([(
        "x-litellm-trace-id".to_owned(),
        SecretString::from("trace-1"),
    )]);
    let input = PrepareInput {
        user_api_key_auth: Some(auth),
        mcp_auth_header: Some(SecretString::from("fallback")),
        mcp_servers: Some(vec!["srv".to_owned()]),
        mcp_server_auth_headers: Some(per_server),
        oauth2_headers: Some(oauth),
        raw_headers: Some(raw),
        client_ip: Some("10.0.0.1".to_owned()),
        mcp_proxy_mode: true,
        wire_compat: WireCompat::Modern,
        protocol_version: Some("2025-06-18".to_owned()),
    };
    (input, expected_auth)
}

#[test]
fn prepare_context_carries_every_field_into_the_operation_context() {
    let (input, expected_auth) = full_prepare_input();
    let context = prepare_context(input);
    assert_eq!(
        serde_json::to_string(context.user_api_key_auth.as_ref().unwrap()).unwrap(),
        expected_auth
    );
    assert_eq!(
        context.mcp_auth_header.as_ref().unwrap().expose_secret(),
        "fallback"
    );
    assert_eq!(context.mcp_servers, Some(vec!["srv".to_owned()]));
    assert_eq!(
        context.mcp_server_auth_headers.as_ref().unwrap()["srv"]["X-Key"].expose_secret(),
        "per-server"
    );
    assert_eq!(
        context.oauth2_headers.as_ref().unwrap()["Authorization"].expose_secret(),
        "Bearer oauth"
    );
    assert_eq!(context.raw_headers.len(), 1);
    assert_eq!(context.raw_headers[0].0, "x-litellm-trace-id");
    assert_eq!(context.raw_headers[0].1.expose_secret(), "trace-1");
    assert_eq!(context.client_ip.as_deref(), Some("10.0.0.1"));
    assert!(context.mcp_proxy_mode);
    assert_eq!(context.wire_compat, WireCompat::Modern);
    assert_eq!(context.protocol_version.as_deref(), Some("2025-06-18"));
    assert_eq!(context.chain_id().as_deref(), Some("trace-1"));
}

#[test]
fn prepare_context_turns_absent_raw_headers_into_no_pairs() {
    let context = prepare_context(fake::prepare_input());
    assert!(context.raw_headers.is_empty());
    assert_eq!(context.chain_id(), None);
}

#[test]
fn chain_id_reads_the_trace_header_before_the_session_header() {
    let raw = BTreeMap::from([
        (
            "x-litellm-trace-id".to_owned(),
            SecretString::from("trace-1"),
        ),
        (
            "x-litellm-session-id".to_owned(),
            SecretString::from("session-1"),
        ),
    ]);
    let context = prepare_context(PrepareInput {
        raw_headers: Some(raw),
        ..fake::prepare_input()
    });
    assert_eq!(context.chain_id().as_deref(), Some("trace-1"));
}

#[test]
fn chain_id_falls_back_past_an_empty_header_value() {
    let empty_trace = BTreeMap::from([
        ("x-litellm-trace-id".to_owned(), SecretString::from("")),
        (
            "x-litellm-session-id".to_owned(),
            SecretString::from("session-1"),
        ),
    ]);
    let single_empty_context = prepare_context(PrepareInput {
        raw_headers: Some(empty_trace),
        ..fake::prepare_input()
    });
    assert_eq!(
        single_empty_context.chain_id().as_deref(),
        Some("session-1")
    );
    let all_empty = BTreeMap::from([
        ("x-litellm-trace-id".to_owned(), SecretString::from("")),
        ("x-litellm-session-id".to_owned(), SecretString::from("")),
    ]);
    let all_empty_context = prepare_context(PrepareInput {
        raw_headers: Some(all_empty),
        ..fake::prepare_input()
    });
    assert_eq!(all_empty_context.chain_id(), None);
}

#[test]
fn from_wire_decodes_every_wire_member_into_the_execution_types() {
    let arguments: Object = serde_json::from_str(r#"{"city":"Paris","days":2}"#).unwrap();
    let guardrail: Object =
        serde_json::from_str(r#"{"model":"gpt-4o","metadata":{"flagged":true}}"#).unwrap();
    let logging: Object = serde_json::from_str(r#"{"requested_server_id":"srv-1"}"#).unwrap();
    let progress = Progress::default();
    let start = Utc::now();
    let call = AuthorizedToolCall::<Progress> {
        name: "weather".to_owned(),
        arguments,
        allowed_mcp_servers: vec![fake::server("srv-1")],
        start_time: start,
        host_progress_callback: Some(progress.clone()),
        guardrail_context: Some(guardrail),
        logging_data: logging,
    };
    let decoded = AuthorizedCall::from_wire(call).unwrap();
    assert_eq!(decoded.name, "weather");
    assert_eq!(
        decoded.arguments.get("city"),
        Some(&Json::Text("Paris".to_owned()))
    );
    assert_eq!(decoded.allowed_mcp_servers.len(), 1);
    assert_eq!(decoded.start_time, start.fixed_offset());
    assert_eq!(
        decoded.guardrail_context.as_ref().unwrap().model.as_deref(),
        Some("gpt-4o")
    );
    assert_eq!(
        decoded.logging_data.get("requested_server_id"),
        Some(&Json::Text("srv-1".to_owned()))
    );
    assert!(decoded.host_progress_callback.is_some());
    assert!(progress.seen().is_empty());
}
