#![cfg(test)]

mod dispatch;

use super::admin::AdminReaders;
use crate::routes::tests::{empty_config, state_for};
use crate::state::jwt_key_resolution::Services;
use crate::state::jwt_provisioning::build::{Built, build};
use crate::state::jwt_team_authorization::backend::TeamBackend;
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::identity_grants::records::UserQuery;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_db_teams::ResolvedTeam;
use betterlite_auth::jwt_key_resolution::ports::{
    KeyCreator as _, MappingCache as _, MappingWrite as _, NewKey, NewMapping,
};
use betterlite_auth::jwt_provisioning::objects::ObjectRequest;
use betterlite_auth::jwt_team_authorization::managed::Delegation;
use betterlite_auth::jwt_team_authorization::selection::RequestFacts;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_management::jwt_auth::admin::{AdminTeamAttach as _, AdminUsers as _};
use betterlite_server_management::jwt_auth::team::{TeamRequest, TeamStage as _};
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;

#[tokio::test]
async fn production_team_service_authorizes_and_preserves_claims() {
    let (built, backend) = team_backend();
    let claims: TypedValue = serde_json::from_str(r#"{"tenant":"example"}"#).unwrap();
    let input = TeamRequest {
        claims: claims.clone(),
        identity: ObjectRequest::default(),
        team: ResolvedTeam::default(),
        token: SecretString::from("signed-token"),
        agent_id: None,
        managed: None,
        provisioning: Some(false),
    };
    let request = RequestFacts {
        route: String::from("/v1/chat/completions"),
        method: Some(String::from("POST")),
        headers: BTreeMap::new(),
        requested_model: None,
    };
    let result = backend.authorize(input, &request).await.unwrap();
    assert_eq!(result.claims, claims);
    assert_eq!(result.team_id, None);
    assert!(!result.is_proxy_admin);
    assert!(Arc::ptr_eq(&built.services, &backend.services.identity));
    assert!(Arc::ptr_eq(
        &built.memberships,
        &backend.services.memberships
    ));
    assert_eq!(
        backend.attach(&request.route, &request.headers, None).await,
        None
    );
}

#[tokio::test]
async fn production_team_service_preserves_domain_denial() {
    let (_built, backend) = team_backend();
    let identity = ObjectRequest {
        valid_user_email: Some(false),
        user_id: None,
        user_email: None,
        org_id: None,
        org_alias: None,
        end_user_id: None,
        team_id: None,
        user_id_upsert: None,
    };
    let input = TeamRequest {
        claims: serde_json::from_str("{}").unwrap(),
        identity,
        team: ResolvedTeam::default(),
        token: SecretString::from("signed-token"),
        agent_id: None,
        managed: None,
        provisioning: Some(false),
    };
    let request = RequestFacts {
        route: String::from("/v1/chat/completions"),
        method: Some(String::from("POST")),
        headers: BTreeMap::new(),
        requested_model: None,
    };
    let error = backend.authorize(input, &request).await.unwrap_err();
    let public = as_proxy_exception(&error);
    assert_eq!(public.exception().code, "403");
    assert_eq!(public.exception().error_type, "auth_error");
    assert_eq!(public.exception().param.as_deref(), Some("user_email"));
}

#[tokio::test]
async fn production_backend_installs_once_and_reuses_services() {
    let mut config = empty_config();
    config.sections.jwt_verification.issuer = Some(String::from("https://issuer.example"));
    let state = state_for(&config);
    state.jwt_auth.install(&state).await.unwrap();
    let first = state.auth_backend_dispatch.ports().backend.unwrap();
    let services = state.jwt_provisioning.services().unwrap();
    state.jwt_auth.install(&state).await.unwrap();
    let second = state.auth_backend_dispatch.ports().backend.unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert!(Arc::ptr_eq(
        &services,
        &state.jwt_provisioning.services().unwrap()
    ));
}

#[tokio::test]
async fn production_managed_team_requires_installed_authorization() {
    let state = state_for(&empty_config());
    let built = build(&state).unwrap();
    let backend = state.jwt_team_authorization.compose(&state, &built);
    let error = backend
        .services
        .managed
        .resolve(Delegation {
            user_id: Some(String::from("user")),
            agent_id: String::from("agent"),
            selected_team: None,
            explicit_team: false,
            allowed_team_ids: None,
        })
        .await
        .unwrap_err();
    let public = error.into_proxy_exception();
    assert_eq!(public.code, "500");
    assert_eq!(public.error_type, "internal_server_error");
}

#[tokio::test]
async fn production_admin_user_read_preserves_database_errors() {
    let state = state_for(&empty_config());
    let built = build(&state).unwrap();
    let admin = AdminReaders(built.users);
    assert!(admin.admin_user(None, None).await.unwrap().is_none());
    let error = admin.admin_user(Some("user"), None).await.unwrap_err();
    assert_eq!(as_proxy_exception(&error).exception().code, "401");
}

#[tokio::test]
async fn production_backend_keeps_an_existing_installation() {
    let mut config = empty_config();
    config.sections.jwt_verification.issuer = Some(String::from("https://issuer.example"));
    let source = state_for(&config);
    source.jwt_auth.install(&source).await.unwrap();
    let ports = source.auth_backend_dispatch.ports();
    let expected = ports.backend.clone().unwrap();
    let destination = state_for(&empty_config());
    destination.auth_backend_dispatch.install(ports).unwrap();
    destination.jwt_auth.install(&destination).await.unwrap();
    let actual = destination.auth_backend_dispatch.ports().backend.unwrap();
    assert!(Arc::ptr_eq(&expected, &actual));
    assert!(destination.jwt_provisioning.services().is_none());
}

fn team_backend() -> (Built, Arc<TeamBackend>) {
    let mut config = empty_config();
    config.sections.jwt_team_authorization.enforce_rbac = false;
    config.sections.jwt_settings.scopes.team_model_access = false;
    config.sections.jwt_settings.teams.team_id_jwt_field = None;
    let state = state_for(&config);
    let built = build(&state).unwrap();
    let backend = state.jwt_team_authorization.compose(&state, &built);
    (built, backend)
}

#[tokio::test]
async fn production_identity_uses_shared_user_cache() {
    let (built, _backend) = team_backend();
    let services = &built.services;
    let user: LiteLLMUserTable =
        serde_json::from_str(r#"{"user_id":"canonical","user_role":"proxy_admin"}"#).unwrap();
    services.cache.write("claim", &user, 60.0).await.unwrap();
    let query = UserQuery {
        user_id: Some(String::from("claim")),
        user_email: None,
        sso_user_id: None,
        upsert: false,
    };
    let identity = services.identity.read_identity(&query, None).await.unwrap();
    assert_eq!(identity.effective_user_id.as_deref(), Some("canonical"));
    assert_eq!(
        identity.user.unwrap().user_role.as_deref(),
        Some("proxy_admin")
    );
    let admin = AdminReaders(built.users);
    assert_eq!(
        admin
            .admin_user(Some("claim"), None)
            .await
            .unwrap()
            .unwrap()
            .user_id,
        "canonical"
    );
}

#[tokio::test]
async fn production_end_user_and_role_writes_require_database() {
    let (built, _backend) = team_backend();
    let request = EndUserRequest {
        end_user_id: Some("customer"),
        key_end_user_budget_id: None,
        token_end_user_max_budget: None,
    };
    assert!(matches!(
        built.services.end_users.get_end_user_object(&request).await,
        Err(EndUserObjectError::NoDatabase)
    ));
    let error = built
        .services
        .writes
        .update_user_role("user", "proxy_admin")
        .await
        .unwrap_err();
    assert_eq!(error.into_proxy_exception().code, "401");
}

#[tokio::test]
async fn production_mapping_requires_its_resolution_services() {
    let state = state_for(&empty_config());
    let mut settings = state.jwt_permissions.settings.clone();
    settings.virtual_keys.virtual_key_claim_field = Some(String::from("client_id"));
    let Err(error) = super::mapping(&state, &Arc::new(settings)) else {
        panic!("a configured mapping must require its services");
    };
    assert_eq!(as_proxy_exception(&error).exception().code, "500");
    assert_eq!(
        as_proxy_exception(&error).exception().error_type,
        "internal_server_error"
    );
}

#[tokio::test]
async fn production_admin_header_attaches_cached_team() {
    let mut config = empty_config();
    config.sections.database_urls.config_url =
        Some(SecretString::from("postgresql://localhost:1/test"));
    let state = state_for(&config);
    let built = build(&state).unwrap();
    assert!(built.memberships.rows.is_some());
    let cached = LiteLLMTeamTableCachedObj {
        team: serde_json::from_str(r#"{"team_id":"team","team_alias":"Tenant"}"#).unwrap(),
        last_refreshed_at: None,
    };
    built
        .central
        .team_lookup
        .cache
        .write_team("team_id:team", &cached, 60.0)
        .await
        .unwrap();
    let backend = state.jwt_team_authorization.compose(&state, &built);
    let headers = BTreeMap::from([(String::from("x-litellm-team-id"), String::from("team"))]);
    let attached = backend
        .attach("/v1/chat/completions", &headers, Some(false))
        .await
        .unwrap();
    assert_eq!(attached.team_id, "team");
    assert_eq!(
        attached.team.fields.base.team_alias.as_deref(),
        Some("Tenant")
    );
}

async fn installed_key_resolution_services(database_url: Option<&str>) -> Arc<Services> {
    let mut config = empty_config();
    config.sections.jwt_verification.issuer = Some(String::from("https://issuer.example"));
    config
        .sections
        .jwt_settings
        .virtual_keys
        .virtual_key_claim_field = Some(String::from("sub"));
    config.sections.database_urls.config_url = database_url.map(SecretString::from);
    let state = state_for(&config);
    state.jwt_auth.install(&state).await.unwrap();
    state
        .jwt_key_resolution
        .services
        .lock()
        .unwrap()
        .clone()
        .unwrap()
}

#[tokio::test]
async fn production_key_resolution_installs_database_services() {
    let services = installed_key_resolution_services(Some("postgresql://localhost:1/test")).await;
    assert!(services.source.is_some());
    services
        .cache
        .set("mapping-key", "mapping-value", 60.0)
        .await
        .unwrap();
    assert_eq!(
        services.cache.get("mapping-key").await.as_deref(),
        Some("mapping-value")
    );
    services.cache.delete("mapping-key").await.unwrap();
    assert!(services.cache.get("mapping-key").await.is_none());
}

#[tokio::test]
async fn production_key_resolution_keeps_unconfigured_key_creation_failing() {
    let services = installed_key_resolution_services(None).await;
    assert!(services.source.is_none());
    let error = services
        .keys
        .create(NewKey {
            team_id: None,
            user_id: Some("mapping-user"),
            organization_id: None,
            agent_id: None,
            metadata_claim_field: "sub",
            metadata_claim_value: "mapping-user",
        })
        .await
        .unwrap_err();
    assert_eq!(format!("{error}"), "JWT auto-registration needs a database");
}

#[tokio::test]
async fn production_key_resolution_fails_registration_on_unreachable_database() {
    let services = installed_key_resolution_services(Some("postgresql://localhost:1/test")).await;
    let error = services
        .keys
        .create(NewKey {
            team_id: None,
            user_id: Some("mapping-user"),
            organization_id: None,
            agent_id: None,
            metadata_claim_field: "sub",
            metadata_claim_value: "mapping-user",
        })
        .await
        .unwrap_err();
    let public = as_proxy_exception(&error);
    assert_eq!(public.exception().code, "401");
    assert_eq!(public.exception().error_type, "auth_error");
}

#[tokio::test]
async fn production_key_resolution_keeps_unconfigured_mapping_writes_failing() {
    let services = installed_key_resolution_services(None).await;
    let error = services
        .mappings
        .create(NewMapping {
            jwt_issuer: "",
            jwt_claim_name: "sub",
            jwt_claim_value: "mapping-user",
            token: "mapping-hash",
            created_by: "mapping-user",
            updated_by: "mapping-user",
        })
        .await
        .unwrap_err();
    assert_eq!(error.message, "No connected db.");
}

#[tokio::test]
async fn production_key_resolution_keeps_unconfigured_mapping_deletes_failing() {
    let services = installed_key_resolution_services(None).await;
    let error = services
        .mappings
        .delete_key("mapping-hash")
        .await
        .unwrap_err();
    assert_eq!(error.message, "No connected db.");
}
