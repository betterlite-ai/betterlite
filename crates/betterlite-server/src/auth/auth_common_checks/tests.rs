#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::rule::CommonChecksRule;
use super::stage_input;
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageInput, dispatch,
};
use crate::auth::auth_tenant_budgets::TenantBudgetRule;
use crate::auth::model_grant_intersection::GrantRule;
use crate::auth::prefetch_stage;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::routes;
use crate::routes::tests::state_for;

// a recognized route, so the auth chain runs before the marking handler
const MODEL_ROUTE: &str = "/v1/files";
const CHAT_ROUTE: &str = "/v1/chat/completions";
const MASTER_KEY: &str = "secret-master-key";
const PLAIN_KEY: &str = r#"{"token":"sk-plain"}"#;
const BLOCKED_TEAM: &str = r#"{"team_id":"team-1","blocked":true}"#;

fn config() -> Config {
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
    let JsonData::Object(fields) =
        serde_json::from_str(PLAIN_KEY).expect("the key fixture decodes")
    else {
        panic!("the key fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture constructs")
}

// every field named, since the injected rule starts empty apart from the rows a case sets
fn rule(auth: Option<UserAPIKeyAuth>, team: Option<LiteLLMTeamTable>) -> Arc<CommonChecksRule> {
    Arc::new(CommonChecksRule {
        auth,
        team,
        team_cached: None,
        project: None,
        user: None,
        end_user: None,
        global_spend: None,
        skip_budget_checks: false,
        catalog: None,
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
        team_lookup: None,
        teams: Arc::new(TeamBudgetRule::default()),
        tenant: Arc::new(TenantBudgetRule::default()),
        grant: Arc::new(GrantRule::default()),
        agent_access: None,
        user_alerts: None,
        end_user_budget: None,
        team_org: None,
        resources: None,
        registry: Arc::new(AgentRegistry::default()),
    })
}

#[tokio::test]
async fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::AuthCommonChecks));

    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let config = config();
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(rule(Some(key()), None));
    request.extensions_mut().insert(state_for(&config));
    let body = Bytes::from_static(br#"{"model":"gpt-4"}"#);
    let Ok(staged) = stage_input(&request, Some(&context), Some(&body)) else {
        panic!("the B732 constructor builds the stage input");
    };
    let Ok(StageInput::AuthCommonChecks(stage)) = prefetch_stage(staged).await else {
        panic!("the installed common checks stage forwards the request");
    };
    let Ok(forwarded) = dispatch(
        AuthBackend::AuthCommonChecks,
        &StageInput::AuthCommonChecks(stage),
        &master_key,
    ) else {
        panic!("the B732 constructor dispatches to the production common checks stage");
    };
    assert_eq!(forwarded.principal.subject, "master_key");
}

#[test]
fn debug_lists_the_rule_fields() {
    let rendered = format!("{:?}", rule(Some(key()), None));
    assert!(rendered.contains("has_auth"), "{rendered}");
    assert!(rendered.contains("skip_budget_checks"), "{rendered}");
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

fn application(config: &Config, rule: Arc<CommonChecksRule>) -> Router {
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

#[tokio::test]
async fn failure_stops_downstream() {
    let reached = Arc::new(AtomicBool::new(false));
    let team = serde_json::from_str(BLOCKED_TEAM).expect("the blocked team decodes");
    let response = application(&config(), rule(None, Some(team)))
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
        text.contains("Team=team-1 is blocked. Update via `/team/unblock` if you're an admin."),
        "{text}"
    );
    assert!(text.contains("\"type\":\"auth_error\""), "{text}");
    assert!(text.contains("\"code\":\"401\""), "{text}");
    assert!(!reached.load(Ordering::Acquire));
}
