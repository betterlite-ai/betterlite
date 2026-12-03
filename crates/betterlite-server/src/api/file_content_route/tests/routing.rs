use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_routing_ids::RoutingIdType;
use betterlite_core::api::file_routing_ids::routing::encode_file_id_with_model;
use betterlite_models::decisions::Json;

use super::super::ports::{OpenFailure, OpenedContent};
use super::support::{self, Fixture};
use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::pre_call::route_type::RouteType;

fn buffered() -> OpenedContent {
    support::buffered_reply(200, &[("content-type", "text/plain")], b"\0abc\xff")
}

fn recorded(fixture: &Fixture) -> Vec<support::RecordedOpen> {
    let mut calls = Vec::new();
    for call in support::locked(fixture.opener.calls()).drain(..) {
        calls.push(call);
    }
    calls
}

async fn assert_alias_body(fixture: &Fixture, path: &str) {
    let response = support::send(fixture, support::get(path)).await;
    let (status, headers, body) = support::read(response).await;
    assert_eq!(status, StatusCode::OK, "{path}");
    assert_eq!(body, b"\0abc\xff", "{path}");
    assert_eq!(
        support::header(&headers, "content-type").as_deref(),
        Some("text/plain"),
        "{path}"
    );
}

// get_file_content's three aliases all reach one upstream call, and a slash in the id stays one catch-all
#[tokio::test]
async fn content_route_aliases() {
    let fixture = support::basic();
    fixture.opener.replies(vec![
        Ok(buffered()),
        Ok(buffered()),
        Ok(buffered()),
        Ok(buffered()),
    ]);
    assert_alias_body(&fixture, "/v1/files/file-1/content").await;
    assert_alias_body(&fixture, "/files/file-1/content").await;
    assert_alias_body(&fixture, "/azure/v1/files/file-1/content").await;
    let slashed = support::send(&fixture, support::get("/v1/files/dir/file-2/content")).await;
    let (slashed_status, _, slashed_body) = support::read(slashed).await;
    assert_eq!(slashed_status, StatusCode::OK);
    assert_eq!(slashed_body, b"\0abc\xff");
    missing_and_anonymous(&fixture).await;
    let calls = recorded(&fixture);
    assert_eq!(
        calls
            .iter()
            .map(|call| call.file_id.as_str())
            .collect::<Vec<_>>(),
        ["file-1", "file-1", "file-1", "dir/file-2"]
    );
    // openai is a streaming provider, and the path provider wins over the default
    assert!(calls[0].stream);
    assert_eq!(calls[2].provider, "azure");
    assert_eq!(fixture.pre_call.seen().len(), 4);
}

// the route that does not end in /content is FastAPI's 404, and a caller with no auth never reaches the pre-call or the provider
async fn missing_and_anonymous(fixture: &Fixture) {
    let missing = support::send(fixture, support::get("/v1/files/file-3")).await;
    let (missing_status, _, missing_body) = support::read(missing).await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND);
    assert_eq!(support::error_body(&missing_body)["detail"], "Not Found");
    assert_eq!(fixture.pre_call.seen().len(), 4);
    assert_eq!(support::locked(fixture.opener.calls()).len(), 4);
    anonymous_is_denied(fixture).await;
}

async fn anonymous_is_denied(fixture: &Fixture) {
    let anonymous = support::request("GET", "/v1/files/file-4/content", None, &[], None);
    let anonymous_response = support::send(fixture, anonymous).await;
    let (anonymous_status, _, anonymous_body) = support::read(anonymous_response).await;
    assert_eq!(anonymous_status, StatusCode::UNAUTHORIZED);
    let anonymous_error = support::error_body(&anonymous_body);
    assert_eq!(
        anonymous_error["error"]["message"],
        "the API key is not valid"
    );
    assert_eq!(anonymous_error["error"]["type"], "auth_error");
    assert_eq!(anonymous_error["error"]["param"], "None");
    assert_eq!(anonymous_error["error"]["code"], "401");
    assert_eq!(fixture.pre_call.seen().len(), 4);
    assert_eq!(support::locked(fixture.opener.calls()).len(), 4);
}

// the provider order is path, custom-llm-provider header, query, body, then openai, and each empty hint falls through
#[tokio::test]
async fn content_provider_and_model_selection() {
    let fixture = support::basic();
    provider_hints_win(&fixture).await;
    fallback_cases(&fixture).await;
    assert_providers(&fixture);
    stream_flag_is_ignored(&fixture).await;
}

async fn provider_hints_win(fixture: &Fixture) {
    fixture.opener.replies(vec![Ok(buffered()), Ok(buffered())]);
    let path_request = support::request(
        "GET",
        "/azure/v1/files/f1/content?custom_llm_provider=openai",
        Some("{}"),
        &[("custom-llm-provider", "openai")],
        Some(r#"{"custom_llm_provider":"openai"}"#),
    );
    let header_request = support::request(
        "GET",
        "/v1/files/f2/content?custom_llm_provider=openai",
        Some("{}"),
        &[("custom-llm-provider", "azure")],
        Some(r#"{"custom_llm_provider":"openai"}"#),
    );
    let path_response = support::send(fixture, path_request).await;
    assert_eq!(support::read(path_response).await.0, StatusCode::OK);
    let header_response = support::send(fixture, header_request).await;
    assert_eq!(support::read(header_response).await.0, StatusCode::OK);
}

async fn fallback_cases(fixture: &Fixture) {
    let cases = [
        (
            "/v1/files/f3/content?custom_llm_provider=azure",
            r#"{"custom_llm_provider":"openai"}"#,
            "",
        ),
        (
            "/v1/files/f4/content",
            r#"{"custom_llm_provider":"azure"}"#,
            "",
        ),
        ("/v1/files/f5/content", "{}", ""),
        (
            "/v1/files/f6/content?custom_llm_provider=",
            r#"{"custom_llm_provider":"azure"}"#,
            "",
        ),
        (
            "/v1/files/f7/content?custom_llm_provider=azure",
            "{}",
            "azure",
        ),
        ("/v1/files/f8/content?custom_llm_provider=azure", "{}", ""),
    ];
    for (path, text, header) in cases {
        fixture.opener.replies(vec![Ok(buffered())]);
        let headers = [("custom-llm-provider", header)];
        let request = support::request("GET", path, Some("{}"), &headers, Some(text));
        let response = support::send(fixture, request).await;
        assert_eq!(support::read(response).await.0, StatusCode::OK, "{path}");
    }
}

// every request runs the pre-call step as afile_content, before any provider is chosen
fn assert_providers(fixture: &Fixture) {
    let calls = recorded(fixture);
    assert_eq!(
        calls
            .iter()
            .map(|call| call.provider.as_str())
            .collect::<Vec<_>>(),
        [
            "azure", "azure", "azure", "azure", "openai", "azure", "azure", "azure"
        ]
    );
    assert!(
        fixture
            .pre_call
            .seen()
            .iter()
            .all(|seen| seen.route_type == RouteType::FileContent)
    );
    assert_eq!(fixture.pre_call.seen().len(), 8);
    assert!(fixture.grants.asked().is_empty());
}

// the stream query parameter never selects streaming; only the provider does
async fn stream_flag_is_ignored(fixture: &Fixture) {
    fixture.opener.replies(vec![Ok(buffered()), Ok(buffered())]);
    let never = support::send(fixture, support::get("/v1/files/f9/content?stream=false")).await;
    assert_eq!(support::read(never).await.0, StatusCode::OK);
    let always = support::send(
        fixture,
        support::get("/azure/v1/files/f10/content?stream=true"),
    )
    .await;
    assert_eq!(support::read(always).await.0, StatusCode::OK);
    let calls = recorded(fixture);
    assert!(calls[0].stream);
    assert!(!calls[1].stream);
    assert!(!calls[1].trusted);
}

// a non-string body hint is a 400 naming the field, before routing or any open
#[tokio::test]
async fn a_non_text_body_provider_is_a_400() {
    let fixture = support::basic();
    let request = support::request(
        "GET",
        "/v1/files/file-1/content",
        Some("{}"),
        &[],
        Some(r#"{"custom_llm_provider":1}"#),
    );
    let response = support::send(&fixture, request).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let error = support::error_body(&body);
    assert_eq!(
        error["error"]["message"],
        "'custom_llm_provider' must be a string"
    );
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert_eq!(error["error"]["param"], JsonValue::Null);
    assert_eq!(error["error"]["code"], "400");
    assert!(support::locked(fixture.opener.calls()).is_empty());
    assert!(fixture.grants.asked().is_empty());
}

fn catalog() -> support::Catalog {
    support::Catalog::with(&[
        (
            "gpt-4o",
            r#"{"model":"gpt-4o","custom_llm_provider":"openai","api_base":"https://up.test","api_key":"sk-up"}"#,
        ),
        (
            "azure-model",
            r#"{"model":"azure-model","custom_llm_provider":"azure","api_base":"https://az.test","api_key":"sk-az","api_version":"2024-01-01"}"#,
        ),
    ])
}

#[tokio::test]
async fn content_encoded_model_overrides_hints() {
    let fixture = support::fixture(
        catalog(),
        support::Grants::default(),
        false,
        None,
        Vec::new(),
    );
    fixture.opener.replies(vec![Ok(buffered())]);
    let encoded = encode_file_id_with_model("file-9", "gpt-4o", RoutingIdType::File);
    let path = format!("/v1/files/{encoded}/content?model=hinted");
    let request = support::request(
        "GET",
        &path,
        Some("{}"),
        &[("x-litellm-model", "hinted2")],
        Some(r#"{"model":"hinted3"}"#),
    );
    let (logs, _guard) = support::capture_logs();
    let response = support::send(&fixture, request).await;
    assert_eq!(support::read(response).await.0, StatusCode::OK);
    let calls = recorded(&fixture);
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.file_id, "file-9");
    assert_eq!(call.provider, "openai");
    assert!(call.stream);
    assert_eq!(call.data.get("model"), None);
    assert_eq!(call.data.get("api_key"), None);
    assert_eq!(call.trusted_key.as_deref(), Some("sk-up"));
    assert!(call.trusted);
    assert_eq!(fixture.grants.asked(), ["gpt-4o"]);
    assert!(logs.text().contains("Using streaming file content helper"));
}

// the failure hook gets the routed data without the deployment key, which travels only in the trusted snapshot
#[tokio::test]
async fn a_routed_failure_hook_never_sees_the_deployment_key() {
    let fixture = support::fixture(
        catalog(),
        support::Grants::default(),
        false,
        None,
        Vec::new(),
    );
    fixture
        .opener
        .replies(vec![Err(OpenFailure::Failure(String::from(
            "upstream broke",
        )))]);
    let encoded = encode_file_id_with_model("file-7", "gpt-4o", RoutingIdType::File);
    let response = support::send(
        &fixture,
        support::get(&format!("/v1/files/{encoded}/content")),
    )
    .await;
    assert_eq!(
        support::read(response).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let failures = fixture.hooks.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].get("api_key"), None);
}

// the rule the auth stage resolved for a caller, with the key grant the route must enforce
fn rule_with_key(fields: &str) -> Arc<EntityModelRule> {
    let context = support::context(fields);
    Arc::new(EntityModelRule {
        key: context.principal.source_key.0,
        user: None,
        org: None,
        model: RequestedModels::One(String::from("hinted")),
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
        teams: None,
        projects: None,
        member_checks: Arc::new(TeamBudgetRule::default()),
        now: || 0.0_f64,
    })
}

// the rule's resolved key check gates the model the file id encodes, not only the hinted model
#[tokio::test]
async fn an_encoded_model_above_the_rule_is_denied() {
    let fixture = support::fixture(
        catalog(),
        support::Grants::default(),
        false,
        None,
        Vec::new(),
    );
    let encoded = encode_file_id_with_model("file-5", "gpt-4o", RoutingIdType::File);
    let mut request = support::get(&format!("/v1/files/{encoded}/content"));
    request
        .extensions_mut()
        .insert(rule_with_key(r#"{"models":["other"]}"#));
    let response = support::send(&fixture, request).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let error = support::error_body(&body);
    assert_eq!(error["error"]["param"], "model");
    assert_eq!(error["error"]["code"], "403");
    assert!(support::locked(fixture.opener.calls()).is_empty());
    assert!(fixture.grants.asked().is_empty());
}

#[tokio::test]
async fn content_buffered_keeps_the_routed_model() {
    let fixture = support::fixture(
        catalog(),
        support::Grants::default(),
        false,
        None,
        Vec::new(),
    );
    fixture.opener.replies(vec![Ok(buffered())]);
    let encoded = encode_file_id_with_model("file-8", "azure-model", RoutingIdType::File);
    let path = format!("/v1/files/{encoded}/content");
    let (logs, _guard) = support::capture_logs();
    let response = support::send(&fixture, support::get(&path)).await;
    assert_eq!(support::read(response).await.0, StatusCode::OK);
    let calls = recorded(&fixture);
    let call = &calls[0];
    assert_eq!(call.file_id, "file-8");
    assert_eq!(call.provider, "azure");
    assert!(!call.stream);
    assert_eq!(
        call.data.get("model"),
        Some(&Json::Text(String::from("azure-model")))
    );
    assert_eq!(call.data.get("custom_llm_provider"), None);
    assert!(call.trusted);
    assert!(logs.text().contains(&format!(
        "Retrieved file content using model: azure-model, file_id: {encoded} -> file-8"
    )));
}

async fn legacy_unified_id_fails_before_any_read() {
    let unified = support::encoded("litellm_proxy;model_id:m;llm_batch_id:b");
    let fixture = support::basic();
    let request = support::get(&format!("/v1/files/{unified}/content"));
    let response = support::send(&fixture, request).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let error = support::error_body(&body);
    assert_eq!(error["error"]["message"], "Managed files hook not found");
    assert_eq!(error["error"]["type"], "internal_server_error");
    assert_eq!(error["error"]["param"], JsonValue::Null);
    assert_eq!(error["error"]["code"], "500");
    assert!(support::locked(fixture.opener.calls()).is_empty());
    assert!(fixture.grants.asked().is_empty());
    assert_eq!(
        fixture.hooks.events(),
        vec![String::from("failure:Managed files hook not found")]
    );
    // the pre-call runs before the unified-id check
    assert_eq!(fixture.pre_call.seen().len(), 1);
}

async fn raw_id_with_the_requirement() {
    let fixture = support::fixture(
        support::Catalog::default(),
        support::Grants::default(),
        true,
        None,
        Vec::new(),
    );
    let request = support::get("/v1/files/file-raw/content");
    let response = support::send(&fixture, request).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let error = support::error_body(&body);
    assert_eq!(
        error["error"]["message"],
        "Raw provider file ids cannot be used when require_managed_files is enabled in litellm_settings. Use the LiteLLM managed file id returned when the file was created."
    );
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert_eq!(error["error"]["param"], JsonValue::Null);
    assert_eq!(error["error"]["code"], "400");
    assert!(fixture.pre_call.seen().is_empty());
    assert!(support::locked(fixture.opener.calls()).is_empty());
}

async fn unified_id_without_a_checker() {
    let unified = support::encoded("litellm_proxy;model_id:m;llm_batch_id:b");
    let fixture = support::fixture(
        support::Catalog::default(),
        support::Grants::default(),
        true,
        None,
        Vec::new(),
    );
    let request = support::get(&format!("/v1/files/{unified}/content"));
    let response = support::send(&fixture, request).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        support::error_body(&body)["error"]["message"],
        "Managed resource ownership validation is unavailable."
    );
}

async fn denied_unified_id() {
    let unified = support::encoded("litellm_proxy;model_id:m;llm_batch_id:b");
    let managed = Arc::new(support::Managed::allowing(false));
    let fixture = support::fixture(
        support::Catalog::default(),
        support::Grants::default(),
        true,
        Some(Arc::clone(&managed)),
        Vec::new(),
    );
    let request = support::get(&format!("/v1/files/{unified}/content"));
    let response = support::send(&fixture, request).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        support::error_body(&body)["error"]["type"],
        "permission_error"
    );
    assert_eq!(managed.asked(), [unified]);
    assert!(support::locked(fixture.opener.calls()).is_empty());
}

async fn raw_cloud_uri_for_a_proxy_admin() {
    let fixture = support::fixture(
        support::Catalog::default(),
        support::Grants::default(),
        false,
        None,
        Vec::new(),
    );
    let request = support::request(
        "GET",
        "/v1/files/s3://bucket/key/content",
        Some(r#"{"user_role":"proxy_admin"}"#),
        &[],
        None,
    );
    let response = support::send(&fixture, request).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        support::error_body(&body)["error"]["message"],
        "Raw cloud storage file ids cannot be retrieved directly. Use the LiteLLM managed file id returned when the file was created."
    );
    assert!(support::locked(fixture.opener.calls()).is_empty());
}

async fn raw_cloud_uri_with_the_requirement() {
    let fixture = support::fixture(
        support::Catalog::default(),
        support::Grants::default(),
        true,
        Some(Arc::new(support::Managed::allowing(true))),
        Vec::new(),
    );
    let request = support::get("/v1/files/gs://bucket/key/content");
    let response = support::send(&fixture, request).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        support::error_body(&body)["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Raw provider file ids cannot be used")
    );
    assert!(support::locked(fixture.opener.calls()).is_empty());
}

// B1021 owns these failures; the route only renders them and never opens content
#[tokio::test]
async fn managed_content_failures() {
    legacy_unified_id_fails_before_any_read().await;
    raw_id_with_the_requirement().await;
    unified_id_without_a_checker().await;
    denied_unified_id().await;
    raw_cloud_uri_for_a_proxy_admin().await;
    raw_cloud_uri_with_the_requirement().await;
}
