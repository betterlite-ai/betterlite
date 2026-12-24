use std::collections::BTreeMap;
use std::mem;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tokio::sync::Mutex as AsyncMutex;

use super::super::vertex::{CredentialAdapter, KeyAuthAdapter, RelayAdapter};
use crate::pass_through_credentials::{
    PassThroughSecrets, PassthroughEndpointRouter, VertexPassThroughCredentials,
};
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::vertex_passthrough_routes::deps::{
    RelayError, VertexCredentialLookup as _, VertexKeyAuth as _, VertexRelay as _, VertexRelayCall,
};

fn credential_router() -> PassthroughEndpointRouter {
    let mut router = PassthroughEndpointRouter {
        deployments: Vec::new(),
        resolve_provider: Arc::new(|_model: &str, _provider: Option<&str>| None),
        credentials: CredentialSnapshot::default(),
        secrets: PassThroughSecrets {
            environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
            lookup: Arc::new(SecretLookup::environment_only()),
        },
        vertex_by_deployment_key: BTreeMap::new(),
        default_vertex_config: None,
    };
    router.add_vertex_credentials("adroit-crow-413218", "us-central1", None);
    router
}

fn found_project(found: Option<VertexPassThroughCredentials>) -> Option<String> {
    found.and_then(|credentials| credentials.vertex_project)
}

#[rstest]
#[case::named_deployment(
    Some("adroit-crow-413218"),
    Some("us-central1"),
    Some("adroit-crow-413218")
)]
#[case::unknown_pair_takes_the_default(
    Some("other"),
    Some("europe-west1"),
    Some("default-project")
)]
#[case::missing_location_takes_the_default(
    Some("adroit-crow-413218"),
    None,
    Some("default-project")
)]
#[tokio::test]
async fn vertex_credentials_come_from_the_shared_router(
    #[case] project: Option<&str>,
    #[case] location: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut router = credential_router();
    router.set_default_vertex_config(VertexPassThroughCredentials {
        vertex_project: Some("default-project".to_owned()),
        vertex_location: Some("us-east1".to_owned()),
        vertex_credentials: None,
    });
    let adapter = CredentialAdapter {
        router: Arc::new(RwLock::new(router)),
    };

    let found = adapter.credentials(project, location).await;

    assert_eq!(found_project(found).as_deref(), expected);
}

#[tokio::test]
async fn vertex_credentials_are_none_without_a_match_or_a_default() {
    let adapter = CredentialAdapter {
        router: Arc::new(RwLock::new(credential_router())),
    };

    let found = adapter
        .credentials(Some("other"), Some("europe-west1"))
        .await;

    assert!(found.is_none());
}

#[tokio::test]
async fn vertex_credentials_read_writes_made_after_the_adapter_was_built() {
    let router = Arc::new(RwLock::new(credential_router()));
    let adapter = CredentialAdapter {
        router: Arc::clone(&router),
    };
    router
        .write()
        .unwrap()
        .add_vertex_credentials("late-project", "asia-east1", None);

    let found = adapter
        .credentials(Some("late-project"), Some("asia-east1"))
        .await;

    assert_eq!(found_project(found).as_deref(), Some("late-project"));
}

struct Routed {
    endpoint: String,
    target: String,
    custom_headers: HeaderMap,
    is_streaming_request: Option<bool>,
    custom_llm_provider: Option<String>,
    subpath: Option<String>,
    path: String,
    team_id: Option<String>,
}

struct RecordingRoutes {
    routed: Mutex<Vec<Routed>>,
    failure: Option<ProxyException>,
}

#[async_trait]
impl PassThroughRoutes for RecordingRoutes {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        self.routed.lock().unwrap().push(Routed {
            endpoint: params.endpoint,
            target: params.target,
            custom_headers: params.custom_headers,
            is_streaming_request: params.is_streaming_request,
            custom_llm_provider: params.custom_llm_provider,
            subpath: call.subpath.map(str::to_owned),
            path: call.request.uri().path().to_owned(),
            team_id: team_id(call.auth).map(str::to_owned),
        });
        if let Some(failure) = self.failure.clone() {
            return Err(Box::new(failure));
        }
        let mut response = call.response;
        *response.status_mut() = StatusCode::CREATED;
        Ok(response)
    }
}

fn key() -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert(
        "team_id".to_owned(),
        JsonData::String("team-vertex".to_owned()),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn routes(failure: Option<ProxyException>) -> Arc<RecordingRoutes> {
    Arc::new(RecordingRoutes {
        routed: Mutex::new(Vec::new()),
        failure,
    })
}

async fn relay(adapter: &RelayAdapter, is_streaming: bool) -> Result<Response, RelayError> {
    let mut request = Request::builder()
        .uri("/vertex_ai/v1/projects/p/locations/l/publishers/google/models/gemini:generateContent")
        .body(Body::empty())
        .unwrap();
    let mut custom_headers = HeaderMap::new();
    custom_headers.insert("authorization", HeaderValue::from_static("Bearer token"));
    let auth = key();
    adapter
        .relay(VertexRelayCall {
            endpoint: "v1/projects/p/locations/l/publishers/google/models/gemini:generateContent",
            target: "https://us-central1-aiplatform.googleapis.com/v1/projects/p",
            custom_headers,
            is_streaming,
            request: &mut request,
            response: Response::new(Body::empty()),
            auth: &auth,
        })
        .await
}

#[rstest]
#[case::plain(false)]
#[case::streaming(true)]
#[tokio::test]
async fn vertex_relay_builds_the_route_and_returns_its_answer(#[case] is_streaming: bool) {
    let recorded = routes(None);
    let port = Arc::clone(&recorded);
    let adapter = RelayAdapter { routes: port };

    let response = relay(&adapter, is_streaming).await.unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let routed = recorded.routed.lock().unwrap();
    assert_eq!(routed.len(), 1);
    let call = &routed[0];
    assert_eq!(
        call.endpoint,
        "v1/projects/p/locations/l/publishers/google/models/gemini:generateContent"
    );
    assert_eq!(
        call.target,
        "https://us-central1-aiplatform.googleapis.com/v1/projects/p"
    );
    assert_eq!(call.custom_headers["authorization"], "Bearer token");
    assert_eq!(call.is_streaming_request, Some(is_streaming));
    assert!(call.custom_llm_provider.is_none());
    assert!(call.subpath.is_none());
    assert_eq!(
        call.path,
        "/vertex_ai/v1/projects/p/locations/l/publishers/google/models/gemini:generateContent"
    );
    assert_eq!(call.team_id.as_deref(), Some("team-vertex"));
}

#[tokio::test]
async fn vertex_relay_failure_is_the_proxy_exception_unchanged() {
    let failure = ProxyException {
        message: "upstream failed".to_owned(),
        error_type: "internal_server_error".to_owned(),
        param: None,
        code: "502".to_owned(),
        openai_code: Some("502".to_owned()),
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    };
    let adapter = RelayAdapter {
        routes: routes(Some(failure.clone())),
    };

    let relayed = relay(&adapter, false).await;

    let Err(RelayError::Proxy(exception)) = relayed else {
        panic!("the factory's exception comes back as RelayError::Proxy");
    };
    assert_eq!(exception.message, failure.message);
    assert_eq!(exception.code, failure.code);
}

const VERTEX_BODY: &str = r#"{"contents":[]}"#;

#[derive(Deserialize)]
struct SeenKey {
    #[serde(default)]
    api_key: Option<String>,
}

fn master_state() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-master\n")
    .unwrap();
    state_for(&config)
}

fn vertex_request(name: &str, value: &str) -> Request {
    Request::builder()
        .method("POST")
        .uri("/vertex_ai/v1/projects/p/locations/l/publishers/google/models/gemini:generateContent")
        .header(name, value)
        .header("content-type", "application/json")
        .body(Body::from(VERTEX_BODY))
        .unwrap()
}

#[tokio::test]
async fn vertex_key_auth_reads_the_explicit_key_and_keeps_the_request() {
    let adapter = KeyAuthAdapter {
        state: master_state(),
    };
    let mut request = vertex_request("authorization", "Bearer google-access-token");

    let token = adapter
        .authenticate(&SecretString::from("Bearer sk-master"), &mut request)
        .await
        .unwrap();

    let seen: SeenKey = serde_json::from_slice(&serde_json::to_vec(&token).unwrap()).unwrap();
    assert_eq!(seen.api_key.as_deref(), Some("litellm_proxy_master_key"));
    assert_eq!(
        request.headers()["authorization"],
        "Bearer google-access-token"
    );
    let body = to_bytes(mem::take(request.body_mut()), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body, VERTEX_BODY.as_bytes());
}

#[tokio::test]
async fn vertex_key_auth_passes_the_key_failure_through() {
    let adapter = KeyAuthAdapter {
        state: master_state(),
    };
    let mut request = vertex_request("authorization", "Bearer sk-master");

    let failure = adapter
        .authenticate(&SecretString::from("Bearer sk-wrong"), &mut request)
        .await
        .unwrap_err();

    let AuthFailure::Proxy { exception, .. } = failure else {
        panic!("an unknown key without a database is the validation's ProxyException");
    };
    assert_eq!(exception.message, "No connected db.");
}

// LiteLLM's direct call leaves these Security parameters unset, so a provider or custom key header never stands in for an empty explicit key
#[rstest]
#[case::custom_key("x-litellm-api-key")]
#[case::azure("api-key")]
#[case::anthropic("x-api-key")]
#[case::google("x-goog-api-key")]
#[case::apim("ocp-apim-subscription-key")]
#[tokio::test]
async fn vertex_key_auth_ignores_the_request_key_headers(#[case] name: &str) {
    let adapter = KeyAuthAdapter {
        state: master_state(),
    };
    let mut request = vertex_request(name, "sk-master");

    let checked = adapter
        .authenticate(&SecretString::from(""), &mut request)
        .await;

    assert!(checked.is_err());
    assert_eq!(request.headers()[name], "sk-master");
}

#[tokio::test]
async fn vertex_key_auth_reads_the_explicit_key_past_an_empty_custom_key_header() {
    let adapter = KeyAuthAdapter {
        state: master_state(),
    };
    let mut request = vertex_request("x-litellm-api-key", "");

    let token = adapter
        .authenticate(&SecretString::from("Bearer sk-master"), &mut request)
        .await
        .unwrap();

    let seen: SeenKey = serde_json::from_slice(&serde_json::to_vec(&token).unwrap()).unwrap();
    assert_eq!(seen.api_key.as_deref(), Some("litellm_proxy_master_key"));
    assert_eq!(request.headers()["x-litellm-api-key"], "");
}
