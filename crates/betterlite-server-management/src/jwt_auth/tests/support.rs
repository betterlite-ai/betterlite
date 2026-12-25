use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::agent_policy::{ManagedAgentContext, ManagedAgentMode};
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::dispatch::{JwtDispatch, Outcome};
use betterlite_auth::auth_backend_dispatch::ports::{
    AgentIdentity, AuthBackend, AuthError, AuthenticatedKey, ClaimsVerification, IdentityEvidence,
    ModelFacts, ModelRequest, ModelResolver, RequestContext, UserBudgets,
};
use betterlite_auth::auth_backend_dispatch::settings::DispatchSettings;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_identity::errors::AuthError as IdentityError;
use betterlite_auth::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::roles::RolePermissions;
use betterlite_auth::dev_auth_mode::{AuthModeFlags, AuthModeSwitch};
use betterlite_auth::identity_grants::records::{IdentityLoadError, ResolvedIdentity, UserQuery};
use betterlite_auth::jwt_db_teams::admin::AttachedTeam;
use betterlite_auth::jwt_key_resolution::ports::{
    KeyCreator, MappingCache, MappingWrite, MappingWriteError, NewKey, NewMapping,
};
use betterlite_auth::jwt_keys::cache::KeyCache;
use betterlite_auth::jwt_keys::clock::Clock;
use betterlite_auth::jwt_keys::errors::KeyError;
use betterlite_auth::jwt_keys::http::FetchError;
use betterlite_auth::jwt_provisioning::error::ProvisioningError;
use betterlite_auth::jwt_provisioning::objects::{IdentityReader, OrgReader};
use betterlite_auth::jwt_provisioning::ports::EndUserRead;
use betterlite_auth::jwt_team_authorization::selection::RequestFacts;
use betterlite_auth::jwt_verification::settings::JwtVerificationSettings;
use betterlite_auth::jwt_verification::source::PublicKeySource;
use betterlite_auth::jwt_verification::userinfo::{UserinfoHttp, UserinfoReply};
use betterlite_auth::jwt_verification::verifier::JwtVerifier;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::records::{OverridePath, RoutingOverride, Selector};
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;

use super::super::admin::AdminTeamAttach;
use super::super::backend::Backend;
use super::super::mapping::Mapping;
use super::super::result::BuilderResult;
use super::super::settings::ClaimSettings;
use super::super::team::{TeamRequest, TeamStage};
use super::super::verification::{Authenticator, JwtAuthentication, VerificationPort};

pub(super) const ROUTE: &str = "/v1/chat/completions";
pub(super) const PRESENTED: &str = "a.b.c";
pub(super) const USER_CLAIMS: &str = r#"{"sub":"user-1","email":"user@example.com"}"#;
pub(super) const ADMIN_CLAIMS: &str =
    r#"{"sub":"admin-1","email":"admin@example.com","scope":"litellm_proxy_admin"}"#;
pub(super) const MAPPED_CLAIMS: &str = r#"{"sub":"user-1","role":"admin"}"#;
pub(super) const MAPPER_CACHE_KEY: &str = "jwt_key_mapping:role:admin";
pub(super) const OPAQUE: &str = "opaque-token";

pub(super) fn claims_settings() -> Settings {
    let mut settings = Settings::default();
    settings.claims.user_id_jwt_field = Some("sub".to_owned());
    settings.claims.user_email_jwt_field = Some("email".to_owned());
    settings.claims.org_id_jwt_field = Some("org_id".to_owned());
    settings.teams.team_id_jwt_field = Some("team_id".to_owned());
    settings
}

pub(super) fn verified(text: &str, settings: &Settings) -> VerifiedClaims {
    let config = ClaimSettings::from_config(settings);
    VerifiedClaims::new(
        serde_json::from_str(text).unwrap(),
        config.auth,
        config.trusted_issuers,
    )
}

pub(super) fn jwt_flags() -> AuthModeFlags {
    AuthModeFlags {
        enable_jwt_auth: AuthModeSwitch(true),
        enable_oauth2_auth: AuthModeSwitch(false),
        enable_oauth2_proxy_auth: AuthModeSwitch(false),
    }
}

pub(super) fn dispatch_settings(mapping_configured: bool) -> DispatchSettings {
    DispatchSettings {
        flags: jwt_flags(),
        mapping_configured,
        mapping_ttl: 300.0,
    }
}

pub(super) fn jwt_backend(
    settings: &Settings,
    claims: VerifiedClaims,
    team: Arc<RecordingTeam>,
) -> Backend {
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

pub(super) fn context<'parts>(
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

pub(super) fn jwt_dispatch(request: RequestContext<'_>) -> JwtDispatch<'_> {
    JwtDispatch {
        token: SecretString::from(PRESENTED.to_owned()),
        request,
        database: false,
    }
}

pub(super) fn tenant_result() -> BuilderResult {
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

pub(super) fn override_for(issuer: &str) -> RoutingOverride {
    RoutingOverride {
        iss: Selector::One(issuer.to_owned()),
        client_id: None,
        scope: None,
        aud: None,
        path: OverridePath::Oauth2,
    }
}

pub(super) fn key_view(token: &UserAPIKeyAuth) -> KeyView {
    let text = serde_json::to_string(token).unwrap();
    serde_json::from_str(&text).unwrap()
}

pub(super) fn authenticated(outcome: Outcome) -> Box<UserAPIKeyAuth> {
    match outcome {
        Outcome::Authenticated(token) => token,
    }
}

pub(super) fn verification_port(claims: VerifiedClaims) -> Arc<dyn ClaimsVerification> {
    Arc::new(VerificationPort(Arc::new(FakeAuthenticator {
        claims,
        trusted: false,
    })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct ClaimsView {
    pub(super) sub: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct KeyView {
    pub(super) user_role: String,
    pub(super) user_id: Option<String>,
    pub(super) user_email: Option<String>,
    pub(super) team_id: Option<String>,
    pub(super) team_alias: Option<String>,
    pub(super) team_tpm_limit: Option<i64>,
    pub(super) team_models: Vec<String>,
    pub(super) agent_id: Option<String>,
    pub(super) jwt_claims: Option<ClaimsView>,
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
    agent_id: Option<String>,
    managed: bool,
    model: Option<String>,
    provisioning: Option<bool>,
}

pub(super) struct RecordingTeam {
    seen: Mutex<Vec<TeamSeen>>,
    answer: Result<BuilderResult, AuthFailure>,
}

impl RecordingTeam {
    pub(super) fn new(answer: Result<BuilderResult, AuthFailure>) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            answer,
        }
    }

    pub(super) fn call_count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    pub(super) fn first_model(&self) -> Option<String> {
        self.seen
            .lock()
            .unwrap()
            .first()
            .and_then(|seen| seen.model.clone())
    }

    pub(super) fn first_team_id(&self) -> Option<String> {
        self.seen
            .lock()
            .unwrap()
            .first()
            .and_then(|seen| seen.team_id.clone())
    }

    pub(super) fn first_user_id(&self) -> Option<String> {
        self.seen
            .lock()
            .unwrap()
            .first()
            .and_then(|seen| seen.user_id.clone())
    }

    pub(super) fn first_agent_id(&self) -> Option<String> {
        self.seen
            .lock()
            .unwrap()
            .first()
            .and_then(|seen| seen.agent_id.clone())
    }

    pub(super) fn first_managed(&self) -> bool {
        self.seen
            .lock()
            .unwrap()
            .first()
            .is_some_and(|seen| seen.managed)
    }

    pub(super) fn first_provisioning(&self) -> Option<bool> {
        self.seen
            .lock()
            .unwrap()
            .first()
            .and_then(|seen| seen.provisioning)
    }
}

#[async_trait]
impl TeamStage for RecordingTeam {
    async fn authorize(
        &self,
        input: TeamRequest,
        request: &RequestFacts,
    ) -> Result<BuilderResult, Box<AuthFailure>> {
        self.seen.lock().unwrap().push(TeamSeen {
            user_id: input.identity.user_id.clone(),
            team_id: input.team.team_id.clone(),
            agent_id: input.agent_id.clone(),
            managed: input.managed.is_some(),
            model: request.requested_model.clone(),
            provisioning: input.provisioning,
        });
        let mut result = self.answer.clone().map_err(Box::new)?;
        result.agent_id = input.agent_id;
        result.managed = input.managed;
        result.user_id = input.identity.user_id;
        result.user_email = input.identity.user_email;
        result.claims = input.claims;
        Ok(result)
    }
}

pub(super) struct AdminAttachment;

#[async_trait]
impl AdminTeamAttach for AdminAttachment {
    async fn attach(
        &self,
        route: &str,
        headers: &BTreeMap<String, String>,
        team_id_upsert: Option<bool>,
    ) -> Option<AttachedTeam> {
        assert_eq!(route, ROUTE);
        assert_eq!(team_id_upsert, Some(true));
        let team_id = headers.get("x-litellm-team-id")?.clone();
        Some(AttachedTeam {
            team_id,
            team: serde_json::from_str(r#"{"team_id":"team-2","team_alias":"Selected"}"#).unwrap(),
        })
    }
}

#[derive(Default)]
pub(super) struct RecordingBackend {
    calls: AtomicUsize,
}

impl RecordingBackend {
    pub(super) fn calls(&self) -> usize {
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
pub(super) struct RecordingModels {
    seen: Mutex<Vec<Option<String>>>,
}

impl RecordingModels {
    pub(super) fn seen(&self) -> Vec<Option<String>> {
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
pub(super) struct RecordingBudgets {
    seen: Mutex<Vec<Vec<String>>>,
}

impl RecordingBudgets {
    pub(super) fn seen(&self) -> Vec<Vec<String>> {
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

pub(super) struct FakeCache {
    values: Mutex<BTreeMap<String, String>>,
    pub(super) write_failure: Option<AuthFailure>,
}

impl FakeCache {
    pub(super) fn new(values: BTreeMap<String, String>) -> Self {
        Self {
            values: Mutex::new(values),
            write_failure: None,
        }
    }
}

#[async_trait]
impl MappingCache for FakeCache {
    async fn get(&self, key: &str) -> Option<String> {
        self.values.lock().unwrap().get(key).cloned()
    }

    async fn set(&self, key: &str, value: &str, _ttl: f64) -> Result<(), AuthFailure> {
        if let Some(failure) = &self.write_failure {
            return Err(failure.clone());
        }
        self.values
            .lock()
            .unwrap()
            .insert(key.to_owned(), value.to_owned());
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

pub(super) fn mapping(settings: &Settings, cache: FakeCache, identity: AuthFailure) -> Mapping {
    mapping_with_keys(settings, cache, identity, Arc::new(NoKeys))
}

pub(super) fn failing_mapping(settings: &Settings, creation: AuthFailure) -> Mapping {
    let identity = AuthFailure::Other {
        message: "the test never resolves a key".to_owned(),
        param: None,
    };
    mapping_with_keys(
        settings,
        FakeCache::new(BTreeMap::new()),
        identity,
        Arc::new(FailingKeys { failure: creation }),
    )
}

fn mapping_with_keys(
    settings: &Settings,
    cache: FakeCache,
    identity: AuthFailure,
    keys: Arc<dyn KeyCreator>,
) -> Mapping {
    Mapping {
        settings: Arc::new(settings.clone()),
        source: Some(Arc::new(NoMappings)),
        cache: Arc::new(cache),
        identity: Arc::new(RevokedResolver { failure: identity }),
        keys,
        mappings: Arc::new(NoWrites),
    }
}

pub(super) struct MemoryCache;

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

pub(super) struct UserinfoDocument;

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

pub(super) struct FrozenClock;

#[async_trait]
impl Clock for FrozenClock {
    fn now(&self) -> f64 {
        1_700_000_000.0
    }

    async fn sleep(&self, _delay: Duration) {}
}

pub(super) struct UnusedSource;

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

pub(super) fn jwt_authentication(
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SeenQuery {
    pub(super) user_id: Option<String>,
    pub(super) user_email: Option<String>,
    pub(super) upsert: bool,
}

pub(super) enum IdentityAnswer {
    Canonical(String),
    Gone,
    Empty,
}

pub(super) struct RecordingIdentity {
    answer: IdentityAnswer,
    seen: Mutex<Option<SeenQuery>>,
}

impl RecordingIdentity {
    pub(super) fn new(answer: IdentityAnswer) -> Self {
        Self {
            answer,
            seen: Mutex::new(None),
        }
    }

    pub(super) fn seen(&self) -> Option<SeenQuery> {
        self.seen.lock().unwrap().clone()
    }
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
        match &self.answer {
            IdentityAnswer::Canonical(id) => Ok(ResolvedIdentity {
                user: None,
                membership: None,
                effective_user_id: Some(id.clone()),
            }),
            IdentityAnswer::Gone => Err(IdentityLoadError::User(Box::new(
                UserLookupError::NotFound(IdentityError::UserNotFound {
                    user_id: "user-1".to_owned(),
                }),
            ))),
            IdentityAnswer::Empty => Ok(ResolvedIdentity {
                user: None,
                membership: None,
                effective_user_id: None,
            }),
        }
    }
}

pub(super) struct NoOrgs;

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

pub(super) struct NoEndUsers;

#[async_trait]
impl EndUserRead for NoEndUsers {
    async fn get_end_user_object(
        &self,
        _request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        Ok(None)
    }
}

pub(super) struct RecordingAgents {
    answer: Option<ManagedAgentContext>,
    recorded: AtomicUsize,
    pub(super) record_failure: Option<AuthError>,
}

impl RecordingAgents {
    pub(super) fn new(answer: Option<ManagedAgentContext>) -> Self {
        Self {
            answer,
            recorded: AtomicUsize::new(0),
            record_failure: None,
        }
    }

    pub(super) fn recorded(&self) -> usize {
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
        if let Some(error) = &self.record_failure {
            return Err(error.clone());
        }
        self.recorded.fetch_add(1, Ordering::SeqCst);
        Ok(IdentityEvidence)
    }
}

pub(super) fn managed_agent(mode: ManagedAgentMode) -> ManagedAgentContext {
    ManagedAgentContext {
        agent_id: "agent-1".to_owned(),
        binding_revision: None,
        mode,
        user_id: Some("agent-owner".to_owned()),
        subject_oid: None,
    }
}

pub(super) fn managed_backend(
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
    backend.agents = Some(agents);
    backend
}

// The managed backend and both recorders the admission tests inspect.
pub(super) fn managed_setup(
    settings: &Settings,
    mode: Option<ManagedAgentMode>,
    trusted: bool,
) -> (Backend, Arc<RecordingAgents>, Arc<RecordingTeam>) {
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let agents = Arc::new(RecordingAgents::new(mode.map(managed_agent)));
    let backend = managed_backend(
        settings,
        verified(USER_CLAIMS, settings),
        trusted,
        Arc::clone(&agents),
        Arc::clone(&team),
    );
    (backend, agents, team)
}

// A managed refusal: an Http auth failure whose detail and status the caller names.
pub(super) fn expect_managed_denial(error: AuthError, detail: &str) {
    let AuthError::Failure(failure) = error else {
        panic!("a managed denial is an auth failure");
    };
    match *failure {
        AuthFailure::Http {
            detail: seen,
            status_code,
            ..
        } => {
            assert_eq!(seen, detail);
            assert_eq!(status_code, 403);
        }
        other @ (AuthFailure::BudgetExceeded { .. }
        | AuthFailure::ModelAccessDenied { .. }
        | AuthFailure::Proxy { .. }
        | AuthFailure::Database(_)
        | AuthFailure::Other { .. }) => {
            panic!("expected the managed denial, got {other:?}")
        }
    }
}
