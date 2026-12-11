#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::agent_policy::{ManagedAgentContext, ManagedAgentMode};
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::dispatch::{JwtDispatch, Outcome, dispatch_jwt};
use betterlite_auth::auth_backend_dispatch::ports::{
    AgentIdentity, AuthBackend, AuthError, AuthenticatedKey, IdentityEvidence, JwtKeyMapping,
    ModelFacts, ModelRequest, ModelResolver, PendingAutoRegister, Ports, RegistrationIdentity,
    RequestContext, UserBudgets,
};
use betterlite_auth::auth_backend_dispatch::settings::DispatchSettings;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_headers::mode::{SelectedValidator, select_mode};
use betterlite_auth::auth_identity::errors::AuthError as IdentityError;
use betterlite_auth::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::roles::RolePermissions;
use betterlite_auth::dev_auth_mode::{AuthModeFlags, AuthModeSwitch};
use betterlite_auth::identity_grants::records::{IdentityLoadError, ResolvedIdentity, UserQuery};
use betterlite_auth::jwt_claims::claims::JwtClaims;
use betterlite_auth::jwt_key_resolution::ports::{
    KeyCreator, MappingCache, MappingWrite, MappingWriteError, NewKey, NewMapping,
};
use betterlite_auth::jwt_keys::agent::NoRegisteredAgents;
use betterlite_auth::jwt_keys::cache::KeyCache;
use betterlite_auth::jwt_keys::clock::Clock;
use betterlite_auth::jwt_keys::errors::KeyError;
use betterlite_auth::jwt_keys::http::FetchError;
use betterlite_auth::jwt_provisioning::error::ProvisioningError;
use betterlite_auth::jwt_provisioning::objects::{IdentityReader, ObjectReaders, OrgReader};
use betterlite_auth::jwt_provisioning::ports::EndUserRead;
use betterlite_auth::jwt_team_authorization::selection::RequestFacts;
use betterlite_auth::jwt_verification::settings::JwtVerificationSettings;
use betterlite_auth::jwt_verification::source::PublicKeySource;
use betterlite_auth::jwt_verification::userinfo::{UserinfoHttp, UserinfoReply};
use betterlite_auth::jwt_verification::verifier::JwtVerifier;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::groups::{ClaimFields, TeamFields};
use betterlite_config::sections::jwt_settings::records::{OverridePath, RoutingOverride, Selector};
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;

use super::backend::Backend;
use super::identity::resolve_claim_identity;
use super::mapping::Mapping;
use super::result::BuilderResult;
use super::settings::ClaimSettings;
use super::team::{TeamRequest, TeamStage};
use super::verification::{Authenticator, JwtAuthentication, VerificationPort};

const ROUTE: &str = "/v1/chat/completions";
const PRESENTED: &str = "a.b.c";
const USER_CLAIMS: &str = r#"{"sub":"user-1","email":"user@example.com"}"#;
const ADMIN_CLAIMS: &str =
    r#"{"sub":"admin-1","email":"admin@example.com","scope":"litellm_proxy_admin"}"#;
const MAPPED_CLAIMS: &str = r#"{"sub":"user-1","role":"admin"}"#;
const MAPPER_CACHE_KEY: &str = "jwt_key_mapping:role:admin";

fn claims_settings() -> Settings {
    Settings {
        claims: ClaimFields {
            user_id_jwt_field: Some("sub".to_owned()),
            user_email_jwt_field: Some("email".to_owned()),
            org_id_jwt_field: Some("org_id".to_owned()),
            ..ClaimFields::default()
        },
        teams: TeamFields {
            team_id_jwt_field: Some("team_id".to_owned()),
            ..TeamFields::default()
        },
        ..Settings::default()
    }
}

fn verified(text: &str, settings: &Settings) -> VerifiedClaims {
    let config = ClaimSettings::from_config(settings);
    VerifiedClaims::new(
        serde_json::from_str(text).unwrap(),
        config.auth,
        config.trusted_issuers,
    )
}

fn jwt_flags() -> AuthModeFlags {
    AuthModeFlags {
        enable_jwt_auth: AuthModeSwitch(true),
        enable_oauth2_auth: AuthModeSwitch(false),
        enable_oauth2_proxy_auth: AuthModeSwitch(false),
    }
}

fn dispatch_settings(mapping_configured: bool) -> DispatchSettings {
    DispatchSettings {
        flags: jwt_flags(),
        mapping_configured,
        mapping_ttl: 300.0,
    }
}

fn jwt_backend(settings: &Settings, claims: VerifiedClaims, team: Arc<dyn TeamStage>) -> Backend {
    Backend {
        settings: Arc::new(settings.clone()),
        claims: ClaimSettings::from_config(settings),
        authentication: Arc::new(FakeAuthenticator {
            claims,
            trusted: false,
        }),
        agents: None,
        agent_lookup: None,
        team,
        attach: None,
        users: None,
        admin_identity: None,
        permissions: RolePermissions::default(),
        database: false,
    }
}

fn context<'parts>(
    headers: &'parts IndexMap<String, String>,
    query: &'parts JsonObject,
    body: &'parts JsonObject,
) -> RequestContext<'parts> {
    RequestContext {
        route: ROUTE,
        method: Some("POST"),
        headers,
        query,
        body,
    }
}

fn jwt_dispatch(request: RequestContext<'_>) -> JwtDispatch<'_> {
    JwtDispatch {
        token: SecretString::from(PRESENTED.to_owned()),
        request,
        database: false,
    }
}

fn tenant_result() -> BuilderResult {
    BuilderResult {
        is_proxy_admin: false,
        team_id: Some("team-1".to_owned()),
        team_object: None,
        user_id: Some("user-1".to_owned()),
        user_email: Some("user@example.com".to_owned()),
        user_object: None,
        org_id: None,
        end_user_id: None,
        token: SecretString::from("resolved-key".to_owned()),
        team_membership: None,
        claims: serde_json::from_str(r#"{"sub":"user-1"}"#).unwrap(),
        agent_id: None,
        managed: None,
    }
}

fn override_for(issuer: &str) -> RoutingOverride {
    RoutingOverride {
        iss: Selector::One(issuer.to_owned()),
        client_id: None,
        scope: None,
        aud: None,
        path: OverridePath::Oauth2,
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ClaimsView {
    sub: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct KeyView {
    user_role: String,
    user_id: Option<String>,
    user_email: Option<String>,
    team_id: Option<String>,
    agent_id: Option<String>,
    jwt_claims: Option<ClaimsView>,
}

fn key_view(token: &UserAPIKeyAuth) -> KeyView {
    let text = serde_json::to_string(token).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn authenticated(outcome: Outcome) -> Box<UserAPIKeyAuth> {
    match outcome {
        Outcome::Authenticated(token) => token,
    }
}

struct FakeAuthenticator {
    claims: VerifiedClaims,
    trusted: bool,
}

#[async_trait]
impl Authenticator for FakeAuthenticator {
    async fn authenticate(
        &self,
        _token: &SecretString,
    ) -> Result<VerifiedClaims, Box<AuthFailure>> {
        Ok(self.claims.clone())
    }

    fn managed_issuer_trusted(&self, _claims: &VerifiedClaims) -> bool {
        self.trusted
    }
}

struct TeamSeen {
    user_id: Option<String>,
    team_id: Option<String>,
}

struct RecordingTeam {
    seen: Mutex<Vec<TeamSeen>>,
    answer: Result<BuilderResult, AuthFailure>,
}

impl RecordingTeam {
    fn call_count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn first_team_id(&self) -> Option<String> {
        self.seen
            .lock()
            .unwrap()
            .first()
            .and_then(|seen| seen.team_id.clone())
    }

    fn first_user_id(&self) -> Option<String> {
        self.seen
            .lock()
            .unwrap()
            .first()
            .and_then(|seen| seen.user_id.clone())
    }
}

#[async_trait]
impl TeamStage for RecordingTeam {
    async fn authorize(
        &self,
        input: TeamRequest,
        _request: &RequestFacts,
    ) -> Result<BuilderResult, Box<AuthFailure>> {
        self.seen.lock().unwrap().push(TeamSeen {
            user_id: input.identity.user_id.clone(),
            team_id: input.team.team_id.clone(),
        });
        self.answer.clone().map_err(Box::new)
    }
}

#[derive(Default)]
struct RecordingBackend {
    calls: AtomicUsize,
}

impl RecordingBackend {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl AuthBackend for RecordingBackend {
    async fn jwt(
        &self,
        _token: SecretString,
        _request: RequestContext<'_>,
    ) -> Result<AuthenticatedKey, AuthError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(AuthError::Failure(Box::new(AuthFailure::Other {
            message: "the mapped-key path must not build a JWT identity".to_owned(),
            param: None,
        })))
    }
}

#[derive(Default)]
struct RecordingModels {
    seen: Mutex<Vec<Option<String>>>,
}

impl RecordingModels {
    fn seen(&self) -> Vec<Option<String>> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelResolver for RecordingModels {
    async fn resolve(&self, request: ModelRequest<'_>) -> Result<ModelFacts, AuthFailure> {
        self.seen
            .lock()
            .unwrap()
            .push(request.team_id.map(str::to_owned));
        Ok(ModelFacts {
            label: "gpt-4o".to_owned(),
            budget_names: vec!["monthly".to_owned()],
            zero_cost: false,
        })
    }
}

#[derive(Default)]
struct RecordingBudgets {
    seen: Mutex<Vec<Vec<String>>>,
}

impl RecordingBudgets {
    fn seen(&self) -> Vec<Vec<String>> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl UserBudgets for RecordingBudgets {
    async fn check(&self, _token: &UserAPIKeyAuth, models: &[String]) -> Result<(), AuthFailure> {
        self.seen.lock().unwrap().push(models.to_vec());
        Ok(())
    }
}

struct FakeCache {
    values: BTreeMap<String, String>,
}

#[async_trait]
impl MappingCache for FakeCache {
    async fn get(&self, key: &str) -> Option<String> {
        self.values.get(key).cloned()
    }

    async fn set(&self, _key: &str, _value: &str, _ttl: f64) -> Result<(), AuthFailure> {
        Ok(())
    }

    async fn delete(&self, _key: &str) -> Result<(), AuthFailure> {
        Ok(())
    }
}

struct NoMappings;

#[async_trait]
impl JwtMappingSource for NoMappings {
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

struct RevokedResolver {
    failure: AuthFailure,
}

#[async_trait]
impl MasterKeyResolver for RevokedResolver {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Err(self.failure.clone())
    }
}

struct FailingKeys {
    failure: AuthFailure,
}

#[async_trait]
impl KeyCreator for FailingKeys {
    async fn create(&self, _request: NewKey<'_>) -> Result<SecretString, AuthFailure> {
        Err(self.failure.clone())
    }
}

struct NoKeys;

#[async_trait]
impl KeyCreator for NoKeys {
    async fn create(&self, _request: NewKey<'_>) -> Result<SecretString, AuthFailure> {
        Err(AuthFailure::Other {
            message: "the mapped-key path must not create a key".to_owned(),
            param: None,
        })
    }
}

struct NoWrites;

#[async_trait]
impl MappingWrite for NoWrites {
    async fn create(&self, _mapping: NewMapping<'_>) -> Result<(), MappingWriteError> {
        Err(MappingWriteError::message(
            "the test never writes a mapping".to_owned(),
        ))
    }

    async fn delete_key(&self, _token_hash: &str) -> Result<(), MappingWriteError> {
        Ok(())
    }
}

fn mapping(settings: &Settings, cache: FakeCache, identity: AuthFailure) -> Mapping {
    Mapping {
        settings: Arc::new(settings.clone()),
        source: Some(Arc::new(NoMappings)),
        cache: Arc::new(cache),
        identity: Arc::new(RevokedResolver { failure: identity }),
        keys: Arc::new(NoKeys),
        mappings: Arc::new(NoWrites),
    }
}

fn failing_mapping(settings: Settings, creation: AuthFailure) -> Mapping {
    Mapping {
        settings: Arc::new(settings),
        source: Some(Arc::new(NoMappings)),
        cache: Arc::new(FakeCache {
            values: BTreeMap::new(),
        }),
        identity: Arc::new(RevokedResolver {
            failure: AuthFailure::Other {
                message: "the test never resolves a key".to_owned(),
                param: None,
            },
        }),
        keys: Arc::new(FailingKeys {
            failure: creation.clone(),
        }),
        mappings: Arc::new(NoWrites),
    }
}

// auth_builder's standard path: the verified claim identity reaches the key the team stage resolved.
#[tokio::test]
async fn verified_jwt_request() {
    let settings = claims_settings();
    let team = Arc::new(RecordingTeam {
        seen: Mutex::new(Vec::new()),
        answer: Ok(tenant_result()),
    });
    let backend = jwt_backend(&settings, verified(USER_CLAIMS, &settings), team.clone());
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let key = backend
        .jwt(
            SecretString::from(PRESENTED.to_owned()),
            context(&headers, &query, &body),
        )
        .await
        .unwrap();
    assert!(!key.is_proxy_admin);
    let view = key_view(&key.token);
    assert_eq!(view.user_role, "internal_user");
    assert_eq!(view.user_id.as_deref(), Some("user-1"));
    assert_eq!(view.user_email.as_deref(), Some("user@example.com"));
    assert_eq!(view.team_id.as_deref(), Some("team-1"));
    assert_eq!(
        view.jwt_claims.and_then(|claims| claims.sub).as_deref(),
        Some("user-1")
    );
    assert_eq!(team.call_count(), 1);
    assert_eq!(team.first_user_id().as_deref(), Some("user-1"));
    assert_eq!(team.first_team_id(), None);
}

// The team stage's denial stops the dispatch: the caller gets its 403 and no key is built.
#[tokio::test]
async fn tenant_denied_no_dispatch() {
    let settings = claims_settings();
    let denial = AuthFailure::Http {
        detail: "Authentication Error: the tenant is not allowed".to_owned(),
        param: None,
        status_code: 403,
        invalid_virtual_key: false,
    };
    let team = Arc::new(RecordingTeam {
        seen: Mutex::new(Vec::new()),
        answer: Err(denial.clone()),
    });
    let backend = jwt_backend(&settings, verified(USER_CLAIMS, &settings), team.clone());
    let ports = Ports {
        backend: Some(Arc::new(backend)),
        ..Ports::default()
    };
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let request = context(&headers, &query, &body);
    let Err(error) = dispatch_jwt(jwt_dispatch(request), &ports, &dispatch_settings(false)).await
    else {
        panic!("a denied tenant must not authenticate");
    };
    assert_eq!(*error, denial);
    assert_eq!(team.call_count(), 1);
}

// auth_builder's budget sequence runs after a non-admin JWT identity resolves.
#[tokio::test]
async fn jwt_common_budget_check() {
    let settings = claims_settings();
    let team = Arc::new(RecordingTeam {
        seen: Mutex::new(Vec::new()),
        answer: Ok(tenant_result()),
    });
    let backend = jwt_backend(&settings, verified(USER_CLAIMS, &settings), team);
    let models = Arc::new(RecordingModels::default());
    let budgets = Arc::new(RecordingBudgets::default());
    let ports = Ports {
        backend: Some(Arc::new(backend)),
        models: Some(Arc::clone(&models)),
        budgets: Some(Arc::clone(&budgets)),
        ..Ports::default()
    };
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let request = context(&headers, &query, &body);
    let token = authenticated(
        dispatch_jwt(jwt_dispatch(request), &ports, &dispatch_settings(false))
            .await
            .unwrap(),
    );
    assert_eq!(key_view(&token).user_role, "internal_user");
    assert_eq!(models.seen(), vec![Some("team-1".to_owned())]);
    assert_eq!(budgets.seen(), vec![vec!["monthly".to_owned()]]);
}

// A cached mapping that resolves to a revoked key fails the dispatch before any JWT identity is built.
#[tokio::test]
async fn jwt_mapped_key_revoked() {
    let mut settings = claims_settings();
    settings.virtual_keys.virtual_key_claim_field = Some("role".to_owned());
    let revoked = AuthFailure::Http {
        detail: "Authentication Error: the key has been revoked".to_owned(),
        param: None,
        status_code: 401,
        invalid_virtual_key: true,
    };
    let cache = FakeCache {
        values: BTreeMap::from([(MAPPER_CACHE_KEY.to_owned(), "hashed-token".to_owned())]),
    };
    let mapping = mapping(&settings, cache, revoked.clone());
    let recorder = Arc::new(RecordingBackend::default());
    let ports = Ports {
        backend: Some(Arc::clone(&recorder)),
        mapping: Some(Arc::new(mapping)),
        verification: Some(Arc::new(VerificationPort(Arc::new(FakeAuthenticator {
            claims: verified(MAPPED_CLAIMS, &settings),
            trusted: false,
        })))),
        ..Ports::default()
    };
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let request = context(&headers, &query, &body);
    let Err(error) = dispatch_jwt(jwt_dispatch(request), &ports, &dispatch_settings(true)).await
    else {
        panic!("a revoked mapped key must not authenticate");
    };
    assert_eq!(*error, revoked);
    assert_eq!(recorder.calls(), 0);
}

// The routing override steers a JWT to the OAuth2 validator only when its verified issuer matches.
#[test]
fn oauth_selected_by_override() {
    let token = "eyJhbGciOiJub25lIn0.eyJpc3MiOiJpZHAuZXhhbXBsZSJ9.";
    let matched = [override_for("idp.example")];
    let other = [override_for("other.example")];
    let flags = jwt_flags();
    assert_eq!(
        select_mode(token, ROUTE, flags, Some(&matched)),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        select_mode(token, ROUTE, flags, Some(&other)),
        SelectedValidator::Jwt
    );
    assert_eq!(
        select_mode(token, ROUTE, flags, None),
        SelectedValidator::Jwt
    );
}

// AUTO_REGISTER's key creation failure keeps the typed answer the creation service raised.
#[tokio::test]
async fn registration_error() {
    let mut settings = claims_settings();
    settings.virtual_keys.virtual_key_claim_field = Some("role".to_owned());
    let creation = AuthFailure::Http {
        detail: "the key store rejected the new key".to_owned(),
        param: Some("key".to_owned()),
        status_code: 500,
        invalid_virtual_key: false,
    };
    let mapping = failing_mapping(settings, creation.clone());
    let pending = PendingAutoRegister {
        claim_field: "role".to_owned(),
        claim_value: "engineer".to_owned(),
        cache_key: "jwt_key_mapping:role:engineer".to_owned(),
        jwt_issuer: None,
    };
    let identity = RegistrationIdentity {
        team_id: None,
        user_id: Some("user-1"),
        org_id: None,
        end_user_id: None,
        agent_id: None,
    };
    let error = mapping
        .register_after_policy(&pending, identity)
        .await
        .unwrap_err();
    let AuthError::Failure(failure) = error else {
        panic!("a key creation failure is an auth failure");
    };
    assert_eq!(*failure, creation);
}

// LiteLLM's OSS build answers "JWT Auth is an enterprise only feature"; the MIT rewrite authenticates.
#[tokio::test]
async fn native_license_checks_and_paid_tier_quotas_are_absent_the_mit_behavior_is_ava() {
    let mut settings = claims_settings();
    settings.routes.admin_allowed_routes = vec!["openai_routes".to_owned()];
    let team = Arc::new(RecordingTeam {
        seen: Mutex::new(Vec::new()),
        answer: Err(AuthFailure::Other {
            message: "an admin never reaches the team stage".to_owned(),
            param: None,
        }),
    });
    let backend = jwt_backend(&settings, verified(ADMIN_CLAIMS, &settings), team.clone());
    let ports = Ports {
        backend: Some(Arc::new(backend)),
        ..Ports::default()
    };
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let request = context(&headers, &query, &body);
    let token = authenticated(
        dispatch_jwt(jwt_dispatch(request), &ports, &dispatch_settings(false))
            .await
            .unwrap(),
    );
    let view = key_view(&token);
    assert_eq!(view.user_role, "proxy_admin");
    assert_eq!(view.user_id.as_deref(), Some("admin-1"));
    assert_eq!(team.call_count(), 0);
}

// authenticate_jwt: an opaque token with oidc_userinfo_enabled reads the UserInfo document, not a JWT decode.
#[tokio::test]
async fn opaque_token_reads_the_oidc_userinfo_document() {
    let mut settings = claims_settings();
    settings.userinfo.oidc_userinfo_endpoint = Some("https://idp.example/userinfo".to_owned());
    settings.userinfo.oidc_userinfo_enabled = true;
    let authentication = jwt_authentication(&settings, None, None, true);
    let token = SecretString::from(OPAQUE.to_owned());
    let claims = authentication.authenticate(&token).await.unwrap();
    assert_eq!(
        claims
            .as_ref()
            .json
            .get("sub")
            .and_then(serde_json::Value::as_str),
        Some("user-1")
    );
}

// authenticate_jwt decodes a JWT even with a UserInfo endpoint configured when the option is off.
#[tokio::test]
async fn opaque_token_without_oidc_keeps_the_jwt_decode_failure() {
    let mut settings = claims_settings();
    settings.userinfo.oidc_userinfo_endpoint = Some("https://idp.example/userinfo".to_owned());
    settings.userinfo.oidc_userinfo_enabled = false;
    let authentication = jwt_authentication(&settings, None, None, false);
    let token = SecretString::from(OPAQUE.to_owned());
    let failure = authentication.authenticate(&token).await.unwrap_err();
    match *failure {
        AuthFailure::Proxy {
            exception,
            invalid_virtual_key,
        } => {
            assert_eq!(exception.error_type, "auth_error");
            assert_eq!(exception.code, "401");
            assert_eq!(exception.param.as_deref(), Some("None"));
            assert!(!invalid_virtual_key);
        }
        other => panic!("a failed JWT decode keeps its proxy exception, got {other:?}"),
    }
}

// managed_issuer_trusted reads the token's iss: only the configured issuer plus a nonempty audience trusts it.
#[test]
fn managed_issuer_trust_requires_the_configured_issuer_and_audience() {
    let settings = claims_settings();
    let scoped = jwt_authentication(
        &settings,
        Some("https://idp.example"),
        Some("litellm-proxy"),
        false,
    );
    assert!(
        scoped.managed_issuer_trusted(&verified(r#"{"iss":"https://idp.example"}"#, &settings))
    );
    assert!(!scoped.managed_issuer_trusted(&verified("{}", &settings)));
    assert!(
        !scoped.managed_issuer_trusted(&verified(r#"{"iss":"https://other.example"}"#, &settings))
    );
    assert!(!scoped.managed_issuer_trusted(&verified(r#"{"iss":5}"#, &settings)));
    let unscoped = jwt_authentication(&settings, Some("https://idp.example"), None, false);
    assert!(
        !unscoped.managed_issuer_trusted(&verified(r#"{"iss":"https://idp.example"}"#, &settings))
    );
}

const OPAQUE: &str = "opaque-token";

struct MemoryCache;

#[async_trait]
impl KeyCache for MemoryCache {
    async fn read_value(&self, _key: &str) -> Result<Option<Json>, AuthCacheError> {
        Ok(None)
    }

    async fn write_value(
        &self,
        _key: &str,
        _value: &Json,
        _ttl_seconds: f64,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }
}

struct UserinfoDocument;

#[async_trait]
impl UserinfoHttp for UserinfoDocument {
    async fn get(
        &self,
        _url: &str,
        _authorization: &str,
        _accept: &str,
    ) -> Result<UserinfoReply, FetchError> {
        Ok(UserinfoReply {
            status: 200,
            body: br#"{"sub":"user-1","email":"user@example.com"}"#.to_vec(),
        })
    }

    fn close(&self) {}
}

struct FrozenClock;

#[async_trait]
impl Clock for FrozenClock {
    fn now(&self) -> f64 {
        1_700_000_000.0
    }

    async fn sleep(&self, _delay: Duration) {}
}

struct UnusedSource;

#[async_trait]
impl PublicKeySource for UnusedSource {
    async fn resolve_public_key(&self, _kid: Option<&str>) -> Result<Json, KeyError> {
        Err(KeyError::Unreachable {
            message: "the test never fetches a key".to_owned(),
        })
    }

    async fn resolve_keys_for_url(
        &self,
        _jwks_url: &str,
        _kid: Option<&str>,
    ) -> Result<Json, KeyError> {
        Err(KeyError::Unreachable {
            message: "the test never fetches a key".to_owned(),
        })
    }
}

fn jwt_authentication(
    settings: &Settings,
    issuer: Option<&str>,
    audience: Option<&str>,
    oidc_userinfo_enabled: bool,
) -> JwtAuthentication {
    let claims = ClaimSettings::from_config(settings);
    JwtAuthentication {
        verifier: Arc::new(JwtVerifier::new(
            Arc::new(JwtVerificationSettings {
                audience: audience.map(str::to_owned),
                issuer: issuer.map(str::to_owned),
                jwt: settings.clone(),
            }),
            Arc::new(MemoryCache),
            Arc::new(UserinfoDocument),
            Arc::new(FrozenClock),
        )),
        source: Arc::new(UnusedSource),
        settings: claims,
        oidc_userinfo_enabled,
    }
}

// _resolve_claim_identity keeps the canonical id the reader returned, not the id the token named.
#[tokio::test]
async fn claim_identity_uses_the_canonical_user_id() {
    let mut settings = claims_settings();
    settings.claims.user_id_upsert = true;
    let claim_settings = ClaimSettings::from_config(&settings);
    let claims = JwtClaims {
        claims: serde_json::from_str(USER_CLAIMS).unwrap(),
        settings: &claim_settings.auth,
        trusted_issuers: &claim_settings.trusted_issuers,
    };
    let identity_reader = Arc::new(RecordingIdentity {
        seen: Mutex::new(None),
    });
    let readers = ObjectReaders {
        orgs: Arc::new(NoOrgs),
        identity: Arc::clone(&identity_reader) as Arc<dyn IdentityReader>,
        end_users: Arc::new(NoEndUsers),
    };
    let identity = resolve_claim_identity(&claims, &settings, &readers, &NoRegisteredAgents)
        .await
        .unwrap();
    assert_eq!(identity.user_id.as_deref(), Some("canonical-1"));
    assert!(identity.user_object.is_none());
    assert!(identity.agent_id.is_none());
    assert_eq!(
        identity_reader.seen.lock().unwrap().clone(),
        Some(SeenQuery {
            user_id: Some("user-1".to_owned()),
            user_email: Some("user@example.com".to_owned()),
            upsert: false,
        })
    );
}

// _resolve_claim_identity denies a token whose email is outside the enforced domain before any write.
#[tokio::test]
async fn claim_identity_denies_a_disallowed_email_domain() {
    let mut settings = claims_settings();
    settings.claims.user_allowed_email_domain = Some("example.com".to_owned());
    let claim_settings = ClaimSettings::from_config(&settings);
    let claims = JwtClaims {
        claims: serde_json::from_str(r#"{"sub":"user-1","email":"user@elsewhere.test"}"#).unwrap(),
        settings: &claim_settings.auth,
        trusted_issuers: &claim_settings.trusted_issuers,
    };
    let readers = ObjectReaders {
        orgs: Arc::new(NoOrgs),
        identity: Arc::new(RecordingIdentity {
            seen: Mutex::new(None),
        }),
        end_users: Arc::new(NoEndUsers),
    };
    let failure = resolve_claim_identity(&claims, &settings, &readers, &NoRegisteredAgents)
        .await
        .unwrap_err();
    match *failure {
        AuthFailure::Proxy {
            exception,
            invalid_virtual_key,
        } => {
            assert_eq!(exception.error_type, "auth_error");
            assert_eq!(exception.param.as_deref(), Some("user_email"));
            assert_eq!(exception.code, "403");
            assert!(!invalid_virtual_key);
        }
        other => panic!("a disallowed email domain keeps its proxy denial, got {other:?}"),
    }
}

// A claim of the wrong type keeps its typed failure instead of becoming an empty identity.
#[tokio::test]
async fn claim_identity_keeps_its_typed_claim_failure() {
    let settings = claims_settings();
    let claim_settings = ClaimSettings::from_config(&settings);
    let claims = JwtClaims {
        claims: serde_json::from_str(r#"{"sub":5}"#).unwrap(),
        settings: &claim_settings.auth,
        trusted_issuers: &claim_settings.trusted_issuers,
    };
    let readers = ObjectReaders {
        orgs: Arc::new(NoOrgs),
        identity: Arc::new(EmptyIdentity),
        end_users: Arc::new(NoEndUsers),
    };
    let failure = resolve_claim_identity(&claims, &settings, &readers, &NoRegisteredAgents)
        .await
        .unwrap_err();
    match *failure {
        AuthFailure::Other { message, param } => {
            assert!(
                message.contains("does not hold the declared type"),
                "{message}"
            );
            assert_eq!(param, None);
        }
        other => panic!("a claim type failure stays an auth failure, got {other:?}"),
    }
}

// A scope claim of the wrong type keeps the role failure it raised.
#[tokio::test]
async fn claim_identity_keeps_its_typed_role_failure() {
    let settings = claims_settings();
    let claim_settings = ClaimSettings::from_config(&settings);
    let claims = JwtClaims {
        claims: serde_json::from_str(r#"{"sub":"user-1","scope":5}"#).unwrap(),
        settings: &claim_settings.auth,
        trusted_issuers: &claim_settings.trusted_issuers,
    };
    let readers = ObjectReaders {
        orgs: Arc::new(NoOrgs),
        identity: Arc::new(EmptyIdentity),
        end_users: Arc::new(NoEndUsers),
    };
    let failure = resolve_claim_identity(&claims, &settings, &readers, &NoRegisteredAgents)
        .await
        .unwrap_err();
    match *failure {
        AuthFailure::Other { message, .. } => {
            assert!(message.contains("scope claim holds number"), "{message}");
        }
        other => panic!("a scope type failure stays an auth failure, got {other:?}"),
    }
}

// An unregistered agent claim is the 403 the agent selection raised.
#[tokio::test]
async fn claim_identity_keeps_its_typed_selection_failure() {
    let mut settings = claims_settings();
    settings.claims.agent_id_jwt_field = Some("agent".to_owned());
    let claim_settings = ClaimSettings::from_config(&settings);
    let claims = JwtClaims {
        claims: serde_json::from_str(r#"{"sub":"user-1","agent":"ghost"}"#).unwrap(),
        settings: &claim_settings.auth,
        trusted_issuers: &claim_settings.trusted_issuers,
    };
    let readers = ObjectReaders {
        orgs: Arc::new(NoOrgs),
        identity: Arc::new(EmptyIdentity),
        end_users: Arc::new(NoEndUsers),
    };
    let failure = resolve_claim_identity(&claims, &settings, &readers, &NoRegisteredAgents)
        .await
        .unwrap_err();
    match *failure {
        AuthFailure::Proxy { exception, .. } => {
            assert_eq!(exception.error_type, "auth_error");
            assert_eq!(exception.code, "403");
        }
        other => panic!("an unregistered agent keeps its selection denial, got {other:?}"),
    }
}

// An admin token whose user row is gone keeps the id the claims named.
#[tokio::test]
async fn claim_identity_keeps_the_admin_id_when_the_user_is_gone() {
    let settings = claims_settings();
    let claim_settings = ClaimSettings::from_config(&settings);
    let claims = JwtClaims {
        claims: serde_json::from_str(ADMIN_CLAIMS).unwrap(),
        settings: &claim_settings.auth,
        trusted_issuers: &claim_settings.trusted_issuers,
    };
    let readers = ObjectReaders {
        orgs: Arc::new(NoOrgs),
        identity: Arc::new(GoneIdentity),
        end_users: Arc::new(NoEndUsers),
    };
    let identity = resolve_claim_identity(&claims, &settings, &readers, &NoRegisteredAgents)
        .await
        .unwrap();
    assert_eq!(identity.user_id.as_deref(), Some("admin-1"));
    assert!(identity.user_object.is_none());
}

// The same gone row fails a non-admin token instead of becoming an identity.
#[tokio::test]
async fn claim_identity_refuses_a_gone_user_for_a_non_admin() {
    let settings = claims_settings();
    let claim_settings = ClaimSettings::from_config(&settings);
    let claims = JwtClaims {
        claims: serde_json::from_str(USER_CLAIMS).unwrap(),
        settings: &claim_settings.auth,
        trusted_issuers: &claim_settings.trusted_issuers,
    };
    let readers = ObjectReaders {
        orgs: Arc::new(NoOrgs),
        identity: Arc::new(GoneIdentity),
        end_users: Arc::new(NoEndUsers),
    };
    let failure = resolve_claim_identity(&claims, &settings, &readers, &NoRegisteredAgents)
        .await
        .unwrap_err();
    match *failure {
        AuthFailure::Proxy { exception, .. } => {
            assert_eq!(exception.error_type, "auth_error");
            assert_eq!(exception.code, "401");
        }
        other => panic!("a gone user keeps its lookup failure, got {other:?}"),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SeenQuery {
    user_id: Option<String>,
    user_email: Option<String>,
    upsert: bool,
}

struct RecordingIdentity {
    seen: Mutex<Option<SeenQuery>>,
}

#[async_trait]
impl IdentityReader for RecordingIdentity {
    async fn read_identity(
        &self,
        query: &UserQuery,
        _team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        *self.seen.lock().unwrap() = Some(SeenQuery {
            user_id: query.user_id.clone(),
            user_email: query.user_email.clone(),
            upsert: query.upsert,
        });
        Ok(ResolvedIdentity {
            user: None,
            membership: None,
            effective_user_id: Some("canonical-1".to_owned()),
        })
    }
}

struct GoneIdentity;

#[async_trait]
impl IdentityReader for GoneIdentity {
    async fn read_identity(
        &self,
        _query: &UserQuery,
        _team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        Err(IdentityLoadError::User(Box::new(
            UserLookupError::NotFound(IdentityError::UserNotFound {
                user_id: "user-1".to_owned(),
            }),
        )))
    }
}

struct EmptyIdentity;

#[async_trait]
impl IdentityReader for EmptyIdentity {
    async fn read_identity(
        &self,
        _query: &UserQuery,
        _team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        Ok(ResolvedIdentity {
            user: None,
            membership: None,
            effective_user_id: None,
        })
    }
}

struct NoOrgs;

#[async_trait]
impl OrgReader for NoOrgs {
    async fn by_id(&self, _org_id: &str) -> Result<Option<OrganizationTable>, ProvisioningError> {
        Ok(None)
    }

    async fn by_alias(
        &self,
        _org_alias: &str,
    ) -> Result<Option<OrganizationTable>, ProvisioningError> {
        Ok(None)
    }
}

struct NoEndUsers;

#[async_trait]
impl EndUserRead for NoEndUsers {
    async fn get_end_user_object(
        &self,
        _request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        Ok(None)
    }
}

struct RecordingAgents {
    answer: Option<ManagedAgentContext>,
    recorded: AtomicUsize,
}

impl RecordingAgents {
    fn recorded(&self) -> usize {
        self.recorded.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl AgentIdentity for RecordingAgents {
    async fn resolve(
        &self,
        _claims: &VerifiedClaims,
    ) -> Result<Option<ManagedAgentContext>, AuthError> {
        Ok(self.answer.clone())
    }

    async fn record(&self, _agent: &ManagedAgentContext) -> Result<IdentityEvidence, AuthError> {
        self.recorded.fetch_add(1, Ordering::SeqCst);
        Ok(IdentityEvidence)
    }
}

fn managed_agent(mode: ManagedAgentMode) -> ManagedAgentContext {
    ManagedAgentContext {
        agent_id: "agent-1".to_owned(),
        binding_revision: None,
        mode,
        user_id: Some("agent-owner".to_owned()),
        subject_oid: None,
    }
}

fn managed_backend(
    settings: &Settings,
    claims: VerifiedClaims,
    trusted: bool,
    agents: Arc<RecordingAgents>,
    team: Arc<RecordingTeam>,
) -> Backend {
    let authenticator_claims = claims.clone();
    let mut backend = jwt_backend(settings, claims, team);
    backend.authentication = Arc::new(FakeAuthenticator {
        claims: authenticator_claims,
        trusted,
    });
    backend.agents = Some(agents as Arc<dyn AgentIdentity>);
    backend
}

// authenticate_jwt's managed branch refuses an issuer the proxy's settings do not trust, before any evidence write.
#[tokio::test]
async fn managed_agent_requires_a_trusted_issuer() {
    let settings = claims_settings();
    let team = Arc::new(RecordingTeam {
        seen: Mutex::new(Vec::new()),
        answer: Ok(tenant_result()),
    });
    let agents = Arc::new(RecordingAgents {
        answer: Some(managed_agent(ManagedAgentMode::Delegated)),
        recorded: AtomicUsize::new(0),
    });
    let backend = managed_backend(
        &settings,
        verified(USER_CLAIMS, &settings),
        false,
        Arc::clone(&agents),
        team.clone(),
    );
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let Err(error) = backend
        .jwt(
            SecretString::from(PRESENTED.to_owned()),
            context(&headers, &query, &body),
        )
        .await
    else {
        panic!("an untrusted managed issuer must not authenticate");
    };
    let AuthError::Failure(failure) = error else {
        panic!("a managed denial is an auth failure");
    };
    match *failure {
        AuthFailure::Http {
            detail,
            status_code,
            ..
        } => {
            assert_eq!(
                detail,
                "Managed agents require trusted JWT issuer and audience validation"
            );
            assert_eq!(status_code, 403);
        }
        other => panic!("expected the issuer denial, got {other:?}"),
    }
    assert_eq!(team.call_count(), 0);
    assert_eq!(agents.recorded(), 0);
}

// A managed agent may call an inference route, and its evidence is recorded before the team stage.
#[tokio::test]
async fn managed_agent_route_is_admitted() {
    let settings = claims_settings();
    let team = Arc::new(RecordingTeam {
        seen: Mutex::new(Vec::new()),
        answer: Ok(tenant_result()),
    });
    let agents = Arc::new(RecordingAgents {
        answer: Some(managed_agent(ManagedAgentMode::Delegated)),
        recorded: AtomicUsize::new(0),
    });
    let backend = managed_backend(
        &settings,
        verified(USER_CLAIMS, &settings),
        true,
        Arc::clone(&agents),
        team.clone(),
    );
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let key = backend
        .jwt(
            SecretString::from(PRESENTED.to_owned()),
            context(&headers, &query, &body),
        )
        .await
        .unwrap();
    let view = key_view(&key.token);
    assert_eq!(view.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(team.first_user_id().as_deref(), Some("agent-owner"));
    assert_eq!(agents.recorded(), 1);
}

// A managed agent outside the inference and discovery routes is refused before its evidence is written.
#[tokio::test]
async fn managed_agent_route_is_refused() {
    let settings = claims_settings();
    let team = Arc::new(RecordingTeam {
        seen: Mutex::new(Vec::new()),
        answer: Ok(tenant_result()),
    });
    let agents = Arc::new(RecordingAgents {
        answer: Some(managed_agent(ManagedAgentMode::Delegated)),
        recorded: AtomicUsize::new(0),
    });
    let backend = managed_backend(
        &settings,
        verified(USER_CLAIMS, &settings),
        true,
        Arc::clone(&agents),
        team.clone(),
    );
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let request = RequestContext {
        route: "/v1/models",
        method: Some("POST"),
        headers: &headers,
        query: &query,
        body: &body,
    };
    let Err(error) = backend
        .jwt(SecretString::from(PRESENTED.to_owned()), request)
        .await
    else {
        panic!("a managed agent outside its routes must not authenticate");
    };
    let AuthError::Failure(failure) = error else {
        panic!("a managed denial is an auth failure");
    };
    match *failure {
        AuthFailure::Http {
            detail,
            status_code,
            ..
        } => {
            assert_eq!(
                detail,
                "Agent identities can only access inference and agent discovery routes"
            );
            assert_eq!(status_code, 403);
        }
        other => panic!("expected the route denial, got {other:?}"),
    }
    assert_eq!(team.call_count(), 0);
    assert_eq!(agents.recorded(), 0);
}

// An autonomous managed agent returns its own identity before the team stage, with no user id.
#[tokio::test]
async fn autonomous_managed_agent_skips_the_team_stage() {
    let settings = claims_settings();
    let team = Arc::new(RecordingTeam {
        seen: Mutex::new(Vec::new()),
        answer: Ok(tenant_result()),
    });
    let agents = Arc::new(RecordingAgents {
        answer: Some(managed_agent(ManagedAgentMode::Autonomous)),
        recorded: AtomicUsize::new(0),
    });
    let backend = managed_backend(
        &settings,
        verified(USER_CLAIMS, &settings),
        true,
        Arc::clone(&agents),
        team.clone(),
    );
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let key = backend
        .jwt(
            SecretString::from(PRESENTED.to_owned()),
            context(&headers, &query, &body),
        )
        .await
        .unwrap();
    let view = key_view(&key.token);
    assert_eq!(view.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(view.user_id, None);
    assert_eq!(team.call_count(), 0);
    assert_eq!(agents.recorded(), 1);
}

// A token with no managed agent keeps the ordinary claim identity and records no evidence.
#[tokio::test]
async fn unmanaged_jwt_skips_the_agent_port() {
    let settings = claims_settings();
    let team = Arc::new(RecordingTeam {
        seen: Mutex::new(Vec::new()),
        answer: Ok(tenant_result()),
    });
    let agents = Arc::new(RecordingAgents {
        answer: None,
        recorded: AtomicUsize::new(0),
    });
    let backend = managed_backend(
        &settings,
        verified(USER_CLAIMS, &settings),
        false,
        Arc::clone(&agents),
        team.clone(),
    );
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    backend
        .jwt(
            SecretString::from(PRESENTED.to_owned()),
            context(&headers, &query, &body),
        )
        .await
        .unwrap();
    assert_eq!(team.first_user_id().as_deref(), Some("user-1"));
    assert_eq!(agents.recorded(), 0);
}
