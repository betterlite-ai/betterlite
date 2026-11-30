#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_request_models::catalog::CatalogError;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::key_context::model_access::{
    FallbackRouteProbe, KeyModelAuthorizer, ModelNameRules, ProbeDenial, RequestModelSource,
};
use betterlite_auth::key_context::view::token_view;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ExceptionCode;
use betterlite_error::proxy_exception::model_access_denied::ModelAccessDeniedProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::{AssembledAuth, KeyContextRule, KeyContextStageInput};
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageFailure, StageInput, dispatch,
};
use crate::auth::auth_model_budgets::SharedViews;
use crate::routes;
use crate::routes::tests::state_for;

const MODEL_ROUTE: &str = "/v1/files";

fn config_with_master_key() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

fn fields(text: &str) -> BTreeMap<String, JsonData> {
    serde_json::from_str(text).expect("the token fields decode")
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let input = StageInput::MasterKey(Some(master_key.clone()));
    let Ok(context) = dispatch(AuthBackend::MasterKey, &input, master_key) else {
        panic!("the master key stage authenticates");
    };
    context
}

struct Names;

#[async_trait]
impl ModelNameRules for Names {
    async fn normalize(&self, request_data: &mut JsonObject) -> Result<(), CatalogError> {
        request_data.insert("model".to_owned(), Json::Text("normalized".to_owned()));
        Ok(())
    }

    async fn resolve_alias(&self, request_data: &mut JsonObject) -> Result<(), CatalogError> {
        request_data.insert("model".to_owned(), Json::Text("aliased".to_owned()));
        Ok(())
    }
}

struct Primary(&'static str);

impl RequestModelSource for Primary {
    fn model(&self, _request_data: &JsonObject) -> Result<RequestedModels, CatalogError> {
        Ok(RequestedModels::One(self.0.to_owned()))
    }
}

struct Authorizer {
    deny: Option<&'static str>,
}

#[async_trait]
impl KeyModelAuthorizer for Authorizer {
    async fn authorize(
        &self,
        model: &RequestedModels,
        _token: &UserAPIKeyAuth,
    ) -> Result<(), EntityModelAccessError> {
        let name = match model {
            RequestedModels::None => String::new(),
            RequestedModels::One(name) => name.clone(),
            RequestedModels::Many(names) => names.join(","),
        };
        if self.deny != Some(name.as_str()) {
            return Ok(());
        }
        Err(EntityModelAccessError::Denied(Box::new(
            ModelAccessDeniedProxyException::new(
                format!("model {name} not allowed"),
                String::new(),
                "key_model_access_denied".to_owned(),
                Some("model".to_owned()),
                ExceptionCode::Status(403),
            ),
        )))
    }
}

struct PermissiveProbe;

#[async_trait]
impl FallbackRouteProbe for PermissiveProbe {
    async fn probe(&self, _model: &str) -> Result<(), ProbeDenial> {
        Ok(())
    }
}

fn rule(deny: Option<&'static str>) -> Arc<KeyContextRule> {
    Arc::new(KeyContextRule {
        auth: Some(AssembledAuth {
            user: None,
            api_key: SecretString::from("sk-test".to_owned()),
            parent_otel_span: None,
            valid_token_dict: fields(r#"{"end_user_id":"u-1"}"#),
            explicit_role: None,
        }),
        end_user: None,
        names: Some(Arc::new(Names)),
        models: Some(Arc::new(Primary("primary"))),
        authorizer: Some(Arc::new(Authorizer { deny })),
        probe: Some(Arc::new(PermissiveProbe)),
        service: None,
        clock: None,
        applied: Mutex::new(None),
    })
}

fn stage_input(rule: Arc<KeyContextRule>, master_key: &SecretString) -> StageInput {
    StageInput::KeyContext(Box::new(KeyContextStageInput {
        context: master_context(master_key),
        rule,
        route: "/v1/chat/completions".to_owned(),
        start_time: Utc::now().fixed_offset(),
        max_end_user_budget_id: None,
        max_fallbacks: 5,
        content_type: Some("application/json".to_owned()),
        body: None,
        views: SharedViews::default(),
    }))
}

#[test]
fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::KeyContext));
    let master_key = SecretString::from("secret-master-key".to_owned());
    let input = stage_input(rule(None), &master_key);
    let Ok(context) = dispatch(AuthBackend::KeyContext, &input, &master_key) else {
        panic!("the B732 constructor dispatches to the production key context stage");
    };
    assert_eq!(context.principal.subject, "master_key");

    let wrong_stage = StageInput::MasterKey(Some(master_key.clone()));
    assert!(matches!(
        dispatch(AuthBackend::KeyContext, &wrong_stage, &master_key),
        Err(StageFailure::Authentication(_))
    ));
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

fn request_to(reached: &Arc<AtomicBool>, body: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(MODEL_ROUTE)
        .header(header::AUTHORIZATION, "Bearer secret-master-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(reached));
    request
}

fn application(rule: Arc<KeyContextRule>) -> Router {
    routes::router(
        state_for(&config_with_master_key()),
        Arc::new(AtomicBool::new(false)),
        Router::new().route(MODEL_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(rule))
}

async fn run_request(rule: Arc<KeyContextRule>, body: &str) -> (StatusCode, String, bool) {
    let reached = Arc::new(AtomicBool::new(false));
    let response = application(rule)
        .oneshot(request_to(&reached, body))
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    (status, text, reached.load(Ordering::Acquire))
}

#[tokio::test]
async fn failure_stops_downstream() {
    let (status, body, reached) =
        run_request(rule(Some("primary")), r#"{"model":"primary"}"#).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        body.contains("\"type\":\"key_model_access_denied\""),
        "{body}"
    );
    assert!(body.contains("\"param\":\"model\""), "{body}");
    assert!(body.contains("\"code\":\"403\""), "{body}");
    assert!(!reached);
}

#[tokio::test]
async fn finished_token_reaches_the_rule() {
    let allowed = rule(None);
    let (status, _body, reached) =
        run_request(Arc::clone(&allowed), r#"{"model":"primary"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert!(reached);
    let applied = allowed
        .applied
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("the stage stores the finished token");
    let view = token_view(&applied);
    assert_eq!(view.end_user_id.as_deref(), Some("u-1"));
    assert_eq!(view.user_role.as_deref(), Some("internal_user"));
    assert!(view.api_key_present);
}

// ten nested override mappings reach the depth cap of 2 * max_fallbacks (5), one more goes past it
fn nesting_body(levels: usize) -> String {
    let mut nested = String::from(r#"{"x":[]}"#);
    for _ in 1..levels {
        nested = format!(r#"{{"x":[{nested}]}}"#);
    }
    format!(r#"{{"model":"primary","fallbacks":[{nested}]}}"#)
}

#[tokio::test]
async fn depth_below_the_cap_passes() {
    let (status, _body, reached) = run_request(rule(None), &nesting_body(10)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(reached);
}

#[tokio::test]
async fn depth_failure_is_a_json_500() {
    let (status, body, reached) = run_request(rule(None), &nesting_body(11)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("\"type\":\"internal_error\""), "{body}");
    assert!(
        body.contains("fallback nesting exceeds the allowed validation depth."),
        "{body}"
    );
    assert!(!reached);
}
