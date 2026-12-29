#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroupCeiling;
use betterlite_auth::agent_access_groups::error::AccessGroupsError;
use betterlite_auth::agent_caller::error::AgentCallerError;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::auth_model_grants::access_source::AgentAccessSource;
use betterlite_auth::auth_model_grants::error::AgentModelGrantsError;
use betterlite_auth::auth_model_patterns::denial::{
    model_access_denied, model_denied_client_message,
};
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_team_lookup::error::{TeamFailure, TeamLookupError};
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_error_types::ModelAccessObject;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::{AgentModelGrantsRule, stage_failure, stage_input};
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageFailure, StageInput, dispatch,
};
use crate::auth::auth_model_patterns::ModelAccessRejection;
use crate::auth::prefetch_stage;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;

// a recognized route, so the auth chain runs before the marking handler
const MODEL_ROUTE: &str = "/v1/chat/completions";
const AGENT_KEY: &str = r#"{"token":"sk-agent","agent_id":"agent-1"}"#;

fn config_with_master_key() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let input = StageInput::MasterKey(Some(master_key.clone()));
    let Ok(context) = dispatch(AuthBackend::MasterKey, &input, master_key) else {
        panic!("the master key stage authenticates");
    };
    context
}

fn key() -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> =
        serde_json::from_str(AGENT_KEY).expect("the key fields decode");
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("the key fixture constructs")
}

fn rule(model: &str) -> Arc<AgentModelGrantsRule> {
    Arc::new(AgentModelGrantsRule {
        key: Some(key()),
        model: RequestedModels::One(model.to_owned()),
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
        teams: None,
        member_checks: Arc::new(TeamBudgetRule::default()),
    })
}

fn ceiling(models: &[&str]) -> AgentAccessGroupCeiling {
    AgentAccessGroupCeiling {
        access_group_ids: vec!["group-1".to_owned()],
        models: models.iter().map(|name| (*name).to_owned()).collect(),
        mcp_server_ids: BTreeSet::new(),
        agent_ids: BTreeSet::new(),
    }
}

// the installed source answers only the unmanaged ceiling, which is all these requests read
struct Unmanaged {
    models: Vec<&'static str>,
}

#[async_trait]
impl AgentAccessSource for Unmanaged {
    fn managed_policy(&self, _auth: Option<&UserAPIKeyAuth>) -> Option<AgentResponse> {
        None
    }

    async fn managed_ceilings(
        &self,
        _policy: &AgentResponse,
    ) -> Result<Vec<AgentAccessGroupCeiling>, AccessGroupsError> {
        Ok(Vec::new())
    }

    async fn unmanaged_ceiling(
        &self,
        _agent_id: &str,
    ) -> Result<Option<AgentAccessGroupCeiling>, AccessGroupsError> {
        Ok(Some(ceiling(&self.models)))
    }

    async fn caller_auth(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<UserAPIKeyAuth>, AgentCallerError> {
        Ok(None)
    }

    async fn caller_team(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, AgentCallerError> {
        Ok(None)
    }

    async fn caller_user(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMUserTable>, AgentCallerError> {
        Ok(None)
    }
}

fn state_with_source(config: &Config, source: Arc<dyn AgentAccessSource>) -> Arc<ServerState> {
    let mut state = state_for(config);
    Arc::get_mut(&mut state)
        .expect("the state is unique")
        .auth_model_grants
        .source = Some(source);
    state
}

fn staged_request(
    config: &Config,
    rule: &Arc<AgentModelGrantsRule>,
    source: Arc<dyn AgentAccessSource>,
    context: &AuthContext,
) -> StageInput {
    let mut request = Request::builder()
        .method("POST")
        .uri(MODEL_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(rule));
    request
        .extensions_mut()
        .insert(state_with_source(config, source));
    let Ok(staged) = stage_input(&request, Some(context)) else {
        panic!("the B732 constructor builds the stage input");
    };
    staged
}

#[tokio::test]
async fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::AuthModelGrants));

    let master_key = SecretString::from("secret-master-key".to_owned());
    let context = master_context(&master_key);
    let config = config_with_master_key();

    let allowed = staged_request(
        &config,
        &rule("claude"),
        Arc::new(Unmanaged {
            models: vec!["claude"],
        }),
        &context,
    );
    let Ok(StageInput::AuthModelGrants(stage)) = prefetch_stage(allowed).await else {
        panic!("the installed source forwards the agent grant stage");
    };
    let Ok(forwarded) = dispatch(
        AuthBackend::AuthModelGrants,
        &StageInput::AuthModelGrants(stage),
        &master_key,
    ) else {
        panic!("the B732 constructor dispatches to the production agent grant stage");
    };
    assert_eq!(forwarded.principal.subject, "master_key");

    let refused = staged_request(
        &config,
        &rule("claude"),
        Arc::new(Unmanaged { models: vec![] }),
        &context,
    );
    assert!(matches!(
        prefetch_stage(refused).await,
        Err(StageFailure::ModelAccess(_))
    ));
}

#[tokio::test]
async fn missing_source_is_initialization_error() {
    let master_key = SecretString::from("secret-master-key".to_owned());
    let context = master_context(&master_key);
    let config = config_with_master_key();
    // a configured agent key without the installed source is an initialization error, not an empty ceiling
    let mut request = Request::builder()
        .method("POST")
        .uri(MODEL_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(rule("claude"));
    // the slot installs B8646's source, so this state drops it to stand for a composition without one
    let mut state = state_for(&config);
    Arc::get_mut(&mut state)
        .expect("the state is unique")
        .auth_model_grants
        .source = None;
    request.extensions_mut().insert(state);
    let Ok(staged) = stage_input(&request, Some(&context)) else {
        panic!("the stage input builds");
    };
    assert!(matches!(
        prefetch_stage(staged).await,
        Err(StageFailure::AuthModelGrants(_))
    ));
}

#[tokio::test]
async fn wrong_stage_is_authentication_failure() {
    let master_key = SecretString::from("secret-master-key".to_owned());
    let wrong_stage = StageInput::MasterKey(Some(master_key.clone()));
    assert!(matches!(
        dispatch(AuthBackend::AuthModelGrants, &wrong_stage, &master_key),
        Err(StageFailure::Authentication(_))
    ));
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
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

fn application(
    config: &Config,
    rule: Arc<AgentModelGrantsRule>,
    source: Arc<dyn AgentAccessSource>,
) -> Router {
    routes::tests::router(
        state_with_source(config, source),
        Router::new().route(MODEL_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(rule))
}

async fn run_request(
    config: &Config,
    rule: Arc<AgentModelGrantsRule>,
    source: Arc<dyn AgentAccessSource>,
) -> (StatusCode, String, bool) {
    let reached = Arc::new(AtomicBool::new(false));
    let response = application(config, rule, source)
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
    let (status, body, reached) = run_request(
        &config_with_master_key(),
        rule("claude"),
        Arc::new(Unmanaged { models: vec![] }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.contains("\"type\":\"agent_model_access_denied\""),
        "{body}"
    );
    assert!(body.contains("\"param\":\"model\""), "{body}");
    assert!(body.contains("\"code\":\"403\""), "{body}");
    assert!(
        body.contains(model_denied_client_message("claude").as_str()),
        "{body}"
    );
    // the private diagnostic names the agent's groups and stays out of the response
    assert!(!body.contains("access groups grant no models"), "{body}");
    assert!(!reached);

    let (allowed_status, allowed_body, allowed_reached) = run_request(
        &config_with_master_key(),
        rule("claude"),
        Arc::new(Unmanaged {
            models: vec!["claude"],
        }),
    )
    .await;
    assert_eq!(allowed_status, StatusCode::OK, "{allowed_body}");
    assert!(allowed_reached);
}

#[test]
fn missing_access_group_keeps_http_status() {
    let group_error = AccessGroupsError::Read {
        access_group_id: "group-1".to_owned(),
        source: Box::new(TeamLookupError::AccessGroupNotFound {
            access_group_id: "group-1".to_owned(),
        }),
    };
    let StageFailure::AuthModelGrants(exception) =
        stage_failure(AgentModelGrantsError::Ceiling(Box::new(group_error)))
    else {
        panic!("missing access groups preserve their HTTP status");
    };
    assert_eq!(exception.code, "404");
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
}

#[test]
fn unavailable_access_policy_keeps_http_status() {
    let policy_error = AccessGroupsError::Read {
        access_group_id: "group-1".to_owned(),
        source: Box::new(TeamLookupError::AccessPolicyUnavailable {
            access_group_id: "group-1".to_owned(),
            cause: Box::new(TeamFailure::Throttled),
        }),
    };
    let StageFailure::AuthModelGrants(exception) =
        stage_failure(AgentModelGrantsError::Ceiling(Box::new(policy_error)))
    else {
        panic!("unavailable access policies preserve their HTTP status");
    };
    assert_eq!(exception.code, "503");
}

#[test]
fn missing_caller_team_keeps_http_status() {
    let caller_error = AgentCallerError::Team {
        team_id: "missing-team".to_owned(),
        source: Box::new(TeamLookupError::TeamNotFound {
            team_id: "missing-team".to_owned(),
        }),
    };
    let StageFailure::AuthModelGrants(exception) =
        stage_failure(AgentModelGrantsError::Caller(Box::new(caller_error)))
    else {
        panic!("missing caller teams preserve their HTTP status");
    };
    assert_eq!(exception.code, "404");
}

#[test]
fn entity_failures_keep_their_translation() {
    let denial = model_access_denied(ModelAccessObject::Team, &["claude".to_owned()], "gpt-4o");
    let StageFailure::ModelAccess(denied_rejection) = stage_failure(AgentModelGrantsError::Entity(
        Box::new(EntityModelAccessError::Denied(Box::new(denial))),
    )) else {
        panic!("entity denials keep the model access response");
    };
    let ModelAccessRejection::Denied(mapped) = *denied_rejection else {
        panic!("entity denials keep the model denial");
    };
    assert_eq!(
        mapped.as_proxy_exception().error_type,
        "team_model_access_denied"
    );
    let StageFailure::ModelAccess(depth_rejection) = stage_failure(AgentModelGrantsError::Entity(
        Box::new(EntityModelAccessError::RecurseDepth {
            model: "claude".to_owned(),
        }),
    )) else {
        panic!("entity depth failures keep the model access response");
    };
    let ModelAccessRejection::RecurseDepth { model } = *depth_rejection else {
        panic!("entity depth failures keep the model denial");
    };
    assert_eq!(model, "claude");
}

#[test]
fn debug_reports_the_key_without_it() {
    let grants = rule("claude");
    let rendered = format!("{grants:?}");
    assert!(rendered.contains("has_key: true"), "{rendered}");
    // the token is never rendered, so a log line cannot carry the key
    assert!(!rendered.contains("sk-agent"), "{rendered}");
}

#[test]
fn debug_reports_the_wired_source() {
    let master_key = SecretString::from("secret-master-key".to_owned());
    let context = master_context(&master_key);
    let config = config_with_master_key();
    let staged = staged_request(
        &config,
        &rule("claude"),
        Arc::new(Unmanaged {
            models: vec!["claude"],
        }),
        &context,
    );
    let StageInput::AuthModelGrants(stage) = staged else {
        panic!("the agent grant stage input builds");
    };
    let rendered = format!("{stage:?}");
    assert!(rendered.contains("has_source: true"), "{rendered}");
    assert!(!rendered.contains("sk-agent"), "{rendered}");
}
