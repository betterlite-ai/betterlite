#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_end_users::object::EndUserRequest;
use betterlite_auth::auth_key_lookup::jwt::{JwtError, get_jwt_key_mapping_object};
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_resource_grants::vector_store::VectorStoreCheckError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::central_auth_checks::fetch::{SlotFailure, TeamSlotFailure};
use betterlite_auth::central_auth_checks::input::{EndUserFetch, UserFetch};
use betterlite_auth::end_user_identity::existence::{ExistenceError, UserProbe};
use betterlite_auth::identity_grants::records::{IdentityLoadError, UserQuery};
use betterlite_auth::membership_load::error::{MembershipLoadError, MembershipReadFailure};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::team_budget_admission::sources::MembershipSource;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup as _;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Deserialize;
use tower::ServiceExt as _;
use tracing::Level;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt;

use super::services::{config, get_health};
use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::api::vector_search_routes::registry::Stores;
use crate::routes::tests::{CatalogDatabase, router, state_for};
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::entity_model_access::content::production_rule;
use crate::state::health::readiness;
use crate::state::jwt_provisioning::build::build as jwt_services;
use crate::state::shared::{routed_stores, shared_stores};

#[derive(Deserialize)]
struct Listing {
    #[serde(rename = "litellm._async_success_callback")]
    asynchronous_success: Vec<String>,
    #[serde(rename = "litellm._async_failure_callback")]
    asynchronous_failure: Vec<String>,
    #[serde(rename = "litellm._async_input_callback")]
    asynchronous_input: Vec<String>,
    all_litellm_callbacks: Vec<String>,
    num_callbacks: usize,
}

fn register_callbacks(registry: &mut CallbackRegistry) {
    let mut register = |name: &str, list| {
        let identity = CallbackIdentity {
            class_name: name.to_owned(),
            attributes: IndexMap::new(),
        };
        let registration = registry.register(identity, CallbackSink::Tracing, list);
        assert_eq!(registration, Registration::Registered);
    };
    register("test-input", CallbackList::Input);
    register("test-failure", CallbackList::Failure);
    register("test-success-first", CallbackList::Success);
    register("test-success-second", CallbackList::Success);
}

#[rstest]
#[case::settings("/settings")]
#[case::callbacks("/active/callbacks")]
#[tokio::test]
async fn readiness_lists_registered_callbacks_in_the_sync_and_async_phases(#[case] path: &str) {
    let state = state_for(&config(BTreeMap::new()));
    register_callbacks(&mut state.shared.callbacks.write().unwrap());
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, path).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let listing: Listing = serde_json::from_slice(&body).unwrap();
    assert_eq!(listing.asynchronous_input, ["test-input"]);
    assert_eq!(listing.asynchronous_failure, ["test-failure"]);
    assert_eq!(
        listing.asynchronous_success,
        ["test-success-first", "test-success-second"]
    );
    let callbacks: Vec<&str> = listing
        .all_litellm_callbacks
        .iter()
        .map(String::as_str)
        .filter(|name| name.starts_with("test-"))
        .collect();
    assert_eq!(
        callbacks,
        [
            "test-input",
            "test-failure",
            "test-success-first",
            "test-success-second",
            "test-success-first",
            "test-success-second",
            "test-failure",
            "test-input",
        ]
    );
    assert_eq!(listing.num_callbacks, listing.all_litellm_callbacks.len());
}

#[derive(Deserialize)]
struct LogDetails {
    log_level: String,
    is_detailed_debug: bool,
}

#[rstest]
#[case::info(Level::INFO, "INFO", false)]
#[case::debug(Level::DEBUG, "DEBUG", true)]
#[case::warn(Level::WARN, "WARNING", false)]
#[tokio::test]
async fn readiness_details_use_litellm_log_levels(
    #[case] level: Level,
    #[case] expected: &str,
    #[case] debug: bool,
) {
    let subscriber = fmt().with_max_level(level).finish();
    let _guard = set_default(subscriber);
    let state = state_for(&config(BTreeMap::new()));
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, "/health/readiness/details").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let details: LogDetails = serde_json::from_slice(&body).unwrap();
    assert_eq!(details.log_level, expected);
    assert_eq!(details.is_detailed_debug, debug);
}

enum Lookup {
    User,
    EndUser,
    Project,
    Team,
    Membership,
    Jwt(JwtLookup),
    JwtMapping,
    ProxyBudget,
    PermissionReader,
    PermissionWriter,
    Access(AccessLookup),
}

enum JwtLookup {
    Membership,
    User,
    EndUser,
}

enum AccessLookup {
    EntityMembership,
    VectorPermission,
    RagPermission,
    KeyValidationUser,
    EndUserValidation(ValidationLookup),
}

enum ValidationLookup {
    User,
    EndUser,
}

async fn stall_permission(ports: &CentralPorts, writer: bool) {
    let database = ports.team_lookup.database.as_ref().unwrap();
    let store = if writer {
        &database.permission_writer
    } else {
        &database.permission_reader
    };
    let result = store.find_permission("stalled-permission").await;
    assert!(matches!(
        result,
        Err(PermissionError::Lookup(DbLookupError::Deadline(_)))
    ));
}

async fn stall_membership(memberships: &dyn MembershipSource) {
    let error = memberships
        .team_membership("stalled-user", "stalled-team")
        .await
        .unwrap_err();
    let MembershipLoadError::Shared(shared) = error else {
        panic!("expected the shared membership lookup to fail");
    };
    assert_membership_deadline(&shared);
}

fn assert_membership_deadline(error: &MembershipLoadError) {
    let MembershipLoadError::Read(MembershipReadFailure::Table { source }) = error else {
        panic!("expected a membership table read error");
    };
    assert!(matches!(
        source.as_ref(),
        AuthReadError::Lookup(DbLookupError::Deadline(_))
    ));
}

fn permission_key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([
        (
            "token".to_owned(),
            JsonData::String("sk-readiness".to_owned()),
        ),
        (
            "object_permission_id".to_owned(),
            JsonData::String("stalled-permission".to_owned()),
        ),
    ])))
    .unwrap()
}

async fn stall_entity_membership(state: &Arc<ServerState>) {
    let rule = production_rule(
        state,
        &permission_key(),
        &state.shared.http.tracker,
        None::<&ConfigCatalog>,
    )
    .unwrap();
    let memberships = rule.member_checks.memberships.as_deref().unwrap();
    let error = memberships
        .team_membership("stalled-user", "stalled-team")
        .await
        .unwrap_err();
    assert_membership_deadline(&error);
}

async fn stall_rag_permission(ports: &CentralPorts) {
    let body: JsonObject =
        serde_json::from_str(r#"{"retrieval_config":{"vector_store_id":"vs-1"}}"#).unwrap();
    let result = ports
        .collaborators
        .resources
        .check_vector_stores(&body, Some(&permission_key()), None)
        .await;
    assert!(matches!(result, Err(VectorStoreCheckError::Lookup(failure))
        if matches!(failure.source.as_ref(), AuthReadError::Lookup(DbLookupError::Deadline(_)))));
}

async fn stall_validation_reader(state: &Arc<ServerState>, lookup: ValidationLookup) {
    let resolver = state
        .end_user_identity
        .resolver(state, &state.shared.http.tracker)
        .unwrap();
    let lookups = resolver.lookups.as_ref().unwrap();
    match lookup {
        ValidationLookup::User => {
            let probe = UserProbe {
                user_id: "stalled-user",
                user_email: None,
                user_id_upsert: false,
                check_db_only: false,
            };
            let result = lookups.users.user_exists(&probe).await;
            assert!(matches!(
                result,
                Err(ExistenceError::User(UserLookupError::Unavailable(_)))
            ));
        }
        ValidationLookup::EndUser => {
            let exists = lookups
                .end_users
                .end_user_exists("stalled-end-user")
                .await
                .unwrap();
            assert!(!exists);
        }
    }
}

async fn stall_access(state: &Arc<ServerState>, ports: &CentralPorts, lookup: AccessLookup) {
    match lookup {
        AccessLookup::EntityMembership => stall_entity_membership(state).await,
        AccessLookup::RagPermission => stall_rag_permission(ports).await,
        AccessLookup::VectorPermission => {
            let registry = Stores::new(state, routed_stores(state)).unwrap();
            let permission = registry
                .load_permission("stalled-permission")
                .await
                .unwrap();
            assert!(permission.is_none());
        }
        AccessLookup::KeyValidationUser => {
            let users = state.auth_key_validation.user_lookup(state, None).unwrap();
            let result = users.get_user_by_id("stalled-user").await;
            assert!(matches!(result, Err(UserLookupError::Unavailable(_))));
        }
        AccessLookup::EndUserValidation(reader) => stall_validation_reader(state, reader).await,
    }
}

async fn stall_jwt_lookup(state: &Arc<ServerState>, lookup: JwtLookup) {
    let built = jwt_services(state).unwrap();
    match lookup {
        JwtLookup::Membership => stall_membership(built.memberships.as_ref()).await,
        JwtLookup::User => {
            let query = UserQuery {
                user_id: Some("stalled-user".to_owned()),
                user_email: None,
                sso_user_id: None,
                upsert: false,
            };
            let result = built.services.identity.read_identity(&query, None).await;
            assert!(matches!(result, Err(IdentityLoadError::User(_))));
        }
        JwtLookup::EndUser => {
            let request = EndUserRequest {
                end_user_id: Some("stalled-end-user"),
                token_end_user_max_budget: Some(Decimal::ONE),
                key_end_user_budget_id: None,
            };
            let result = built.services.end_users.get_end_user_object(&request).await;
            assert!(result.unwrap().is_none());
        }
    }
}

async fn stall_jwt_mapping(state: &ServerState) {
    let services = state
        .jwt_key_resolution
        .services
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    let mappings = services.source.as_deref().unwrap();
    let result = get_jwt_key_mapping_object("sub", "stalled-user", None, mappings).await;
    assert!(
        matches!(result, Err(JwtError::Read(source)) if matches!(source.as_ref(), AuthReadError::Lookup(DbLookupError::Deadline(_))))
    );
}

async fn stall_central_end_user(ports: &CentralPorts) {
    let request = EndUserFetch {
        end_user_id: "stalled-end-user",
        token_end_user_max_budget: Some(Decimal::ONE),
        key_end_user_budget_id: None,
    };
    // The end-user lookup catches the read error and treats the row as absent.
    assert!(ports.fetches.end_user(request).await.unwrap().is_none());
}

async fn stall_lookup(state: &Arc<ServerState>, ports: &CentralPorts, lookup: Lookup) {
    match lookup {
        Lookup::Access(source) => stall_access(state, ports, source).await,
        Lookup::PermissionReader => stall_permission(ports, false).await,
        Lookup::PermissionWriter => stall_permission(ports, true).await,
        Lookup::Membership => {
            stall_membership(ports.member_checks.memberships.as_deref().unwrap()).await;
        }
        Lookup::Jwt(source) => stall_jwt_lookup(state, source).await,
        Lookup::JwtMapping => stall_jwt_mapping(state).await,
        Lookup::Team => assert!(matches!(
            ports.fetches.team("stalled-team").await,
            Err(TeamSlotFailure::Lookup(_))
        )),
        Lookup::ProxyBudget => assert!(matches!(
            ports.fetches.global_spend("sk-readiness").await,
            Err(SlotFailure::Swallowed(_))
        )),
        Lookup::User => {
            let request = UserFetch {
                user_id: "stalled-user",
                upsert: false,
            };
            let result = ports.fetches.user(request).await;
            assert!(matches!(result, Err(SlotFailure::Swallowed(_))));
        }
        Lookup::EndUser => stall_central_end_user(ports).await,
        Lookup::Project => assert!(matches!(
            ports.fetches.project("stalled-project").await,
            Err(SlotFailure::Swallowed(_) | SlotFailure::Http(_))
        )),
    }
}

#[rstest]
#[case::user(Lookup::User, false, StatusCode::SERVICE_UNAVAILABLE)]
#[case::end_user(Lookup::EndUser, false, StatusCode::SERVICE_UNAVAILABLE)]
#[case::project(Lookup::Project, false, StatusCode::SERVICE_UNAVAILABLE)]
#[case::jwt_mapping(Lookup::JwtMapping, false, StatusCode::SERVICE_UNAVAILABLE)]
#[case::jwt_membership(
    Lookup::Jwt(JwtLookup::Membership),
    false,
    StatusCode::SERVICE_UNAVAILABLE
)]
#[case::jwt_user(Lookup::Jwt(JwtLookup::User), false, StatusCode::SERVICE_UNAVAILABLE)]
#[case::jwt_end_user(
    Lookup::Jwt(JwtLookup::EndUser),
    false,
    StatusCode::SERVICE_UNAVAILABLE
)]
#[case::membership(Lookup::Membership, false, StatusCode::SERVICE_UNAVAILABLE)]
#[case::membership_allowed(Lookup::Membership, true, StatusCode::OK)]
#[case::team(Lookup::Team, false, StatusCode::SERVICE_UNAVAILABLE)]
#[case::team_allowed(Lookup::Team, true, StatusCode::OK)]
#[case::proxy_budget(Lookup::ProxyBudget, false, StatusCode::SERVICE_UNAVAILABLE)]
#[case::proxy_budget_allowed(Lookup::ProxyBudget, true, StatusCode::OK)]
#[case::permission_reader(Lookup::PermissionReader, false, StatusCode::SERVICE_UNAVAILABLE)]
#[case::permission_writer(Lookup::PermissionWriter, true, StatusCode::OK)]
#[case::entity_membership(
    Lookup::Access(AccessLookup::EntityMembership),
    false,
    StatusCode::SERVICE_UNAVAILABLE
)]
#[case::vector_permission(
    Lookup::Access(AccessLookup::VectorPermission),
    false,
    StatusCode::SERVICE_UNAVAILABLE
)]
#[case::rag_permission(
    Lookup::Access(AccessLookup::RagPermission),
    false,
    StatusCode::SERVICE_UNAVAILABLE
)]
#[case::key_validation_user(
    Lookup::Access(AccessLookup::KeyValidationUser),
    false,
    StatusCode::SERVICE_UNAVAILABLE
)]
#[case::end_user_validation_user(
    Lookup::Access(AccessLookup::EndUserValidation(ValidationLookup::User)),
    false,
    StatusCode::SERVICE_UNAVAILABLE
)]
#[case::end_user_validation_end_user(
    Lookup::Access(AccessLookup::EndUserValidation(ValidationLookup::EndUser)),
    false,
    StatusCode::SERVICE_UNAVAILABLE
)]
#[tokio::test]
async fn readiness_reports_central_lookup_deadlines_after_a_successful_ping(
    #[case] lookup: Lookup,
    #[case] allowed: bool,
    #[case] expected: StatusCode,
) {
    let fixture = CatalogDatabase::open(3).await;
    let settings = lookup_settings(&fixture, &lookup, allowed);
    let state = fixture.state(&settings);
    if matches!(lookup, Lookup::JwtMapping) {
        state.jwt_auth.install(&state).await.unwrap();
    }
    let app = readiness::routes(&state);
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(
            &state,
            || shared_stores(&state.shared),
            &state.shared.http.tracker,
        )
        .unwrap();
    let held = fixture.pool.session().await.unwrap();
    held.batch_execute(
        r#"BEGIN; LOCK TABLE "LiteLLM_UserTable", "LiteLLM_EndUserTable", "LiteLLM_ProjectTable",
        "LiteLLM_TeamTable", "LiteLLM_TeamMembership", "LiteLLM_JWTKeyMapping", "LiteLLM_ObjectPermissionTable" IN ACCESS EXCLUSIVE MODE"#,
    )
    .await
    .unwrap();
    stall_lookup(&state, &ports, lookup).await;
    held.batch_execute("ROLLBACK").await.unwrap();
    drop(held);
    let request = Request::get("/health/readiness")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    assert!(text.contains("\"db\":\"stalled\""), "{text}");
    drop(ports);
    drop(state);
    fixture.close().await;
}

fn lookup_settings(fixture: &CatalogDatabase, lookup: &Lookup, allowed: bool) -> Config {
    let mut settings = ConfigLoader {
        lookup: BTreeMap::from([("PROXY_DB_LOOKUP_DEADLINE_SECONDS".to_owned(), "0.1".to_owned())]),
    }
    .load(&format!("general_settings:\n  allow_requests_on_db_unavailable: {allowed}\nlitellm_settings:\n  max_budget: 100.0\n"))
    .unwrap();
    if matches!(lookup, Lookup::JwtMapping) {
        settings.sections.jwt_verification.issuer = Some("https://issuer.example".to_owned());
        settings
            .sections
            .jwt_settings
            .virtual_keys
            .virtual_key_claim_field = Some("sub".to_owned());
    }
    if matches!(lookup, Lookup::Access(AccessLookup::EndUserValidation(_))) {
        settings.sections.database_urls.config_url = Some(SecretString::from(fixture.url()));
        settings
            .sections
            .end_user_registry
            .validate_end_user_id_in_db = true;
    }
    settings
}
