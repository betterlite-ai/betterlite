#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use betterlite_anthropic::credentials::{ANTHROPIC_VERSION, AnthropicSettings};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_models::judge_primitives::provider_qualified::ProviderCache;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_models::source::CatalogStore;
use chrono::{Duration, Utc};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret;

use super::{
    LifecycleState, identity_of_caller, judge_resolution, lifecycle_response, lifecycle_state,
    start_deps, start_route, stop_route, store_from_state,
};
use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::{empty_config, snapshot_over, state_for};
use crate::shadow_eval_job_loading::jobs::ShadowEvalDirection;
use crate::shadow_eval_lifecycle::body::ShadowBodyError;
use crate::shadow_eval_lifecycle::error::LifecycleError;
use crate::shadow_eval_lifecycle::response::job_from_legs;
use crate::shadow_eval_models::ShadowEvalTargetType;
use crate::shadow_eval_validation::error::AccessError;
use crate::shadow_result_aggregation::legs::LegRow;

fn principal(user_id: &str, roles: &[Role]) -> Principal {
    Principal {
        principal_type: PrincipalType::Human,
        subject: user_id.to_owned(),
        issuer: None,
        audience: Vec::new(),
        user: Some(UserIdentity {
            id: user_id.to_owned(),
            external_id: None,
            user_name: None,
            email: None,
            display_name: None,
        }),
        organization: None,
        teams: Vec::new(),
        project: None,
        end_user: None,
        roles: roles.to_vec(),
        scopes: Vec::new(),
        auth_method: AuthMethod::ApiKey,
        credential_ref: CredentialRef::default(),
        network: NetworkContext::default(),
        source_key: SourceKey::default(),
    }
}

fn caller(user_id: &str, roles: &[Role]) -> Extension<AuthContext> {
    Extension(AuthContext {
        principal: principal(user_id, roles),
    })
}

fn state() -> Arc<LifecycleState> {
    Arc::new(LifecycleState {
        store: None,
        globals: GlobalCredentials::default(),
        anthropic: AnthropicSettings::default(),
        model_cost: Arc::new(CatalogStore::bundled()),
    })
}

fn configured_config(lookup: BTreeMap<String, String>) -> Config {
    let yaml = "general_settings:\n  database_url: postgresql://betterlite:betterlite@localhost:5432/betterlite\nlitellm_settings:\n  api_key: sk-resource-key\n  api_base: https://resource.example\n  use_bearer_for_custom_base: true\n";
    ConfigLoader { lookup }.load(yaml).unwrap()
}

#[tokio::test]
async fn an_unauthenticated_start_answers_401() {
    let response = start_route(State(state()), None, Bytes::new()).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_non_admin_stop_answers_403() {
    let response = stop_route(
        State(state()),
        Path("job-1".to_owned()),
        Some(caller("user-1", &[])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_admin_start_without_a_database_answers_500() {
    let response = start_route(
        State(state()),
        Some(caller("admin-1", &[Role::PlatformAdmin])),
        Bytes::new(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn identity_of_caller_refuses_a_request_without_a_principal() {
    let response = identity_of_caller(None).err().unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn identity_of_caller_reads_the_principal_the_auth_layer_published() {
    let published = caller("admin-1", &[Role::PlatformAdmin]);
    let identity = identity_of_caller(Some(&published)).unwrap();
    assert_eq!(identity.user_id.as_deref(), Some("admin-1"));
    assert_eq!(identity.user_role.as_deref(), Some("proxy_admin"));
}

#[test]
fn lifecycle_response_maps_every_error_code() {
    let too_large = LifecycleError::Body(ShadowBodyError::TooLarge { bytes: 2, limit: 1 });
    let forbidden = LifecycleError::Access(AccessError::WriterForbidden {
        action: "start a shadow eval".to_owned(),
    });
    let missing = LifecycleError::JobNotFound {
        job_id: "job-1".to_owned(),
    };
    let claimed = LifecycleError::AlreadyClaimed {
        direction: "forward".to_owned(),
        targets: "key key-1 (job job-1)".to_owned(),
    };
    let bad_request = lifecycle_response(Err(too_large), StatusCode::CREATED).status();
    let not_allowed = lifecycle_response(Err(forbidden), StatusCode::CREATED).status();
    let not_found = lifecycle_response(Err(missing), StatusCode::CREATED).status();
    let conflict = lifecycle_response(Err(claimed), StatusCode::CREATED).status();
    let unavailable = lifecycle_response(
        Err(LifecycleError::DatabaseUnavailable),
        StatusCode::CREATED,
    )
    .status();
    assert_eq!(bad_request, StatusCode::BAD_REQUEST);
    assert_eq!(not_allowed, StatusCode::FORBIDDEN);
    assert_eq!(not_found, StatusCode::NOT_FOUND);
    assert_eq!(conflict, StatusCode::CONFLICT);
    assert_eq!(unavailable, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn store_from_state_builds_a_store_from_the_configured_url() {
    let state = state_for(&configured_config(BTreeMap::new()));
    assert!(store_from_state(&state).is_some());
}

#[test]
fn the_lifecycle_state_holds_the_server_catalog() {
    let server = state_for(&configured_config(BTreeMap::new()));
    assert!(Arc::ptr_eq(
        &judge_resolution(&lifecycle_state(&server)).catalog,
        &server.shared.model_cost.load().catalog
    ));
}

#[rstest]
#[case::api_key("ANTHROPIC_API_KEY", "sk-ant-key", Some("sk-ant-key"), None)]
#[case::auth_token("ANTHROPIC_AUTH_TOKEN", "sk-ant-token", None, Some("sk-ant-token"))]
#[test]
fn lifecycle_state_carries_the_configured_credentials_into_start_validation(
    #[case] variable: &str,
    #[case] value: &str,
    #[case] want_key: Option<&str>,
    #[case] want_token: Option<&str>,
) {
    let lookup = BTreeMap::from([
        (variable.to_owned(), value.to_owned()),
        (
            "ANTHROPIC_API_BASE".to_owned(),
            "https://anthropic.example".to_owned(),
        ),
    ]);
    let state = lifecycle_state(&state_for(&configured_config(lookup)));
    let settings = &state.anthropic;
    assert_eq!(
        settings.api_key.as_ref().map(ExposeSecret::expose_secret),
        want_key
    );
    assert_eq!(
        settings
            .auth_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        want_token
    );
    assert_eq!(settings.api_base, "https://anthropic.example");
    assert!(settings.use_bearer_for_custom_base);
    assert_eq!(settings.anthropic_version, ANTHROPIC_VERSION);
    assert!(state.store.is_some());
    assert_eq!(
        state
            .globals
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-resource-key")
    );
    assert_eq!(
        state.globals.api_base.as_deref(),
        Some("https://resource.example")
    );
    carried_credentials(&state, want_key, want_token);
}

// The start validation reads the same credentials the lifecycle state was built from.
fn carried_credentials(state: &LifecycleState, want_key: Option<&str>, want_token: Option<&str>) {
    let resolution = judge_resolution(state);
    let context = resolution.context();
    let cache = ProviderCache::default();
    let deps = start_deps(state, &context, &cache);
    let carried = deps.credentials.settings;
    assert_eq!(
        carried.api_key.as_ref().map(ExposeSecret::expose_secret),
        want_key
    );
    assert_eq!(
        carried.auth_token.as_ref().map(ExposeSecret::expose_secret),
        want_token
    );
}

#[test]
fn lifecycle_response_passes_a_started_job_through_with_its_status() {
    let now = Utc::now();
    let leg = LegRow {
        id: "leg-1".to_owned(),
        group_id: "job-1".to_owned(),
        target_type: ShadowEvalTargetType::Key,
        target_id: "key-1".to_owned(),
        router_name: "shadow-router".to_owned(),
        router_names: vec!["shadow-router".to_owned()],
        models: Vec::new(),
        direction: ShadowEvalDirection::Forward,
        baseline_model: None,
        judge_model: "judge-model".to_owned(),
        shadow_percentage: 10.0_f64,
        max_turns: 10_000,
        max_budget: Some(Decimal::new(1000, 2)),
        created_at: now,
        ends_at: now + Duration::days(7),
        stopped_at: None,
        stopped_by: None,
    };
    let started = job_from_legs("job-1", &[leg], None)
        .unwrap()
        .response(now)
        .unwrap();
    let answered = lifecycle_response(Ok(started), StatusCode::CREATED);
    assert_eq!(answered.status(), StatusCode::CREATED);
}

fn judge_provider(state: &LifecycleState, model: &str) -> Option<String> {
    let resolution = judge_resolution(state);
    let request = ResolutionRequest {
        model,
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
    };
    let resolved = resolve(&request, &resolution.context()).ok()?;
    Some(resolved.provider.slug().to_owned())
}

#[test]
fn shadow_eval_lifecycle_follows_a_swapped_cost_map() {
    let server = state_for(&empty_config());
    let state = lifecycle_state(&server);
    let model = "judge-family-model";
    assert_eq!(judge_provider(&state, model), None);
    server.shared.model_cost.store(snapshot_over(
        r#"{"fallback_generalizations": {"rules": [
            {"name": "judge", "pattern": "^judge-family-", "model_info": {"litellm_provider": "anthropic"}}
        ]}}"#,
    ));
    assert_eq!(judge_provider(&state, model).as_deref(), Some("anthropic"));
}
