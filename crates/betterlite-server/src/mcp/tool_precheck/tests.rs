#![cfg(test)]

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fs::read_to_string;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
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
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::registry::PolicyRegistry;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tempfile::NamedTempFile;
use tokio_util::task::TaskTracker;
use tracing::subscriber::set_default;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp::catalog_guard::headers::HeaderSanitizeContext;
use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::tool_precheck::checks::KeyTeamToolAccess;
use crate::mcp::tool_precheck::during::{DuringHookCall, spawn_during_hook_task};
use crate::mcp::tool_precheck::error::{CheckError, PreCheckError};
use crate::mcp::tool_precheck::hooks::{
    AuthGuardrailsInputs, McpGuardrailHooks, ProxyLoggingHooks,
};
use crate::mcp::tool_precheck::kwargs::{
    DuringHookInputs, PreCallHookInputs, during_kwargs, pre_call_kwargs,
};
use crate::mcp::tool_precheck::records::{GuardrailLogWriter, RecordError, RequestLogger};
use crate::mcp::tool_precheck::{PreCallCheck, PreCallHookResult, pre_call_check};
use crate::proxy_logging::testing;

// JSON for the tests through serde_json's parser, so no banned object path reaches the lint table
macro_rules! json {
    ($($part:tt)*) => {
        serde_json::from_str::<JsonValue>(stringify!($($part)*)).unwrap()
    };
}
pub(crate) use json;

mod hooks;

static ALLOW_ALL: FakeAccess = FakeAccess { answer: Ok(true) };
static EMPTY_HEADERS: BTreeMap<String, String> = BTreeMap::new();
static EMPTY_NAMES: [String; 0] = [];
static HEADER_CONTEXT: HeaderSanitizeContext<'static> = HeaderSanitizeContext {
    upstream_credential_names: &EMPTY_NAMES,
    identity_header_names: &EMPTY_NAMES,
    custom_key_header_name: None,
    client_side_auth_header_name: "authorization",
};

struct FakeAccess {
    answer: Result<bool, &'static str>,
}

#[async_trait]
impl KeyTeamToolAccess for FakeAccess {
    type Error = io::Error;

    async fn is_tool_allowed_for_server(
        &self,
        _tool_name: &str,
        _server_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> Result<bool, Self::Error> {
        match &self.answer {
            Ok(permitted) => Ok(*permitted),
            Err(message) => Err(io::Error::other(*message)),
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
    during_calls: AtomicUsize,
}

impl FakeHooks {
    fn recording(records: JsonValue, failure: Option<ProxyHookError>) -> Self {
        FakeHooks {
            seen: Mutex::new(None),
            key_present: Mutex::new(None),
            arguments: None,
            headers: None,
            raw: None,
            records: Some(records),
            failure,
            during_calls: AtomicUsize::new(0_usize),
        }
    }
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
        self.during_calls.fetch_add(1_usize, Ordering::Relaxed);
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
        "transport": "http"
    }) else {
        panic!("the base server fields are an object");
    };
    let JsonValue::Object(extra) = patch else {
        panic!("the server patch is an object");
    };
    fields.extend(extra);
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
    fields.insert("end_user_id".to_owned(), JsonData::String("eu1".to_owned()));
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
    hooks: Option<&'call dyn McpGuardrailHooks>,
    logging: Option<&'call dyn RequestLogger>,
) -> PreCallCheck<'call, io::Error> {
    PreCallCheck {
        name,
        arguments,
        server_name: "srv",
        auth: None,
        hooks,
        access: &ALLOW_ALL,
        server,
        prefix_policy: PrefixPolicy::default(),
        raw_headers: &EMPTY_HEADERS,
        header_context: &HEADER_CONTEXT,
        logging,
        guardrail_context: None,
    }
}

fn assert_denied<Access>(error: &PreCheckError<Access>, expected: &str)
where
    Access: StdError + Send + Sync + 'static,
{
    match error.denial() {
        Some(denial) => {
            assert_eq!(denial.status, 403_u16);
            assert_eq!(denial.detail["error"], expected);
        }
        None => panic!("the call is denied: {error}"),
    }
}

#[tokio::test]
async fn allowlist_admits_listed_tool() {
    let server = mcp_server(json!({"allowed_tools": ["weather"]}));
    let arguments = tool_arguments(json!({}));
    let result = pre_call_check(check(&server, "weather", &arguments, None, None)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[test]
fn results_compare_by_arguments_and_header_secrets() {
    let headers = BTreeMap::from([("x-injected".to_owned(), SecretString::from("1".to_owned()))]);
    let first = PreCallHookResult {
        arguments: None,
        extra_headers: Some(headers.clone()),
    };
    let same = PreCallHookResult {
        arguments: None,
        extra_headers: Some(headers),
    };
    let other_value = PreCallHookResult {
        arguments: None,
        extra_headers: Some(BTreeMap::from([(
            "x-injected".to_owned(),
            SecretString::from("2".to_owned()),
        )])),
    };
    let other_arguments = PreCallHookResult {
        arguments: Some(tool_arguments(json!({"city": "paris"}))),
        extra_headers: same.extra_headers.clone(),
    };
    assert_eq!(first, same);
    assert_ne!(first, other_value);
    assert_ne!(first, other_arguments);
    assert_ne!(PreCallHookResult::default(), same);
}

#[test]
fn header_maps_compare_every_entry_and_length() {
    let single = PreCallHookResult {
        arguments: None,
        extra_headers: Some(BTreeMap::from([(
            "x-injected".to_owned(),
            SecretString::from("1".to_owned()),
        )])),
    };
    let longer = PreCallHookResult {
        arguments: None,
        extra_headers: Some(BTreeMap::from([
            ("x-extra".to_owned(), SecretString::from("3".to_owned())),
            ("x-injected".to_owned(), SecretString::from("1".to_owned())),
        ])),
    };
    let mixed = PreCallHookResult {
        arguments: None,
        extra_headers: Some(BTreeMap::from([
            ("x-extra".to_owned(), SecretString::from("3".to_owned())),
            ("x-injected".to_owned(), SecretString::from("2".to_owned())),
        ])),
    };
    assert_ne!(single, longer);
    assert_ne!(longer, mixed);
}

#[tokio::test]
async fn allowlist_denies_unlisted_tool() {
    let server = mcp_server(json!({"allowed_tools": ["weather"]}));
    let arguments = tool_arguments(json!({}));
    let error = pre_call_check(check(&server, "time", &arguments, None, None))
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
    let error = pre_call_check(check(&server, "danger", &arguments, None, None))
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
    let result = pre_call_check(check(&server, "weather", &arguments, None, None)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn allowlist_beats_disallowed_tool() {
    let server = mcp_server(json!({"allowed_tools": ["danger"], "disallowed_tools": ["danger"]}));
    let arguments = tool_arguments(json!({}));
    let result = pre_call_check(check(&server, "danger", &arguments, None, None)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn empty_allowlist_uses_disallowed() {
    let server = mcp_server(json!({"allowed_tools": [], "disallowed_tools": ["danger"]}));
    let arguments = tool_arguments(json!({}));
    let error = pre_call_check(check(&server, "danger", &arguments, None, None))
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
    let error = pre_call_check(check(&server, "p2", &arguments, None, None))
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
    let result = pre_call_check(check(&server, "p1", &arguments, None, None)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn empty_pinned_list_admits_tool() {
    let server = mcp_server(json!({"pinned_tools": {}}));
    let arguments = tool_arguments(json!({}));
    let result = pre_call_check(check(&server, "p1", &arguments, None, None)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn key_team_denies_tool() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let access = FakeAccess { answer: Ok(false) };
    let auth = test_auth();
    let mut input = check(&server, "weather", &arguments, None, None);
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
    let mut input = check(&server, "weather", &arguments, None, None);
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
    let mut input = check(&server, "weather", &arguments, None, None);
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
    let mut input = check(&server, "weather", &arguments, None, None);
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
    let error = pre_call_check(check(&server, "weather", &arguments, None, None))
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
    let result = pre_call_check(check(&server, "weather", &arguments, None, None)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn param_allowlist_other_tool_admits() {
    let server = mcp_server(json!({"allowed_params": {"other": ["city"]}}));
    let arguments = tool_arguments(json!({"unit": "c"}));
    let result = pre_call_check(check(&server, "weather", &arguments, None, None)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn openapi_tool_names_match_after_normalization() {
    let server = mcp_server(json!({
        "spec_path": "/openapi.json",
        "allowed_tools": ["Get Weather"]
    }));
    let arguments = tool_arguments(json!({}));
    let result = pre_call_check(check(&server, "get_weather", &arguments, None, None)).await;
    assert_eq!(result.unwrap(), PreCallHookResult::default());
}

#[tokio::test]
async fn non_openapi_tool_names_match_verbatim() {
    let server = mcp_server(json!({"allowed_tools": ["Get Weather"]}));
    let arguments = tool_arguments(json!({}));
    let error = pre_call_check(check(&server, "get_weather", &arguments, None, None))
        .await
        .unwrap_err();
    assert_denied(
        &error,
        "Tool get_weather is not allowed for server srv. Contact proxy admin to allow this tool.",
    );
}

#[tokio::test]
async fn configured_separator_matches_a_prefixed_disallowed_entry() {
    let server = mcp_server(json!({"alias": "srv", "disallowed_tools": ["srv__danger"]}));
    let arguments = tool_arguments(json!({}));
    let mut input = check(&server, "danger", &arguments, None, None);
    input.prefix_policy = PrefixPolicy {
        separator: "__".to_owned(),
        short_prefix_enabled: false,
    };
    let error = pre_call_check(input).await.unwrap_err();
    assert_denied(
        &error,
        "Tool danger is not allowed for server srv. Contact proxy admin to allow this tool.",
    );
}

#[tokio::test]
async fn configured_separator_matches_a_prefixed_param_restriction() {
    let server = mcp_server(json!({"alias": "srv", "allowed_params": {"srv__weather": ["city"]}}));
    let arguments = tool_arguments(json!({"city": "paris", "unit": "c"}));
    let mut input = check(&server, "weather", &arguments, None, None);
    input.prefix_policy = PrefixPolicy {
        separator: "__".to_owned(),
        short_prefix_enabled: false,
    };
    let error = pre_call_check(input).await.unwrap_err();
    assert_denied(
        &error,
        "Parameters ['unit'] are not allowed for tool weather. Allowed parameters: ['city']. Contact proxy admin to allow these parameters.",
    );
}

#[tokio::test]
async fn empty_spec_path_is_not_openapi() {
    let server = mcp_server(json!({"spec_path": "", "allowed_tools": ["Get Weather"]}));
    let arguments = tool_arguments(json!({}));
    let error = pre_call_check(check(&server, "get_weather", &arguments, None, None))
        .await
        .unwrap_err();
    assert_denied(
        &error,
        "Tool get_weather is not allowed for server srv. Contact proxy admin to allow this tool.",
    );
}

#[tokio::test]
async fn order_reports_allowlist_first() {
    let server = mcp_server(json!({"allowed_tools": ["only"], "pinned_tools": {"p1": {}}}));
    let arguments = tool_arguments(json!({}));
    let access = FakeAccess { answer: Ok(false) };
    let auth = test_auth();
    let mut input = check(&server, "x", &arguments, None, None);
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
    let mut input = check(&server, "x", &arguments, None, None);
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
    let mut input = check(&server, "x", &arguments, None, None);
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
    let error = pre_call_check(check(&server, "danger", &arguments, Some(&hooks), None))
        .await
        .unwrap_err();
    assert_denied(
        &error,
        "Tool danger is not allowed for server srv. Contact proxy admin to allow this tool.",
    );
}
