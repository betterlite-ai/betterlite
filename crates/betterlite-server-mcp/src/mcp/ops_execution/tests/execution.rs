#![cfg(test)]

use std::io;
use std::sync::PoisonError;

use betterlite_mcp::client::tools::result::{InputRequiredResult, ToolCallResult};
use betterlite_mcp::credential_contracts::errors::CredError;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::tool_outcome::{JsonResult, ToolFailure, ToolOutcome};
use betterlite_prompts::arguments::json::Json;
use rstest::rstest;
use secrecy::SecretString;

use super::support::{
    FakeStore, Harness, TestResult, arguments_fixture, auth_fixture, complete_result, error_result,
    hook_error_fixture, json_fixture, plain_result, request_data_fixture, server_fixture,
    tool_call_request, upstream_auth_fixture,
};
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_execution::error::{ExecutionError, InternalError, USER_NOT_ALLOWED};
use crate::mcp::ops_execution::local::LocalToolError;
use crate::mcp::ops_execution::managed::ManagedError;
use crate::mcp::ops_execution::route::tool_allowed;
use crate::mcp::ops_execution::types::{RequestData, sanitized_request_data};
use crate::mcp::tool_precheck::error::{CheckError, PreCheckError};
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::{upstream_auth::AuthError, upstream_client::ClientError};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

fn srv() -> MCPServer {
    server_fixture(r#"{"server_id":"srv-1","name":"srv","transport":"http"}"#)
}

fn other() -> MCPServer {
    server_fixture(r#"{"server_id":"other-1","name":"other","transport":"http"}"#)
}

fn byok_server() -> MCPServer {
    server_fixture(r#"{"server_id":"srv-1","name":"srv","transport":"http","is_byok":true}"#)
}

fn tool_json(fields: &str) -> Json {
    serde_json::from_str(fields).expect("the tool json fixture builds")
}

async fn execute(
    harness: &Harness,
    name: &str,
    call_arguments: &ToolArguments,
    allowed: &[MCPServer],
) -> TestResult {
    let engine = harness.operations();
    let request_data = RequestData::new();
    engine
        .execute_mcp_tool(tool_call_request(
            name,
            call_arguments,
            allowed,
            &request_data,
        ))
        .await
}

fn expose(harness: &Harness, names: &[&str]) {
    harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .exposes = names.iter().map(|name| (*name).to_owned()).collect();
}

#[tokio::test]
async fn managed_tool_reaches_manager() {
    let harness = Harness::new(vec![srv()]);
    let call_arguments = arguments_fixture(r#"{"x":1}"#);
    let allowed = [srv()];
    let result = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the managed call completes");
    assert_eq!(result, complete_result(plain_result("managed")));
    let state = harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let record = state.calls.first().expect("the manager saw the call");
    assert_eq!(state.calls.len(), 1_usize);
    assert_eq!(record.server_name, "srv");
    assert_eq!(record.name, "read");
    assert_eq!(record.arguments, call_arguments);
    assert_eq!(record.header, None);
}

#[tokio::test]
async fn local_tool_uses_the_prefixed_lookup_name() {
    let harness = Harness::new(vec![srv()]);
    expose(&harness, &["srv-read"]);
    let call_arguments = arguments_fixture(r#"{"x":1}"#);
    let allowed = [srv()];
    let result = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the local call completes");
    assert_eq!(result, complete_result(plain_result("local")));
    let record = harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .first()
        .cloned()
        .expect("the local registry saw the call");
    assert_eq!(record.name, "srv-read");
    assert_eq!(record.server.as_deref(), Some("srv"));
}

#[tokio::test]
async fn local_tool_receives_the_caller_header() {
    let harness = Harness::new(vec![srv()]);
    expose(&harness, &["srv-read"]);
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let engine = harness.operations();
    let request_data = RequestData::new();
    let mut request = tool_call_request("srv-read", &call_arguments, &allowed, &request_data);
    request.mcp_auth_header = Some(SecretString::from("local-token".to_owned()));
    engine
        .execute_mcp_tool(request)
        .await
        .expect("the local call completes");
    let record = harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .first()
        .cloned()
        .expect("the local registry saw the call");
    assert_eq!(record.header.as_deref(), Some("local-token"));
}

#[tokio::test]
async fn local_json_outcome_keeps_structured_content() {
    let harness = Harness::new(vec![srv()]);
    expose(&harness, &["srv-read"]);
    harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Ok(ToolOutcome::Json(JsonResult {
        value: tool_json(r#"{"answer":42}"#),
        original_text: "{\"answer\":42}".to_owned(),
    })));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let result = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the local call completes");
    let ToolCallResult::Complete(completed) = result else {
        panic!("a local call completes");
    };
    assert_eq!(
        completed.structured_content,
        Some(tool_json(r#"{"answer":42}"#))
    );
}

#[tokio::test]
async fn local_failure_becomes_a_tool_error() {
    let harness = Harness::new(vec![srv()]);
    expose(&harness, &["srv-read"]);
    harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Err(LocalToolError::Failed("boom".to_owned())));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let result = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("a local failure is reported inside the result");
    assert_eq!(result, complete_result(error_result("Error: boom")));
}

#[tokio::test]
async fn local_failure_outcome_is_logged_as_a_tool_error() {
    let harness = Harness::new(vec![srv()]);
    expose(&harness, &["srv-read"]);
    harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Ok(ToolOutcome::Failure(ToolFailure {
        error_type: "HTTPException".to_owned(),
        message: "rejected".to_owned(),
    })));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let result = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the failure outcome becomes an isError result");
    assert_eq!(
        result,
        complete_result(error_result("HTTPException: rejected"))
    );
}

#[tokio::test]
async fn local_not_found_is_404() {
    let harness = Harness::new(vec![srv()]);
    expose(&harness, &["srv-read"]);
    harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Err(LocalToolError::NotFound("srv-read".to_owned())));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let error = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect_err("a missing tool fails");
    let response = error.http_response().expect("a 404 response");
    assert_eq!(response.status, 404_u16);
    assert_eq!(
        response.detail,
        json_fixture("\"Tool 'srv-read' not found\"")
    );
}

#[tokio::test]
async fn legacy_tool_runs_checks_with_the_bare_name() {
    let mut harness = Harness::new(Vec::new());
    harness.with_hooks = true;
    expose(&harness, &["read"]);
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let result = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the legacy call completes");
    assert_eq!(result, complete_result(plain_result("local")));
    assert_eq!(harness.events.labels(), ["hook", "local", "post"]);
    let record = harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .first()
        .cloned()
        .expect("the local registry saw the call");
    assert_eq!(record.name, "read");
    assert_eq!(record.server, None);
    assert_eq!(record.arguments, call_arguments);
}

#[tokio::test]
async fn local_tool_without_a_server_is_503() {
    let harness = Harness::new(Vec::new());
    expose(&harness, &["read"]);
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let error = execute(&harness, "read", &call_arguments, &allowed)
        .await
        .expect_err("a local tool needs its server");
    let response = error.http_response().expect("a 503 response");
    assert_eq!(response.status, 503_u16);
    assert_eq!(
        response.detail,
        json_fixture(
            "\"MCP server for tool 'read' is not available; refusing to dispatch without authorization checks. Retry once the server is registered.\""
        )
    );
}

#[tokio::test]
async fn pre_call_hook_rewrites_the_arguments() {
    let mut harness = Harness::new(vec![srv()]);
    harness.with_hooks = true;
    harness.hooks.modified = Some(arguments_fixture(r#"{"y":2}"#));
    expose(&harness, &["srv-read"]);
    let call_arguments = arguments_fixture(r#"{"x":1}"#);
    let allowed = [srv()];
    execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the local call completes");
    assert_eq!(harness.events.labels(), ["hook", "local", "post"]);
    let record = harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .first()
        .cloned()
        .expect("the local registry saw the call");
    assert_eq!(record.arguments, arguments_fixture(r#"{"y":2}"#));
}

#[tokio::test]
async fn pre_call_denial_stops_the_upstream_call() {
    let harness = Harness::new(vec![server_fixture(
        r#"{"server_id":"srv-1","name":"srv","transport":"http","disallowed_tools":["read"]}"#,
    )]);
    expose(&harness, &["srv-read"]);
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let error = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect_err("the disallowed tool is refused");
    let ExecutionError::PreCheck(PreCheckError::Check(CheckError::Denied(response))) = &error
    else {
        panic!("the denial keeps its pre-check type");
    };
    assert_eq!(response.status, 403_u16);
    let http = error
        .http_response()
        .expect("the denial has an HTTP response");
    assert_eq!(http.status, 403_u16);
    assert!(
        harness
            .local
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .is_empty()
    );
    assert!(
        harness
            .managed
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .is_empty()
    );
}

#[tokio::test]
async fn pre_call_hook_rejection_reaches_the_caller() {
    let mut harness = Harness::new(vec![srv()]);
    harness.with_hooks = true;
    harness.hooks.failure = Some(hook_error_fixture(400, "blocked by policy"));
    expose(&harness, &["srv-read"]);
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let error = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect_err("the hook rejects the call");
    let ExecutionError::Guardrail(ProxyHookError::Http { status, detail }) = &error else {
        panic!("the rejection keeps its guardrail type");
    };
    assert_eq!((*status, detail.as_str()), (400_u16, "blocked by policy"));
    assert!(
        harness
            .local
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .is_empty()
    );
}

#[tokio::test]
async fn post_call_guardrail_runs_after_the_manager() {
    let harness = Harness::new(vec![srv()]);
    harness
        .post
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Ok(plain_result("masked")));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let result = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the guarded call completes");
    assert_eq!(result, complete_result(plain_result("masked")));
    assert_eq!(harness.events.labels(), ["managed", "post"]);
    let record = harness
        .post
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .first()
        .cloned()
        .expect("the guardrail saw the call");
    assert_eq!(record.request_data, RequestData::new());
    assert!(!record.has_auth);
}

#[tokio::test]
async fn post_call_guardrail_sees_the_logger_details() {
    let mut harness = Harness::new(vec![srv()]);
    harness.log.details = Some(request_data_fixture(r#"{"name":"read"}"#));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the guarded call completes");
    let record = harness
        .post
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .first()
        .cloned()
        .expect("the guardrail saw the call");
    assert_eq!(
        record.request_data,
        request_data_fixture(r#"{"name":"read"}"#)
    );
}

#[tokio::test]
async fn post_call_guardrail_rejection_reaches_the_caller() {
    let harness = Harness::new(vec![srv()]);
    harness
        .post
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Err(hook_error_fixture(403, "masked rejection")));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let error = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect_err("the guardrail rejects the result");
    let ExecutionError::Guardrail(ProxyHookError::Http { status, detail }) = &error else {
        panic!("the rejection keeps its guardrail type");
    };
    assert_eq!((*status, detail.as_str()), (403_u16, "masked rejection"));
}

#[rstest]
#[case::unauthorized(401_u16, "Unauthorized")]
#[case::forbidden(403_u16, "Forbidden")]
#[tokio::test]
async fn managed_upstream_auth_maps_to_a_challenge(#[case] status: u16, #[case] detail: &str) {
    let harness = Harness::new(vec![srv()]);
    harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Err(ManagedError::UpstreamAuth(upstream_auth_fixture(
        status,
    ))));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let error = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect_err("the upstream auth failure propagates");
    assert!(matches!(error, ExecutionError::UpstreamAuth(_)));
    let response = error.http_response().expect("a challenge response");
    assert_eq!(response.status, status);
    assert_eq!(response.detail, json_fixture(&format!("\"{detail}\"")));
    assert_eq!(
        response.headers,
        vec![(
            "www-authenticate".to_owned(),
            "Bearer resource_metadata=\"https://idp/.well-known\"".to_owned()
        )]
    );
}

#[tokio::test]
async fn local_upstream_auth_propagates() {
    let harness = Harness::new(vec![srv()]);
    expose(&harness, &["srv-read"]);
    harness
        .local
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Err(LocalToolError::UpstreamAuth(upstream_auth_fixture(
        401,
    ))));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let error = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect_err("the upstream auth failure propagates");
    assert!(matches!(error, ExecutionError::UpstreamAuth(_)));
    let response = error.http_response().expect("a challenge response");
    assert_eq!(response.status, 401_u16);
    assert_eq!(response.detail, json_fixture("\"Unauthorized\""));
}

fn challenge_detail(response: &McpHttpError) -> (&str, &str) {
    let error = response.detail["error"].as_str().expect("the error code");
    let message = response.detail["message"].as_str().expect("the message");
    (error, message)
}

async fn byok_error(
    harness: &Harness,
    header: Option<&str>,
    auth_fields: Option<&str>,
) -> ExecutionError<io::Error> {
    let call_arguments = arguments_fixture("{}");
    let allowed = [byok_server()];
    let engine = harness.operations();
    let request_data = RequestData::new();
    let mut request = tool_call_request("srv-read", &call_arguments, &allowed, &request_data);
    request.mcp_auth_header = header.map(|value| SecretString::from(value.to_owned()));
    let auth = auth_fields.map(auth_fixture);
    request.auth = auth.as_ref();
    Box::pin(engine.execute_mcp_tool(request))
        .await
        .expect_err("the BYOK check fails")
}

#[tokio::test]
async fn byok_missing_credential_challenges() {
    let mut harness = Harness::new(vec![byok_server()]);
    harness.store = Some(FakeStore { credential: None });
    let error = byok_error(&harness, None, Some(r#"{"user_id":"u1"}"#)).await;
    let response = error.http_response().expect("a challenge response");
    assert_eq!(response.status, 401_u16);
    assert_eq!(
        challenge_detail(&response),
        (
            "byok_auth_required",
            "No stored credential found for this BYOK server. Complete the OAuth authorization flow to provide your API key."
        )
    );
    let challenge =
        r#"Bearer resource_metadata="https://proxy.test/v1/mcp/oauth/protected-resource""#;
    let header = ("WWW-Authenticate".to_owned(), challenge.to_owned());
    assert_eq!(response.headers, [header]);
    assert_eq!(error.to_string(), response.detail.to_string());
}

#[tokio::test]
async fn byok_identity_missing_challenges() {
    let harness = Harness::new(vec![byok_server()]);
    let error = byok_error(&harness, None, None).await;
    let response = error.http_response().expect("a challenge response");
    assert_eq!(response.status, 401_u16);
    assert_eq!(challenge_detail(&response).0, "byok_auth_required");
}

#[tokio::test]
async fn byok_supplied_header_requires_a_stored_credential() {
    let mut harness = Harness::new(vec![byok_server()]);
    harness.store = Some(FakeStore { credential: None });
    let error = byok_error(
        &harness,
        Some("external-token"),
        Some(r#"{"user_id":"u1"}"#),
    )
    .await;
    let response = error.http_response().expect("a challenge response");
    assert_eq!(response.status, 401_u16);
    assert_eq!(challenge_detail(&response).0, "byok_auth_required");
}

#[tokio::test]
async fn byok_supplied_header_without_a_database_is_503() {
    let harness = Harness::new(vec![byok_server()]);
    let error = byok_error(
        &harness,
        Some("external-token"),
        Some(r#"{"user_id":"u1"}"#),
    )
    .await;
    let response = error.http_response().expect("a challenge response");
    assert_eq!(response.status, 503_u16);
    assert_eq!(challenge_detail(&response).0, "byok_auth_unavailable");
    assert!(response.headers.is_empty());
}

#[tokio::test]
async fn byok_stored_credential_rides_the_call() {
    let mut harness = Harness::new(vec![byok_server()]);
    harness.store = Some(FakeStore {
        credential: Some(SecretString::from("stored-token".to_owned())),
    });
    let call_arguments = arguments_fixture("{}");
    let allowed = [byok_server()];
    let engine = harness.operations();
    let request_data = RequestData::new();
    let mut request = tool_call_request("srv-read", &call_arguments, &allowed, &request_data);
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    request.auth = Some(&auth);
    engine
        .execute_mcp_tool(request)
        .await
        .expect("the stored credential authorizes the call");
    let record = harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .first()
        .cloned()
        .expect("the manager saw the call");
    assert_eq!(record.header.as_deref(), Some("stored-token"));
}

#[tokio::test]
async fn byok_supplied_header_rides_the_call() {
    let mut harness = Harness::new(vec![byok_server()]);
    harness.store = Some(FakeStore {
        credential: Some(SecretString::from("stored-token".to_owned())),
    });
    let call_arguments = arguments_fixture("{}");
    let allowed = [byok_server()];
    let engine = harness.operations();
    let request_data = RequestData::new();
    let mut request = tool_call_request("srv-read", &call_arguments, &allowed, &request_data);
    request.mcp_auth_header = Some(SecretString::from("external-token".to_owned()));
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    request.auth = Some(&auth);
    engine
        .execute_mcp_tool(request)
        .await
        .expect("the supplied header authorizes the call");
    let record = harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .first()
        .cloned()
        .expect("the manager saw the call");
    assert_eq!(record.header.as_deref(), Some("external-token"));
}

#[tokio::test]
async fn unallowed_server_is_403() {
    let harness = Harness::new(vec![srv()]);
    let call_arguments = arguments_fixture("{}");
    let allowed = [other()];
    let error = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect_err("the server is not in the caller's grant");
    let response = error.http_response().expect("a 403 response");
    assert_eq!(response.status, 403_u16);
    assert_eq!(
        response.detail,
        json_fixture(&format!("\"{USER_NOT_ALLOWED}\""))
    );
}

#[tokio::test]
async fn requested_server_mismatch_is_403() {
    let harness = Harness::new(vec![srv(), other()]);
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv(), other()];
    let engine = harness.operations();
    let request_data = RequestData::new();
    let mut request = tool_call_request("srv-read", &call_arguments, &allowed, &request_data);
    request.requested_server_id = Some("other-1");
    let error = engine
        .execute_mcp_tool(request)
        .await
        .expect_err("the routed server disagrees with the request");
    let response = error.http_response().expect("a 403 response");
    assert_eq!(response.status, 403_u16);
    assert_eq!(
        response.detail["error"],
        json_fixture("\"tool_server_mismatch\"")
    );
}

#[tokio::test]
async fn warm_up_runs_before_dispatch() {
    let mut harness = Harness::new(vec![srv()]);
    harness.routing.exposes = false;
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the managed call completes");
    assert_eq!(harness.events.labels(), ["warm_up", "managed", "post"]);
    let state = harness
        .warm
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        state
            .first()
            .map(|(server, tool)| (server.as_str(), tool.as_str())),
        Some(("srv", "read"))
    );
}

#[tokio::test]
async fn warm_up_with_a_requested_bare_name_uses_the_requested_server() {
    let mut harness = Harness::new(vec![srv()]);
    harness.routing.exposes = false;
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let engine = harness.operations();
    let request_data = RequestData::new();
    let mut request = tool_call_request("unknown-tool", &call_arguments, &allowed, &request_data);
    request.requested_server_id = Some("srv-1");
    engine
        .execute_mcp_tool(request)
        .await
        .expect("the managed call completes");
    let state = harness
        .warm
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        state
            .first()
            .map(|(server, tool)| (server.as_str(), tool.as_str())),
        Some(("srv", "unknown-tool"))
    );
}

#[tokio::test]
async fn warm_up_with_a_requested_prefixed_name_strips_the_prefix() {
    let mut harness = Harness::new(vec![srv()]);
    harness.routing.exposes = false;
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let engine = harness.operations();
    let request_data = RequestData::new();
    let mut request = tool_call_request("srv-read", &call_arguments, &allowed, &request_data);
    request.requested_server_id = Some("srv-1");
    engine
        .execute_mcp_tool(request)
        .await
        .expect("the managed call completes");
    let state = harness
        .warm
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        state
            .first()
            .map(|(server, tool)| (server.as_str(), tool.as_str())),
        Some(("srv", "read"))
    );
}

#[tokio::test]
async fn input_required_skips_post_guardrails() {
    let harness = Harness::new(vec![srv()]);
    harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Ok(ToolCallResult::InputRequired(InputRequiredResult {
        input_requests: None,
        request_state: None,
        result_type: "input_required".to_owned(),
        meta: None,
    })));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let result = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the interim result returns");
    assert!(matches!(result, ToolCallResult::InputRequired(_)));
    assert!(
        harness
            .post
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .is_empty()
    );
}

#[tokio::test]
async fn metadata_carries_the_server_cost_info() {
    let harness = Harness::new(vec![server_fixture(
        r#"{"server_id":"srv-1","name":"srv","transport":"http","mcp_info":{"server_name":"Srv","logo_url":"https://logo.test/srv.png","mcp_server_cost_info":{"input_cost_per_token":0.5}}}"#,
    )]);
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the managed call completes");
    assert_eq!(
        harness
            .log
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .metadata
            .len(),
        2_usize
    );
    let (metadata, model) = harness
        .log
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .metadata
        .last()
        .cloned()
        .expect("the final metadata");
    assert_eq!(model, "MCP: srv-read");
    assert_eq!(
        metadata.mcp_server_cost_info,
        Some(json_fixture(r#"{"input_cost_per_token":0.5}"#))
    );
    assert_eq!(metadata.mcp_server_name.as_deref(), Some("Srv"));
    assert_eq!(
        metadata.mcp_server_logo_url.as_deref(),
        Some("https://logo.test/srv.png")
    );
}

#[tokio::test]
async fn metadata_without_a_server_carries_no_cost() {
    let harness = Harness::new(Vec::new());
    expose(&harness, &["read"]);
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect("the legacy call completes");
    assert_eq!(
        harness
            .log
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .metadata
            .len(),
        1_usize
    );
    let (metadata, model) = harness
        .log
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .metadata
        .first()
        .cloned()
        .expect("the metadata");
    assert_eq!(model, "MCP: srv-read");
    assert_eq!(metadata.mcp_server_cost_info, None);
}

#[tokio::test]
async fn managed_failure_maps_to_an_internal_error() {
    let harness = Harness::new(vec![srv()]);
    harness
        .managed
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .reply = Some(Err(ManagedError::Failed("upstream broke".to_owned())));
    let call_arguments = arguments_fixture("{}");
    let allowed = [srv()];
    let error = execute(&harness, "srv-read", &call_arguments, &allowed)
        .await
        .expect_err("the manager failure propagates");
    let ExecutionError::Internal { error_type, .. } = &error else {
        panic!("a manager failure is an internal error");
    };
    assert_eq!(error_type, "MCPError");
    assert_eq!(error.to_string(), "upstream broke");
    let response = error.http_response().expect("a 500 response");
    assert_eq!(response.status, 500_u16);
}

#[test]
fn tool_allowed_requires_a_matching_grant() {
    assert!(!tool_allowed(&[], "srv"));
    assert!(!tool_allowed(&[other()], "srv"));
    assert!(tool_allowed(&[srv()], "srv"));
}

#[test]
fn sanitized_request_data_drops_credentials() {
    let data = request_data_fixture(
        r#"{"name":"read","raw_headers":{},"mcp_auth_header":"secret","oauth2_headers":{},"user_api_key_auth":{},"mcp_server_auth_headers":{}}"#,
    );
    let sanitized = sanitized_request_data(&data);
    let keys: Vec<&str> = sanitized.keys().map(String::as_str).collect();
    assert_eq!(keys, ["name"]);
}

use crate::mcp::ops_execution::branches::managed_error;
use crate::mcp::tool_call::error::{CallError, DispatchError};

#[test]
fn managed_failures_retain_http_details() {
    let timeout = managed_error::<io::Error>(ManagedError::Dispatch(Box::new(
        DispatchError::Call(CallError::Timeout { seconds: 1.5_f64 }),
    )));
    let response = timeout.http_response().unwrap();
    assert_eq!(response.status, 504);
    assert_eq!(response.detail["error"], "timeout");
    assert!(response.detail["message"].as_str().unwrap().contains("1.5"));
    let forbidden = managed_error::<io::Error>(ManagedError::Dispatch(Box::new(
        DispatchError::Call(CallError::Forbidden("restricted")),
    )));
    let denial = forbidden.http_response().unwrap();
    assert_eq!(denial.status, 403);
    assert_eq!(denial.detail, "restricted");
    let expected = McpHttpError {
        status: 403,
        detail: serde_json::from_str(r#"{"error":"tool denied"}"#).unwrap(),
        headers: vec![("x-policy".to_owned(), "key".to_owned())],
    };
    let check = CheckError::Denied(expected.clone());
    let failure = managed_error::<io::Error>(ManagedError::Dispatch(Box::new(
        DispatchError::Precheck(PreCheckError::Check(check)),
    )));
    assert_eq!(failure.http_response().unwrap(), expected);
}
#[test]
fn managed_challenge_and_hook() {
    let challenge = upstream_auth_fixture(401);
    let error = managed_error::<io::Error>(ManagedError::UpstreamAuth(challenge.clone()));
    assert!(matches!(error, ExecutionError::UpstreamAuth(auth) if auth == challenge));
    let hook = CheckError::Hooks(hook_error_fixture(400, "blocked"));
    let failure = managed_error::<io::Error>(ManagedError::Dispatch(Box::new(
        DispatchError::Precheck(PreCheckError::Check(hook)),
    )));
    assert!(matches!(failure, ExecutionError::Guardrail(_)));
}

#[test]
fn managed_access_errors() {
    use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
    let access = RestAccessError::Http {
        status: 403,
        detail: RestDetail::Error {
            error: "blocked".to_owned(),
        },
    };
    let denied = DispatchError::Precheck(PreCheckError::Access(access));
    let failure = managed_error::<io::Error>(ManagedError::Dispatch(Box::new(denied)));
    let response = failure.http_response().unwrap();
    assert_eq!(response.status, 403);
    assert_eq!(response.detail["error"], "blocked");
    let store = RestAccessError::Port("offline".to_owned());
    let missing = DispatchError::Precheck(PreCheckError::Access(store));
    let unavailable = managed_error::<io::Error>(ManagedError::Dispatch(Box::new(missing)));
    assert!(
        matches!(unavailable,ExecutionError::Internal{error_type,source} if error_type=="RestAccessError" && source.to_string()=="offline")
    );
}

#[test]
fn managed_missing_tool_keeps_its_name() {
    let missing = CallError::NotFound("serialize".to_owned());
    let dispatch = DispatchError::Call(missing);
    let failure = managed_error::<io::Error>(ManagedError::Dispatch(Box::new(dispatch)));
    let response = failure.http_response().unwrap();
    assert_eq!(response.status, 404);
    assert_eq!(response.detail, "Tool serialize not found");
}

#[rstest]
#[case::client(CallError::Client(ClientError::Forbidden("private".to_owned())), 403_u16)]
#[case::spec(CallError::Spec(CredError::UpstreamUnavailable("offline".to_owned())), 503_u16)]
#[case::auth(CallError::Auth(AuthError::Spec(CredError::PreconditionRequired("missing".to_owned()))), 412_u16)]
fn managed_public_errors(#[case] source: CallError, #[case] status: u16) {
    let detail = source.to_string();
    let failure = ExecutionError::<io::Error>::from_dispatch(DispatchError::Call(source));
    let response = failure.http_response().unwrap();
    assert_eq!(response.status, status);
    assert_eq!(response.detail, detail);
}

#[test]
fn managed_non_http_failure_keeps_its_message() {
    let dispatch = DispatchError::Call(CallError::InvalidLimit(-1));
    let failure = managed_error::<io::Error>(ManagedError::Dispatch(Box::new(dispatch)));
    let ExecutionError::Internal {
        error_type,
        source: InternalError::Call(source),
    } = failure
    else {
        panic!("invalid configuration should be an internal error")
    };
    assert_eq!(error_type, "MCPError");
    assert_eq!(source.to_string(), "invalid max_concurrent_requests: -1");
    assert!(matches!(*source, CallError::InvalidLimit(-1)));
}
