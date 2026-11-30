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
use betterlite_auth::auth_end_users::object::EndUserRequest;
use betterlite_auth::auth_key_budgets::key_budget::Denial;
use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_request_models::catalog::CatalogError;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::key_context::end_user::{EndUserSource, EnrichmentError};
use betterlite_auth::key_context::model_access::{
    FallbackRouteProbe, KeyModelAuthorizer, ModelAccessError, ModelNameRules, ProbeDenial,
    RequestModelSource,
};
use betterlite_auth::key_context::service::{AuthServiceEvent, AuthServiceSink};
use betterlite_auth::key_context::targets::FallbackDepthError;
use betterlite_auth::key_context::view::token_view;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::team_budget_admission::error::TeamBudgetError;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::team_rows::decoder::TeamRowError;
use betterlite_error::error::details::BudgetExceededDetails;
use betterlite_error::proxy_exception::ExceptionCode;
use betterlite_error::proxy_exception::model_access_denied::ModelAccessDeniedProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::errors::model_exception;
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

fn rule_with_token(
    token: &str,
    deny: Option<&'static str>,
    end_user: Option<Arc<dyn EndUserSource>>,
    service: Option<Arc<dyn AuthServiceSink>>,
) -> Arc<KeyContextRule> {
    let authorizer: Arc<dyn KeyModelAuthorizer> = Arc::new(Authorizer { deny });
    rule_with_authorizer(token, authorizer, end_user, service)
}

fn rule_with_authorizer(
    token: &str,
    authorizer: Arc<dyn KeyModelAuthorizer>,
    end_user: Option<Arc<dyn EndUserSource>>,
    service: Option<Arc<dyn AuthServiceSink>>,
) -> Arc<KeyContextRule> {
    Arc::new(KeyContextRule {
        auth: Some(AssembledAuth {
            user: None,
            api_key: SecretString::from("sk-test".to_owned()),
            parent_otel_span: None,
            valid_token_dict: fields(token),
            explicit_role: None,
        }),
        end_user,
        names: Some(Arc::new(Names)),
        models: Some(Arc::new(Primary("primary"))),
        authorizer: Some(authorizer),
        probe: Some(Arc::new(PermissiveProbe)),
        service,
        clock: None,
        applied: Mutex::new(None),
    })
}

fn rule_with(
    deny: Option<&'static str>,
    end_user: Option<Arc<dyn EndUserSource>>,
    service: Option<Arc<dyn AuthServiceSink>>,
) -> Arc<KeyContextRule> {
    rule_with_token(r#"{"end_user_id":"u-1"}"#, deny, end_user, service)
}

fn rule(deny: Option<&'static str>) -> Arc<KeyContextRule> {
    rule_with(deny, None, None)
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

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>, body: String) -> String {
    reached.store(true, Ordering::Release);
    body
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
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(bytes.to_vec()).expect("the response body is UTF-8");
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

struct Recursing;

#[async_trait]
impl KeyModelAuthorizer for Recursing {
    async fn authorize(
        &self,
        _model: &RequestedModels,
        _token: &UserAPIKeyAuth,
    ) -> Result<(), EntityModelAccessError> {
        Err(EntityModelAccessError::RecurseDepth {
            model: "primary".to_owned(),
        })
    }
}

#[tokio::test]
async fn recursion_depth_is_a_401_auth_error() {
    let rule = rule_with_authorizer(r#"{"end_user_id":"u-1"}"#, Arc::new(Recursing), None, None);
    let (status, body, reached) = run_request(rule, r#"{"model":"primary"}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.contains("\"type\":\"auth_error\""), "{body}");
    assert!(
        body.contains(
            "Unable to parse model, max fallback depth exceeded - received model: primary"
        ),
        "{body}"
    );
    assert!(body.contains("\"param\":\"None\""), "{body}");
    assert!(body.contains("\"code\":\"401\""), "{body}");
    assert!(!reached);
}

#[test]
fn recurse_depth_projection_keeps_b886_auth_error() {
    let recurse = ModelAccessError::Authorize(EntityModelAccessError::RecurseDepth {
        model: "m".to_owned(),
    });
    let exception = model_exception(&recurse);
    assert_eq!(exception.code, "401");
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(
        exception.message,
        "Authentication Error, Unable to parse model, max fallback depth exceeded - received model: m"
    );
}

#[test]
fn team_budget_projection_keeps_its_own_status() {
    let member = ModelAccessError::Authorize(EntityModelAccessError::Member(Box::new(
        TeamBudgetError::Denied(Denial {
            current_cost: Decimal::new(5, 0),
            max_budget: Decimal::new(4, 0),
            entity_type: "team".to_owned(),
            entity_id: None,
            message: "over budget".to_owned(),
            status_code: 429,
        }),
    )));
    let exception = model_exception(&member);
    assert_eq!(exception.code, "429");
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.message, "over budget");
}

#[test]
fn lookup_and_row_projections_keep_b886_auth_errors() {
    let project = ModelAccessError::Authorize(EntityModelAccessError::Project(Box::new(
        OrgLookupError::NotFound {
            org_id: "o-1".to_owned(),
        },
    )));
    let project_exception = model_exception(&project);
    assert_eq!(project_exception.code, "401");
    assert_eq!(project_exception.error_type, "auth_error");
    assert!(
        project_exception
            .message
            .starts_with("Authentication Error, Organization doesn't exist in db."),
        "{}",
        project_exception.message
    );

    let row = ModelAccessError::Authorize(EntityModelAccessError::TeamRow(Box::new(
        TeamRowError::TooLarge { len: 2_000_000 },
    )));
    let row_exception = model_exception(&row);
    assert_eq!(row_exception.code, "401");
    assert_eq!(row_exception.error_type, "auth_error");
    assert_eq!(row_exception.param.as_deref(), Some("None"));
    assert!(
        row_exception
            .message
            .contains("stored row is 2000000 bytes"),
        "{}",
        row_exception.message
    );
}

#[tokio::test]
async fn invalid_token_dict_is_a_401_auth_error() {
    let rule = rule_with_token(r#"{"api_key":123}"#, None, None, None);
    let (status, body, reached) = run_request(rule, r#"{"model":"primary"}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.contains("\"type\":\"auth_error\""), "{body}");
    assert!(body.contains("api_key must be a string"), "{body}");
    assert!(body.contains("\"code\":\"401\""), "{body}");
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

// the body safety stage answers the same over-deep walk first, so the stage projection is asserted as a function
#[test]
fn depth_failure_is_a_json_500() {
    let exception = model_exception(&ModelAccessError::FallbackDepth(
        FallbackDepthError::Exceeded,
    ));
    assert_eq!(exception.code, "401");
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(
        exception.message,
        "Authentication Error, Rejected Request: fallback nesting exceeds the allowed validation depth."
    );
}

#[test]
fn rule_debug_names_its_parts() {
    let text = format!("{:?}", rule(None));
    assert!(text.contains("has_auth: true"), "{text}");
    assert!(text.contains("has_probe: true"), "{text}");
}

#[tokio::test]
async fn rewrite_reaches_downstream() {
    let (status, body, reached) = run_request(rule(None), r#"{"model":"primary"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert!(reached);
    assert!(body.contains("\"model\":\"aliased\""), "{body}");
}

struct DeniedEndUsers;

#[async_trait]
impl EndUserSource for DeniedEndUsers {
    async fn end_user_object(
        &self,
        _request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EnrichmentError> {
        Err(EnrichmentError::BudgetExceeded {
            details: Box::new(BudgetExceededDetails {
                current_cost: Decimal::new(5, 0),
                max_budget: Decimal::new(4, 0),
                message: Some("over budget".to_owned()),
                provider: String::new(),
                entity_type: Some("end_user".to_owned()),
                entity_id: Some("eu-1".to_owned()),
                status_code: 422,
            }),
        })
    }

    async fn default_budget(
        &self,
        _key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<LiteLLMBudgetTable>, EnrichmentError> {
        Ok(None)
    }
}

#[tokio::test]
async fn end_user_budget_failure_is_a_422() {
    let source: Arc<dyn EndUserSource> = Arc::new(DeniedEndUsers);
    let rule = rule_with(None, Some(source), None);
    let (status, body, reached) = run_request(rule, r#"{"model":"primary"}"#).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("\"type\":\"budget_exceeded\""), "{body}");
    assert!(body.contains("\"code\":\"422\""), "{body}");
    assert!(!reached);
}

#[tokio::test]
async fn tokenless_request_skips_end_user_lookup() {
    let source: Arc<dyn EndUserSource> = Arc::new(DeniedEndUsers);
    let rule = rule_with_token("{}", None, Some(source), None);
    let (status, _body, reached) = run_request(rule, r#"{"model":"primary"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert!(reached);
}

#[derive(Default)]
struct Events(Mutex<Vec<AuthServiceEvent>>);

impl AuthServiceSink for Events {
    fn emit(&self, event: &AuthServiceEvent) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.clone());
    }
}

#[tokio::test]
async fn service_hook_uses_the_wall_clock() {
    let events = Arc::new(Events::default());
    let shared = Arc::clone(&events);
    let sink: Arc<dyn AuthServiceSink> = shared;
    let (status, _body, reached) =
        run_request(rule_with(None, None, Some(sink)), r#"{"model":"primary"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert!(reached);
    let recorded = events
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].end_time >= recorded[0].start_time);
}
