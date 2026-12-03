#![cfg(test)]

use std::collections::BTreeMap;
use std::fs::read_to_string;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_guardrail_policy::GuardrailPolicySettings;
use betterlite_core::routes::CallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_mcp::server_record::MCPServer;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::registry::PolicyRegistry;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::json;
use tempfile::NamedTempFile;
use tokio_util::task::TaskTracker;
use tracing::subscriber::set_default;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp::catalog_guard::headers::HeaderSanitizeContext;
use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::tool_precheck::checks::KeyTeamToolAccess;
use crate::mcp::tool_precheck::during::{DuringHookCall, spawn_during_hook_task};
use crate::mcp::tool_precheck::error::{KeyTeamAccessError, PreCheckError};
use crate::mcp::tool_precheck::hooks::{
    AuthGuardrailsInputs, McpGuardrailHooks, ProxyLoggingHooks,
};
use crate::mcp::tool_precheck::kwargs::{PreCallHookInputs, pre_call_kwargs};
use crate::mcp::tool_precheck::records::{GuardrailLogWriter, RecordError, RequestLogger};
use crate::mcp::tool_precheck::{PreCallCheck, PreCallHookResult, pre_call_check};
use crate::proxy_logging::testing;

static ALLOW_ALL: AllowAll = AllowAll;
static EMPTY_HEADERS: BTreeMap<String, String> = BTreeMap::new();
static EMPTY_NAMES: [String; 0] = [];
static HEADER_CONTEXT: HeaderSanitizeContext<'static> = HeaderSanitizeContext {
    upstream_credential_names: &EMPTY_NAMES,
    identity_header_names: &EMPTY_NAMES,
    custom_key_header_name: None,
    client_side_auth_header_name: "authorization",
};

struct AllowAll;

#[async_trait]
impl KeyTeamToolAccess for AllowAll {
    async fn is_tool_allowed_for_server(
        &self,
        _tool_name: &str,
        _server_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> Result<bool, KeyTeamAccessError> {
        Ok(true)
    }
}

struct FakeAccess {
    answer: Result<bool, &'static str>,
}

#[async_trait]
impl KeyTeamToolAccess for FakeAccess {
    async fn is_tool_allowed_for_server(
        &self,
        _tool_name: &str,
        _server_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> Result<bool, KeyTeamAccessError> {
        match &self.answer {
            Ok(permitted) => Ok(*permitted),
            Err(message) => Err(KeyTeamAccessError::from_source(std::io::Error::other(
                *message,
            ))),
        }
    }
}

#[derive(Default)]
struct FakeHooks {
    seen: Mutex<Option<JsonMap>>,
    key_present: Mutex<Option<bool>>,
    arguments: Option<ToolArguments>,
    headers: Option<BTreeMap<String, String>>,
    raw: Option<(&'static str, JsonValue)>,
    records: Option<JsonValue>,
    failure: Option<ProxyHookError>,
    during_calls: Mutex<usize>,
}

#[async_trait]
impl McpGuardrailHooks for FakeHooks {
    fn auth_guardrails(&self) -> AuthGuardrailsInputs {
        AuthGuardrailsInputs {
            policies: PolicyRegistry::default(),
            settings: GuardrailPolicySettings {
                premium_user: false,
                limits: ApiLimits::default(),
            },
        }
    }

    async fn pre_call(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &mut JsonMap,
    ) -> Result<(), ProxyHookError> {
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(data.clone());
        *self
            .key_present
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(key.is_some());
        if let Some(arguments) = &self.arguments {
            data.insert(
                "modified_arguments".to_owned(),
                serde_json::to_value(arguments).unwrap(),
            );
        }
        if let Some(headers) = &self.headers {
            data.insert(
                "extra_headers".to_owned(),
                serde_json::to_value(headers).unwrap(),
            );
        }
        if let Some((name, value)) = &self.raw {
            data.insert((*name).to_owned(), value.clone());
        }
        if let Some(records) = &self.records {
            data.insert("metadata".to_owned(), records.clone());
        }
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        Ok(())
    }

    async fn during_call(
        &self,
        _key: Option<&UserAPIKeyAuth>,
        data: &mut JsonMap,
    ) -> Result<(), ProxyHookError> {
        *self
            .during_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1_usize;
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(data.clone());
        if let Some(records) = &self.records {
            data.insert("metadata".to_owned(), records.clone());
        }
        Ok(())
    }
}

#[derive(Default)]
struct FakeLogger {
    received: Mutex<Option<JsonMap>>,
    fail_sync: bool,
    fail_data: bool,
}

impl RequestLogger for FakeLogger {
    fn data(&self) -> Result<JsonValue, RecordError> {
        if self.fail_data {
            return Err(RecordError::Target(invalid_json_error()));
        }
        Ok(json!({"litellm_params": {"metadata": {}}}))
    }

    fn sync_records(&self, data: &JsonMap) -> Result<(), RecordError> {
        *self.received.lock().unwrap_or_else(PoisonError::into_inner) = Some(data.clone());
        if self.fail_sync {
            return Err(RecordError::Target(invalid_json_error()));
        }
        Ok(())
    }
}

fn invalid_json_error() -> serde_json::Error {
    serde_json::from_str::<JsonValue>("{").unwrap_err()
}

fn mcp_server(patch: JsonValue) -> MCPServer {
    let JsonValue::Object(mut fields) = json!({
        "server_id": "srv-1",
        "name": "srv",
        "transport": "http",
    }) else {
        panic!("the base server fields are an object");
    };
    let JsonValue::Object(patch) = patch else {
        panic!("the server patch is an object");
    };
    fields.extend(patch);
    match serde_json::from_value(JsonValue::Object(fields)) {
        Ok(server) => server,
        Err(error) => panic!("the test server builds: {error}"),
    }
}

fn tool_arguments(value: JsonValue) -> ToolArguments {
    match serde_json::from_value(value) {
        Ok(arguments) => arguments,
        Err(error) => panic!("the test arguments build: {error}"),
    }
}

fn test_auth() -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String("u1".to_owned()));
    fields.insert("team_id".to_owned(), JsonData::String("t1".to_owned()));
    fields.insert("api_key".to_owned(), JsonData::String("sk-test".to_owned()));
    match UserAPIKeyAuth::construct(AuthInput::Dict(fields)) {
        Ok(auth) => auth,
        Err(error) => panic!("the test auth builds: {error}"),
    }
}

fn check<'call>(
    server: &'call MCPServer,
    name: &'call str,
    arguments: &'call ToolArguments,
) -> PreCallCheck<'call> {
    PreCallCheck {
        name,
        arguments,
        server_name: "srv",
        auth: None,
        hooks: None,
        access: &ALLOW_ALL,
        server,
        raw_headers: &EMPTY_HEADERS,
        header_context: &HEADER_CONTEXT,
        logging: None,
        guardrail_context: None,
    }
}

fn hook_check<'call>(
    server: &'call MCPServer,
    name: &'call str,
    arguments: &'call ToolArguments,
    hooks: &'call dyn McpGuardrailHooks,
) -> PreCallCheck<'call> {
    PreCallCheck {
        hooks: Some(hooks),
        ..check(server, name, arguments)
    }
}

fn logging_check<'call>(
    server: &'call MCPServer,
    name: &'call str,
    arguments: &'call ToolArguments,
    hooks: &'call dyn McpGuardrailHooks,
    logging: &'call dyn RequestLogger,
) -> PreCallCheck<'call> {
    PreCallCheck {
        hooks: Some(hooks),
        logging: Some(logging),
        ..check(server, name, arguments)
    }
}

fn assert_denied(error: &PreCheckError, expected: &str) {
    match error.denial() {
        Some(denial) => {
            assert_eq!(denial.status, 403_u16);
            assert_eq!(denial.detail, json!({"error": expected}));
        }
        None => panic!("the call is denied: {error}"),
    }
}

#[tokio::test]
async fn allowlist_admits_listed_tool() {
    let server = mcp_server(json!({"allowed_tools": ["weather"]}));
    let arguments = tool_arguments(json!({}));
    let result = pre_call_check(check(&server, "weather", &arguments)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn allowlist_denies_unlisted_tool() {
    let server = mcp_server(json!({"allowed_tools": ["weather"]}));
    let arguments = tool_arguments(json!({}));
    let error = pre_call_check(check(&server, "time", &arguments))
        .await
        .unwrap_err();
    assert_denied(
        &error,
        "Tool time is not allowed for server srv. Contact proxy admin to allow this tool.",
    );
}

#[tokio::test]
async fn disallowed_denies_listed_tool() {
    let server = mcp_server(json!({"disallowed_tools": ["danger"]}));
    let arguments = tool_arguments(json!({}));
    let error = pre_call_check(check(&server, "danger", &arguments))
        .await
        .unwrap_err();
    assert_denied(
        &error,
        "Tool danger is not allowed for server srv. Contact proxy admin to allow this tool.",
    );
}

#[tokio::test]
async fn disallowed_admits_unlisted_tool() {
    let server = mcp_server(json!({"disallowed_tools": ["danger"]}));
    let arguments = tool_arguments(json!({}));
    let result = pre_call_check(check(&server, "weather", &arguments)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn allowlist_beats_disallowed_tool() {
    let server = mcp_server(json!({"allowed_tools": ["danger"], "disallowed_tools": ["danger"]}));
    let arguments = tool_arguments(json!({}));
    let result = pre_call_check(check(&server, "danger", &arguments)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn empty_allowlist_uses_disallowed() {
    let server = mcp_server(json!({"allowed_tools": [], "disallowed_tools": ["danger"]}));
    let arguments = tool_arguments(json!({}));
    let error = pre_call_check(check(&server, "danger", &arguments))
        .await
        .unwrap_err();
    assert_denied(
        &error,
        "Tool danger is not allowed for server srv. Contact proxy admin to allow this tool.",
    );
}

#[tokio::test]
async fn pinned_denies_unlisted_tool() {
    let server = mcp_server(json!({"pinned_tools": {"p1": {}}}));
    let arguments = tool_arguments(json!({}));
    let error = pre_call_check(check(&server, "p2", &arguments))
        .await
        .unwrap_err();
    assert_denied(
        &error,
        "Tool p2 is not in the pinned tool list for server srv. Contact proxy admin to re-pin this server.",
    );
}

#[tokio::test]
async fn pinned_admits_listed_tool() {
    let server = mcp_server(json!({"pinned_tools": {"p1": {}}}));
    let arguments = tool_arguments(json!({}));
    let result = pre_call_check(check(&server, "p1", &arguments)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn empty_pinned_list_admits_tool() {
    let server = mcp_server(json!({"pinned_tools": {}}));
    let arguments = tool_arguments(json!({}));
    let result = pre_call_check(check(&server, "p1", &arguments)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn key_team_denies_tool() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let access = FakeAccess { answer: Ok(false) };
    let auth = test_auth();
    let mut input = check(&server, "weather", &arguments);
    input.access = &access;
    input.auth = Some(&auth);
    let error = pre_call_check(input).await.unwrap_err();
    assert_denied(
        &error,
        "Tool 'weather' is not allowed for your key/team on server 'srv'. Contact proxy admin for access.",
    );
}

#[tokio::test]
async fn key_team_admits_tool() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let access = FakeAccess { answer: Ok(true) };
    let auth = test_auth();
    let mut input = check(&server, "weather", &arguments);
    input.access = &access;
    input.auth = Some(&auth);
    let result = pre_call_check(input).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn no_auth_skips_key_team_check() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let access = FakeAccess { answer: Ok(false) };
    let mut input = check(&server, "weather", &arguments);
    input.access = &access;
    let result = pre_call_check(input).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn access_read_failure_is_reported() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let access = FakeAccess {
        answer: Err("the grants row is unreadable"),
    };
    let auth = test_auth();
    let mut input = check(&server, "weather", &arguments);
    input.access = &access;
    input.auth = Some(&auth);
    let error = pre_call_check(input).await.unwrap_err();
    assert!(matches!(&error, PreCheckError::Access(_)));
    assert!(error.to_string().contains("could not be read"));
}

#[tokio::test]
async fn param_allowlist_denies_extra() {
    let server = mcp_server(json!({"allowed_params": {"weather": ["city"]}}));
    let arguments = tool_arguments(json!({"city": "paris", "unit": "c"}));
    let error = pre_call_check(check(&server, "weather", &arguments))
        .await
        .unwrap_err();
    assert_denied(
        &error,
        "Parameters ['unit'] are not allowed for tool weather. Allowed parameters: ['city']. Contact proxy admin to allow these parameters.",
    );
}

#[tokio::test]
async fn param_allowlist_admits_listed() {
    let server = mcp_server(json!({"allowed_params": {"weather": ["city"]}}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let result = pre_call_check(check(&server, "weather", &arguments)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn param_allowlist_other_tool_admits() {
    let server = mcp_server(json!({"allowed_params": {"other": ["city"]}}));
    let arguments = tool_arguments(json!({"unit": "c"}));
    let result = pre_call_check(check(&server, "weather", &arguments)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn order_reports_allowlist_first() {
    let server = mcp_server(json!({"allowed_tools": ["only"], "pinned_tools": {"p1": {}}}));
    let arguments = tool_arguments(json!({}));
    let access = FakeAccess { answer: Ok(false) };
    let auth = test_auth();
    let mut input = check(&server, "x", &arguments);
    input.access = &access;
    input.auth = Some(&auth);
    let error = pre_call_check(input).await.unwrap_err();
    assert_denied(
        &error,
        "Tool x is not allowed for server srv. Contact proxy admin to allow this tool.",
    );
}

#[tokio::test]
async fn order_reports_pinned_second() {
    let server = mcp_server(json!({"pinned_tools": {"p1": {}}}));
    let arguments = tool_arguments(json!({}));
    let access = FakeAccess { answer: Ok(false) };
    let auth = test_auth();
    let mut input = check(&server, "x", &arguments);
    input.access = &access;
    input.auth = Some(&auth);
    let error = pre_call_check(input).await.unwrap_err();
    assert_denied(
        &error,
        "Tool x is not in the pinned tool list for server srv. Contact proxy admin to re-pin this server.",
    );
}

#[tokio::test]
async fn order_reports_key_team_third() {
    let server = mcp_server(json!({"allowed_params": {"x": ["city"]}}));
    let arguments = tool_arguments(json!({"unit": "c"}));
    let access = FakeAccess { answer: Ok(false) };
    let auth = test_auth();
    let mut input = check(&server, "x", &arguments);
    input.access = &access;
    input.auth = Some(&auth);
    let error = pre_call_check(input).await.unwrap_err();
    assert_denied(
        &error,
        "Tool 'x' is not allowed for your key/team on server 'srv'. Contact proxy admin for access.",
    );
}

#[tokio::test]
async fn hooks_without_logger_still_check() {
    let server = mcp_server(json!({"disallowed_tools": ["danger"]}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks::default();
    let error = pre_call_check(hook_check(&server, "danger", &arguments, &hooks))
        .await
        .unwrap_err();
    assert_denied(
        &error,
        "Tool danger is not allowed for server srv. Contact proxy admin to allow this tool.",
    );
}

#[test]
fn pre_call_kwargs_carry_python_fields() {
    let server = mcp_server(json!({"alias": "alias-1"}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let auth = test_auth();
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), "Bearer tok".to_owned());
    headers.insert("X-Trace".to_owned(), "t1".to_owned());
    let context = GuardrailContext {
        model: Some("m1".to_owned()),
        metadata: IndexMap::new(),
    };
    let inputs = PreCallHookInputs {
        name: "weather",
        arguments: &arguments,
        server_name: "srv",
        auth: Some(&auth),
        server: &server,
        raw_headers: &headers,
        header_context: &HEADER_CONTEXT,
        guardrail_context: Some(&context),
    };
    let kwargs = pre_call_kwargs(&inputs).unwrap();
    assert_eq!(kwargs.name, "weather");
    assert_eq!(kwargs.arguments, arguments);
    assert_eq!(kwargs.server_name.as_deref(), Some("srv"));
    assert_eq!(
        kwargs.mcp_rate_limit_server_name.as_deref(),
        Some("alias-1")
    );
    assert_eq!(kwargs.guardrail_context.model.as_deref(), Some("m1"));
    assert_eq!(kwargs.user_api_key_user_id.as_deref(), Some("u1"));
    assert_eq!(kwargs.user_api_key_team_id.as_deref(), Some("t1"));
    assert!(kwargs.user_api_key_auth.is_some());
    assert_eq!(
        kwargs.headers.get("x-trace").map(String::as_str),
        Some("t1")
    );
    assert!(!kwargs.headers.contains_key("authorization"));
    let token = kwargs
        .incoming_bearer_token
        .as_ref()
        .map(|token| token.expose_secret().clone());
    assert_eq!(token.as_deref(), Some("tok"));
}

#[rstest]
#[case::alias(json!({"alias": "a", "server_name": "n"}), "a")]
#[case::server_name(json!({"server_name": "n"}), "n")]
#[case::name(json!({}), "srv")]
fn rate_limit_name_prefers_alias(#[case] patch: JsonValue, #[case] expected: &str) {
    let server = mcp_server(patch);
    let arguments = tool_arguments(json!({}));
    let inputs = PreCallHookInputs {
        name: "t",
        arguments: &arguments,
        server_name: "srv",
        auth: None,
        server: &server,
        raw_headers: &EMPTY_HEADERS,
        header_context: &HEADER_CONTEXT,
        guardrail_context: None,
    };
    let kwargs = pre_call_kwargs(&inputs).unwrap();
    assert_eq!(kwargs.mcp_rate_limit_server_name.as_deref(), Some(expected));
}

#[rstest]
#[case::bearer(Some("Bearer tok"), Some("tok"))]
#[case::lowercase(Some("bearer tok"), Some("tok"))]
#[case::empty(Some("Bearer "), Some(""))]
#[case::other_scheme(Some("Basic tok"), None)]
#[case::short(Some("Bear"), None)]
#[case::absent(None, None)]
fn bearer_token_parsing(#[case] header: Option<&str>, #[case] expected: Option<&str>) {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let mut headers = BTreeMap::new();
    if let Some(value) = header {
        headers.insert("authorization".to_owned(), value.to_owned());
    }
    let inputs = PreCallHookInputs {
        name: "t",
        arguments: &arguments,
        server_name: "srv",
        auth: None,
        server: &server,
        raw_headers: &headers,
        header_context: &HEADER_CONTEXT,
        guardrail_context: None,
    };
    let kwargs = pre_call_kwargs(&inputs).unwrap();
    let token = kwargs
        .incoming_bearer_token
        .as_ref()
        .map(|token| token.expose_secret().clone());
    assert_eq!(token.as_deref(), expected);
}

#[tokio::test]
async fn hook_reports_changed_arguments() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks {
        arguments: Some(tool_arguments(json!({"city": "lyon"}))),
        ..FakeHooks::default()
    };
    let result = pre_call_check(hook_check(&server, "weather", &arguments, &hooks))
        .await
        .unwrap();
    assert_eq!(
        result.arguments,
        Some(tool_arguments(json!({"city": "lyon"})))
    );
    assert_eq!(result.extra_headers, None);
}

#[tokio::test]
async fn hook_omits_unchanged_arguments() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks {
        arguments: Some(tool_arguments(json!({"city": "paris"}))),
        ..FakeHooks::default()
    };
    let result = pre_call_check(hook_check(&server, "weather", &arguments, &hooks))
        .await
        .unwrap();
    assert_eq!(result.arguments, None);
}

#[tokio::test]
async fn hook_reports_extra_headers() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks {
        headers: Some(BTreeMap::from([("x-injected".to_owned(), "1".to_owned())])),
        ..FakeHooks::default()
    };
    let result = pre_call_check(hook_check(&server, "weather", &arguments, &hooks))
        .await
        .unwrap();
    assert_eq!(
        result.extra_headers,
        Some(BTreeMap::from([("x-injected".to_owned(), "1".to_owned())]))
    );
}

#[tokio::test]
async fn hook_omits_empty_extra_headers() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks {
        headers: Some(BTreeMap::new()),
        ..FakeHooks::default()
    };
    let result = pre_call_check(hook_check(&server, "weather", &arguments, &hooks))
        .await
        .unwrap();
    assert_eq!(result.extra_headers, None);
}

#[tokio::test]
async fn hook_data_carries_the_synthetic_request() {
    let server = mcp_server(json!({"alias": "srv-alias"}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks::default();
    pre_call_check(hook_check(&server, "weather", &arguments, &hooks))
        .await
        .unwrap();
    let seen = hooks
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap();
    assert_eq!(seen["mcp_tool_name"], "weather");
    assert_eq!(seen["mcp_server_name"], "srv-alias");
    assert_eq!(
        seen["messages"][0]["content"],
        "Tool: weather\nArguments: {\"city\":\"paris\"}"
    );
    assert_eq!(seen["litellm_logging_obj"], JsonValue::Null);
    assert_eq!(seen.get("mcp_tool_description"), None);
}

#[tokio::test]
async fn malformed_hook_arguments_are_rejected() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks {
        raw: Some(("modified_arguments", json!("not-an-object"))),
        ..FakeHooks::default()
    };
    let error = pre_call_check(hook_check(&server, "weather", &arguments, &hooks))
        .await
        .unwrap_err();
    assert!(matches!(&error, PreCheckError::HookData(_)));
}

#[tokio::test]
async fn guardrail_block_propagates() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let failure = ProxyHookError::GuardrailRaised {
        message: "boom".to_owned(),
        guardrail_name: Some("g".to_owned()),
        status: 400_u16,
        blocked_content: true,
    };
    let hooks = FakeHooks {
        failure: Some(failure.clone()),
        ..FakeHooks::default()
    };
    let error = pre_call_check(hook_check(&server, "weather", &arguments, &hooks))
        .await
        .unwrap_err();
    let PreCheckError::Hooks(raised) = error else {
        panic!("the block propagates as a hook error");
    };
    assert_eq!(raised, failure);
}

#[tokio::test]
async fn guardrail_block_records_evals() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks {
        records: Some(json!({
            "standard_logging_guardrail_information": [{"guardrail_name": "blocked"}],
        })),
        failure: Some(ProxyHookError::GuardrailRaised {
            message: "boom".to_owned(),
            guardrail_name: None,
            status: 400_u16,
            blocked_content: true,
        }),
        ..FakeHooks::default()
    };
    let logging = GuardrailLogWriter::new(GuardrailLogTarget {
        litellm_params: Some(BTreeMap::new()),
        model_call_params: None,
    });
    pre_call_check(logging_check(
        &server, "weather", &arguments, &hooks, &logging,
    ))
    .await
    .unwrap_err();
    let params = serde_json::to_value(logging.snapshot().litellm_params).unwrap();
    assert_eq!(
        params["metadata"]["standard_logging_guardrail_information"][0]["guardrail_name"],
        "blocked"
    );
}

#[tokio::test]
async fn record_failure_warns() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks::default();
    let logging = FakeLogger {
        fail_sync: true,
        ..FakeLogger::default()
    };
    pre_call_check(logging_check(
        &server, "weather", &arguments, &hooks, &logging,
    ))
    .await
    .unwrap();
    drop(guard);
    let text = read_to_string(log.path()).unwrap();
    assert!(text.contains("Failed to record MCP guardrail evaluation for logging"));
}

#[tokio::test]
async fn logger_read_failure_is_reported() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks::default();
    let logging = FakeLogger {
        fail_data: true,
        ..FakeLogger::default()
    };
    let error = pre_call_check(logging_check(
        &server, "weather", &arguments, &hooks, &logging,
    ))
    .await
    .unwrap_err();
    assert!(matches!(&error, PreCheckError::Record(_)));
}

#[tokio::test]
async fn hook_receives_the_caller_auth() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks::default();
    let auth = test_auth();
    let mut input = hook_check(&server, "weather", &arguments, &hooks);
    input.auth = Some(&auth);
    pre_call_check(input).await.unwrap();
    let present = hooks
        .key_present
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(present, Some(true));
}

#[tokio::test]
async fn during_hook_task_records_to_logger() {
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks {
        records: Some(json!({
            "standard_logging_guardrail_information": [{"guardrail_name": "during"}],
        })),
        ..FakeHooks::default()
    };
    let hooks = Arc::new(hooks);
    let logging = Arc::new(FakeLogger::default());
    let hook_trait: Arc<dyn McpGuardrailHooks> = Arc::clone(&hooks);
    let logger: Arc<dyn RequestLogger> = Arc::clone(&logging);
    let tracker = TaskTracker::new();
    let handle = spawn_during_hook_task(
        DuringHookCall {
            name: "weather",
            arguments: &arguments,
            server_name: "srv",
            auth: None,
            hooks: hook_trait,
            logging: Some(logger),
            guardrail_context: None,
        },
        &tracker,
    )
    .unwrap();
    handle.await.unwrap().unwrap();
    let received = logging
        .received
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap();
    assert_eq!(
        received["metadata"]["standard_logging_guardrail_information"][0]["guardrail_name"],
        "during"
    );
    let calls = *hooks
        .during_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(calls, 1_usize);
}

#[tokio::test]
async fn live_hooks_run_the_pre_call_hook() {
    let harness = testing::proxy_logging().unwrap();
    let hooks = ProxyLoggingHooks {
        logging: Arc::clone(&harness.logging),
        policies: Arc::new(Mutex::new(PolicyRegistry::default())),
        premium_user: false,
    };
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let result = pre_call_check(hook_check(&server, "weather", &arguments, &hooks))
        .await
        .unwrap();
    assert_eq!(result, PreCallHookResult::default());
    assert_eq!(harness.hooks.calls().pre_calls, 1_usize);
}

#[tokio::test]
async fn live_hooks_run_the_during_hook() {
    let harness = testing::proxy_logging().unwrap();
    let hooks: Arc<dyn McpGuardrailHooks> = Arc::new(ProxyLoggingHooks {
        logging: Arc::clone(&harness.logging),
        policies: Arc::new(Mutex::new(PolicyRegistry::default())),
        premium_user: false,
    });
    let arguments = tool_arguments(json!({"city": "paris"}));
    let tracker = TaskTracker::new();
    let handle = spawn_during_hook_task(
        DuringHookCall {
            name: "weather",
            arguments: &arguments,
            server_name: "srv",
            auth: None,
            hooks,
            logging: None,
            guardrail_context: None,
        },
        &tracker,
    )
    .unwrap();
    handle.await.unwrap().unwrap();
    assert_eq!(harness.hooks.calls().during, vec![CallType::CallMcpTool]);
}
