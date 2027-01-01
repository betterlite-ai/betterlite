#![cfg(test)]

mod support;

use std::borrow::Borrow as _;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog as _;
use betterlite_core::api::managed_store_access::error::UNABLE_TO_VALIDATE_DETAIL;
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::request::Parts;
use rstest::rstest;

use self::support::{
    BLOCKED_DETAIL, TWO_MODELS, TestGuardrail, cli_server_state, config_router, data,
    install_guardrail, key, parts, server_state,
};
use super::adapters::{ManagedStores, StreamOptions};
use super::key::StepKey;
use super::pre_call_step;
use super::router_view::RouterRows;
use crate::api::vector_search_routes::registry::{RegistryError, Stores};
use crate::app::inference::router_calls::text_executors::{COMPLETION, EMBEDDING};
use crate::app::inference::router_routing::single::direct_timeout;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call::ports::{StreamOptionsCheck as _, VectorStoreAccess as _};
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::state::ServerState;
use crate::state::shared::SharedCli;

const ALIAS_KEY: &str =
    r#"{"api_key":"key-1","router_settings":{"model_group_alias":{"alias":"second"}}}"#;
const ALIAS_BODY: &str = r#"{"model":"alias","messages":[{"role":"user","content":"hello"}]}"#;
const GROUPED_SECOND: &str = "model_list:\n  - {model_name: second, litellm_params: {model: openai/up-second, api_base: 'http://127.0.0.1:9/v1', api_key: deployment-key}, model_info: {id: dep-2, access_groups: [beta]}}\n";
const CLIENT_BODY: &str =
    r#"{"model":"client-model","messages":[{"role":"user","content":"hello"}]}"#;
const PLAIN_KEY: &str = r#"{"api_key":"key-1"}"#;
const FIRST_BODY: &str = r#"{"model":"first","messages":[{"role":"user","content":"hello"}]}"#;

async fn run(
    state: &Arc<ServerState>,
    caller: &UserAPIKeyAuth,
    body: &str,
) -> Result<PreCallOutput, PreCallError> {
    let request = parts();
    pre_call_step(state)
        .pre_call(PreCallInput {
            data: data(body),
            request: &request,
            key: caller,
            route_type: RouteType::Completion,
            version: None,
            model: None,
            skip_guardrails: false,
        })
        .await
}

async fn alias_call(
    step: &Arc<dyn PreCall<UserAPIKeyAuth>>,
    request: &Parts,
    caller: &UserAPIKeyAuth,
) -> Result<PreCallOutput, PreCallError> {
    step.pre_call(PreCallInput {
        data: data(ALIAS_BODY),
        request,
        key: caller,
        route_type: RouteType::Completion,
        version: None,
        model: None,
        skip_guardrails: false,
    })
    .await
}

// PreCallOutput has no Debug, so a refusal is read with a pattern instead of expect_err
async fn refused(state: &Arc<ServerState>, caller: &UserAPIKeyAuth, body: &str) -> PreCallError {
    let Err(error) = run(state, caller, body).await else {
        panic!("the pre-call step refuses the request");
    };
    error
}

fn model(data: &JsonMap) -> Option<&str> {
    data.get("model").and_then(JsonValue::as_str)
}

fn cli_model(overrides: CliOverrides) -> SharedCli {
    SharedCli {
        user_model: Some("gpt-cli".to_owned()),
        cli_overrides: overrides,
    }
}

#[tokio::test]
async fn cli_model_replaces_the_body_model() {
    let state = cli_server_state("model_list: []\n", cli_model(CliOverrides::default()));
    let output = run(&state, &key(PLAIN_KEY), CLIENT_BODY)
        .await
        .expect("a key with every model may call the CLI model");
    assert_eq!(model(&output.data), Some("gpt-cli"));
}

#[tokio::test]
async fn cli_model_overrides_are_written_into_the_body() {
    let overrides = CliOverrides {
        temperature: Some(0.5_f64),
        request_timeout: Some(30.0_f64),
        max_tokens: Some(64),
        api_base: Some("http://cli.example/v1".to_owned()),
        headers: None,
    };
    let state = cli_server_state("model_list: []\n", cli_model(overrides));
    let output = run(&state, &key(PLAIN_KEY), CLIENT_BODY)
        .await
        .expect("the overrides pass the step");
    let number = |name: &str| output.data.get(name).and_then(JsonValue::as_f64);
    assert_eq!(number("temperature"), Some(0.5_f64));
    assert_eq!(number("request_timeout"), Some(30.0_f64));
    assert_eq!(number("max_tokens"), Some(64.0_f64));
    let base = output.data.get("api_base").and_then(JsonValue::as_str);
    assert_eq!(base, Some("http://cli.example/v1"));
}

#[tokio::test]
async fn cli_model_loses_to_the_general_completion_model() {
    let config = "general_settings:\n  completion_model: gpt-general\nmodel_list: []\n";
    let state = cli_server_state(config, cli_model(CliOverrides::default()));
    let output = run(&state, &key(PLAIN_KEY), CLIENT_BODY)
        .await
        .expect("the completion model passes the step");
    assert_eq!(model(&output.data), Some("gpt-general"));
}

#[tokio::test]
async fn key_alias_target_is_written() {
    let state = server_state(TWO_MODELS);
    let output = run(&state, &key(ALIAS_KEY), ALIAS_BODY)
        .await
        .expect("a key with every model may call the alias target");
    assert_eq!(model(&output.data), Some("second"));
}

#[tokio::test]
async fn empty_model_list_rewrites() {
    let state = server_state("model_list: []\n");
    let output = run(&state, &key(ALIAS_KEY), ALIAS_BODY)
        .await
        .expect("the router port exists for a config with no deployments");
    assert_eq!(model(&output.data), Some("second"));
}

#[tokio::test]
async fn denied_alias_keeps_the_model() {
    let state = server_state(TWO_MODELS);
    let caller = key(
        r#"{"api_key":"key-1","models":["first"],"router_settings":{"model_group_alias":{"alias":"second"}}}"#,
    );
    let denied = refused(&state, &caller, ALIAS_BODY).await;
    let PreCallFailure::Proxy(exception) = &denied.failure else {
        panic!("the denial is a proxy exception: {denied:?}");
    };
    assert_eq!(exception.code, "403");
    assert_eq!(model(&denied.data), Some("alias"));
}

// the live case serves the grouped deployment only from shared.router, as the DB sync installs it
#[rstest]
#[case::config(false)]
#[case::live_router(true)]
#[tokio::test]
async fn access_group_alias_allowed(#[case] live: bool) {
    let state = server_state(if live { TWO_MODELS } else { GROUPED_SECOND });
    if live {
        let installed = state
            .shared
            .router
            .install_from_config(
                &server_state(GROUPED_SECOND).config,
                false,
                RouterConstruction::default(),
            )
            .expect("the live router installs");
        assert!(installed, "the grouped router replaces the empty handle");
    }
    let caller = key(
        r#"{"api_key":"key-1","models":["beta"],"router_settings":{"model_group_alias":{"alias":"second"}}}"#,
    );
    let output = run(&state, &caller, ALIAS_BODY)
        .await
        .expect("the key's access group holds the alias target");
    assert_eq!(model(&output.data), Some("second"));
}

#[tokio::test]
async fn step_reads_a_router_installed_after_it_was_built() {
    let state = server_state(TWO_MODELS);
    let step = pre_call_step(&state);
    let caller = key(
        r#"{"api_key":"key-1","models":["beta"],"router_settings":{"model_group_alias":{"alias":"second"}}}"#,
    );
    let request = parts();
    let Err(denied) = alias_call(&step, &request, &caller).await else {
        panic!("the alias target is outside the key's models");
    };
    let PreCallFailure::Proxy(exception) = &denied.failure else {
        panic!("the denial is a proxy exception: {denied:?}");
    };
    assert_eq!(exception.code, "403");
    assert_eq!(model(&denied.data), Some("alias"));
    let installed = state
        .shared
        .router
        .install_from_config(
            &server_state(GROUPED_SECOND).config,
            false,
            RouterConstruction::default(),
        )
        .expect("the live router installs");
    assert!(installed, "the grouped router replaces the empty handle");
    let second = alias_call(&step, &request, &caller)
        .await
        .expect("the key's access group holds the alias target");
    assert_eq!(model(&second.data), Some("second"));
}

#[rstest]
#[case::router(
    "router_settings:\n  fallbacks: [{first: [second]}]\n",
    r#"{"api_key":"key-1"}"#
)]
#[case::key_settings(
    "",
    r#"{"api_key":"key-1","router_settings":{"fallbacks":[{"first":["second"]}]}}"#
)]
#[case::generic_entry("", r#"{"router_settings":{"fallbacks":[{"*":["second"]}]}}"#)]
#[case::group_before_generic(
    "",
    r#"{"router_settings":{"fallbacks":[{"*":["first"]},{"first":["second"]}]}}"#
)]
#[case::parameter_target(
    "",
    r#"{"router_settings":{"fallbacks":[{"first":[{"model":"second"}]}]}}"#
)]
#[tokio::test]
async fn limited_model_falls_back(#[case] setting: &str, #[case] wire: &str) {
    let state = server_state(&format!("{TWO_MODELS}{setting}"));
    install_guardrail(&state, TestGuardrail::LimitModel("first"));
    let output = run(&state, &key(wire), FIRST_BODY)
        .await
        .expect("the configured fallback group is admitted");
    assert_eq!(model(&output.data), Some("second"));
}

#[tokio::test]
async fn limit_without_fallbacks_fails() {
    let state = server_state(TWO_MODELS);
    install_guardrail(&state, TestGuardrail::LimitModel("first"));
    let limited = refused(&state, &key(r#"{"api_key":"key-1"}"#), FIRST_BODY).await;
    assert!(
        matches!(limited.failure, PreCallFailure::RateLimited(_)),
        "the local limit stays a rate limit: {limited:?}"
    );
}

#[tokio::test]
async fn guardrail_blocks_the_request() {
    let state = server_state(TWO_MODELS);
    install_guardrail(&state, TestGuardrail::Block);
    let blocked = refused(&state, &key(r#"{"api_key":"key-1"}"#), FIRST_BODY).await;
    assert_eq!(
        blocked.failure,
        PreCallFailure::Http {
            status: 400_u16,
            detail: JsonValue::String(BLOCKED_DETAIL.to_owned()),
        }
    );
}

#[rstest]
#[case::config_alias(r#"{"api_key":"key-1"}"#, "first")]
#[case::key_alias_after(r#"{"api_key":"key-1","aliases":{"first":"second"}}"#, "second")]
#[tokio::test]
async fn config_and_key_aliases_apply(#[case] wire: &str, #[case] expected: &str) {
    let yaml = format!("{TWO_MODELS}litellm_settings:\n  model_alias_map: {{short: first}}\n");
    let state = server_state(&yaml);
    let body = r#"{"model":"short","messages":[{"role":"user","content":"hello"}]}"#;
    let output = run(&state, &key(wire), body)
        .await
        .expect("an aliased request passes");
    assert_eq!(model(&output.data), Some(expected));
}

#[rstest]
#[case::unset("", Some(r#"{"include_usage":true}"#))]
#[case::forced(
    "general_settings:\n  always_include_stream_usage: true\n",
    Some(r#"{"include_usage":true}"#)
)]
#[case::disabled("general_settings:\n  always_include_stream_usage: false\n", None)]
#[tokio::test]
async fn stream_usage_follows_config(#[case] setting: &str, #[case] expected: Option<&str>) {
    let state = server_state(&format!("{TWO_MODELS}{setting}"));
    let body = r#"{"model":"first","stream":true,"messages":[{"role":"user","content":"hello"}]}"#;
    let output = run(&state, &key(r#"{"api_key":"key-1"}"#), body)
        .await
        .expect("a streaming request passes");
    let wanted = expected.map(|wire| JsonValue::Object(data(wire)));
    assert_eq!(output.data.get("stream_options"), wanted.as_ref());
}

#[test]
fn stream_check_needs_router() {
    let state = server_state(TWO_MODELS);
    let configured = StreamOptions {
        router: Some(config_router(&state)),
    };
    assert!(configured.supports("openai/up-first"));
    assert!(configured.supports("github_copilot/gpt-4o"));
    assert!(configured.supports("chatgpt/gpt-5"));
    let empty = StreamOptions { router: None };
    assert!(!empty.supports("openai/up-first"));
}

#[test]
fn stream_options_check_reads_chat_params() {
    let state = server_state(TWO_MODELS);
    let check = StreamOptions {
        router: Some(config_router(&state)),
    };
    assert!(check.supports("azure/gpt-4o"));
    assert!(!check.supports("anthropic/claude-sonnet-4-5"));
}

#[test]
fn step_key_reads_the_key() {
    let auth = key(
        r#"{"api_key":"key-1","team_id":"t1","aliases":{"short":"first"},"router_settings":{"num_retries":2}}"#,
    );
    let step = StepKey::from(&auth);
    assert_eq!(step.team_id(), Some("t1"));
    assert_eq!(step.key_aliases(), Some(&data(r#"{"short":"first"}"#)));
    assert_eq!(
        step.key_router_settings(),
        Some(&JsonValue::Object(data(r#"{"num_retries":2}"#)))
    );
    let held: &UserAPIKeyAuth = step.borrow();
    assert_eq!(
        serde_json::to_value(held).expect("the held key serializes"),
        serde_json::to_value(&auth).expect("the key serializes")
    );
}

#[tokio::test]
async fn intake_writes_key_metadata() {
    let state = server_state(TWO_MODELS);
    let caller = key(
        r#"{"api_key":"key-1","user_id":"u1","spend":5,"team_budget_snapshot":{"user_api_key_team_budget_reset_at":null,"user_api_key_team_table_max_budget":1.5}}"#,
    );
    let output = run(&state, &caller, FIRST_BODY)
        .await
        .expect("the request passes");
    let request = output
        .data
        .get("proxy_server_request")
        .and_then(JsonValue::as_object)
        .expect("the intake records the request");
    let url = request.get("url").and_then(JsonValue::as_str);
    assert!(
        url.is_some_and(|text| text.ends_with("/v1/chat/completions")),
        "the request URL comes from the HTTP request: {url:?}"
    );
    let metadata = output
        .data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("the intake writes the key metadata");
    let number = |name: &str| metadata.get(name).and_then(JsonValue::as_f64);
    assert_eq!(
        metadata
            .get("user_api_key_user_id")
            .and_then(JsonValue::as_str),
        Some("u1")
    );
    assert_eq!(number("user_api_key_spend"), Some(5.0_f64));
    assert_eq!(number("user_api_key_team_table_max_budget"), Some(1.5_f64));
}

#[tokio::test]
async fn unvalidated_stores_are_500() {
    let stores = ManagedStores {
        stores: Err(RegistryError::Access),
    };
    let caller = StepKey::from(&key(r#"{"api_key":"key-1"}"#));
    let refused = stores
        .assert_access("vs_1", &caller)
        .await
        .expect_err("no access check can run");
    assert_eq!(
        refused,
        PreCallFailure::Http {
            status: 500_u16,
            detail: JsonValue::String(UNABLE_TO_VALIDATE_DETAIL.to_owned()),
        }
    );
}

#[tokio::test]
async fn unknown_vector_store_passes() {
    let state = server_state(TWO_MODELS);
    let stores = ManagedStores {
        stores: Stores::new(&state, None),
    };
    let caller = StepKey::from(&key(r#"{"api_key":"key-1"}"#));
    stores
        .assert_access("vs_unknown", &caller)
        .await
        .expect("a store the registry does not manage passes");
}

#[test]
fn router_rows_read_the_router() {
    let state = server_state(GROUPED_SECOND);
    let rows = RouterRows {
        router: Some(config_router(&state)),
    };
    let second = vec![String::from("second")];
    assert_eq!(rows.model_names(None).expect("the names list"), second);
    let groups = rows.model_access_groups().expect("the access groups");
    assert_eq!(groups.get("beta"), Some(&second));
    let listed = rows.deployments().expect("the model list");
    let names: Vec<&str> = listed.iter().map(|row| row.model_name.as_str()).collect();
    assert_eq!(names, ["second"]);
    let info = rows
        .resolved_model_info("dep-2")
        .expect("the model info lookup")
        .expect("dep-2 is served");
    assert!(
        info.contains_key("access_groups"),
        "the model info as configured: {info:?}"
    );
    let credentials = rows.credentials_with_provider("dep-2", None);
    assert_eq!(
        credentials.expect("the alias check reads no credentials"),
        None
    );
    let empty = RouterRows { router: None };
    assert!(empty.deployments().expect("an empty model list").is_empty());
    assert_eq!(empty.resolved_model_info("dep-2").expect("no router"), None);
}

#[rstest]
#[case::completion_takes_request_timeout(
    COMPLETION,
    r#"{"request_timeout":1.5}"#,
    None,
    Some("1.5")
)]
#[case::completion_keeps_its_timeout(
    COMPLETION,
    r#"{"timeout":2,"request_timeout":1.5}"#,
    None,
    Some("2")
)]
#[case::completion_reads_the_global(
    COMPLETION,
    r#"{"timeout":null,"request_timeout":null}"#,
    Some(30.0_f64),
    Some("30.0")
)]
#[case::completion_falls_back_to_600(COMPLETION, "{}", None, Some("600.0"))]
#[case::chat_reads_the_global("acompletion", "{}", Some(1.0_f64), Some("1.0"))]
#[case::chat_falls_back_to_600("acompletion", "{}", None, Some("600.0"))]
#[case::embedding_defaults_to_600(
    EMBEDDING,
    r#"{"request_timeout":1.5}"#,
    Some(30.0_f64),
    Some("600.0")
)]
#[case::embedding_keeps_its_timeout(EMBEDDING, r#"{"timeout":2}"#, None, Some("2"))]
#[case::other_routes_keep_theirs("aimage_generation", "{}", None, None)]
fn cli_model_direct_calls_resolve_their_timeout(
    #[case] route: &str,
    #[case] data: &str,
    #[case] configured: Option<f64>,
    #[case] expected: Option<&str>,
) {
    // a config or REQUEST_TIMEOUT value sets the flag, and without one the package default stays unset
    let global = RequestTimeout {
        seconds: configured.unwrap_or(RequestTimeout::DEFAULT_SECONDS),
        explicitly_set: configured.is_some(),
    };
    let mut fields = serde_json::from_str(data).unwrap();
    direct_timeout(route, &mut fields, global);
    let resolved = fields.get("timeout").map(ToString::to_string);
    assert_eq!(resolved.as_deref(), expected);
}
