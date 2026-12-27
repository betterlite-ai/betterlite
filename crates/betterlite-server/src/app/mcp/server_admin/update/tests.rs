#![cfg(test)]

use std::error::Error as _;
use std::fs;
use std::path::PathBuf;

use axum::Router;
use axum::http::StatusCode;
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_db::mcp_server_encoding::request::FieldsSet;
use betterlite_db::mcp_stored_contracts::{MAX_STORED_BYTES, MAX_STORED_DEPTH};
use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
use rstest::rstest;

use super::{UpdateError, validate_update_fields};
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
#[case::not_a_number(r#"{"timeout":"NaN"}"#, r#""server_id""#)]
#[case::infinity(r#"{"timeout":"-Infinity"}"#, r#""server_id""#)]
#[case::overflow_timeout(r#"{"timeout":1e400}"#, r#""server_id""#)]
#[case::wide_integer(
    r#"{"max_concurrent_requests":18446744073709551616}"#,
    r#""server_id""#
)]
#[case::http_spec_path(r#"{"transport":"http","spec_path":"doc"}"#, r#""server_id""#)]
#[case::env_name(
    r#"{"server_id":"docs","env_vars":[{"name":"REGION"},{"value":"private"}]}"#,
    r#""env_vars",1,"name""#
)]
#[case::missing_after_valid_containers(
    r#"{
        "server_id":"docs","credentials":{"scopes":["read"]},
        "mcp_info":{"protocol_version":"auto"},"static_headers":{"region":"west"},
        "env_vars":[{},{"name":"REGION"}],"timeout":"NaN"
    }"#,
    r#""env_vars",0,"name""#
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
#[case::overflow_discovery(r#"{"auth_type":"none","per_server_oauth_discovery":1e400}"#)]
#[case::numeric_discovery(r#"{"auth_type":"none","per_server_oauth_discovery":1}"#)]
#[case::raw_flag(r#"{"auth_type":"oauth2","dcr_bridge":"false"}"#)]
#[case::object_flag(r#"{"auth_type":"oauth2","dcr_bridge":{"$serde_json::private::Number":"0"}}"#)]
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
async fn non_string_stdio_command_fails_the_model_check() {
    let mut settings = config();
    settings.sections.mcp_env_values.stdio.enabled = true;
    let app = router(state_for(&settings), Router::new(), Router::new());
    let body = r#"{"server_id":"docs","transport":"stdio","command":42,"args":["ok"]}"#;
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
#[case::unsupported_date(
    r#"{"server_id":"docs","mcp_info":{"protocol_version":"2026-07-28"}}"#,
    ""
)]
#[case::wrong_type(r#"{"server_id":"docs","mcp_info":{"protocol_version":false}}"#, "")]
#[case::null(r#"{"server_id":"docs","mcp_info":{"protocol_version":null}}"#, "")]
#[case::missing_id(
    r#"{"mcp_info":{"protocol_version":"2026-07-28"}}"#,
    r#"{"type":"missing","loc":["body","server_id"],"msg":"Field required"},"#
)]
#[tokio::test]
async fn invalid_protocol_reports_both_literal_branches(#[case] body: &str, #[case] prior: &str) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let alternatives = concat!(
        r#"{"type":"literal_error","loc":["body","mcp_info","literal['2024-11-05','2025-03-26','2025-06-18','2025-11-25']"],"#,
        r#""msg":"Input should be '2024-11-05', '2025-03-26', '2025-06-18' or '2025-11-25'"},{"type":"literal_error","loc":["body","mcp_info","literal['auto']"],"#,
        r#""msg":"Input should be 'auto'"}"#
    );
    let expected = format!(r#"{{"detail":[{prior}{alternatives}]}}"#);
    assert_eq!(str::from_utf8(&reply).unwrap(), expected);
}

#[tokio::test]
async fn errors_follow_model_then_container_order() {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let body = r#"{
        "timeout":"private","env_vars":[{"scope":null,"value":null},[]],
        "static_headers":{"z":false,"a":[]}, "allowed_tools":[null,"ok",{}],
        "mcp_info":{"protocol_version":"2026-07-28"},
        "credentials":{"redirect_uris":[true],"scopes":[[]],"client_id":42},
        "server_id":false
    }"#;
    let reply = send(&app, "PUT", SERVER, body, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        str::from_utf8(&reply).unwrap(),
        concat!(
            r#"{"detail":[{"type":"string_type","loc":["body","server_id"],"msg":"Input should be a valid string"},"#,
            r#"{"type":"string_type","loc":["body","credentials","client_id"],"msg":"Input should be a valid string"},"#,
            r#"{"type":"string_type","loc":["body","credentials","scopes",0],"msg":"Input should be a valid string"},"#,
            r#"{"type":"string_type","loc":["body","credentials","redirect_uris",0],"msg":"Input should be a valid string"},"#,
            r#"{"type":"literal_error","loc":["body","mcp_info","literal['2024-11-05','2025-03-26','2025-06-18','2025-11-25']"],"msg":"Input should be '2024-11-05', '2025-03-26', '2025-06-18' or '2025-11-25'"},"#,
            r#"{"type":"literal_error","loc":["body","mcp_info","literal['auto']"],"msg":"Input should be 'auto'"},"#,
            r#"{"type":"string_type","loc":["body","allowed_tools",0],"msg":"Input should be a valid string"},"#,
            r#"{"type":"string_type","loc":["body","allowed_tools",2],"msg":"Input should be a valid string"},"#,
            r#"{"type":"string_type","loc":["body","static_headers","z"],"msg":"Input should be a valid string"},"#,
            r#"{"type":"string_type","loc":["body","static_headers","a"],"msg":"Input should be a valid string"},"#,
            r#"{"type":"missing","loc":["body","env_vars",0,"name"],"msg":"Field required"},"#,
            r#"{"type":"string_type","loc":["body","env_vars",0,"value"],"msg":"Input should be a valid string"},"#,
            r#"{"type":"enum","loc":["body","env_vars",0,"scope"],"msg":"Input should be 'global' or 'user'"},"#,
            r#"{"type":"model_attributes_type","loc":["body","env_vars",1],"msg":"Input should be a valid dictionary or object to extract fields from"},"#,
            r#"{"type":"float_parsing","loc":["body","timeout"],"msg":"Input should be a valid number, unable to parse string as a number"}]}"#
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
    assert!(message.contains(r#""msg":"Input should be a valid dictionary""#));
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
#[case::number_marker_flag(
    r#"{"server_id":"docs","allow_all_keys":{"$serde_json::private::Number":"1"}}"#,
    r#""allow_all_keys""#,
    "bool_type"
)]
#[case::number_marker_integer(
    r#"{"server_id":"docs","max_concurrent_requests":{"\u0024serde_json::private::Number":"1"}}"#,
    r#""max_concurrent_requests""#,
    "int_type"
)]
#[case::number_marker_timeout(
    r#"{"server_id":"docs","timeout":{"$serde_json::private::Number":"1.0"}}"#,
    r#""timeout""#,
    "float_type"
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
#[case::at_limit("", 4_300, StatusCode::INTERNAL_SERVER_ERROR)]
#[case::over_limit("", 4_301, StatusCode::BAD_REQUEST)]
#[case::negative_at_limit("-", 4_300, StatusCode::INTERNAL_SERVER_ERROR)]
#[case::negative_over_limit("-", 4_301, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn json_integer_limit_excludes_the_sign(
    #[case] sign: &str,
    #[case] digits: usize,
    #[case] status: StatusCode,
) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let value = "9".repeat(digits);
    let body = format!(r#"{{"server_id":"docs","max_concurrent_requests":{sign}{value}}}"#);
    let reply = send(&app, "PUT", SERVER, &body, status).await;
    let message = str::from_utf8(&reply).unwrap();
    if status == StatusCode::BAD_REQUEST {
        assert_eq!(
            message,
            r#"{"detail":"There was an error parsing the body"}"#
        );
    } else {
        assert!(message.contains("Database not connected"));
    }
}

#[tokio::test]
async fn an_integer_outside_float_range_is_a_timeout_type_error() {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let body = format!(r#"{{"server_id":"docs","timeout":{}}}"#, "9".repeat(400));
    let reply = send(&app, "PUT", SERVER, &body, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        str::from_utf8(&reply).unwrap(),
        r#"{"detail":[{"type":"float_type","loc":["body","timeout"],"msg":"Input should be a valid number"}]}"#
    );
}

#[tokio::test]
async fn oversized_nested_integer_precedes_missing_server_id() {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let body = format!(r#"{{"mcp_info":{{"values":[{}]}}}}"#, "9".repeat(4_301));
    send(&app, "PUT", SERVER, &body, StatusCode::BAD_REQUEST).await;
}

#[rstest]
#[case::at_limit("", 4_300, None)]
#[case::over_limit("", 4_301, Some("int_parsing_size"))]
#[case::negative("-", 4_300, Some("int_parsing_size"))]
#[case::leading_zero("0", 4_300, None)]
#[case::malformed("x", 4_300, Some("int_parsing"))]
#[case::retry_too_long("+", 4_301, Some("int_parsing"))]
#[tokio::test]
async fn integer_errors_keep_the_size_boundary_without_echoing_input(
    #[case] prefix: &str,
    #[case] digits: usize,
    #[case] kind: Option<&str>,
) {
    let value = "9".repeat(digits);
    let body = format!(r#"{{"max_concurrent_requests":"{prefix}{value}"}}"#);
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, &body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let extra = kind.map_or_else(String::new, |name| {
        let msg = if name == "int_parsing_size" {
            "Unable to parse input string as an integer, exceeded maximum size"
        } else {
            "Input should be a valid integer, unable to parse string as an integer"
        };
        format!(r#",{{"type":"{name}","loc":["body","max_concurrent_requests"],"msg":"{msg}"}}"#)
    });
    let expected = format!(
        r#"{{"detail":[{{"type":"missing","loc":["body","server_id"],"msg":"Field required"}}{extra}]}}"#
    );
    assert_eq!(str::from_utf8(&reply).unwrap(), expected);
}

#[rstest]
#[case::metadata_envelope("mcp_info", r#"{"notes":"X"}"#, 1, false)]
#[case::two_entries("mcp_info", r#"{"a":"X","b":1}"#, 1, false)]
#[case::large_key("mcp_info", r#"{"X":null}"#, 1, false)]
#[case::text_at_limit("description", r#""X""#, 0, false)]
#[case::text_over_limit("description", r#""X""#, 1, true)]
#[case::list_at_limit("args", r#"["X","b"]"#, 0, false)]
#[case::list_over_limit("args", r#"["X","b"]"#, 1, true)]
#[case::headers("static_headers", r#"{"a":"X","b":"ok"}"#, 1, true)]
#[case::credentials("credentials", r#"{"scopes":["X"]}"#, 1, true)]
#[case::separate_env_vars("env_vars", r#"[{"name":"REGION","description":"X"}]"#, 1, false)]
fn storage_checks_each_encoded_column(
    #[case] field: &str,
    #[case] template: &str,
    #[case] excess: usize,
    #[case] exceeds_storage: bool,
) {
    let length = MAX_STORED_BYTES
        .checked_sub(template.len())
        .unwrap()
        .checked_add(1)
        .unwrap()
        .checked_add(excess)
        .unwrap();
    let value = template.replace('X', &"x".repeat(length));
    let body = format!(r#"{{"server_id":"docs","{field}":{value}}}"#);
    let validated =
        validate_update_fields(body.as_bytes(), &PayloadRules::default().stdio).unwrap();
    assert_eq!(
        validated.oversized.as_deref(),
        exceeds_storage.then_some(field)
    );
    assert!(validated.fields_set.contains(field));
    assert_eq!(format!("{validated:?}"), "ValidatedUpdate { .. }");
}

#[rstest]
#[case::default_global(r#"{"name":"REGION","value":"X"}"#)]
#[case::user(r#"{"name":"REGION","scope":"user","value":"X"}"#)]
#[case::description(r#"{"name":"REGION","description":"X"}"#)]
#[case::name(r#"{"name":"X"}"#)]
fn runtime_environment_limits_each_quoted_string(#[case] template: &str) {
    let rules = PayloadRules::default();
    let mut escaped = r"\\".repeat(0x0007_ffff);
    for expected in [None, Some("env_vars")] {
        let entry = template.replace('X', &escaped);
        let body = format!(r#"{{"server_id":"docs","env_vars":[{entry}]}}"#);
        let checked = validate_update_fields(body.as_bytes(), &rules.stdio).unwrap();
        assert_eq!(checked.oversized.as_deref(), expected);
        escaped.push('x');
    }
}

#[rstest]
#[case::at_limit(2, None)]
#[case::over_limit(1, Some("mcp_info"))]
fn metadata_limit_counts_the_quotes_of_each_value(
    #[case] spare: usize,
    #[case] oversized: Option<&str>,
) {
    let text = "x".repeat(MAX_STORED_BYTES.checked_sub(spare).unwrap());
    let body = format!(r#"{{"server_id":"docs","mcp_info":{{"a":0,"notes":"{text}"}}}}"#);
    let validated =
        validate_update_fields(body.as_bytes(), &PayloadRules::default().stdio).unwrap();
    assert_eq!(validated.oversized.as_deref(), oversized);
    assert_eq!(validated.payload.mcp_info.is_some(), oversized.is_none());
}

#[test]
fn storage_counts_compact_json_per_field() {
    let text = "x".repeat(MAX_STORED_BYTES - 2);
    let body =
        format!(r#"{{"server_id":"docs","description":   "{text}", "mcp_info":{{"n": 123}}}}"#);
    let validated =
        validate_update_fields(body.as_bytes(), &PayloadRules::default().stdio).unwrap();
    assert_eq!(validated.oversized, None);
    assert_eq!(
        validated.payload.description.as_deref(),
        Some(text.as_str())
    );
}

#[test]
fn timeout_size_uses_the_coerced_number() {
    let zeros = "0".repeat(MAX_STORED_BYTES);
    let body = format!(r#"{{"server_id":"docs","timeout":1.{zeros}}}"#);
    let validated =
        validate_update_fields(body.as_bytes(), &PayloadRules::default().stdio).unwrap();
    assert_eq!(validated.oversized, None);
    assert_eq!(validated.payload.timeout, Some(1.0_f64));
}

#[rstest]
#[case::positive("9223372036854775808")]
#[case::negative("-9223372036854775809")]
#[case::text(r#""+18_446_744_073_709_551_616.00""#)]
fn unrepresentable_integers_cannot_silently_saturate(#[case] value: &str) {
    let body = format!(r#"{{"server_id":"docs","max_concurrent_requests":{value}}}"#);
    let validated =
        validate_update_fields(body.as_bytes(), &PayloadRules::default().stdio).unwrap();
    assert_eq!(
        validated.oversized.as_deref(),
        Some("max_concurrent_requests")
    );
    assert!(validated.fields_set.contains("max_concurrent_requests"));
}

#[test]
fn large_metadata_does_not_hide_unsupported_fields() {
    let blob = "x".repeat(MAX_STORED_BYTES);
    let body = format!(
        r#"{{"server_id":"docs","mcp_info":{{"notes":"{blob}"}},"credentials":{{"typo":"secret"}}}}"#
    );
    let error =
        validate_update_fields(body.as_bytes(), &PayloadRules::default().stdio).unwrap_err();
    assert!(matches!(error, UpdateError::Unsupported { .. }));
}

#[rstest]
#[case::database("", StatusCode::INTERNAL_SERVER_ERROR, "Database not connected")]
#[case::protocol(
    r#""protocol_version":"wrong","#,
    StatusCode::UNPROCESSABLE_ENTITY,
    "literal_error"
)]
#[tokio::test]
async fn large_metadata_preserves_validation_and_database_errors(
    #[case] extra: &str,
    #[case] status: StatusCode,
    #[case] reason: &str,
) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let blob = "x".repeat(MAX_STORED_BYTES);
    let body = format!(r#"{{"server_id":"docs","mcp_info":{{{extra}"notes":"{blob}"}}}}"#);
    let reply = send(&app, "PUT", SERVER, &body, status).await;
    assert!(str::from_utf8(&reply).unwrap().contains(reason));
}

#[test]
fn nested_maps_obey_the_mcp_depth_limit() {
    let depth = MAX_STORED_DEPTH - 1;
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

#[rstest]
#[case::yes("allow_all_keys", r#""yes""#, "true")]
#[case::one_text("allow_all_keys", r#""1""#, "true")]
#[case::false_text("allow_all_keys", r#""FALSE""#, "false")]
#[case::short_yes("allow_all_keys", r#""Y""#, "true")]
#[case::short_no("allow_all_keys", r#""F""#, "false")]
#[case::zero_text("available_on_public_internet", r#""0""#, "false")]
#[case::true_text("delegate_auth_to_upstream", r#""true""#, "true")]
#[case::mixed_case("oauth_passthrough", r#""oFf""#, "false")]
#[case::short_true("dcr_bridge", r#""T""#, "true")]
#[case::short_false("is_byok", r#""n""#, "false")]
#[case::no("is_byok", r#""NO""#, "false")]
#[case::on("is_byok", r#""ON""#, "true")]
#[case::flag("is_byok", "true", "true")]
#[case::one("per_server_oauth_discovery", "1", "true")]
#[case::zero("is_byok", "0", "false")]
#[case::whole_float("allow_all_keys", "1.0", "true")]
#[case::negative_zero("allow_all_keys", "-0.0", "false")]
#[case::optional_flag("dcr_bridge", "null", "null")]
#[case::optional_text("description", "null", "null")]
#[case::optional_list("allowed_tools", "null", "null")]
#[case::optional_map("static_headers", "null", "null")]
#[case::optional_credentials("credentials", "null", "null")]
#[case::optional_integer("max_concurrent_requests", "null", "null")]
#[case::optional_float("timeout", "null", "null")]
#[case::method(
    "credentials",
    r#"{"token_endpoint_auth_method":"client_secret_post"}"#,
    r#"{"token_endpoint_auth_method":"client_secret_post"}"#
)]
#[case::scope(
    "env_vars",
    r#"[{"name":"REGION","scope":"global"}]"#,
    r#"[{"name":"REGION","scope":"global"}]"#
)]
#[case::auth("auth_type", r#""aws_sigv4""#, r#""aws_sigv4""#)]
#[case::flow("oauth2_flow", r#""authorization_code""#, r#""authorization_code""#)]
#[case::integer_true("max_concurrent_requests", "true", "1")]
#[case::integer_prefix("max_concurrent_requests", r#""0__01""#, "1")]
#[case::integer_zero_fraction("max_concurrent_requests", r#""-00.00""#, "0")]
#[case::integer_min(
    "max_concurrent_requests",
    "-9223372036854775808",
    "-9223372036854775808"
)]
#[case::integer_max(
    "max_concurrent_requests",
    "9223372036854775807",
    "9223372036854775807"
)]
#[case::integer_inner_float(
    "max_concurrent_requests",
    "9223372036854774784.0",
    "9223372036854774784"
)]
#[case::integer_bool("max_concurrent_requests", "false", "0")]
#[case::integer_float("max_concurrent_requests", "-2.0", "-2")]
#[case::integer_exponent("max_concurrent_requests", "1e2", "100")]
#[case::integer_text("max_concurrent_requests", r#"" +001_2.00 ""#, "12")]
#[case::negative_text("max_concurrent_requests", r#""-5""#, "-5")]
#[case::integer_zero("max_concurrent_requests", r#""0""#, "0")]
#[case::timeout_integer("timeout", "2", "2.0")]
#[case::timeout_beyond_u64("timeout", "100000000000000000000", "1e20")]
#[case::timeout_fraction("timeout", "0.5", "0.5")]
#[case::timeout_bool("timeout", "true", "1.0")]
#[case::timeout_exponent("timeout", r#"" 1.25e1 ""#, "12.5")]
#[case::timeout_separator("timeout", r#""1_0.5""#, "10.5")]
#[case::map_marker(
    "env",
    r#"{"$serde_json::private::Number":"1"}"#,
    r#"{"$serde_json::private::Number":"1"}"#
)]
#[case::nested_metadata("mcp_info", r#"{"x":[null,{"k":true}]}"#, r#"{"x":[null,{"k":true}]}"#)]
#[case::credential_nulls(
    "credentials",
    r#"{"scopes":null,"client_id":null}"#,
    r#"{"scopes":null,"client_id":null}"#
)]
#[case::env_defaults(
    "env_vars",
    r#"[{"name":"REGION","description":null}]"#,
    r#"[{"name":"REGION","description":null}]"#
)]
fn coercion_preserves_partial_updates(
    #[case] field: &str,
    #[case] raw: &str,
    #[case] expected: &str,
) {
    let body = format!(r#"{{"server_id":"docs","{field}":{raw}}}"#);
    let validated =
        validate_update_fields(body.as_bytes(), &PayloadRules::default().stdio).unwrap();
    let normalized = format!(r#"{{"server_id":"docs","{field}":{expected}}}"#);
    let model: UpdateMCPServerRequest = serde_json::from_str(&normalized).unwrap();
    assert_eq!(
        serde_json::to_string(&validated.payload).unwrap(),
        serde_json::to_string(&model).unwrap()
    );
    assert_eq!(
        validated.fields_set,
        FieldsSet::from(["server_id".to_owned(), field.to_owned()])
    );
    assert_eq!(validated.oversized, None);
}

#[rstest]
#[case::coerced(r#"{"server_id":"docs","allow_all_keys":"yes","timeout":"3.5","max_concurrent_requests":"2.0"}"#)]
#[case::above_max(r#"{"server_id":"docs","max_concurrent_requests":9223372036854775808}"#)]
#[case::below_min(r#"{"server_id":"docs","max_concurrent_requests":-9223372036854775809}"#)]
#[case::large_text(r#"{"server_id":"docs","max_concurrent_requests":"18446744073709551616"}"#)]
#[tokio::test]
async fn valid_fields_reach_database_check(#[case] body: &str) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let reply = send(&app, "PUT", SERVER, body, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(
        str::from_utf8(&reply)
            .unwrap()
            .contains("Database not connected")
    );
}

#[rstest]
#[case::above_max(
    "allow_all_keys",
    "9223372036854775808",
    "bool_type",
    "Input should be a valid boolean"
)]
#[case::below_min(
    "allow_all_keys",
    "-9223372036854775809",
    "bool_type",
    "Input should be a valid boolean"
)]
#[case::float_overflow("is_byok", "1e30", "bool_type", "Input should be a valid boolean")]
#[case::upper_float_limit(
    "allow_all_keys",
    "9223372036854775808.0",
    "bool_type",
    "Input should be a valid boolean"
)]
#[case::upper_float_inside(
    "allow_all_keys",
    "9223372036854774784.0",
    "bool_parsing",
    "Input should be a valid boolean, unable to interpret input"
)]
#[case::lower_float_limit(
    "allow_all_keys",
    "-9223372036854775808.0",
    "bool_type",
    "Input should be a valid boolean"
)]
#[case::lower_float_inside(
    "allow_all_keys",
    "-9223372036854774784.0",
    "bool_parsing",
    "Input should be a valid boolean, unable to interpret input"
)]
#[case::max(
    "is_byok",
    "9223372036854775807",
    "bool_parsing",
    "Input should be a valid boolean, unable to interpret input"
)]
#[case::min(
    "is_byok",
    "-9223372036854775808",
    "bool_parsing",
    "Input should be a valid boolean, unable to interpret input"
)]
#[case::space(
    "is_byok",
    r#"" yes ""#,
    "bool_parsing",
    "Input should be a valid boolean, unable to interpret input"
)]
#[case::flag_list(
    "oauth_passthrough",
    "[]",
    "bool_type",
    "Input should be a valid boolean"
)]
#[case::null_list(
    "mcp_access_groups",
    "null",
    "list_type",
    "Input should be a valid list"
)]
#[case::null_args("args", "null", "list_type", "Input should be a valid list")]
#[case::null_descriptions(
    "byok_description",
    "null",
    "list_type",
    "Input should be a valid list"
)]
#[case::null_map("env", "null", "dict_type", "Input should be a valid dictionary")]
#[case::optional_map(
    "tool_name_to_description",
    "[]",
    "dict_type",
    "Input should be a valid dictionary"
)]
#[case::optional_list("extra_headers", "{}", "list_type", "Input should be a valid list")]
#[case::optional_string("source_url", "[]", "string_type", "Input should be a valid string")]
#[case::bad_auth(
    "auth_type",
    "[]",
    "literal_error",
    "Input should be <MCPAuth.none: 'none'>, <MCPAuth.api_key: 'api_key'>, <MCPAuth.bearer_token: 'bearer_token'>, <MCPAuth.basic: 'basic'>, <MCPAuth.authorization: 'authorization'>, <MCPAuth.oauth2: 'oauth2'>, <MCPAuth.aws_sigv4: 'aws_sigv4'>, <MCPAuth.token: 'token'>, <MCPAuth.oauth2_token_exchange: 'oauth2_token_exchange'>, <MCPAuth.oauth2_id_jag: 'oauth2_id_jag'>, <MCPAuth.true_passthrough: 'true_passthrough'> or <MCPAuth.oauth_delegate: 'oauth_delegate'>"
)]
#[case::bad_flow(
    "oauth2_flow",
    "true",
    "literal_error",
    "Input should be 'client_credentials' or 'authorization_code'"
)]
#[case::bad_transport(
    "transport",
    "null",
    "literal_error",
    "Input should be <MCPTransport.sse: 'sse'>, <MCPTransport.http: 'http'> or <MCPTransport.stdio: 'stdio'>"
)]
#[case::integer_list(
    "max_concurrent_requests",
    "[]",
    "int_type",
    "Input should be a valid integer"
)]
#[case::fraction(
    "max_concurrent_requests",
    "1.5",
    "int_from_float",
    "Input should be a valid integer, got a number with a fractional part"
)]
#[case::fraction_text(
    "max_concurrent_requests",
    r#""1.5""#,
    "int_parsing",
    "Input should be a valid integer, unable to parse string as an integer"
)]
#[case::exponent_text(
    "max_concurrent_requests",
    r#""1e2""#,
    "int_parsing",
    "Input should be a valid integer, unable to parse string as an integer"
)]
#[case::integer_separator(
    "max_concurrent_requests",
    r#""1__2""#,
    "int_parsing",
    "Input should be a valid integer, unable to parse string as an integer"
)]
#[case::trailing_integer_separator(
    "max_concurrent_requests",
    r#""1_""#,
    "int_parsing",
    "Input should be a valid integer, unable to parse string as an integer"
)]
#[case::non_finite(
    "max_concurrent_requests",
    "1e400",
    "finite_number",
    "Input should be a finite number"
)]
#[case::zero_before_sign(
    "max_concurrent_requests",
    r#""0-01""#,
    "int_parsing",
    "Input should be a valid integer, unable to parse string as an integer"
)]
#[case::float_underscores(
    "timeout",
    r#"" 1_0 ""#,
    "float_parsing",
    "Input should be a valid number, unable to parse string as a number"
)]
#[case::float_min(
    "max_concurrent_requests",
    "-9223372036854775808.0",
    "int_parsing_size",
    "Unable to parse input string as an integer, exceeded maximum size"
)]
#[case::true_string(
    "max_concurrent_requests",
    r#""true""#,
    "int_parsing",
    "Input should be a valid integer, unable to parse string as an integer"
)]
#[case::empty_fraction(
    "max_concurrent_requests",
    r#""1.""#,
    "int_parsing",
    "Input should be a valid integer, unable to parse string as an integer"
)]
#[case::too_large_float(
    "max_concurrent_requests",
    "1e30",
    "int_parsing_size",
    "Unable to parse input string as an integer, exceeded maximum size"
)]
#[case::float_map("timeout", "{}", "float_type", "Input should be a valid number")]
#[case::unrepresentable_timeout(
    "timeout",
    r#""NaN""#,
    "finite_number",
    "Input should be a finite number"
)]
#[case::infinite_timeout(
    "timeout",
    r#""-Infinity""#,
    "finite_number",
    "Input should be a finite number"
)]
#[case::overflow_timeout("timeout", "1e400", "finite_number", "Input should be a finite number")]
#[case::float_separator(
    "timeout",
    r#""1__2""#,
    "float_parsing",
    "Input should be a valid number, unable to parse string as a number"
)]
#[case::leading_float_separator(
    "timeout",
    r#""_1""#,
    "float_parsing",
    "Input should be a valid number, unable to parse string as a number"
)]
#[case::trailing_float_separator(
    "timeout",
    r#""1_""#,
    "float_parsing",
    "Input should be a valid number, unable to parse string as a number"
)]
#[tokio::test]
async fn field_errors_match_the_wire_model(
    #[case] field: &str,
    #[case] raw: &str,
    #[case] kind: &str,
    #[case] msg: &str,
) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let body = format!(r#"{{"server_id":"docs","{field}":{raw}}}"#);
    let reply = send(&app, "PUT", SERVER, &body, StatusCode::UNPROCESSABLE_ENTITY).await;
    let expected =
        format!(r#"{{"detail":[{{"type":"{kind}","loc":["body","{field}"],"msg":"{msg}"}}]}}"#);
    assert_eq!(str::from_utf8(&reply).unwrap(), expected);
}
