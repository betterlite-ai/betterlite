#![cfg(test)]

use super::super::dispatch::complete;
use crate::budget_services::tests::support::seed_spend;
use crate::routes::tests::{auth_state, empty_config, state_for};
use crate::state::jwt_provisioning::build::build;
use betterlite_auth::auth_backend_dispatch::ports::{ModelRequest, Ports, RequestContext};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::model_budget_values::budget_scope::BudgetScope;
use betterlite_auth::model_budget_values::spend_keys::model_budget_spend_cache_key;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use indexmap::IndexMap;
use std::collections::BTreeMap;
use std::sync::Arc;

#[tokio::test]
async fn production_dispatch_installs_models_budgets_and_projects() {
    let state = state_for(&empty_config());
    let mut ports = Ports::default();
    complete(&state, &mut ports).unwrap();
    let body = serde_json::from_str(r#"{"model":"gpt-4"}"#).unwrap();
    let request = RequestContext {
        route: "/v1/chat/completions",
        method: Some("POST"),
        headers: &IndexMap::new(),
        query: &IndexMap::new(),
        body: &body,
    };
    let facts = ports
        .models
        .as_ref()
        .unwrap()
        .resolve(ModelRequest {
            request: &request,
            team_id: Some("team"),
        })
        .await
        .unwrap();
    assert_eq!(facts.label, "gpt-4");
    assert_eq!(facts.budget_names, ["gpt-4"]);
    assert!(!facts.zero_cost);
    ports
        .budgets
        .as_ref()
        .unwrap()
        .check(
            &UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap(),
            &facts.budget_names,
        )
        .await
        .unwrap();
    assert!(ports.projects.is_some());
}

// a second composition keeps the services the first one installed
#[tokio::test]
async fn production_dispatch_keeps_installed_services() {
    let state = state_for(&empty_config());
    let mut ports = Ports::default();
    complete(&state, &mut ports).unwrap();
    let saved = ports.clone();
    complete(&state, &mut ports).unwrap();
    assert!(Arc::ptr_eq(
        ports.models.as_ref().unwrap(),
        saved.models.as_ref().unwrap()
    ));
    assert!(Arc::ptr_eq(
        ports.budgets.as_ref().unwrap(),
        saved.budgets.as_ref().unwrap()
    ));
    assert!(Arc::ptr_eq(
        ports.projects.as_ref().unwrap(),
        saved.projects.as_ref().unwrap()
    ));
}

use betterlite_auth::auth_backend_dispatch::dispatch::{JwtDispatch, Outcome, dispatch_jwt};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use secrecy::SecretString;
use std::time::Duration;

#[tokio::test]
async fn ordinary_signed_jwt_reaches_the_complete_production_dispatch() {
    let body = format!("{{\"keys\":[{}]}}", include_str!("../fixtures/key.json"));
    let jwks = serve(
        reply("200 OK", &[("content-type", "application/json")], &body),
        Duration::ZERO,
    )
    .unwrap();
    let mut config = empty_config();
    config.sections.jwt_verification.audience = Some(String::from("litellm-proxy"));
    config.sections.jwt_keys.public_key_url = Some(format!("http://{}/jwks", jwks.address));
    config.sections.jwt_team_authorization.enforce_rbac = false;
    config.sections.jwt_settings.scopes.team_model_access = false;
    config.sections.jwt_settings.teams.team_id_jwt_field = None;
    config.sections.jwt_settings.claims.user_id_jwt_field = None;
    let state = state_for(&config);
    state.jwt_auth.install(&state).await.unwrap();
    let request = RequestContext {
        route: "/v1/chat/completions",
        method: Some("POST"),
        headers: &IndexMap::new(),
        query: &IndexMap::new(),
        body: &serde_json::from_str(r#"{"model":"gpt-4"}"#).unwrap(),
    };
    let Outcome::Authenticated(auth) = dispatch_jwt(
        JwtDispatch {
            token: SecretString::from(include_str!("../fixtures/token.txt")),
            request,
            database: false,
        },
        &state.auth_backend_dispatch.ports(),
        &state.auth_backend_dispatch.settings,
    )
    .await
    .unwrap();
    let view: AuthView = serde_json::from_str(&serde_json::to_string(&auth).unwrap()).unwrap();
    assert_eq!(view.user_role, "internal_user");
    assert_eq!(view.team_id, None);
    assert_eq!(view.jwt_claims.sub, "user-1");
    jwks.finish().unwrap();
}

#[derive(serde::Deserialize)]
struct AuthView {
    user_role: String,
    team_id: Option<String>,
    jwt_claims: ClaimsView,
}

#[derive(serde::Deserialize)]
struct ClaimsView {
    sub: String,
}

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::auth_model_budgets::limits::UserModelBudgetLimiter;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::error::ErrorClass;
use rstest::rstest;
use std::sync::Mutex;

struct Limiter(Mutex<Vec<String>>);

#[async_trait]
impl UserModelBudgetLimiter for Limiter {
    async fn is_user_within_model_budget(
        &self,
        user_id: &str,
        user_model_max_budget: &BTreeMap<String, JsonData>,
        model: &str,
    ) -> Result<bool, ErrorClass> {
        assert_eq!(user_id, "user");
        assert!(user_model_max_budget.contains_key("gpt-4"));
        self.0.lock().unwrap().push(model.to_owned());
        Ok(false)
    }
}

#[tokio::test]
async fn production_jwt_budget_uses_installed_limiter_in_model_order() {
    let mut state = state_for(&empty_config());
    let limiter = Arc::new(Limiter(Mutex::new(Vec::new())));
    Arc::get_mut(&mut state)
        .unwrap()
        .auth_model_budgets
        .user_limiter = Some(Arc::<Limiter>::clone(&limiter));
    let mut ports = Ports::default();
    complete(&state, &mut ports).unwrap();
    let fields =
        serde_json::from_str(r#"{"user_id":"user","user_model_max_budget":{"gpt-4":5}}"#).unwrap();
    let token = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let names = [String::from("gpt-4"), String::from("gpt-4")];
    ports.budgets.unwrap().check(&token, &names).await.unwrap();
    assert_eq!(*limiter.0.lock().unwrap(), names);
}

#[rstest]
#[case::required(r#"{"user_id":"user","user_model_max_budget":{"gpt-4":5}}"#, vec![String::from("gpt-4")], true)]
#[case::no_user(r#"{"user_model_max_budget":{"gpt-4":5}}"#, vec![String::from("gpt-4")], false)]
#[case::empty_budget(r#"{"user_id":"user","user_model_max_budget":{}}"#, vec![String::from("gpt-4")], false)]
#[case::no_models(r#"{"user_id":"user","user_model_max_budget":{"gpt-4":5}}"#, vec![], false)]
#[tokio::test]
async fn production_jwt_budget_requires_services_only_for_a_cap(
    #[case] fields: &str,
    #[case] models: Vec<String>,
    #[case] rejected: bool,
) {
    let mut state = state_for(&empty_config());
    // both limiter sources emptied: the slot's shared limiter and the central budget cell
    *state.virtual_key_auth.central_ports.budget.lock().unwrap() = None;
    Arc::get_mut(&mut state)
        .unwrap()
        .auth_model_budgets
        .user_limiter = None;
    let mut ports = Ports::default();
    complete(&state, &mut ports).unwrap();
    let token =
        UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap();
    let result = ports.budgets.unwrap().check(&token, &models).await;
    if rejected {
        let error = result.unwrap_err();
        assert_eq!(as_proxy_exception(&error).exception().code, "500");
    } else {
        result.unwrap();
    }
}

#[tokio::test]
async fn production_jwt_budget_accepts_spend_below_the_installed_cap() {
    let ports = installed_budget_ports(4.0_f64);
    ports
        .budgets
        .unwrap()
        .check(&capped_user_token(), &[String::from("gpt-4o")])
        .await
        .unwrap();
}

#[tokio::test]
async fn production_jwt_budget_refuses_spend_at_the_installed_cap() {
    let ports = installed_budget_ports(5.0_f64);
    let failure = ports
        .budgets
        .unwrap()
        .check(&capped_user_token(), &[String::from("gpt-4o")])
        .await
        .unwrap_err();
    let AuthFailure::Proxy { exception, .. } = failure else {
        panic!("an exhausted user cap is a budget denial");
    };
    assert_eq!(exception.code, "422");
    assert_eq!(exception.error_type, "budget_exceeded");
    assert!(exception.param.is_none());
}

// production dispatch over the one shared spend counter cache the auth slot's limiter reads, never a fake limiter
fn installed_budget_ports(spend: f64) -> Ports {
    let state = state_for(&empty_config());
    let spend_key = model_budget_spend_cache_key(BudgetScope::User, "u1", "gpt-4o", "1d");
    seed_spend(&state.shared.spend_counter_cache, &spend_key, spend);
    let mut ports = Ports::default();
    complete(&state, &mut ports).unwrap();
    ports
}

fn capped_user_token() -> UserAPIKeyAuth {
    let fields = r#"{"user_id":"u1","user_model_max_budget":{"gpt-4o":{"max_budget":5,"budget_duration":"1d"}}}"#;
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap()
}

#[tokio::test]
async fn production_jwt_projects_reuse_the_central_cache() {
    let mut config = empty_config();
    config.sections.database_urls.config_url =
        Some(SecretString::from("postgresql://localhost:1/test"));
    let state = auth_state(&config);
    let built = build(&state).unwrap();
    let project = serde_json::from_str(
        r#"{"project_id":"project","models":["gpt-4"],"created_by":"user","updated_by":"user"}"#,
    )
    .unwrap();
    built
        .central
        .org
        .cache
        .write_project("project_id:project", &project, 60.0)
        .await
        .unwrap();
    let mut ports = Ports::default();
    complete(&state, &mut ports).unwrap();
    let row = ports
        .projects
        .unwrap()
        .find("project")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row, project);
}

const DATABASE_URL: &str = "postgresql://localhost:1/test";

#[tokio::test]
async fn mapping_without_a_database_checks_agent_bindings_before_fallback() {
    let mut config = empty_config();
    config.sections.jwt_verification.issuer = Some(String::from("https://issuer.example"));
    config
        .sections
        .jwt_settings
        .virtual_keys
        .virtual_key_claim_field = Some(String::from("sub"));
    let state = state_for(&config);
    state.jwt_auth.install(&state).await.unwrap();
    let ports = state.auth_backend_dispatch.ports();
    let claims = verified_claims(r#"{"sub":"user","iss":"issuer","tid":"tenant","azp":"client"}"#);
    let result = mapping::resolve(&claims, &ports).await.unwrap();
    assert!(matches!(result, MappingOutcome::NoMapping));
}

#[tokio::test]
async fn database_backed_jwt_without_agent_claims_reaches_the_team_stage() {
    let body = format!("{{\"keys\":[{}]}}", include_str!("../fixtures/key.json"));
    let jwks = serve(
        reply("200 OK", &[("content-type", "application/json")], &body),
        Duration::ZERO,
    )
    .unwrap();
    let mut config = empty_config();
    config.sections.jwt_verification.audience = Some(String::from("litellm-proxy"));
    config.sections.jwt_keys.public_key_url = Some(format!("http://{}/jwks", jwks.address));
    config.sections.jwt_team_authorization.enforce_rbac = false;
    config.sections.jwt_settings.scopes.team_model_access = false;
    config.sections.jwt_settings.teams.team_id_jwt_field = None;
    config.sections.jwt_settings.claims.user_id_jwt_field = None;
    config.sections.database_urls.config_url = Some(SecretString::from(DATABASE_URL));
    let state = auth_state(&config);
    state.jwt_auth.install(&state).await.unwrap();
    assert!(state.auth_backend_dispatch.ports().agents.is_some());
    let request = RequestContext {
        route: "/v1/chat/completions",
        method: Some("POST"),
        headers: &IndexMap::new(),
        query: &IndexMap::new(),
        body: &serde_json::from_str(r#"{"model":"gpt-4"}"#).unwrap(),
    };
    let Outcome::Authenticated(auth) = dispatch_jwt(
        JwtDispatch {
            token: SecretString::from(include_str!("../fixtures/token.txt")),
            request,
            database: true,
        },
        &state.auth_backend_dispatch.ports(),
        &state.auth_backend_dispatch.settings,
    )
    .await
    .unwrap();
    let view: AuthView = serde_json::from_str(&serde_json::to_string(&auth).unwrap()).unwrap();
    assert_eq!(view.user_role, "internal_user");
    assert_eq!(view.jwt_claims.sub, "user-1");
    jwks.finish().unwrap();
}

use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::mapping;
use betterlite_auth::auth_backend_dispatch::ports::MappingOutcome;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_claims::settings::JwtAuthSettings;

fn verified_claims(text: &str) -> VerifiedClaims {
    let claims: TypedValue = serde_json::from_str(text).unwrap();
    VerifiedClaims::new(claims, JwtAuthSettings::default(), Vec::new())
}
