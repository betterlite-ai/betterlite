use std::collections::BTreeMap;

use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http_fixture::error::FixtureError;
use betterlite_models::decisions::Json;

use super::{
    CREATE_PATH, Harness, OK, RETRIEVE_PATH, Setup, assert_sent, processed, read_reply, send,
    set_up, upstream,
};
use crate::api::vector_file_routes::processing::VectorFileReply;
use crate::api::vector_file_routes::tests::support::{json, object};
use crate::app::inference::vector_files::calls::catalog::{FileCatalog, with_resolution};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::route_type::RouteType;

const COMPLETION_GROUP: &str = "general_settings:\n  completion_model: vs-group\n";
const CREATE_DATA: &str =
    r#"{"vector_store_id":"vs_a","file_id":"file_7","litellm_call_id":"call-7"}"#;

// the local rate limit a pre-call hook raises, which the pre-call step reads as a ProxyRateLimitError
fn rate_limit() -> ProxyHookError {
    ProxyHookError::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: "rate limited".to_owned(),
        error_type: "rate_limit_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(429),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}

// without llm_router the key's router_settings never become router_settings_override, so route_request finds no model
#[tokio::test]
async fn key_router_settings_without_a_router_still_find_no_model() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let setup = Setup::new(r#"{"router_settings":{"num_retries":2}}"#, "", false);
    let harness = set_up(deployed.address, direct.address, &setup);
    let answered = send(&harness, "POST", CREATE_PATH, r#"{"file_id":"file_7"}"#).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// LiteLLM reads the key's fallbacks only when llm_router is set, so a local rate limit without one answers its own 429
#[tokio::test]
async fn a_rate_limited_call_without_a_router_keeps_its_429_and_tries_no_fallback() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let key = r#"{"router_settings":{"fallbacks":[{"vs-group":["vs-other"]}]}}"#;
    let harness = set_up(
        deployed.address,
        direct.address,
        &Setup::new(key, "", false),
    );
    harness.hooks.set_pre_call(Err(rate_limit()));
    let wire = CREATE_DATA.replace('}', r#","model":"vs-group"}"#);
    let mut data = object(&wire);
    let Err(response) = processed(&harness, RouteType::VectorStoreFileCreate, &mut data).await
    else {
        panic!("a rate limited call is not an answer");
    };
    let answered = read_reply(response).await;
    assert_eq!(
        answered.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{:?}",
        answered.body
    );
    assert_eq!(harness.hooks.calls().pre_calls, 1);
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// route_request's user_model branch: without a router a CLI model sends the call to the SDK function, and the pre-call step wrote it first
#[tokio::test]
async fn a_cli_model_without_a_router_reaches_the_sdk() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let mut setup = Setup::new("{}", "", false);
    setup.user_model = Some("openai/text-embedding-3-small");
    let harness = set_up(deployed.address, direct.address, &setup);
    let answered = send(&harness, "POST", CREATE_PATH, r#"{"file_id":"file_7"}"#).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_sent(
        &direct.finish().unwrap(),
        "POST /vector_stores/vs_a/files",
        "sk-direct",
    );
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
    let seen = harness.hooks.pre_call_data();
    let hooked = seen.first().and_then(Option::as_ref).unwrap();
    assert_eq!(
        hooked.get("model").and_then(JsonValue::as_str),
        Some("openai/text-embedding-3-small")
    );
}

// resolve_inference_model puts general_settings.completion_model on a model-less call, so the router serves the read
#[tokio::test]
async fn a_model_less_read_takes_the_completion_model_to_the_deployment() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let setup = Setup::new("{}", COMPLETION_GROUP, true);
    let harness = set_up(deployed.address, direct.address, &setup);
    let answered = send(&harness, "GET", RETRIEVE_PATH, "").await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_sent(
        &deployed.finish().unwrap(),
        "GET /vector_stores/vs_a/files/file_7",
        "sk-deployment",
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

// common_processing_pre_call_logic copies the CLI api_base into data, and route_request then calls the SDK function with it
#[tokio::test]
async fn a_cli_api_base_reaches_the_sdk_for_an_unmanaged_store() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let flagged = upstream("200 OK", OK);
    let base = format!("http://{}", flagged.address);
    let mut setup = Setup::new("{}", "", false);
    setup.cli_base = Some(&base);
    let harness = set_up(deployed.address, direct.address, &setup);
    let answered = send(&harness, "POST", CREATE_PATH, r#"{"file_id":"file_7"}"#).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_sent(
        &flagged.finish().unwrap(),
        "POST /vector_stores/vs_a/files",
        "sk-direct",
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
    let seen = harness.hooks.pre_call_data();
    let hooked = seen.first().and_then(Option::as_ref).unwrap();
    assert_eq!(
        hooked.get("api_base").and_then(JsonValue::as_str),
        Some(base.as_str())
    );
}

// the destination check still refuses a URL the caller put in the body when no flag set one
#[tokio::test]
async fn a_caller_api_base_is_still_refused() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let setup = Setup::new("{}", "", false);
    let harness = set_up(deployed.address, direct.address, &setup);
    let payload = r#"{"file_id":"file_7","api_base":"http://127.0.0.1:1"}"#;
    let answered = send(&harness, "POST", CREATE_PATH, payload).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// the key may call only the alias, so an alias rewrite and its authorization would answer 403 where the missing router answers 400
#[tokio::test]
async fn a_key_model_group_alias_without_a_router_leaves_the_model() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let key = r#"{"models":["vs-alias"],"router_settings":{"model_group_alias":{"vs-alias":"vs-group"}}}"#;
    let setup = Setup::new(key, "", false);
    let harness = set_up(deployed.address, direct.address, &setup);
    let wire = CREATE_DATA.replace('}', r#","model":"vs-alias"}"#);
    let mut data = object(&wire);
    let Err(response) = processed(&harness, RouteType::VectorStoreFileCreate, &mut data).await
    else {
        panic!("no router and no CLI model leave the call without a model");
    };
    let answered = read_reply(response).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    let left = serde_json::to_value(&data).unwrap();
    assert_eq!(left["model"], "vs-alias");
    assert!(left.get("router_settings_override").is_none());
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// route_request sends a request that carries its own router_settings_override to the SDK function when there is no router
#[tokio::test]
async fn a_request_router_override_without_a_router_reaches_the_sdk() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let setup = Setup::new("{}", "", false);
    let harness = set_up(deployed.address, direct.address, &setup);
    let wire = CREATE_DATA.replace('}', r#","router_settings_override":{"num_retries":1}}"#);
    let mut data = object(&wire);
    let reply = processed(&harness, RouteType::VectorStoreFileCreate, &mut data)
        .await
        .unwrap();
    assert_eq!(reply.body, json(OK));
    assert_sent(
        &direct.finish().unwrap(),
        "POST /vector_stores/vs_a/files",
        "sk-direct",
    );
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// a list call whose hint is vs-group's deployment, run under the resolution scope the route's model-hint step opens
async fn hinted_list(harness: &Harness) -> Result<VectorFileReply, Response> {
    let state = &harness.processor.state;
    let catalog = FileCatalog::from_state(state).unwrap();
    with_resolution(state, "vs_a", async {
        let mut data = catalog
            .credentials_with_provider("vs-group", None)
            .unwrap()
            .unwrap();
        data.insert("vector_store_id".to_owned(), Json::Text("vs_a".to_owned()));
        processed(harness, RouteType::VectorStoreFileList, &mut data).await
    })
    .await
}

// the flag's api_base and the default model both land on the request; only the flag's endpoint is called, with the hint's key
#[tokio::test]
async fn a_cli_api_base_and_completion_model_win_over_the_hint_deployment() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let flagged = upstream("200 OK", OK);
    let base = format!("http://{}", flagged.address);
    let mut setup = Setup::new("{}", COMPLETION_GROUP, true);
    setup.cli_base = Some(&base);
    let harness = set_up(deployed.address, direct.address, &setup);
    hinted_list(&harness).await.unwrap();
    assert_sent(
        &flagged.finish().unwrap(),
        "GET /vector_stores/vs_a/files",
        "sk-deployment",
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// model_alias_map rewrites the default model before routing, and the hint accepts the rewritten name
#[tokio::test]
async fn a_completion_model_alias_of_the_hinted_group_passes_the_hint() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let general = "general_settings:\n  completion_model: short\n";
    let harness = set_up(
        deployed.address,
        direct.address,
        &Setup::new("{}", general, true),
    );
    let answered = hinted_list(&harness).await.unwrap();
    assert_eq!(answered.body, json(OK));
    assert_sent(
        &deployed.finish().unwrap(),
        "GET /vector_stores/vs_a/files",
        "sk-deployment",
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

// a hinted list whose model is rewritten to vs-other's group: the hint's key and endpoint still serve it, and only the rewritten group's deployment model shows
async fn hinted_list_is_served_by_the_hint(mut setup: Setup<'_>) {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let other = upstream("200 OK", OK);
    setup.other = Some(other.address);
    let harness = set_up(deployed.address, direct.address, &setup);
    let answered = hinted_list(&harness).await.unwrap();
    let name = answered.headers.get("x-litellm-model-name");
    assert_eq!(
        name.and_then(|value| value.to_str().ok()),
        Some("openai/text-embedding-3-large")
    );
    assert_sent(
        &deployed.finish().unwrap(),
        "GET /vector_stores/vs_a/files",
        "sk-deployment",
    );
    assert!(matches!(other.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

// a default naming another group routes to that group, with the hint's credentials and destination
#[tokio::test]
async fn a_completion_model_naming_another_group_routes_to_that_group() {
    let general = "general_settings:\n  completion_model: vs-other\n";
    hinted_list_is_served_by_the_hint(Setup::new("{}", general, true)).await;
}

// model_alias_map rewrites the hint's concrete model with no operator default set, and the hint accepts the rewrite
#[tokio::test]
async fn an_alias_of_the_hinted_concrete_model_routes_to_the_aliased_group() {
    let mut setup = Setup::new("{}", "", true);
    setup.aliases = r#""openai/text-embedding-3-small": vs-other"#;
    hinted_list_is_served_by_the_hint(setup).await;
}

// a default naming a group that is called like the hint's concrete model still routes to that group
#[tokio::test]
async fn a_completion_group_named_like_the_hinted_model_routes_to_that_group() {
    let general = "general_settings:\n  completion_model: openai/text-embedding-3-small\n";
    let mut setup = Setup::new("{}", general, true);
    setup.other_name = "openai/text-embedding-3-small";
    hinted_list_is_served_by_the_hint(setup).await;
}
