#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Extension;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::agent_policy::inference::InferenceModelKind;
use betterlite_auth::auth_admission::input::{CentralChecksGate, CommonChecksRun};
use betterlite_auth::auth_admission::ports::ManagedAdmission;
use betterlite_auth::auth_request_models::catalog::CatalogError;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::central_auth_checks::input::EndUserIdResolution;
use betterlite_auth::key_context::model_access::ModelNameRules;
use betterlite_auth::managed_admission::error::AdmissionError;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::rule::{AuthAdmissionRule, AuthAdmissionStageInput};
use super::stage_input;
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageFailure, StageInput, dispatch,
};
use crate::auth::prefetch_stage;
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;

// a recognized route, so the auth chain runs before the marking handler
const MODEL_ROUTE: &str = "/v1/files";
const CHAT_ROUTE: &str = "/v1/chat/completions";
const MASTER_KEY: &str = "secret-master-key";
const PLAIN_KEY: &str = r#"{"user_id":"user-1","api_key":"sk-plain"}"#;

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

// general_settings.allow_requests_on_db_unavailable, the switch B757's outage recovery reads
fn outage_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "general_settings:\n  master_key: secret-master-key\n  allow_requests_on_db_unavailable: true\n",
    )
    .expect("the outage test config loads")
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let input = StageInput::MasterKey(Some(master_key.clone()));
    let Ok(context) = dispatch(AuthBackend::MasterKey, &input, master_key) else {
        panic!("the master key stage authenticates");
    };
    context
}

fn key() -> UserAPIKeyAuth {
    let JsonData::Object(fields) =
        serde_json::from_str(PLAIN_KEY).expect("the key fixture decodes")
    else {
        panic!("the key fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture constructs")
}

fn proxy_exception(message: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: "auth_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(401),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// PrismaDBExceptionHandler.is_database_connection_error: the protected block delegates this to B757
fn no_db_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: "No DB Connected".to_owned(),
        error_type: "no_db_connection".to_owned(),
        param: None,
        code: ExceptionCode::Status(400),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

struct Names;

#[async_trait]
impl ModelNameRules for Names {
    async fn normalize(&self, _request_data: &mut JsonObject) -> Result<(), CatalogError> {
        Ok(())
    }

    async fn resolve_alias(&self, _request_data: &mut JsonObject) -> Result<(), CatalogError> {
        Ok(())
    }
}

struct RefusingNames;

#[async_trait]
impl ModelNameRules for RefusingNames {
    async fn normalize(&self, _request_data: &mut JsonObject) -> Result<(), CatalogError> {
        Err(CatalogError::InvalidDeployment)
    }

    async fn resolve_alias(&self, _request_data: &mut JsonObject) -> Result<(), CatalogError> {
        Ok(())
    }
}

struct Managed;

#[async_trait]
impl ManagedAdmission for Managed {
    async fn admit(&self, _auth: &mut UserAPIKeyAuth) -> Result<(), AdmissionError> {
        Ok(())
    }

    async fn prepare(
        &self,
        _auth: &mut UserAPIKeyAuth,
        _target_name: &str,
        _billable: bool,
    ) -> Result<(), AdmissionError> {
        Ok(())
    }
}

struct EndUsers;

#[async_trait]
impl EndUserIdResolution for EndUsers {
    fn raw_id(&self, _body: &JsonObject, _headers: &HeaderMap) -> Option<String> {
        None
    }

    async fn resolve(
        &self,
        _raw: Option<&str>,
        _key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<String>, CentralChecksError> {
        Ok(None)
    }
}

struct RefusingEndUsers;

#[async_trait]
impl EndUserIdResolution for RefusingEndUsers {
    fn raw_id(&self, _body: &JsonObject, _headers: &HeaderMap) -> Option<String> {
        Some(String::from("ghost"))
    }

    async fn resolve(
        &self,
        _raw: Option<&str>,
        _key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<String>, CentralChecksError> {
        Err(CentralChecksError::http(
            String::from("no such end user"),
            400,
        ))
    }
}

// the centralized checks the admission calls once, answering the failure a case installs
struct Gate {
    failure: Option<ProxyException>,
    runs: AtomicUsize,
}

impl Gate {
    fn passing() -> Self {
        Self {
            failure: None,
            runs: AtomicUsize::new(0),
        }
    }

    fn failing(failure: ProxyException) -> Self {
        Self {
            failure: Some(failure),
            runs: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl CentralChecksGate for Gate {
    async fn run(&self, _request: CommonChecksRun<'_>) -> Result<(), CentralChecksError> {
        self.runs.fetch_add(1, Ordering::AcqRel);
        if let Some(failure) = &self.failure {
            return Err(CentralChecksError::Proxy(Box::new(failure.clone())));
        }
        Ok(())
    }
}

fn resolve_model(
    _body: Option<&str>,
    _cli: Option<&str>,
    _endpoint: Option<&str>,
    _kind: InferenceModelKind,
) -> Option<String> {
    None
}

fn rule(state: Arc<ServerState>, gate: Arc<Gate>) -> Arc<AuthAdmissionRule> {
    let names: Arc<dyn ModelNameRules> = Arc::new(Names);
    let end_users: Arc<dyn EndUserIdResolution> = Arc::new(EndUsers);
    build_rule(state, gate, names, end_users)
}

fn build_rule(
    state: Arc<ServerState>,
    gate: Arc<Gate>,
    names: Arc<dyn ModelNameRules>,
    end_users: Arc<dyn EndUserIdResolution>,
) -> Arc<AuthAdmissionRule> {
    let managed: Arc<dyn ManagedAdmission> = Arc::new(Managed);
    Arc::new(AuthAdmissionRule {
        auth: key(),
        api_key: SecretString::from("sk-test".to_owned()),
        force_virtual_key_checks: false,
        path_model: None,
        path_model_name: None,
        cli_model: None,
        registry: Arc::new(PassThroughRegistry {
            root_path: String::new(),
            registrations: Vec::new(),
        }),
        names,
        resolve_model: Arc::new(resolve_model),
        managed: Some(managed),
        checks: gate,
        end_users,
        state,
        applied: Mutex::new(None),
        recovered: AtomicBool::new(false),
    })
}

fn applied(rule: &AuthAdmissionRule) -> Option<UserAPIKeyAuth> {
    rule.applied
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

#[tokio::test]
async fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::AuthAdmission));

    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let config = config();
    let state = state_for(&config);
    let gate = Arc::new(Gate::passing());
    let injected = rule(Arc::clone(&state), Arc::clone(&gate));
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(&injected));
    request.extensions_mut().insert(state);
    let body = Bytes::from_static(br#"{"model":"gpt-4"}"#);
    let Ok(staged) = stage_input(&request, Some(&context), Some(&body)) else {
        panic!("the B732 constructor builds the admission stage input");
    };
    let Ok(StageInput::AuthAdmission(admission)) = prefetch_stage(staged).await else {
        panic!("the installed admission stage forwards the request");
    };
    let Ok(forwarded) = dispatch(
        AuthBackend::AuthAdmission,
        &StageInput::AuthAdmission(admission),
        &master_key,
    ) else {
        panic!("the B732 constructor dispatches to the production admission stage");
    };
    assert_eq!(forwarded.principal.subject, "master_key");
    assert_eq!(
        gate.runs.load(Ordering::Acquire),
        1,
        "the composition runs the centralized checks exactly once"
    );
    assert!(
        applied(&injected).is_some(),
        "the stage keeps the token the admission produced"
    );
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

fn application(config: &Config, rule: Arc<AuthAdmissionRule>) -> Router {
    routes::router(
        state_for(config),
        Arc::new(AtomicBool::new(false)),
        Router::new().route(MODEL_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(rule))
}

fn request_to(reached: &Arc<AtomicBool>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(MODEL_ROUTE)
        .header(header::AUTHORIZATION, "Bearer secret-master-key")
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(reached));
    request
}

// The router's answer for a rule built by a case, with whether the marking handler ran.
async fn response_for(rule: Arc<AuthAdmissionRule>) -> (StatusCode, String, bool) {
    let reached = Arc::new(AtomicBool::new(false));
    let response = application(&config(), rule)
        .oneshot(request_to(&reached))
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
    let reached = Arc::new(AtomicBool::new(false));
    let state = state_for(&config());
    let gate = Arc::new(Gate::failing(proxy_exception(
        "the admission checks rejected this key",
    )));
    let response = application(&config(), rule(Arc::clone(&state), Arc::clone(&gate)))
        .oneshot(request_to(&reached))
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    assert!(
        text.contains("the admission checks rejected this key"),
        "{text}"
    );
    assert!(text.contains("\"type\":\"auth_error\""), "{text}");
    assert!(text.contains("\"code\":\"401\""), "{text}");
    assert!(!reached.load(Ordering::Acquire));
}

#[tokio::test]
async fn model_rewrite_failure_answers_a_bare_500() {
    let state = state_for(&config());
    let rule = build_rule(
        Arc::clone(&state),
        Arc::new(Gate::passing()),
        Arc::new(RefusingNames),
        Arc::new(EndUsers),
    );
    let (status, text, reached) = response_for(rule).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text, "Internal Server Error");
    assert!(!reached);
}

#[tokio::test]
async fn end_user_failure_answers_its_exception() {
    let state = state_for(&config());
    let rule = build_rule(
        Arc::clone(&state),
        Arc::new(Gate::passing()),
        Arc::new(Names),
        Arc::new(RefusingEndUsers),
    );
    let (status, text, reached) = response_for(rule).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(text.contains("no such end user"), "{text}");
    assert!(!reached);
}

#[tokio::test]
async fn db_outage_setting_recovers_the_protected_block() {
    let state = state_for(&outage_config());
    let gate = Arc::new(Gate::failing(no_db_exception()));
    let injected = rule(Arc::clone(&state), Arc::clone(&gate));
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(&injected));
    request.extensions_mut().insert(state);
    let body = Bytes::from_static(br#"{"model":"gpt-4"}"#);
    let Ok(staged) = stage_input(&request, Some(&context), Some(&body)) else {
        panic!("the B732 constructor builds the admission stage input");
    };
    let Ok(StageInput::AuthAdmission(_stage)) = prefetch_stage(staged).await else {
        panic!("allow_requests_on_db_unavailable recovers the failed common checks");
    };
    assert_eq!(
        gate.runs.load(Ordering::Acquire),
        1,
        "the outage recovery happens after the checks ran once"
    );
    assert!(
        applied(&injected).is_some(),
        "the restricted outage identity replaces the caller's token"
    );
}

#[tokio::test]
async fn db_error_without_the_outage_setting_is_rejected() {
    let state = state_for(&config());
    let gate = Arc::new(Gate::failing(no_db_exception()));
    let injected = rule(Arc::clone(&state), Arc::clone(&gate));
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(&injected));
    request.extensions_mut().insert(state);
    let body = Bytes::from_static(br#"{"model":"gpt-4"}"#);
    let Ok(staged) = stage_input(&request, Some(&context), Some(&body)) else {
        panic!("the B732 constructor builds the admission stage input");
    };
    let Err(failure) = prefetch_stage(staged).await else {
        panic!("without allow_requests_on_db_unavailable a database error rejects the request");
    };
    assert!(
        matches!(failure, StageFailure::AuthAdmission(_)),
        "the rejection keeps the database exception"
    );
    assert!(
        applied(&injected).is_none(),
        "a rejected request keeps no token"
    );
}

#[test]
fn forwarded_for_reaches_the_provenance() {
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .header("x-forwarded-for", "203.0.113.9")
        .body(Body::empty())
        .expect("the request builds");
    let Ok(StageInput::AuthAdmission(stage)) = stage_input(&request, Some(&context), None) else {
        panic!("the B732 constructor builds the admission stage input");
    };
    assert_eq!(stage.forwarded_for.as_deref(), Some("203.0.113.9"));
}

// Either the stage or the admitted rule forces the virtual-key checks into the order.
#[test]
fn forced_checks_follow_the_stage_or_the_rule() {
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let state = state_for(&config());
    let gate = Arc::new(Gate::passing());
    let mut rule = build_rule(
        Arc::clone(&state),
        gate,
        Arc::new(Names),
        Arc::new(EndUsers),
    );
    Arc::get_mut(&mut rule)
        .expect("the rule is unshared")
        .force_virtual_key_checks = true;
    let mut admission = AuthAdmissionStageInput {
        context,
        rule: None,
        route: CHAT_ROUTE.to_owned(),
        method: None,
        body: JsonObject::new(),
        headers: HeaderMap::new(),
        query: JsonObject::new(),
        forwarded_for: None,
        force_virtual_key_checks: false,
    };
    let mut token = key();
    let input = super::authorize_input(&rule, &mut admission, &mut token);
    assert!(
        input.force_virtual_key_checks,
        "the rule's forced checks reach the admission order"
    );
}

#[test]
fn debug_lists_the_rule_fields() {
    let state = state_for(&config());
    let rendered = format!("{:?}", rule(state, Arc::new(Gate::passing())));
    assert!(rendered.contains("force_virtual_key_checks"), "{rendered}");
    assert!(rendered.contains("has_path_model"), "{rendered}");
}
