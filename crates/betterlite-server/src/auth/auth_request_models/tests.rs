#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{HeaderName, HeaderValue, Request, StatusCode, header};
use axum::routing::post;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use betterlite_auth::auth_request_models::MODEL_ROUTING_HEADER_NAME;
use betterlite_auth::auth_request_models::catalog::{
    CatalogError, Collaborators, DeploymentRecord, ModelCatalog, RequestModelResolver,
};
use betterlite_auth::auth_request_models::sources::{
    DispatchContext, RequestSnapshot, request_model_candidates,
};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;
use tower::ServiceExt as _;

use crate::auth::auth_context_sources::model_stage_input;
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageFailure, StageInput, dispatch,
};
use crate::auth::{headers_json, query_json, resolver_stage_input};
use crate::error_body::AuthenticationFailure;
use crate::routes;
use crate::routes::tests::state_for;

use super::{CoreDecoders, RequestModelStageInput};

#[derive(Debug, Default)]
struct FakeCatalog {
    resolved: BTreeMap<String, String>,
    failing: bool,
}

impl ModelCatalog for FakeCatalog {
    fn resolve_model_name(&self, model_id: &str) -> Result<Option<String>, CatalogError> {
        if self.failing {
            return Err(CatalogError::InvalidDeployment);
        }
        Ok(self.resolved.get(model_id).cloned())
    }

    fn deployment(&self, _deployment_id: &str) -> Result<Option<DeploymentRecord>, CatalogError> {
        Ok(None)
    }

    fn model_names(&self) -> Result<BTreeSet<String>, CatalogError> {
        if self.failing {
            return Err(CatalogError::InvalidDeployment);
        }
        Ok(BTreeSet::new())
    }

    fn model_list(&self) -> Result<Vec<DeploymentRecord>, CatalogError> {
        Ok(Vec::new())
    }
}

#[derive(Debug)]
struct FailingCatalog;

impl ModelCatalog for FailingCatalog {
    fn resolve_model_name(&self, _model_id: &str) -> Result<Option<String>, CatalogError> {
        Err(CatalogError::InvalidDeployment)
    }

    fn deployment(&self, _deployment_id: &str) -> Result<Option<DeploymentRecord>, CatalogError> {
        Err(CatalogError::InvalidDeployment)
    }

    fn model_names(&self) -> Result<BTreeSet<String>, CatalogError> {
        Err(CatalogError::InvalidDeployment)
    }

    fn model_list(&self) -> Result<Vec<DeploymentRecord>, CatalogError> {
        Err(CatalogError::InvalidDeployment)
    }
}

fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the fixture parses")
}

fn config_with_master_key(master_key: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("general_settings:\n  master_key: {master_key}\n"))
    .expect("the test config loads")
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let input = StageInput::MasterKey(Some(master_key.clone()));
    match dispatch(AuthBackend::MasterKey, &input, master_key) {
        Ok(context) => context,
        Err(StageFailure::Authentication(_)) => panic!("the master key stage authenticates"),
        Err(
            StageFailure::ModelAccess(_)
            | StageFailure::EntityModelAccess(_)
            | StageFailure::AuthModelGrants(_)
            | StageFailure::AuthRequestPolicy(_)
            | StageFailure::ResourceGrants(_)
            | StageFailure::Pricing(_)
            | StageFailure::TagBudgets(_)
            | StageFailure::RequestBodySafety(_)
            | StageFailure::JwtPermissions(_)
            | StageFailure::VirtualKeyRoutes(_)
            | StageFailure::KeyBudgets(_)
            | StageFailure::ModelBudgets(_)
            | StageFailure::TeamBudgets(_)
            | StageFailure::OrganizationRoutePolicy(_)
            | StageFailure::AuthRoutePolicy(_)
            | StageFailure::OrgLookup(_)
            | StageFailure::EndUsers(_)
            | StageFailure::AuthPolicySupport(_)
            | StageFailure::ModelGrants(_)
            | StageFailure::KeyLookup(_)
            | StageFailure::TenantBudgets(_)
            | StageFailure::EndUserIdentity(_)
            | StageFailure::TrustedNetwork(_)
            | StageFailure::AuthContextSources(_)
            | StageFailure::JwtKeys(_)
            | StageFailure::JwtVerification(_)
            | StageFailure::JwtTeamSelection(_)
            | StageFailure::JwtDbTeams(_)
            | StageFailure::OauthTokens(_)
            | StageFailure::AuthCommonChecks(_)
            | StageFailure::KeyContext(_)
            | StageFailure::AuthHeaders(_)
            | StageFailure::BudgetAdmissionHandoff(_)
            | StageFailure::AuthAdmission(_)
            | StageFailure::CentralAuthChecks(_)
            | StageFailure::Unhandled,
        ) => panic!("the master key stage runs no other auth check"),
    }
}

fn stage_input(
    context: AuthContext,
    route: &str,
    body: &str,
    resolver: Arc<RequestModelResolver>,
) -> RequestModelStageInput {
    RequestModelStageInput {
        context,
        route: route.to_owned(),
        body: object(body),
        headers: None,
        query: None,
        endpoint_marker: None,
        path_params: BTreeSet::new(),
        team_id: None,
        resolver,
    }
}

fn resolver_with(catalog: FakeCatalog) -> Arc<RequestModelResolver> {
    Arc::new(RequestModelResolver {
        catalog: Arc::new(catalog),
        decoders: Arc::new(CoreDecoders),
    })
}

fn candidates_with_catalog(body: &JsonObject, catalog: &dyn ModelCatalog) -> Vec<String> {
    let path_params = BTreeSet::new();
    let request = RequestSnapshot {
        route: "/files",
        body,
        headers: None,
        query: None,
        dispatch: DispatchContext {
            endpoint_marker: None,
            path_params: &path_params,
        },
        team_id: None,
    };
    let decoders = CoreDecoders;
    let collaborators = Collaborators {
        catalog: Some(catalog),
        decoders: &decoders,
    };
    request_model_candidates(&request, &collaborators).expect("the catalog lookup succeeds")
}

fn managed(text: &str) -> String {
    URL_SAFE_NO_PAD.encode(text)
}

#[test]
fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::AuthRequestModels));
    let config = config_with_master_key("secret-master-key");
    let app = state_for(&config);
    let master_key = SecretString::from("secret-master-key".to_owned());
    let request_stage = stage_input(
        master_context(&master_key),
        "/v1/chat/completions",
        r#"{"model": "gpt-4"}"#,
        Arc::clone(&app.auth_request_models.resolver),
    );
    let input = StageInput::AuthRequestModels(Box::new(request_stage));
    let Ok(forwarded) = dispatch(AuthBackend::AuthRequestModels, &input, &master_key) else {
        panic!("the B732 constructor dispatches to the production model stage");
    };
    assert_eq!(forwarded.principal.subject, "master_key");
    let failing = Arc::new(RequestModelResolver {
        catalog: Arc::new(FailingCatalog),
        decoders: Arc::new(CoreDecoders),
    });
    let context = master_context(&master_key);
    let request = Request::builder()
        .method("POST")
        .uri("/azure/gpt-4/chat/completions")
        .body(Body::from(r#"{"model": "gpt-4"}"#))
        .expect("the request builds");
    assert!(matches!(
        resolver_stage_input(
            AuthBackend::AuthRequestModels,
            &request,
            Some(&context),
            &failing,
        ),
        Err(StageFailure::Authentication(failure))
            if matches!(*failure, AuthenticationFailure::Missing)
    ));
}

async fn mark_reached(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

fn azure_request(
    reached: &Arc<AtomicBool>,
    resolver: Option<Arc<RequestModelResolver>>,
) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri("/azure/gpt-4/chat/completions")
        .header(header::AUTHORIZATION, "Bearer secret-master-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"model": "gpt-4"}"#))
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(reached));
    if let Some(custom) = resolver {
        request.extensions_mut().insert(custom);
    }
    request
}

#[tokio::test]
async fn failure_stops_downstream() {
    let config = config_with_master_key("secret-master-key");
    let reached = Arc::new(AtomicBool::new(false));
    let chat = Router::new().route("/azure/{model}/chat/completions", post(mark_reached));
    let application = routes::router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        chat,
        Router::new(),
    );
    let passing = application
        .clone()
        .oneshot(azure_request(&reached, None))
        .await
        .expect("the request reaches the router");
    assert_eq!(passing.status(), StatusCode::OK);
    assert!(reached.load(Ordering::Acquire));
    reached.store(false, Ordering::Release);
    let failing = Arc::new(RequestModelResolver {
        catalog: Arc::new(FailingCatalog),
        decoders: Arc::new(CoreDecoders),
    });
    let response = application
        .oneshot(azure_request(&reached, Some(failing)))
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the error body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the error body is UTF-8");
    assert_eq!(text, "Internal Server Error");
    assert!(!reached.load(Ordering::Acquire));
}

#[test]
fn legacy_then_unified_then_video() {
    let legacy = format!("file-{}", managed("litellm:file-1;model,legacy-model"));
    let unified = managed("litellm_proxy:file;unified_id,u;target_model_names,a,b;model_id,mid");
    let video = format!(
        "video_{}",
        managed("litellm:custom_llm_provider:az;model_id:video-model;video_id:v1")
    );
    let body = object(&format!(
        r#"{{"file_id": "{legacy}", "batch_id": "{unified}", "video_id": "{video}"}}"#
    ));
    let catalog = FakeCatalog {
        resolved: BTreeMap::from([
            ("mid".to_owned(), "unified-group".to_owned()),
            ("video-model".to_owned(), "video-group".to_owned()),
        ]),
        failing: false,
    };
    assert_eq!(
        candidates_with_catalog(&body, &catalog),
        ["legacy-model", "a", "b", "unified-group", "video-group"]
    );
}

#[test]
fn malformed_id_next_decoder() {
    let legacy_only = format!("file-{}", managed("litellm:file-1;model,legacy-model"));
    let unified_only = managed("litellm_proxy:file;unified_id,u;model_id,mid");
    let body = object(&format!(
        r#"{{"file_id": "{legacy_only}", "batch_id": "{unified_only}"}}"#
    ));
    let catalog = FakeCatalog {
        resolved: BTreeMap::from([("mid".to_owned(), "unified-group".to_owned())]),
        failing: false,
    };
    assert_eq!(
        candidates_with_catalog(&body, &catalog),
        ["legacy-model", "unified-group"]
    );
}

#[test]
fn unknown_model_id_kept() {
    let video = format!(
        "video_{}",
        managed("litellm:custom_llm_provider:az;model_id:unknown-model;video_id:v1")
    );
    let body = object(&format!(r#"{{"video_id": "{video}"}}"#));
    let catalog = FakeCatalog::default();
    assert_eq!(candidates_with_catalog(&body, &catalog), ["unknown-model"]);
}

#[test]
fn resolver_error_debug_kept() {
    let video = format!(
        "video_{}",
        managed("litellm:custom_llm_provider:az;model_id:unknown-model;video_id:v1")
    );
    let body = object(&format!(r#"{{"video_id": "{video}"}}"#));
    let catalog = FakeCatalog {
        resolved: BTreeMap::new(),
        failing: true,
    };
    assert_eq!(candidates_with_catalog(&body, &catalog), ["unknown-model"]);
}

#[test]
fn video_character_field_specific() {
    let video = format!(
        "video_{}",
        managed("litellm:custom_llm_provider:az;model_id:video-model;video_id:v1")
    );
    let character = format!(
        "character_{}",
        managed("litellm:custom_llm_provider:az;model_id:character-model;character_id:c1")
    );
    let catalog = FakeCatalog {
        resolved: BTreeMap::from([
            ("video-model".to_owned(), "video-group".to_owned()),
            ("character-model".to_owned(), "character-group".to_owned()),
        ]),
        failing: false,
    };
    let paired = object(&format!(
        r#"{{"video_id": "{video}", "character_id": "{character}"}}"#
    ));
    assert_eq!(
        candidates_with_catalog(&paired, &catalog),
        ["video-group", "character-group"]
    );
    let swapped = object(&format!(
        r#"{{"video_id": "{character}", "character_id": "{video}"}}"#
    ));
    assert!(candidates_with_catalog(&swapped, &catalog).is_empty());
}

#[test]
fn empty_and_nonstring_ids_yield_no_hints() {
    let body = object(r#"{"file_id": "", "batch_id": 7, "video_id": null}"#);
    assert!(candidates_with_catalog(&body, &FakeCatalog::default()).is_empty());
}

#[test]
fn request_headers_and_query_reach_the_stage() {
    let mut request = Request::builder()
        .uri("/files/list?model=x%20y&target_model_names=batch")
        .header(MODEL_ROUTING_HEADER_NAME, "gpt-4")
        .body(Body::empty())
        .expect("the request builds");
    request.headers_mut().insert(
        "x-binary",
        HeaderValue::from_bytes(&[0xff, 0xfe]).expect("opaque bytes are a valid header value"),
    );
    let headers = headers_json(request.headers());
    assert_eq!(headers.len(), 1);
    assert_eq!(
        headers.get(MODEL_ROUTING_HEADER_NAME),
        Some(&Json::Text("gpt-4".to_owned()))
    );
    let query = query_json(request.uri().query());
    assert_eq!(query.len(), 2);
    assert_eq!(query.get("model"), Some(&Json::Text("x y".to_owned())));
    assert_eq!(
        query.get("target_model_names"),
        Some(&Json::Text("batch".to_owned()))
    );
    assert!(query_json(None).is_empty());
    let master_key = SecretString::from("secret-master-key".to_owned());
    let resolver = resolver_with(FakeCatalog::default());
    let stage = model_stage_input(&request, master_context(&master_key), &resolver);
    assert_eq!(stage.route, "/files/list");
    assert_eq!(stage.headers, Some(headers));
    assert_eq!(stage.query, Some(query));
    assert!(stage.body.is_empty());
    assert!(stage.path_params.is_empty());
    assert_eq!(stage.endpoint_marker, None);
    assert_eq!(stage.team_id, None);
}

#[test]
fn credentials_stay_out_of_the_stage_input() {
    let request = Request::builder()
        .uri("/files/list?api_key=sk-query-secret")
        .header(header::AUTHORIZATION, "Bearer super-secret-key")
        .body(Body::empty())
        .expect("the request builds");
    let master_key = SecretString::from("secret-master-key".to_owned());
    let resolver = resolver_with(FakeCatalog::default());
    let stage = model_stage_input(&request, master_context(&master_key), &resolver);
    let debug = format!("{stage:?}");
    assert!(!debug.contains("super-secret-key"));
    assert!(!debug.contains("sk-query-secret"));
    assert!(stage.headers.is_some_and(|headers| headers.is_empty()));
    assert!(stage.query.is_some_and(|query| query.is_empty()));
}

#[test]
fn non_utf8_model_header_keeps_its_latin1_value() {
    let mut request = Request::builder()
        .uri("/files/list")
        .body(Body::empty())
        .expect("the request builds");
    request.headers_mut().insert(
        HeaderName::from_static(MODEL_ROUTING_HEADER_NAME),
        HeaderValue::from_bytes(b"gpt-\xff").expect("opaque bytes are a valid header value"),
    );
    let headers = headers_json(request.headers());
    assert_eq!(
        headers.get(MODEL_ROUTING_HEADER_NAME),
        Some(&Json::Text("gpt-\u{ff}".to_owned()))
    );
}
