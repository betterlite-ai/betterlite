#![cfg(test)]

use std::error::Error as _;
use std::fs;
use std::path::PathBuf;

use axum::Router;
use axum::http::StatusCode;
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_db::mcp_stored_contracts::MAX_STORED_DEPTH;
use rstest::rstest;

use super::validate_update_fields;
use crate::app::mcp::server_admin::tests::{SERVER, config, send};
use crate::routes::tests::{router, state_for};

#[tokio::test]
async fn empty_put_preserves_the_required_body_issue() {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, "", StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        str::from_utf8(&reply).unwrap(),
        r#"{"detail":[{"type":"missing","loc":["body"],"msg":"Field required"}]}"#
    );
}

#[tokio::test]
async fn key_auth_rejects_json_null_before_put_validation() {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, " null\n", StatusCode::BAD_REQUEST).await;
    let message = str::from_utf8(&reply).unwrap();
    assert!(message.contains(r#""type":"invalid_request_error""#));
    assert!(message.contains(r#""param":"request_body""#));
    assert!(message.contains(r#""code":"400""#));
}

#[rstest]
#[case::server_id("{}", r#""server_id""#)]
#[case::http_spec_path(r#"{"transport":"http","spec_path":"doc"}"#, r#""server_id""#)]
#[case::env_name(
    r#"{"server_id":"docs","env_vars":[{"name":"REGION"},{"value":"private"}]}"#,
    r#""env_vars",1,"name""#
)]
#[tokio::test]
async fn required_update_fields_are_named_at_their_full_path(
    #[case] body: &'static str,
    #[case] path: &str,
) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let expected = format!(
        r#"{{"detail":[{{"type":"missing","loc":["body",{path}],"msg":"Field required"}}]}}"#
    );
    assert_eq!(str::from_utf8(&reply).unwrap(), expected);
}

#[rstest]
#[case::http(r#"{"transport":"http"}"#)]
#[case::array(r#"{"transport":"http","credentials":["private"]}"#)]
#[case::sse(r#"{"transport":"sse","credentials":"private"}"#)]
#[case::protocol(
    r#"{"server_id":"docs","transport":"http","mcp_info":{"protocol_version":"private"}}"#
)]
#[case::dcr(r#"{"auth_type":"private","dcr_bridge":true}"#)]
#[case::discovery(r#"{"auth_type":"private","per_server_oauth_discovery":true}"#)]
#[case::stdio(r#"{"transport":"stdio","command":"python","args":["private"]}"#)]
#[tokio::test]
async fn model_errors_precede_field_errors_without_echoing_input(#[case] body: &str) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        str::from_utf8(&reply).unwrap(),
        r#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Invalid MCP server update"}]}"#
    );
}

#[tokio::test]
async fn model_validation_uses_the_configured_stdio_policy() {
    let mut settings = config();
    settings.sections.mcp_env_values.stdio.enabled = true;
    let app = router(state_for(&settings), Router::new(), Router::new());
    let body = r#"{"transport":"stdio","command":"python","args":["private"]}"#;
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        str::from_utf8(&reply).unwrap(),
        r#"{"detail":[{"type":"missing","loc":["body","server_id"],"msg":"Field required"}]}"#
    );
}

#[rstest]
#[case::unsupported_date(r#"{"server_id":"docs","mcp_info":{"protocol_version":"2026-07-28"}}"#)]
#[case::wrong_type(r#"{"server_id":"docs","mcp_info":{"protocol_version":false}}"#)]
#[tokio::test]
async fn invalid_protocol_reports_both_literal_branches(#[case] body: &str) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        str::from_utf8(&reply).unwrap(),
        concat!(
            r#"{"detail":[{"type":"literal_error","loc":["body","mcp_info","literal['2024-11-05','2025-03-26','2025-06-18','2025-11-25']"],"#,
            r#""msg":"Unsupported MCP protocol version"},{"type":"literal_error","loc":["body","mcp_info","literal['auto']"],"#,
            r#""msg":"Unsupported MCP protocol version"}]}"#
        )
    );
}

#[tokio::test]
async fn invalid_credentials_name_the_field_without_echoing_the_value() {
    let body = r#"{"server_id":"docs","credentials":"sk-sensitive-placeholder"}"#;
    let error =
        validate_update_fields(body.as_bytes(), &PayloadRules::default().stdio).unwrap_err();
    assert!(error.source().unwrap().is::<serde_json::Error>());
    assert_eq!(format!("{error:?}"), "Invalid MCP server update field");
    assert!(!error.to_string().contains("sk-sensitive-placeholder"));
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let message = str::from_utf8(&reply).unwrap();
    assert!(message.contains(r#""type":"dict_type""#));
    assert!(message.contains(r#""loc":["body","credentials"]"#));
    assert!(message.contains(r#""msg":"Invalid MCP server update field: credentials""#));
    assert!(!message.contains("sk-sensitive-placeholder"));
}

#[rstest]
#[case::ignored(
    r#"{"server_id":"docs","credentials":{"api.key":"private"}}"#,
    r#""credentials","api.key""#,
    "value_error"
)]
#[case::invalid(
    r#"{"server_id":"docs","env_vars":[{"name":"a"},{"name":"b","scope":"private"}]}"#,
    r#""env_vars",1,"scope""#,
    "enum"
)]
#[case::duplicate(
    r#"{"server_id":"docs","mcp_info":{"a":[{"x":0,"\u0078":1}]}}"#,
    r#""mcp_info","a",0,"x""#,
    "value_error"
)]
#[case::wrong_id_type(r#"{"server_id":null}"#, r#""server_id""#, "string_type")]
#[case::wrong_name_type(
    r#"{"server_id":"docs","env_vars":[{"name":null}]}"#,
    r#""env_vars",0,"name""#,
    "string_type"
)]
#[case::header_named_scope(
    r#"{"server_id":"docs","static_headers":{"scope":false}}"#,
    r#""static_headers","scope""#,
    "string_type"
)]
#[case::header_named_scopes(
    r#"{"server_id":"docs","static_headers":{"scopes":false}}"#,
    r#""static_headers","scopes""#,
    "string_type"
)]
#[case::argument(r#"{"server_id":"docs","args":[false]}"#, r#""args",0"#, "string_type")]
#[case::wrong_list_type(
    r#"{"server_id":"docs","env_vars":"private"}"#,
    r#""env_vars""#,
    "list_type"
)]
#[case::wrong_item_type(
    r#"{"server_id":"docs","env_vars":["private"]}"#,
    r#""env_vars",0"#,
    "model_attributes_type"
)]
#[case::positional_environment(
    r#"{"server_id":"docs","env_vars":[["REGION","private"]]}"#,
    r#""env_vars",0"#,
    "model_attributes_type"
)]
#[case::positional_credentials(
    r#"{"server_id":"docs","credentials":["private"]}"#,
    r#""credentials""#,
    "dict_type"
)]
#[case::wrong_literal(
    r#"{"server_id":"docs","transport":"private"}"#,
    r#""transport""#,
    "literal_error"
)]
#[case::credential_list(
    r#"{"server_id":"docs","credentials":{"scopes":"private"}}"#,
    r#""credentials","scopes""#,
    "list_type"
)]
#[case::credential_string(
    r#"{"server_id":"docs","credentials":{"client_id":false}}"#,
    r#""credentials","client_id""#,
    "string_type"
)]
#[case::credential_method(
    r#"{"server_id":"docs","credentials":{"token_endpoint_auth_method":"private"}}"#,
    r#""credentials","token_endpoint_auth_method""#,
    "literal_error"
)]
#[case::wrong_dictionary(r#"{"server_id":"docs","env":false}"#, r#""env""#, "dict_type")]
#[case::wrong_metadata(
    r#"{"server_id":"docs","mcp_info":"private"}"#,
    r#""mcp_info""#,
    "dict_type"
)]
#[case::positive_boolean(
    r#"{"server_id":"docs","allow_all_keys":2}"#,
    r#""allow_all_keys""#,
    "bool_parsing"
)]
#[case::negative_boolean(
    r#"{"server_id":"docs","allow_all_keys":-1}"#,
    r#""allow_all_keys""#,
    "bool_parsing"
)]
#[case::public_boolean(
    r#"{"server_id":"docs","available_on_public_internet":2}"#,
    r#""available_on_public_internet""#,
    "bool_parsing"
)]
#[case::optional_boolean(
    r#"{"server_id":"docs","dcr_bridge":2.5}"#,
    r#""dcr_bridge""#,
    "bool_type"
)]
#[case::whole_float_boolean(
    r#"{"server_id":"docs","allow_all_keys":2.0}"#,
    r#""allow_all_keys""#,
    "bool_parsing"
)]
#[case::fractional_boolean(
    r#"{"server_id":"docs","allow_all_keys":2.5}"#,
    r#""allow_all_keys""#,
    "bool_type"
)]
#[case::incompatible_boolean(
    r#"{"server_id":"docs","allow_all_keys":{}}"#,
    r#""allow_all_keys""#,
    "bool_type"
)]
#[case::wrong_boolean(
    r#"{"server_id":"docs","allow_all_keys":null}"#,
    r#""allow_all_keys""#,
    "bool_type"
)]
#[case::invalid_boolean(
    r#"{"server_id":"docs","allow_all_keys":"private"}"#,
    r#""allow_all_keys""#,
    "bool_parsing"
)]
#[case::wrong_integer(
    r#"{"server_id":"docs","max_concurrent_requests":{}}"#,
    r#""max_concurrent_requests""#,
    "int_type"
)]
#[case::invalid_integer(
    r#"{"server_id":"docs","max_concurrent_requests":"private"}"#,
    r#""max_concurrent_requests""#,
    "int_parsing"
)]
#[case::fractional_integer(
    r#"{"server_id":"docs","max_concurrent_requests":1.5}"#,
    r#""max_concurrent_requests""#,
    "int_from_float"
)]
#[case::wrong_timeout(r#"{"server_id":"docs","timeout":[]}"#, r#""timeout""#, "float_type")]
#[case::invalid_timeout(
    r#"{"server_id":"docs","timeout":"private"}"#,
    r#""timeout""#,
    "float_parsing"
)]
#[tokio::test]
async fn nested_errors_keep_indices_and_literal_field_names(
    #[case] body: &'static str,
    #[case] path: &str,
    #[case] kind: &str,
) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let message = str::from_utf8(&reply).unwrap();
    assert!(message.contains(&format!(r#""type":"{kind}""#)));
    assert!(message.contains(&format!(r#""loc":["body",{path}]"#)));
    assert!(!message.contains("private"));
}

#[rstest]
#[case::at_limit("", 4_300, "int_parsing")]
#[case::over_limit("", 4_301, "int_parsing_size")]
#[case::negative("-", 4_300, "int_parsing_size")]
#[case::leading_zero("0", 4_300, "int_parsing")]
#[case::malformed("x", 4_300, "int_parsing")]
#[tokio::test]
async fn integer_errors_keep_the_size_boundary_without_echoing_input(
    #[case] prefix: &str,
    #[case] digits: usize,
    #[case] kind: &str,
) {
    let value = "9".repeat(digits);
    let body = format!(r#"{{"server_id":"docs","max_concurrent_requests":"{prefix}{value}"}}"#);
    let error =
        validate_update_fields(body.as_bytes(), &PayloadRules::default().stdio).unwrap_err();
    assert_eq!(format!("{error:?}"), "Invalid MCP server update field");
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, &body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let expected = format!(
        r#"{{"detail":[{{"type":"{kind}","loc":["body","max_concurrent_requests"],"msg":"Invalid MCP server update field: max_concurrent_requests"}}]}}"#
    );
    assert_eq!(str::from_utf8(&reply).unwrap(), expected);
}

#[test]
fn nested_maps_obey_the_mcp_depth_limit() {
    let depth = MAX_STORED_DEPTH - 2;
    let nested = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
    let at_limit = format!(r#"{{"server_id":"docs","mcp_info":{{"x":{nested}}}}}"#);
    validate_update_fields(at_limit.as_bytes(), &PayloadRules::default().stdio).unwrap();
    let over_limit = format!(r#"{{"server_id":"docs","mcp_info":{{"x":[{nested}]}}}}"#);
    let error =
        validate_update_fields(over_limit.as_bytes(), &PayloadRules::default().stdio).unwrap_err();
    assert!(error.to_string().contains("depth"));
}

#[rstest]
fn replays_the_mcp_update_fields_corpus(#[files("fuzz/corpus/mcp_update_fields/*")] seed: PathBuf) {
    let bytes = fs::read(&seed).unwrap();
    let result = validate_update_fields(&bytes, &PayloadRules::default().stdio);
    let name = seed.file_name().unwrap().to_str().unwrap();
    if name.starts_with("valid-") {
        result.unwrap();
    } else {
        result.unwrap_err();
    }
}
