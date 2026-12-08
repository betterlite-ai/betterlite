#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_auth::jwt_key_resolution::ports::{
    KeyCreator, MappingCache, MappingWrite, MappingWriteError, NewKey, NewMapping,
    RegistrationIdentity,
};
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_paths::paths::Document;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::rule::{JwtKeyResolutionClaims, JwtKeyResolutionRule};
use crate::auth::auth_identity::credential_stages::CredentialStage;
use crate::auth::auth_identity::{AuthBackend, INSTALLED_STAGES, dispatch};
use crate::auth::{prefetch_stage, resolver_for, stage_input};
use crate::auth_context::testing::{MASTER_TEXT, master_caller};
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::jwt_key_resolution::Services;

const CHAT_ROUTE: &str = "/v1/chat/completions";

struct NullCache;

#[async_trait]
impl MappingCache for NullCache {
    async fn get(&self, _key: &str) -> Option<String> {
        None
    }

    async fn set(&self, _key: &str, _value: &str, _ttl: f64) -> Result<(), AuthFailure> {
        Ok(())
    }

    async fn delete(&self, _key: &str) -> Result<(), AuthFailure> {
        Ok(())
    }
}

struct UnusedIdentity;

#[async_trait]
impl MasterKeyResolver for UnusedIdentity {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Err(port_not_installed())
    }
}

struct UnusedSource;

#[async_trait]
impl JwtMappingSource for UnusedSource {
    async fn find_active_mapping(
        &self,
        _filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        Ok(None)
    }

    async fn mappings_for_tokens(
        &self,
        _hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        Ok(Vec::new())
    }
}

struct UnusedKeyCreator;

#[async_trait]
impl KeyCreator for UnusedKeyCreator {
    async fn create(&self, _request: NewKey<'_>) -> Result<SecretString, AuthFailure> {
        Err(port_not_installed())
    }
}

struct UnusedMappingWrite;

#[async_trait]
impl MappingWrite for UnusedMappingWrite {
    async fn create(&self, _mapping: NewMapping<'_>) -> Result<(), MappingWriteError> {
        Err(MappingWriteError::message(
            "the mapping port is not installed for this test".to_owned(),
        ))
    }

    async fn delete_key(&self, _token_hash: &str) -> Result<(), MappingWriteError> {
        Err(MappingWriteError::message(
            "the mapping port is not installed for this test".to_owned(),
        ))
    }
}

// The mapping a verified issuer-scoped claim resolves to; the stage's own filter belongs to B738's tests.
struct MappedSource(JwtMappingRow);

#[async_trait]
impl JwtMappingSource for MappedSource {
    async fn find_active_mapping(
        &self,
        _filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        Ok(Some(self.0.clone()))
    }

    async fn mappings_for_tokens(
        &self,
        _hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        Ok(Vec::new())
    }
}

struct MappedIdentity(UserAPIKeyAuth);

#[async_trait]
impl MasterKeyResolver for MappedIdentity {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Ok(self.0.clone())
    }
}

fn port_not_installed() -> AuthFailure {
    AuthFailure::Other {
        message: "the identity port is not installed for this test".to_owned(),
        param: None,
    }
}

fn services() -> Services {
    services_with(Arc::new(UnusedSource), Arc::new(UnusedIdentity))
}

fn services_with(
    source: Arc<dyn JwtMappingSource>,
    identity: Arc<dyn MasterKeyResolver>,
) -> Services {
    Services {
        source: Some(source),
        cache: Arc::new(NullCache),
        identity,
        keys: Arc::new(UnusedKeyCreator),
        mappings: Arc::new(UnusedMappingWrite),
    }
}

// the ports carry connections and secrets, so the stage input's Debug prints only the type name
#[test]
fn debug_names_the_services_without_the_ports() {
    assert_eq!(format!("{:?}", services()), "Services");
}

fn mapped_row() -> JwtMappingRow {
    JwtMappingRow {
        token: "hash-mapped".to_owned(),
        jwt_issuer: String::new(),
        jwt_claim_name: "role".to_owned(),
        jwt_claim_value: "admin".to_owned(),
    }
}

fn mapped_key() -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert(
        "token".to_owned(),
        JsonData::String("hash-mapped".to_owned()),
    );
    fields.insert("user_id".to_owned(), JsonData::String("user-42".to_owned()));
    fields.insert("team_id".to_owned(), JsonData::String("team-9".to_owned()));
    fields.insert("org_id".to_owned(), JsonData::String("org-9".to_owned()));
    fields.insert(
        "end_user_id".to_owned(),
        JsonData::String("end-9".to_owned()),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the mapped key builds")
}

fn config(behavior: &str) -> Config {
    let yaml = format!(
        "general_settings:\n  master_key: {MASTER_TEXT}\n  litellm_jwtauth:\n    virtual_key_claim_field: role\n    unregistered_jwt_client_behavior: {behavior}\n"
    );
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .expect("the test config loads")
}

fn claims(text: &str) -> JwtKeyResolutionClaims {
    JwtKeyResolutionClaims {
        claims: Document {
            json: serde_json::from_str(text).expect("the claims decode"),
        },
        identity: RegistrationIdentity {
            team_id: Some("team-1".to_owned()),
            user_id: Some("user-1".to_owned()),
            org_id: Some("org-1".to_owned()),
            end_user_id: None,
            agent_id: None,
        },
        managed_agent: false,
    }
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

#[tokio::test]
async fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::Credential(CredentialStage::JwtKeyResolution)));
    let db_teams = INSTALLED_STAGES
        .iter()
        .position(|stage| *stage == AuthBackend::JwtDbTeams)
        .unwrap();
    let resolution = INSTALLED_STAGES
        .iter()
        .position(|stage| *stage == AuthBackend::Credential(CredentialStage::JwtKeyResolution))
        .unwrap();
    let lookup = INSTALLED_STAGES
        .iter()
        .position(|stage| *stage == AuthBackend::AuthKeyLookup)
        .unwrap();
    assert!(db_teams < resolution);
    assert!(resolution < lookup);
    let config = config("fallback_team_mapping");
    let state = state_for(&config);
    *state.jwt_key_resolution.services.lock().unwrap() = Some(Arc::new(services()));
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(Arc::new(JwtKeyResolutionRule));
    request
        .extensions_mut()
        .insert(claims(r#"{"role":"admin"}"#));
    request.extensions_mut().insert(Arc::clone(&state));
    let caller = master_caller();
    let staged = stage_input(
        AuthBackend::Credential(CredentialStage::JwtKeyResolution),
        &request,
        Some(&caller),
        &resolver_for(&request),
        None,
    )
    .unwrap();
    let ready = prefetch_stage(staged).await.unwrap();
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let context = dispatch(
        AuthBackend::Credential(CredentialStage::JwtKeyResolution),
        &ready,
        &master,
    )
    .unwrap();
    assert_eq!(context.principal.subject, caller.principal.subject);
}

#[tokio::test]
async fn mapped_key_authorizes_the_request() {
    let config = config("fallback_team_mapping");
    let state = state_for(&config);
    *state.jwt_key_resolution.services.lock().unwrap() = Some(Arc::new(services_with(
        Arc::new(MappedSource(mapped_row())),
        Arc::new(MappedIdentity(mapped_key())),
    )));
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(Arc::new(JwtKeyResolutionRule));
    request
        .extensions_mut()
        .insert(claims(r#"{"role":"admin"}"#));
    request.extensions_mut().insert(Arc::clone(&state));
    let caller = master_caller();
    let staged = stage_input(
        AuthBackend::Credential(CredentialStage::JwtKeyResolution),
        &request,
        Some(&caller),
        &resolver_for(&request),
        None,
    )
    .unwrap();
    let ready = prefetch_stage(staged).await.unwrap();
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let context = dispatch(
        AuthBackend::Credential(CredentialStage::JwtKeyResolution),
        &ready,
        &master,
    )
    .unwrap();
    let principal = &context.principal;
    assert_eq!(principal.subject, "user-42");
    assert_eq!(principal.auth_method, AuthMethod::BearerJwt);
    assert_eq!(
        principal.organization.as_ref().map(|org| org.id.as_str()),
        Some("org-9")
    );
    assert_eq!(
        principal.end_user.as_ref().map(|end| end.id.as_str()),
        Some("end-9")
    );
    assert_eq!(
        principal.teams.first().map(|team| team.id.as_str()),
        Some("team-9")
    );
    let source = principal
        .source_key
        .0
        .as_ref()
        .expect("the mapped key is the caller's source");
    assert_eq!(key_identity(source).token_hash, Some("hash-mapped"));
}

#[tokio::test]
async fn failure_stops_downstream() {
    let config = config("reject");
    let state = state_for(&config);
    *state.jwt_key_resolution.services.lock().unwrap() = Some(Arc::new(services()));
    let reached = Arc::new(AtomicBool::new(false));
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_TEXT}"))
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(Arc::clone(&reached));
    let application = routes::router(
        Arc::clone(&state),
        Arc::new(AtomicBool::new(false)),
        Router::new().route(CHAT_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(Arc::new(JwtKeyResolutionRule)))
    .layer(Extension(claims(r#"{"sub":"user-1"}"#)));
    let response = application
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(
        text.contains(
            "JWT Key Mapping: Required claim 'role' is missing from the JWT. Access denied."
        ),
        "{text}"
    );
    assert!(text.contains("\"type\":\"auth_error\""), "{text}");
    assert!(text.contains("\"code\":\"403\""), "{text}");
    assert!(
        !reached.load(Ordering::Acquire),
        "the downstream handler is not called"
    );
}
