use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object;
use tower::ServiceExt as _;

use super::{
    CREATE, RESULT, SEARCH, Stores, context, gateway, post, reply, routes, send, serve, state_for,
};
use crate::api::vector_file_routes::processing::ProcessorSettings;

#[tokio::test]
async fn modeled_create_keeps_the_explicit_provider_override() {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"name":"fileSearchStores/a","displayName":"notes","createTime":"2025-01-01T00:00:00.000Z"}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small";
    let app = gateway(
        config,
        BTreeMap::from([
            (
                "GEMINI_API_BASE".to_owned(),
                format!("http://{}", server.address),
            ),
            ("GEMINI_API_KEY".to_owned(), "studio-key".to_owned()),
        ]),
    );
    let (_, body) = send(
        &app,
        post(
            "/v1/vector_stores",
            r#"{"name":"notes","model":"alias","custom_llm_provider":"gemini"}"#,
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("id"), Some(&JsonValue::from("fileSearchStores/a")));
    let wire = server.finish().unwrap();
    assert_eq!(wire.line, "POST /v1beta/fileSearchStores HTTP/1.1");
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("x-goog-api-key: studio-key")
    );
}

#[tokio::test]
async fn empty_deployment_credentials_fall_back_to_global_values() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: ''\n      api_key: ''\nlitellm_settings:\n  api_base: http://{}/global\n  api_key: sk-global",
        server.address
    );
    send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/global/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-global")
    );
}

#[tokio::test]
async fn empty_declared_provider_uses_deployment_model_prefix() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      custom_llm_provider: ''\n      api_base: http://{}/deployed\n      api_key: sk-deploy",
        server.address
    );
    send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/deployed/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-deploy")
    );
}

#[tokio::test]
async fn malformed_registered_header_credential_is_sanitized() {
    let secret = "Bearer must-not-leak";
    let config = format!(
        "credential_list:\n  - credential_name: stored\n    credential_info: {{}}\n    credential_values:\n      extra_headers: '{secret}'\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      litellm_credential_name: stored"
    );
    let (_, body) = send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(body.to_string().contains("extra_headers"));
    assert!(!body.to_string().contains(secret));
}

#[tokio::test]
async fn registered_header_credential_rejects_nontext_values() {
    let config = "credential_list:\n  - credential_name: stored\n    credential_info: {}\n    credential_values:\n      extra_headers: {Authorization: 3}\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      litellm_credential_name: stored";
    let (_, body) = send(
        &gateway(config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body.get("detail"),
        Some(&JsonValue::from(
            "the extra_headers field has an invalid type"
        ))
    );
}

#[tokio::test]
async fn unsupported_registered_credential_field_is_named_and_rejected() {
    let config = "credential_list:\n  - credential_name: stored\n    credential_info: {}\n    credential_values: {ssl_protocol: TLSv1}\nvector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      litellm_credential_name: stored";
    let (_, body) = send(
        &gateway(config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body.get("detail"),
        Some(&JsonValue::from(
            "unsupported vector store credential field: ssl_protocol"
        ))
    );
}

#[test]
fn registered_ssl_verify_overrides_the_global_setting() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(
        "litellm_settings:\n  ssl_verify: true\ncredential_list:\n  - credential_name: stored\n    credential_info: {}\n    credential_values: {ssl_verify: false}",
    )
    .unwrap();
    let stores = Stores::new(&state_for(&config), None).unwrap();
    let mut data = Object::new();
    data.insert(
        "litellm_credential_name".to_owned(),
        JsonValue::from("stored"),
    );
    stores.credentials.fill_missing(&mut data).unwrap();
    assert_eq!(data.get("ssl_verify"), Some(&JsonValue::from(false)));
}

#[tokio::test]
async fn model_group_selection_is_scoped_to_the_callers_team() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::new() }
        .load(&format!(
            "model_list:\n  - model_name: shared\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/team-a\n      api_key: sk-team-a\n    model_info: {{team_id: team-a, team_public_model_name: shared}}\n  - model_name: shared\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/team-b\n      api_key: sk-team-b\n    model_info: {{team_id: team-b, team_public_model_name: shared}}",
            address = server.address
        ))
        .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"query":"hello","model":"shared"}"#);
    request.extensions_mut().insert(context(
        r#"{"team_id":"team-a","user_role":"internal_user"}"#,
    ));
    send(&app, request, StatusCode::OK).await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/team-a/vector_stores/vs_a/search"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-team-a")
    );
    assert!(!wire.head.contains("sk-team-b"));
}

#[tokio::test]
async fn deployment_id_selects_its_model() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/deployed\n      api_key: sk-deploy\n    model_info: {{id: deployment-id}}",
        server.address
    );
    send(
        &gateway(&config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"deployment-id"}"#),
        StatusCode::OK,
    )
    .await;
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .contains("/deployed/vector_stores/vs_a/search")
    );
}

#[tokio::test]
async fn configured_deployment_mock_answers_search_without_provider_io() {
    let config = "model_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://127.0.0.1:1\n      mock_response: '{\"object\":\"vector_store.search_results.page\",\"search_query\":\"mocked\",\"data\":[]}'";
    let (_, body) = send(
        &gateway(config, BTreeMap::new()),
        post(SEARCH, r#"{"query":"hello","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("search_query"), Some(&JsonValue::from("mocked")));
}

#[tokio::test]
async fn search_keeps_a_recognized_prefix_that_provider_inference_reclassifies() {
    let app = gateway(
        "model_list:\n  - model_name: alias\n    litellm_params:\n      model: azure/command-a-03-2025\n      api_base: http://127.0.0.1:1\n      api_key: sk-azure",
        BTreeMap::new(),
    );
    let response = app
        .oneshot(post(SEARCH, r#"{"query":"hello","model":"alias"}"#))
        .await
        .unwrap();
    assert!(!response.status().is_success());
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert!(body.to_string().contains("azure"));
}

#[tokio::test]
async fn modeled_create_uses_router_timeout_instead_of_passthrough_timeout() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], CREATE),
        Duration::from_secs(2),
    )
    .unwrap();
    let config = format!(
        "general_settings:\n  pass_through_request_timeout: 1\nmodel_list:\n  - model_name: alias\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/deployed\n      api_key: sk-deploy",
        server.address
    );
    let (_, body) = send(
        &gateway(&config, BTreeMap::new()),
        post("/v1/vector_stores", r#"{"name":"notes","model":"alias"}"#),
        StatusCode::OK,
    )
    .await;
    assert_eq!(body.get("id"), Some(&JsonValue::from("vs_a")));
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .contains("/deployed/vector_stores")
    );
}
