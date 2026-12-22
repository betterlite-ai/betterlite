use std::sync::Arc;

use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_credential_sources::vertex_settings::AdcEnvironment;
use betterlite_http::interactions::base::access::InteractionAccess;
use betterlite_http::interactions::base::{Logging, Params};
use betterlite_http::interactions::create::asynchronous::async_create_interaction;
use betterlite_http::interactions::create::synchronous::create_interaction;
use betterlite_http::interactions::create::{
    CompleteUrlRequest, CreateInteractionConfig, CreateInteractionRequest, CreateOutcome,
};
use betterlite_http::interactions::get::asynchronous::async_get_interaction;
use betterlite_http::interactions::lifecycle::InteractionsHttpHandler;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_models::identity::provider_id::ProviderId;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::super::GoogleInteractionsConfig;
use super::super::error::GoogleInteractionError;
use super::support::{
    FailingMint, FakeMint, MintCall, StreamHarness, assert_header, assert_json,
    assert_missing_header, assert_no_request, assert_provider_failure, clients, configured_text,
    create_provider, create_request, fake_mint, get_request, lifecycle_request, params_for,
    provider_access, request_headers, secret, serving, set_text, vertex_config, vertex_config_with,
};
use crate::vertex_interactions::error::VertexInteractionsError;

const REPLY_BODY: &str =
    r#"{"id":"int-1","object":"interaction","model":"gemini-2.5-flash","status":"completed"}"#;

fn vertex_request<'request>(
    input: Option<&'request InteractionInput>,
    optional: &'request Params,
    params: &'request Params,
) -> CreateInteractionRequest<'request> {
    let mut request = create_request(Some("gemini-2.5-flash"), input, optional, params);
    request.provider = ProviderId::VertexAi;
    request
}

fn assert_mint_call(mint: &FakeMint, credentials: Option<&str>, project: Option<&str>) {
    let expected = vec![MintCall {
        credentials: credentials.map(str::to_owned),
        project: project.map(str::to_owned),
    }];
    assert_eq!(mint.calls(), expected);
}

#[tokio::test]
async fn vertex_create_posts_minted_project_with_bearer_and_no_revision() {
    let server = serving("200 OK", &[], REPLY_BODY);
    let mut params = params_for(&server);
    set_text(&mut params, "vertex_project", "request-project");
    set_text(&mut params, "vertex_credentials", "service-key");
    let mint = fake_mint("minted-token", "minted-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("ignored-key");
    let mut request = vertex_request(Some(&input), &optional, &params);
    request.api_key = Some(&key);
    let mut clients = clients();
    let mut logging = Logging::default();
    let outcome = async_create_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();
    let CreateOutcome::Response(response) = outcome else {
        panic!("a non-streaming create answers the reply");
    };
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(
        sent.line,
        "POST /v1beta1/projects/minted-project/locations/global/interactions HTTP/1.1"
    );
    assert_header(&sent.head, "Authorization", "Bearer minted-token");
    assert_header(&sent.head, "Content-Type", "application/json");
    assert_missing_header(&sent.head, "Api-Revision");
    assert_missing_header(&sent.head, "x-goog-api-key");
    assert_json(
        &sent.body,
        r#"{"model":"gemini-2.5-flash","input":"hello"}"#,
    );
    assert_eq!(response.id.as_deref(), Some("int-1"));
    assert_mint_call(&mint, Some("service-key"), Some("request-project"));
}

#[tokio::test]
async fn vertex_create_caller_authorization_wins_and_keeps_other_headers() {
    let server = serving("200 OK", &[], REPLY_BODY);
    let params = params_for(&server);
    let mint = fake_mint("minted-token", "minted-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let mut request = vertex_request(Some(&input), &optional, &params);
    request.extra_headers = request_headers(&[
        ("Authorization", "Bearer caller-token"),
        ("Content-Type", "text/custom"),
        ("X-Caller", "kept"),
    ]);
    let mut clients = clients();
    let mut logging = Logging::default();
    let outcome = async_create_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();
    let CreateOutcome::Response(response) = outcome else {
        panic!("a non-streaming create answers the reply");
    };
    let sent = server.finish().expect("the fixture saw the request");
    assert_header(&sent.head, "Authorization", "Bearer caller-token");
    assert_header(&sent.head, "Content-Type", "text/custom");
    assert_header(&sent.head, "X-Caller", "kept");
    assert_missing_header(&sent.head, "Api-Revision");
    assert_eq!(response.id.as_deref(), Some("int-1"));
    assert_eq!(mint.calls().len(), 1);
}

#[tokio::test]
async fn vertex_create_uses_settings_fallback_and_ignores_settings_location() {
    let server = serving("200 OK", &[], REPLY_BODY);
    let params = params_for(&server);
    let mint = fake_mint("minted-token", "minted-project");
    let settings = VertexSettings {
        project: Some("settings-project".to_owned()),
        location: Some("europe-west1".to_owned()),
        credentials: Some(configured_text("settings-key")),
        adc: AdcEnvironment::default(),
        default_video_duration_seconds: 8,
    };
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config_with(settings, Arc::clone(&mint), &harness.handles);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let request = vertex_request(Some(&input), &optional, &params);
    let mut clients = clients();
    let mut logging = Logging::default();
    async_create_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(
        sent.line,
        "POST /v1beta1/projects/minted-project/locations/global/interactions HTTP/1.1"
    );
    assert_header(&sent.head, "Authorization", "Bearer minted-token");
    assert_mint_call(&mint, Some("settings-key"), Some("settings-project"));
}

#[tokio::test]
async fn vertex_create_reads_alias_params_for_location_and_mint() {
    let server = serving("200 OK", &[], REPLY_BODY);
    let mut params = params_for(&server);
    set_text(&mut params, "vertex_ai_project", "alias-project");
    set_text(&mut params, "vertex_ai_credentials", "alias-key");
    set_text(&mut params, "vertex_ai_location", "us");
    let mint = fake_mint("minted-token", "minted-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let request = vertex_request(Some(&input), &optional, &params);
    let mut clients = clients();
    let mut logging = Logging::default();
    async_create_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(
        sent.line,
        "POST /v1beta1/projects/minted-project/locations/us/interactions HTTP/1.1"
    );
    assert_header(&sent.head, "Authorization", "Bearer minted-token");
    assert_mint_call(&mint, Some("alias-key"), Some("alias-project"));
}

#[rstest]
#[case::region(
    "vertex_location",
    "us-central1",
    "https://us-central1-aiplatform.googleapis.com",
    "us-central1"
)]
#[case::region_alias(
    "vertex_ai_location",
    "us-central1",
    "https://us-central1-aiplatform.googleapis.com",
    "us-central1"
)]
#[case::geography(
    "vertex_location",
    "us",
    "https://aiplatform.us.rep.googleapis.com",
    "us"
)]
#[case::geography_alias(
    "vertex_ai_location",
    "us",
    "https://aiplatform.us.rep.googleapis.com",
    "us"
)]
#[case::empty("vertex_location", "", "https://aiplatform.googleapis.com", "global")]
fn vertex_complete_url_selects_the_location_host(
    #[case] name: &str,
    #[case] location: &str,
    #[case] host: &str,
    #[case] expected_location: &str,
) {
    let harness = StreamHarness::new(IndexMap::new());
    let mint = fake_mint("token", "project-1");
    let config = vertex_config(mint, &harness.handles);
    let mut params = Params::new();
    set_text(&mut params, name, location);
    let access = provider_access("token", "project-1");
    let request = CompleteUrlRequest {
        api_base: "",
        model: Some("gemini-2.5-flash"),
        agent: None,
        litellm_params: &params,
        api_key: None,
        access: Some(&access),
        stream: false,
    };
    let url =
        <GoogleInteractionsConfig as CreateInteractionConfig>::get_complete_url(&config, &request)
            .unwrap();
    assert_eq!(
        url,
        format!("{host}/v1beta1/projects/project-1/locations/{expected_location}/interactions")
    );
}

#[test]
fn vertex_complete_url_ignores_settings_location() {
    let settings = VertexSettings {
        project: None,
        location: Some("europe-west1".to_owned()),
        credentials: None,
        adc: AdcEnvironment::default(),
        default_video_duration_seconds: 8,
    };
    let harness = StreamHarness::new(IndexMap::new());
    let mint = fake_mint("token", "project-1");
    let config = vertex_config_with(settings, mint, &harness.handles);
    let params = Params::new();
    let access = provider_access("token", "project-1");
    let request = CompleteUrlRequest {
        api_base: "",
        model: Some("gemini-2.5-flash"),
        agent: None,
        litellm_params: &params,
        api_key: None,
        access: Some(&access),
        stream: false,
    };
    let url =
        <GoogleInteractionsConfig as CreateInteractionConfig>::get_complete_url(&config, &request)
            .unwrap();
    assert_eq!(
        url,
        "https://aiplatform.googleapis.com/v1beta1/projects/project-1/locations/global/interactions"
    );
}

#[test]
fn vertex_complete_url_appends_alt_sse_for_streams() {
    let harness = StreamHarness::new(IndexMap::new());
    let mint = fake_mint("token", "project-1");
    let config = vertex_config(mint, &harness.handles);
    let mut params = Params::new();
    set_text(&mut params, "vertex_location", "us-central1");
    let access = provider_access("token", "project-1");
    let request = CompleteUrlRequest {
        api_base: "",
        model: Some("gemini-2.5-flash"),
        agent: None,
        litellm_params: &params,
        api_key: None,
        access: Some(&access),
        stream: true,
    };
    let url =
        <GoogleInteractionsConfig as CreateInteractionConfig>::get_complete_url(&config, &request)
            .unwrap();
    assert_eq!(
        url,
        "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/project-1/locations/us-central1/interactions?alt=sse"
    );
}

#[tokio::test]
async fn vertex_create_empty_minted_project_fails_before_request() {
    let server = serving("200 OK", &[], "{}");
    let params = params_for(&server);
    let mint = fake_mint("minted-token", "");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let request = vertex_request(Some(&input), &optional, &params);
    let mut clients = clients();
    let mut logging = Logging::default();
    let failure = async_create_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .err()
        .expect("the missing project fails");
    let error = create_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        error,
        GoogleInteractionError::Vertex(VertexInteractionsError::MissingProject)
    ));
    assert_no_request(server);
}

#[tokio::test]
async fn vertex_create_mint_error_fails_before_request() {
    let server = serving("200 OK", &[], "{}");
    let params = params_for(&server);
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::new(FailingMint), &harness.handles);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let request = vertex_request(Some(&input), &optional, &params);
    let mut clients = clients();
    let mut logging = Logging::default();
    let failure = async_create_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .err()
        .expect("the mint error fails");
    let error = create_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        error,
        GoogleInteractionError::Vertex(VertexInteractionsError::Mint(_))
    ));
    assert_no_request(server);
}

#[tokio::test]
async fn vertex_reads_get_builds_encoded_interaction_url() {
    let body = r#"{"id":"id/1","status":"completed"}"#;
    let server = serving("200 OK", &[], body);
    let params = params_for(&server);
    let mint = fake_mint("minted-token", "minted-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let mut request = get_request("id/1", &params);
    request.provider = ProviderId::VertexAi;
    let mut clients = clients();
    let mut logging = Logging::default();
    let response = async_get_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(
        sent.line,
        "GET /v1beta1/projects/minted-project/locations/global/interactions/id%2F1 HTTP/1.1"
    );
    assert_header(&sent.head, "Authorization", "Bearer minted-token");
    assert_header(&sent.head, "Content-Type", "application/json");
    assert_missing_header(&sent.head, "Api-Revision");
    assert_missing_header(&sent.head, "x-goog-api-key");
    assert_eq!(response.id.as_deref(), Some("id/1"));
    assert_eq!(mint.calls().len(), 1);
}

#[tokio::test]
async fn vertex_reads_delete_builds_encoded_interaction_url() {
    let server = serving("204 No Content", &[], "");
    let params = params_for(&server);
    let mint = fake_mint("minted-token", "minted-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let mut request = lifecycle_request("id/1", &params);
    request.provider = ProviderId::VertexAi;
    let mut handler = InteractionsHttpHandler {
        config: &config,
        clients: clients(),
        logging: Logging::default(),
        supplied: None,
    };
    let deleted = handler.async_delete_interaction(&request).await.unwrap();
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(
        sent.line,
        "DELETE /v1beta1/projects/minted-project/locations/global/interactions/id%2F1 HTTP/1.1"
    );
    assert_header(&sent.head, "Authorization", "Bearer minted-token");
    assert_header(&sent.head, "Content-Type", "application/json");
    assert_missing_header(&sent.head, "Api-Revision");
    assert_missing_header(&sent.head, "x-goog-api-key");
    assert!(deleted.success);
    assert_eq!(deleted.id.as_deref(), Some("id/1"));
    assert_eq!(mint.calls().len(), 1);
}

#[tokio::test]
async fn vertex_reads_cancel_builds_encoded_interaction_url() {
    let body = r#"{"id":"id/1","status":"cancelled"}"#;
    let server = serving("200 OK", &[], body);
    let params = params_for(&server);
    let mint = fake_mint("minted-token", "minted-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let mut request = lifecycle_request("id/1", &params);
    request.provider = ProviderId::VertexAi;
    let mut handler = InteractionsHttpHandler {
        config: &config,
        clients: clients(),
        logging: Logging::default(),
        supplied: None,
    };
    let cancelled = handler.async_cancel_interaction(&request).await.unwrap();
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(
        sent.line,
        "POST /v1beta1/projects/minted-project/locations/global/interactions/id%2F1:cancel HTTP/1.1"
    );
    assert_header(&sent.head, "Authorization", "Bearer minted-token");
    assert_header(&sent.head, "Content-Type", "application/json");
    assert_missing_header(&sent.head, "Api-Revision");
    assert_missing_header(&sent.head, "x-goog-api-key");
    assert_json(&sent.body, "{}");
    assert_eq!(cancelled.id.as_deref(), Some("id/1"));
    assert_eq!(cancelled.status.as_deref(), Some("cancelled"));
    assert_eq!(mint.calls().len(), 1);
}

#[test]
fn vertex_create_blocking_transport_mints_and_posts() {
    let server = serving("200 OK", &[], REPLY_BODY);
    let params = params_for(&server);
    let mint = fake_mint("minted-token", "minted-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let request = vertex_request(Some(&input), &optional, &params);
    let mut clients = clients();
    let mut logging = Logging::default();
    let outcome = create_interaction(&config, &mut clients, &mut logging, None, &request)
        .expect("the blocking create succeeds");
    let CreateOutcome::Response(response) = outcome else {
        panic!("a non-streaming create answers the reply");
    };
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(
        sent.line,
        "POST /v1beta1/projects/minted-project/locations/global/interactions HTTP/1.1"
    );
    assert_header(&sent.head, "Authorization", "Bearer minted-token");
    assert_eq!(response.id.as_deref(), Some("int-1"));
    assert_eq!(mint.calls().len(), 1);
}

#[test]
fn vertex_access_blocking_plain_thread_returns_provider_access() {
    let mint = fake_mint("plain-token", "plain-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let params = Params::new();
    let access = config
        .access_blocking(&params)
        .unwrap()
        .expect("the mint returns access");
    assert_eq!(access.token.expose_secret(), "plain-token");
    assert_eq!(access.project, "plain-project");
    let expected = vec![MintCall {
        credentials: None,
        project: None,
    }];
    assert_eq!(mint.calls(), expected);
}

#[tokio::test]
async fn vertex_access_blocking_inside_runtime_is_refused() {
    let mint = fake_mint("plain-token", "plain-project");
    let harness = StreamHarness::new(IndexMap::new());
    let config = vertex_config(Arc::clone(&mint), &harness.handles);
    let params = Params::new();
    let error = config
        .access_blocking(&params)
        .err()
        .expect("the runtime is refused");
    assert_provider_failure(&error, 0);
    assert!(matches!(error, GoogleInteractionError::BlockingInRuntime));
    assert!(mint.calls().is_empty(), "the mint never ran");
}
