#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::Request;
use betterlite_auth::auth_request_models::catalog::{
    CatalogError, DeploymentRecord, ModelCatalog, RequestModelResolver,
};
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::central_auth_checks::input::{
    CentralPolicyChecks as _, SkipBudgetChecks as _, SkipRequest, TeamModelBudgetRequest,
};
use betterlite_auth::model_budget_values::budget_scope::BudgetScope;
use betterlite_auth::model_budget_values::spend_keys::model_budget_spend_cache_key;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use crate::auth::auth_common_checks::stage_input;
use crate::auth::auth_identity::{AuthBackend, AuthContext, StageInput, dispatch};
use crate::budget_services::tests::support::seed_spend;
use crate::routes::tests::state_for;
use crate::state::ServerState;

use super::ProductionPolicy;

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

fn master_context() -> AuthContext {
    let master_key = SecretString::from("secret-master-key".to_owned());
    let input = StageInput::MasterKey(Some(master_key.clone()));
    let Ok(context) = dispatch(AuthBackend::MasterKey, &input, &master_key) else {
        panic!("the master key stage authenticates");
    };
    context
}

pub(crate) fn production_policy(state: &Arc<ServerState>) -> ProductionPolicy {
    let request = Request::post("/v1/chat/completions")
        .body(Body::empty())
        .expect("the request builds");
    let bytes = Bytes::from_static(br#"{"model":"gpt-4"}"#);
    let context = master_context();
    let Ok(StageInput::AuthCommonChecks(common)) =
        stage_input(&request, Some(&context), Some(&bytes))
    else {
        panic!("the common-check stage input builds");
    };
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(state, || None, &tasks)
        .expect("the shared ports build without a database");
    ProductionPolicy {
        state: Arc::clone(state),
        ports,
        stage: *common,
        release: None,
        counter: None,
    }
}

fn token(entries: &[(&str, JsonData)]) -> UserAPIKeyAuth {
    let fields = entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the token fixture constructs")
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

fn state_with_a_broken_catalog() -> Arc<ServerState> {
    let mut state = state_for(&config());
    let decoders = Arc::clone(&state.auth_request_models.resolver.decoders);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .auth_request_models
        .resolver = Arc::new(RequestModelResolver {
        catalog: Arc::new(FailingCatalog),
        decoders,
    });
    state
}

#[tokio::test]
async fn team_model_budget_skips_a_token_without_a_team() {
    let state = state_for(&config());
    let production = production_policy(&state);
    let body: JsonObject = serde_json::from_str(r#"{"model":"gpt-4"}"#).expect("a request body");
    let no_team = token(&[("user_id", JsonData::String("user-1".to_owned()))]);
    production
        .team_model_budget(TeamModelBudgetRequest {
            route: "/v1/chat/completions",
            body: &body,
            token: &no_team,
        })
        .await
        .expect("a token without a team skips the check");
}

#[tokio::test]
async fn team_model_budget_skips_an_empty_team_budget() {
    let state = state_for(&config());
    let production = production_policy(&state);
    let body: JsonObject = serde_json::from_str(r#"{"model":"gpt-4"}"#).expect("a request body");
    let empty_budget = token(&[
        ("user_id", JsonData::String("user-1".to_owned())),
        ("team_id", JsonData::String("team-1".to_owned())),
        ("team_model_max_budget", JsonData::Object(BTreeMap::new())),
    ]);
    production
        .team_model_budget(TeamModelBudgetRequest {
            route: "/v1/chat/completions",
            body: &body,
            token: &empty_budget,
        })
        .await
        .expect("an empty team budget skips the check");
}

#[tokio::test]
async fn team_model_budget_reads_shared_spend_and_refuses_at_the_cap() {
    let state = state_for(&config());
    let production = production_policy(&state);
    let body: JsonObject = serde_json::from_str(r#"{"model":"gpt-4"}"#).expect("a request body");
    let budget = serde_json::from_str(r#"{"gpt-4":{"max_budget":5,"budget_duration":"1d"}}"#)
        .expect("the team model budget decodes");
    let budgeted = token(&[
        ("user_id", JsonData::String("user-1".to_owned())),
        ("team_id", JsonData::String("team-1".to_owned())),
        ("team_model_max_budget", budget),
    ]);
    let request = || TeamModelBudgetRequest {
        route: "/v1/chat/completions",
        body: &body,
        token: &budgeted,
    };
    production
        .team_model_budget(request())
        .await
        .expect("the team has spend remaining");
    let key = model_budget_spend_cache_key(BudgetScope::Team, "team-1", "gpt-4", "1d");
    seed_spend(&state.shared.spend_counter_cache, &key, 5.0_f64);
    let Err(CentralChecksError::Proxy(exception)) = production.team_model_budget(request()).await
    else {
        panic!("the team has exhausted its model budget");
    };
    assert_eq!(exception.code, "422");
    assert_eq!(exception.error_type, "budget_exceeded");
    assert!(exception.param.is_none());
}

// with no pricing catalog a named model never skips, and a model the catalog cannot read is a 401
#[tokio::test]
async fn skip_keeps_a_priced_model_in_the_budget_checks() {
    let state = state_for(&config());
    let production = production_policy(&state);
    let body: JsonObject = serde_json::from_str(r#"{"model":"gpt-4"}"#).expect("a request body");
    let auth = token(&[("user_id", JsonData::String("user-1".to_owned()))]);
    let skipped = production
        .skip(&SkipRequest {
            route: "/v1/chat/completions",
            body: &body,
            token: &auth,
        })
        .expect("the free-model read answers");
    assert!(!skipped, "a priced model still runs the budget checks");
}

#[tokio::test]
async fn skip_refuses_a_model_it_cannot_read() {
    let state = state_with_a_broken_catalog();
    let production = production_policy(&state);
    let body: JsonObject = serde_json::from_str(r#"{"model":"gpt-4"}"#).expect("a request body");
    let auth = token(&[("user_id", JsonData::String("user-1".to_owned()))]);
    let Err(error) = production.skip(&SkipRequest {
        route: "/azure/deployments/dep",
        body: &body,
        token: &auth,
    }) else {
        panic!("an unreadable deployment is refused");
    };
    let CentralChecksError::Proxy(exception) = error else {
        panic!("the unreadable model keeps its auth exception");
    };
    assert_eq!(exception.code, "401");
    assert_eq!(exception.error_type, "auth_error");
}

// the common rule reads organizations through the shared port, never a copy
#[tokio::test]
async fn tenant_rule_carries_the_shared_organization_lookup() {
    let state = state_for(&config());
    let production = production_policy(&state);
    let rule = production.tenant_rule();
    let organizations = rule
        .organizations
        .as_ref()
        .expect("the tenant rule reads organizations");
    assert!(Arc::ptr_eq(organizations, &production.ports.org));
}
