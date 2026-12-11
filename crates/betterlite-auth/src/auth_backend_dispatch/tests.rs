#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::jwt_settings::records::{OverridePath, RoutingOverride, Selector};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use tracing::Level;

use crate::agent_identity::error::AgentIdentityError;
use crate::agent_policy::{ManagedAgentContext, ManagedAgentMode};
use crate::auth_backend_dispatch::claims::VerifiedClaims;
use crate::auth_backend_dispatch::dispatch::{JwtDispatch, Outcome, dispatch_jwt};
use crate::auth_backend_dispatch::mapping::MANAGED_AGENT_MAPPING;
use crate::auth_backend_dispatch::ports::{
    AccountEmail, AccountLookup, AgentIdentity, AuthBackend, AuthError, BUDGETS_MISSING,
    ClaimsVerification, JwtKeyMapping, LookupFailure, MappingOutcome, ModelFacts, ModelResolver,
    PendingAutoRegister, Ports, PortsError, ProjectLookup, RequestContext, UserBudgets,
};
use crate::auth_backend_dispatch::settings::DispatchSettings;
use crate::auth_backend_dispatch::standard::ADMIN_SENTINEL;
use crate::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use crate::auth_headers::mode::{SelectedValidator, select_mode};
use crate::dev_auth_mode::{AuthModeFlags, AuthModeSwitch};
use crate::resolved_key::auth::UserAPIKeyAuth;

mod support;
use support::{
    FakeAgents, FakeBackend, FakeBudgets, FakeMapping, FakeModels, FakeProjects, FakeUsers,
    FakeVerification, Recorder, SeenIdentity, SeenRequest, authenticated, capture_log, claims,
    identity_claims, project, secret, token, user,
};

const ROUTE: &str = "/v1/chat/completions";
const INFO_ROUTE: &str = "/team/list";
const OTHER_ROUTE: &str = "/team/delete";
const OPAQUE: &str = "opaque-token";
const SCIM_REFUSAL: &str =
    "User=user-1 has been deactivated via SCIM. Keys owned by this user cannot be used.";
// {"alg":"none"} . {"iss":"idp.example","sub":"user-1"} . "sig"
const IDP_JWT: &str = "eyJhbGciOiJub25lIn0.eyJpc3MiOiJpZHAuZXhhbXBsZSIsInN1YiI6InVzZXItMSJ9.c2ln";
// {"alg":"none"} . {"iss":"other.example","sub":"user-1"} . "sig"
const OTHER_JWT: &str =
    "eyJhbGciOiJub25lIn0.eyJpc3MiOiJvdGhlci5leGFtcGxlIiwic3ViIjoidXNlci0xIn0.c2ln";

fn switches(enabled: [bool; 3]) -> AuthModeFlags {
    let [jwt, oauth2, proxy] = enabled;
    AuthModeFlags {
        enable_jwt_auth: AuthModeSwitch(jwt),
        enable_oauth2_auth: AuthModeSwitch(oauth2),
        enable_oauth2_proxy_auth: AuthModeSwitch(proxy),
    }
}

fn settings(enabled: [bool; 3]) -> DispatchSettings {
    DispatchSettings {
        flags: switches(enabled),
        mapping_configured: false,
        mapping_ttl: 300.0,
    }
}

fn mapping_settings(ttl: f64) -> DispatchSettings {
    DispatchSettings {
        flags: AuthModeFlags::default(),
        mapping_configured: true,
        mapping_ttl: ttl,
    }
}

// the selection reads the flags and the routing overrides for a presented credential
fn selected(
    settings: DispatchSettings,
    token: Option<&SecretString>,
    route: &str,
    overrides: Option<&[RoutingOverride]>,
) -> SelectedValidator {
    let presented = token.map_or("", |credential| credential.expose_secret());
    select_mode(presented, route, settings.flags, overrides)
}

fn payload(verified: &VerifiedClaims) -> Payload {
    serde_json::from_value(verified.claims.json.clone()).unwrap_or_default()
}

fn overrides_for(issuer: &str) -> Vec<RoutingOverride> {
    vec![RoutingOverride {
        iss: Selector::One(issuer.to_owned()),
        client_id: None,
        scope: None,
        aud: None,
        path: OverridePath::Oauth2,
    }]
}

fn pending_registration() -> PendingAutoRegister {
    PendingAutoRegister {
        claim_field: "sub".to_owned(),
        claim_value: "user-1".to_owned(),
        cache_key: "jwt:mapping:https://idp.example:user-1".to_owned(),
        jwt_issuer: Some("https://idp.example".to_owned()),
    }
}

fn facts(names: &[&str], zero_cost: bool) -> ModelFacts {
    ModelFacts {
        label: "gpt-4o".to_owned(),
        budget_names: names.iter().map(|name| (*name).to_owned()).collect(),
        zero_cost,
    }
}

struct Fixture {
    headers: IndexMap<String, String>,
    query: JsonObject,
    body: JsonObject,
}

impl Fixture {
    fn new() -> Self {
        let mut headers = IndexMap::new();
        headers.insert("authorization".to_owned(), format!("Bearer {IDP_JWT}"));
        Self {
            headers,
            query: JsonObject::new(),
            body: serde_json::from_str("{\"model\":\"gpt-4o\"}").unwrap(),
        }
    }

    fn request(&self) -> RequestContext<'_> {
        RequestContext {
            route: ROUTE,
            method: Some("POST"),
            headers: &self.headers,
            query: &self.query,
            body: &self.body,
        }
    }
}

// Every fake shares one recorder, so the call order is the whole dispatch order.
struct Parts {
    order: Recorder,
    verification: Arc<FakeVerification>,
    agents: Arc<FakeAgents>,
    mapping: Arc<FakeMapping>,
    backend: Arc<FakeBackend>,
    users: Arc<FakeUsers>,
    projects: Arc<FakeProjects>,
    models: Arc<FakeModels>,
    budgets: Arc<FakeBudgets>,
}

impl Parts {
    fn new(backend_token: UserAPIKeyAuth) -> Self {
        Self::with_facts(backend_token, facts(&["gpt-4o"], false))
    }

    fn with_facts(backend_token: UserAPIKeyAuth, model_facts: ModelFacts) -> Self {
        let order = Recorder::default();
        Self {
            verification: Arc::new(FakeVerification::new(order.clone(), claims("{}"))),
            agents: Arc::new(FakeAgents::new(order.clone(), None)),
            mapping: Arc::new(FakeMapping::new(order.clone(), MappingOutcome::NoMapping)),
            backend: Arc::new(FakeBackend::new(
                order.clone(),
                authenticated(backend_token),
            )),
            users: Arc::new(FakeUsers::new(order.clone(), Ok(None))),
            projects: Arc::new(FakeProjects::new(order.clone(), None)),
            models: Arc::new(FakeModels::new(order.clone(), model_facts)),
            budgets: Arc::new(FakeBudgets::new(order.clone(), None)),
            order,
        }
    }

    fn ports(&self) -> Ports {
        let backend: Arc<dyn AuthBackend> = Arc::<FakeBackend>::clone(&self.backend);
        let mapping: Arc<dyn JwtKeyMapping> = Arc::<FakeMapping>::clone(&self.mapping);
        let agents: Arc<dyn AgentIdentity> = Arc::<FakeAgents>::clone(&self.agents);
        let verification: Arc<dyn ClaimsVerification> =
            Arc::<FakeVerification>::clone(&self.verification);
        let users: Arc<dyn AccountLookup> = Arc::<FakeUsers>::clone(&self.users);
        let projects: Arc<dyn ProjectLookup> = Arc::<FakeProjects>::clone(&self.projects);
        let models: Arc<dyn ModelResolver> = Arc::<FakeModels>::clone(&self.models);
        let budgets: Arc<dyn UserBudgets> = Arc::<FakeBudgets>::clone(&self.budgets);
        Ports {
            backend: Some(backend),
            mapping: Some(mapping),
            agents: Some(agents),
            verification: Some(verification),
            users: Some(users),
            projects: Some(projects),
            models: Some(models),
            budgets: Some(budgets),
        }
    }
}

// the standard builder's backend answer, with the user row the auth path reads for SCIM state
fn parts_with_user_object(user_object: LiteLLMUserTable) -> Parts {
    let mut parts = Parts::new(token(&[("user_id", "user-1")]));
    let mut backend = authenticated(token(&[("user_id", "user-1")]));
    backend.user_object = Some(user_object);
    parts.backend = Arc::new(FakeBackend::new(parts.order.clone(), backend));
    parts
}

async fn run_dispatch(
    parts: &Parts,
    dispatch_settings: &DispatchSettings,
    database: bool,
) -> Result<UserAPIKeyAuth, Box<AuthFailure>> {
    let fixture = Fixture::new();
    let outcome = dispatch_jwt(
        JwtDispatch {
            token: secret(IDP_JWT),
            request: fixture.request(),
            database,
        },
        &parts.ports(),
        dispatch_settings,
    )
    .await?;
    let Outcome::Authenticated(answer) = outcome;
    Ok(*answer)
}

fn mapped(parts: &mut Parts, key: UserAPIKeyAuth, verified: VerifiedClaims) {
    parts.verification = Arc::new(FakeVerification::new(parts.order.clone(), verified));
    parts.mapping = Arc::new(FakeMapping::new(
        parts.order.clone(),
        MappingOutcome::Mapped(Box::new(key)),
    ));
}

fn pending(parts: &mut Parts, verified: VerifiedClaims) {
    parts.verification = Arc::new(FakeVerification::new(parts.order.clone(), verified));
    parts.mapping = Arc::new(FakeMapping::new(
        parts.order.clone(),
        MappingOutcome::Pending(Box::new(pending_registration())),
    ));
}

fn exempt_agent() -> ManagedAgentContext {
    ManagedAgentContext {
        agent_id: "agent-1".to_owned(),
        binding_revision: None,
        mode: ManagedAgentMode::Autonomous,
        user_id: None,
        subject_oid: None,
    }
}

#[test]
fn oauth_nonjwt_llm_info_only() {
    let dispatch = settings([false, true, false]);
    assert_eq!(
        selected(dispatch, Some(&secret(OPAQUE)), ROUTE, None),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        selected(dispatch, Some(&secret(OPAQUE)), INFO_ROUTE, None),
        SelectedValidator::Oauth2
    );
    assert_eq!(
        selected(dispatch, Some(&secret(OPAQUE)), OTHER_ROUTE, None),
        SelectedValidator::Key
    );
    // without the JWT switch a JWT-shaped token is just another non-JWT input
    assert_eq!(
        selected(dispatch, Some(&secret(IDP_JWT)), ROUTE, None),
        SelectedValidator::Oauth2
    );
    // the global OAuth branch opens on an LLM route even when no credential was presented
    assert_eq!(
        selected(dispatch, None, ROUTE, None),
        SelectedValidator::Oauth2
    );
}

// the override claims its issuer on the LLM route and on the info route, and only there
#[rstest]
#[case::issuer_on_llm_route(IDP_JWT, ROUTE, SelectedValidator::Oauth2)]
#[case::issuer_on_info_route(IDP_JWT, INFO_ROUTE, SelectedValidator::Oauth2)]
#[case::other_issuer_on_llm_route(OTHER_JWT, ROUTE, SelectedValidator::Jwt)]
#[case::issuer_on_other_route(IDP_JWT, OTHER_ROUTE, SelectedValidator::Jwt)]
fn jwt_override_route_boundary(
    #[case] token: &str,
    #[case] route: &str,
    #[case] expected: SelectedValidator,
) {
    let dispatch = settings([true, false, false]);
    let overrides = overrides_for("idp.example");
    assert_eq!(
        selected(dispatch, Some(&secret(token)), route, Some(&overrides)),
        expected
    );
    // with no routing override configured the JWT path wins
    assert_eq!(
        selected(dispatch, Some(&secret(IDP_JWT)), ROUTE, None),
        SelectedValidator::Jwt
    );
    // the override is only consulted with the JWT switch on, as LiteLLM computes is_jwt
    assert_eq!(
        selected(
            settings([false, false, false]),
            Some(&secret(IDP_JWT)),
            ROUTE,
            Some(&overrides)
        ),
        SelectedValidator::Key
    );
}

#[test]
fn oauth_before_proxy_before_jwt() {
    let all = settings([true, true, true]);
    // a non-JWT credential on an inference route introspects before the proxy sees it
    assert_eq!(
        selected(all, Some(&secret(OPAQUE)), ROUTE, None),
        SelectedValidator::Oauth2
    );
    // a JWT the override did not claim reaches the proxy before the JWT validator
    assert_eq!(
        selected(all, Some(&secret(IDP_JWT)), ROUTE, None),
        SelectedValidator::Oauth2Proxy
    );
    // the proxy branch does not depend on the route kind
    assert_eq!(
        selected(all, Some(&secret(OPAQUE)), OTHER_ROUTE, None),
        SelectedValidator::Oauth2Proxy
    );
    assert_eq!(
        selected(all, Some(&secret(IDP_JWT)), OTHER_ROUTE, None),
        SelectedValidator::Oauth2Proxy
    );
    // without the proxy the same JWT token reaches the JWT validator
    assert_eq!(
        selected(
            settings([true, true, false]),
            Some(&secret(IDP_JWT)),
            ROUTE,
            None
        ),
        SelectedValidator::Jwt
    );
}

#[test]
fn nonjwt_fallthrough() {
    let dispatch = settings([true, false, false]);
    assert_eq!(
        selected(dispatch, Some(&secret(OPAQUE)), ROUTE, None),
        SelectedValidator::Key
    );
    assert_eq!(
        selected(dispatch, Some(&secret(OPAQUE)), OTHER_ROUTE, None),
        SelectedValidator::Key
    );
    assert_eq!(
        selected(dispatch, None, ROUTE, None),
        SelectedValidator::Key
    );
}

// a configured validator or mapping without its implementation refuses to start
#[test]
fn missing_ports_refuse_startup() {
    let empty = Ports::default();
    assert_eq!(
        empty.require(&settings([true, false, false])),
        Err(PortsError::Backend)
    );
    // with the JWT switch off nothing is required
    empty.require(&settings([false, false, false])).unwrap();
    // a configured mapping needs its three implementations
    assert_eq!(
        empty.require(&mapping_settings(300.0)),
        Err(PortsError::Agents)
    );
    // the complete set passes every requirement
    let parts = Parts::new(token(&[("user_id", "user-1")]));
    parts
        .ports()
        .require(&settings([true, false, false]))
        .unwrap();
    parts.ports().require(&mapping_settings(300.0)).unwrap();
}

// LiteLLM's virtual_key_mapping_cache_ttl default is five minutes
#[test]
fn mapping_ttl_defaults_to_five_minutes() {
    assert_eq!(
        DispatchSettings::default().mapping_ttl.to_bits(),
        300.0_f64.to_bits()
    );
}

#[tokio::test]
async fn mapped_key_claims_and_empty_token() {
    let verified = claims("{\"sub\":\"user-1\"}");
    let expected_claims = payload(&verified);
    let original = token(&[("api_key", "sk-mapped"), ("user_id", "user-1")]);
    let expected_token = original
        .view
        .token
        .token
        .as_ref()
        .expect("a mapped key with an api_key carries its hash")
        .expose_secret()
        .to_owned();
    let mut parts = Parts::new(token(&[]));
    mapped(&mut parts, original, verified);
    let answer = run_dispatch(&parts, &mapping_settings(300.0), false)
        .await
        .unwrap();
    let replaced = answer
        .extra
        .api_key
        .0
        .as_ref()
        .expect("the mapped token's api_key replaces the key's")
        .expose_secret()
        .to_owned();
    assert_eq!(replaced, expected_token);
    assert_eq!(answer.extra.jwt_claims, Some(expected_claims));

    // a mapped key with no token of its own replaces api_key with the empty string
    let empty_verified = claims("{\"sub\":\"user-1\"}");
    let without_token = token(&[("user_id", "user-1")]);
    let mut empty_parts = Parts::new(token(&[]));
    mapped(&mut empty_parts, without_token, empty_verified);
    let empty_answer = run_dispatch(&empty_parts, &mapping_settings(300.0), false)
        .await
        .unwrap();
    assert!(empty_answer.extra.api_key.0.is_none());
}

// a mapping lookup that finds nothing falls through to the standard JWT builder
#[tokio::test]
async fn no_mapping_falls_through_to_standard() {
    let parts = Parts::new(token(&[("user_id", "user-1")]));
    let answer = run_dispatch(&parts, &mapping_settings(300.0), false)
        .await
        .unwrap();
    assert_eq!(answer.view.token.user_id.as_deref(), Some("user-1"));
    assert_eq!(
        parts.order.calls(),
        vec![
            "verify", "agents", "mapping", "backend", "models", "budgets"
        ]
    );
}

#[tokio::test]
async fn mapped_email_identity_match() {
    let matching = identity_claims("{\"sub\":\"user-1\",\"email\":\"user@example.com\"}");
    let key = token(&[("api_key", "sk-mapped"), ("user_id", "user-1")]);
    let mut parts = Parts::new(token(&[]));
    mapped(&mut parts, key, matching);
    parts.users = Arc::new(FakeUsers::new(
        parts.order.clone(),
        Ok(Some(AccountEmail(Some("row@example.com".to_owned())))),
    ));
    let answer = run_dispatch(&parts, &mapping_settings(300.0), false)
        .await
        .unwrap();
    assert_eq!(answer.extra.user_email.as_deref(), Some("row@example.com"));
    assert_eq!(
        parts.users.query.lock().unwrap().clone(),
        Some(("user-1".to_owned(), "user@example.com".to_owned()))
    );

    // a claim naming another user never triggers the lookup
    let foreign = identity_claims("{\"sub\":\"someone-else\",\"email\":\"user@example.com\"}");
    let foreign_key = token(&[("api_key", "sk-mapped"), ("user_id", "user-1")]);
    let mut foreign_parts = Parts::new(token(&[]));
    mapped(&mut foreign_parts, foreign_key, foreign);
    foreign_parts.users = Arc::new(FakeUsers::new(
        foreign_parts.order.clone(),
        Ok(Some(AccountEmail(Some("row@example.com".to_owned())))),
    ));
    let foreign_answer = run_dispatch(&foreign_parts, &mapping_settings(300.0), false)
        .await
        .unwrap();
    assert!(foreign_answer.extra.user_email.is_none());
    assert!(foreign_parts.users.query.lock().unwrap().is_none());
}

#[tokio::test]
async fn backfill_failure_debug_drop() {
    let (log, _guard) = capture_log();
    let verified = identity_claims("{\"sub\":\"user-1\",\"email\":\"user@example.com\"}");
    let key = token(&[("api_key", "sk-mapped"), ("user_id", "user-1")]);
    let mut parts = Parts::new(token(&[]));
    mapped(&mut parts, key, verified);
    parts.users = Arc::new(FakeUsers::new(
        parts.order.clone(),
        Err(LookupFailure {
            message: "lookup failed".to_owned(),
        }),
    ));
    let answer = run_dispatch(&parts, &mapping_settings(300.0), false)
        .await
        .unwrap();
    assert!(answer.extra.user_email.is_none());
    assert!(
        log.messages().iter().any(|message| {
            message == "JWT mapped-key user_email backfill skipped: lookup failed"
        }),
        "{:?}",
        log.messages()
    );
}

#[tokio::test]
async fn managed_agent_mapping_403() {
    let verified = claims("{\"sub\":\"user-1\"}");
    let mut parts = Parts::new(token(&[]));
    parts.verification = Arc::new(FakeVerification::new(parts.order.clone(), verified));
    parts.agents = Arc::new(FakeAgents::new(parts.order.clone(), Some(exempt_agent())));
    let error = run_dispatch(&parts, &mapping_settings(300.0), false)
        .await
        .unwrap_err();
    let AuthFailure::Http {
        detail,
        param,
        status_code,
        ..
    } = *error
    else {
        panic!("a managed agent refuses the mapping with an HTTP auth_error");
    };
    assert_eq!(detail, MANAGED_AGENT_MAPPING);
    assert_eq!(param, None);
    assert_eq!(status_code, 403_u16);
    assert_eq!(parts.order.calls(), vec!["verify", "agents"]);
}

#[tokio::test]
async fn pending_policy_before_create() {
    let verified = claims("{\"sub\":\"user-1\"}");
    let backend_token = token(&[
        ("user_id", "user-1"),
        ("team_id", "team-1"),
        ("org_id", "org-1"),
        ("end_user_id", "end-1"),
        ("agent_id", "agent-1"),
    ]);
    let mut parts = Parts::new(backend_token);
    pending(&mut parts, verified);
    let answer = run_dispatch(&parts, &mapping_settings(300.0), true)
        .await
        .unwrap();
    assert_eq!(
        parts.order.calls(),
        vec![
            "verify", "agents", "mapping", "backend", "register", "models", "budgets"
        ]
    );
    assert_eq!(
        parts.mapping.identity.lock().unwrap().clone(),
        Some(SeenIdentity {
            team: Some("team-1".to_owned()),
            user: Some("user-1".to_owned()),
            org: Some("org-1".to_owned()),
            end_user: Some("end-1".to_owned()),
            agent: Some("agent-1".to_owned()),
        })
    );
    assert_eq!(answer.view.token.user_id.as_deref(), Some("user-1"));
}

#[tokio::test]
async fn scim_literal_false_401() {
    let parts = parts_with_user_object(user(
        "{\"user_id\":\"user-1\",\"metadata\":{\"scim_active\":false}}",
    ));
    let error = run_dispatch(&parts, &DispatchSettings::default(), false)
        .await
        .unwrap_err();
    let AuthFailure::Http {
        detail,
        param,
        status_code,
        ..
    } = *error
    else {
        panic!("an inactive SCIM user refuses the JWT with an HTTP auth_error");
    };
    assert_eq!(detail, SCIM_REFUSAL);
    assert_eq!(param, None);
    assert_eq!(status_code, 401_u16);

    // the string "false" is not the literal False LiteLLM reads: the user stays active
    let active_parts = parts_with_user_object(user(
        "{\"user_id\":\"user-1\",\"metadata\":{\"scim_active\":\"false\"}}",
    ));
    let active_answer = run_dispatch(&active_parts, &DispatchSettings::default(), false)
        .await
        .unwrap();
    assert_eq!(active_answer.view.token.user_id.as_deref(), Some("user-1"));
}

#[tokio::test]
async fn admin_sentinel_ttl_and_early_return() {
    let registration = pending_registration();
    let cache_key = registration.cache_key.clone();
    let mut parts = Parts::new(token(&[("user_id", "admin-1")]));
    parts.verification = Arc::new(FakeVerification::new(
        parts.order.clone(),
        claims("{\"sub\":\"admin-1\"}"),
    ));
    parts.mapping = Arc::new(FakeMapping::new(
        parts.order.clone(),
        MappingOutcome::Pending(Box::new(registration)),
    ));
    let mut admin = authenticated(token(&[("user_id", "admin-1")]));
    admin.is_proxy_admin = true;
    parts.backend = Arc::new(FakeBackend::new(parts.order.clone(), admin));
    let answer = run_dispatch(&parts, &mapping_settings(90.0), true)
        .await
        .unwrap();
    assert_eq!(
        parts.mapping.sentinel.lock().unwrap().clone(),
        Some((cache_key, ADMIN_SENTINEL.to_owned(), 90.0_f64))
    );
    assert_eq!(
        parts.order.calls(),
        vec!["verify", "agents", "mapping", "backend", "sentinel"]
    );
    assert_eq!(answer.view.token.user_id.as_deref(), Some("admin-1"));
}

#[tokio::test]
async fn pending_without_db() {
    let verified = claims("{\"sub\":\"user-1\"}");
    let mut parts = Parts::new(token(&[("user_id", "user-1")]));
    pending(&mut parts, verified);
    let answer = run_dispatch(&parts, &mapping_settings(300.0), false)
        .await
        .unwrap();
    assert_eq!(
        parts.order.calls(),
        vec![
            "verify", "agents", "mapping", "backend", "models", "budgets"
        ]
    );
    assert!(parts.mapping.identity.lock().unwrap().is_none());
    assert_eq!(answer.view.token.user_id.as_deref(), Some("user-1"));
}

#[tokio::test]
async fn registration_none_keeps_identity() {
    let verified = claims("{\"sub\":\"user-1\"}");
    let mut parts = Parts::new(token(&[("user_id", "user-1")]));
    pending(&mut parts, verified);
    let answer = run_dispatch(&parts, &mapping_settings(300.0), true)
        .await
        .unwrap();
    assert!(parts.order.calls().contains(&"register"));
    assert_eq!(answer.view.token.user_id.as_deref(), Some("user-1"));
    assert!(answer.extra.jwt_claims.is_none());
}

#[tokio::test]
async fn registration_keeps_user_budget() {
    let verified = claims("{\"sub\":\"user-1\"}");
    let expected_claims = payload(&verified);
    let mut backend_token = token(&[("user_id", "user-1"), ("team_id", "team-1")]);
    backend_token.extra.user_email = Some("jwt@example.com".to_owned());
    backend_token.extra.jwt_claims = Some(expected_claims.clone());
    let row = user("{\"user_id\":\"user-1\",\"model_max_budget\":{\"gpt-4o\":100}}");
    let expected_budget = row
        .model_max_budget
        .0
        .clone()
        .expect("the loaded user carries its model budget");
    let mut parts = Parts::new(token(&[("user_id", "unused")]));
    pending(&mut parts, verified);
    let mut backend = authenticated(backend_token);
    backend.user_object = Some(row);
    parts.backend = Arc::new(FakeBackend::new(parts.order.clone(), backend));
    let mut registration = FakeMapping::new(
        parts.order.clone(),
        MappingOutcome::Pending(Box::new(pending_registration())),
    );
    registration.registered = Some(token(&[
        ("api_key", "sk-registered"),
        ("user_id", "registered-1"),
    ]));
    parts.mapping = Arc::new(registration);
    let answer = run_dispatch(&parts, &mapping_settings(300.0), true)
        .await
        .unwrap();
    assert_eq!(answer.view.token.user_id.as_deref(), Some("registered-1"));
    assert_eq!(answer.extra.jwt_claims, Some(expected_claims));
    assert_eq!(answer.extra.user_email.as_deref(), Some("jwt@example.com"));
    assert_eq!(answer.extra.user_model_max_budget, Some(expected_budget));
}

#[tokio::test]
async fn zero_cost_logs_skip_budget() {
    let (log, _guard) = capture_log();
    let mut parts = Parts::new(token(&[("user_id", "user-1")]));
    parts.models = Arc::new(FakeModels::new(
        parts.order.clone(),
        facts(&["gpt-4o"], true),
    ));
    let answer = run_dispatch(&parts, &DispatchSettings::default(), false)
        .await
        .unwrap();
    assert_eq!(answer.view.token.user_id.as_deref(), Some("user-1"));
    assert_eq!(parts.order.calls(), vec!["backend", "models"]);
    assert!(parts.budgets.seen.lock().unwrap().is_empty());
    assert!(
        log.at(Level::INFO)
            .iter()
            .any(|event| event.message == "Skipping all budget checks for zero-cost model: gpt-4o"),
        "{:?}",
        log.messages()
    );
    assert_eq!(
        parts.backend.seen.lock().unwrap().clone(),
        Some(SeenRequest {
            route: ROUTE.to_owned(),
            method: Some("POST".to_owned()),
            authorization: Some(format!("Bearer {IDP_JWT}")),
            body_model: Some("gpt-4o".to_owned()),
        })
    );
}

#[tokio::test]
async fn project_fields_before_budget() {
    let row = project(
        "{\"project_id\":\"proj-1\",\"project_alias\":\"alias-1\",\"metadata\":{\"tier\":\"gold\"}}",
    );
    let mut parts = Parts::with_facts(
        token(&[
            ("user_id", "user-1"),
            ("project_id", "proj-1"),
            ("team_id", "team-1"),
        ]),
        facts(&["gpt-4o", "gpt-4o-mini"], false),
    );
    parts.projects = Arc::new(FakeProjects::new(parts.order.clone(), Some(row)));
    let answer = run_dispatch(&parts, &DispatchSettings::default(), false)
        .await
        .unwrap();
    assert_eq!(answer.view.project_alias.as_deref(), Some("alias-1"));
    assert_eq!(
        answer.view.project_metadata.as_ref().unwrap().0.get("tier"),
        Some(&JsonData::String("gold".to_owned()))
    );
    assert_eq!(
        parts.order.calls(),
        vec!["backend", "models", "projects", "budgets"]
    );
    assert_eq!(
        parts.budgets.seen.lock().unwrap().clone(),
        vec!["gpt-4o".to_owned(), "gpt-4o-mini".to_owned()]
    );
    assert_eq!(
        parts.models.team_id.lock().unwrap().clone(),
        Some("team-1".to_owned())
    );
}

#[tokio::test]
async fn budget_port_missing_fails_closed() {
    let parts = Parts::new(token(&[("user_id", "user-1")]));
    let mut installed = parts.ports();
    installed.budgets = None;
    let fixture = Fixture::new();
    let failure = dispatch_jwt(
        JwtDispatch {
            token: secret(IDP_JWT),
            request: fixture.request(),
            database: false,
        },
        &installed,
        &DispatchSettings::default(),
    )
    .await
    .err()
    .expect("a non-zero-cost model without a budget implementation is refused");
    let AuthFailure::Proxy { exception, .. } = *failure else {
        panic!("the missing budget implementation is a named server error");
    };
    assert_eq!(exception.message, BUDGETS_MISSING);
    assert_eq!(exception.code, "500");
}

#[tokio::test]
async fn budget_429_envelope() {
    let rejection = AuthFailure::BudgetExceeded {
        message: "over the gpt-4o model budget".to_owned(),
        status_code: Some(429_u16),
        llm_provider: "openai".to_owned(),
    };
    let mut parts = Parts::new(token(&[("user_id", "user-1")]));
    parts.budgets = Arc::new(FakeBudgets::new(parts.order.clone(), Some(rejection)));
    let error = run_dispatch(&parts, &DispatchSettings::default(), false)
        .await
        .unwrap_err();
    let projected = as_proxy_exception(&error);
    let exception = projected.exception();
    assert_eq!(exception.error_type, "budget_exceeded");
    assert_eq!(exception.param, None);
    assert_eq!(exception.code, "429");
    assert_eq!(exception.message, "over the gpt-4o model budget");
}

// JWTHandler.auth_jwt raises expired_key with its own type and 401; the dispatch hands that
// envelope to the response unchanged instead of rebuilding an auth_error around it.
#[tokio::test]
async fn expired_key_envelope_passes_through() {
    let expired = ProxyException::new(ProxyExceptionInit {
        message: "Token Expired".to_owned(),
        error_type: "expired_key".to_owned(),
        param: None,
        code: ExceptionCode::Status(401),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let mut parts = Parts::new(token(&[]));
    let mut backend = FakeBackend::new(parts.order.clone(), authenticated(token(&[])));
    backend.failure = Some(AuthError::Failure(Box::new(AuthFailure::Proxy {
        exception: expired,
        invalid_virtual_key: false,
    })));
    parts.backend = Arc::new(backend);
    let failure = run_dispatch(&parts, &DispatchSettings::default(), false)
        .await
        .unwrap_err();
    let projected = as_proxy_exception(&failure);
    let exception = projected.exception();
    assert_eq!(exception.error_type, "expired_key");
    assert_eq!(exception.message, "Token Expired");
    assert_eq!(exception.code, "401");
    assert_eq!(exception.param, None);
}

// B8646's identity failure still converts to the status it carries, so a 503 stays a 503.
#[tokio::test]
async fn identity_failure_keeps_its_status() {
    let mut parts = Parts::new(token(&[]));
    let mut backend = FakeBackend::new(parts.order.clone(), authenticated(token(&[])));
    backend.failure = Some(AuthError::Identity(AgentIdentityError {
        status: 503_u16,
        message: "identity policy unavailable".to_owned(),
    }));
    parts.backend = Arc::new(backend);
    let failure = run_dispatch(&parts, &DispatchSettings::default(), false)
        .await
        .unwrap_err();
    let projected = as_proxy_exception(&failure);
    let exception = projected.exception();
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.message, "identity policy unavailable");
    assert_eq!(exception.code, "503");
    assert_eq!(exception.param.as_deref(), Some("None"));
}

// user_api_key_auth_from_result marks a delegated managed-agent JWT, and admission consumes the
// proof exactly once.
#[test]
fn verified_delegation_constructor_consumed_once() {
    let mut delegated = token(&[("user_id", "agent-1")]).verified_delegation();
    assert!(delegated.take_delegation_verified());
    assert!(!delegated.take_delegation_verified());

    // a key the standard builder constructs carries no delegation proof
    let mut plain = token(&[("user_id", "user-1")]);
    assert!(!plain.take_delegation_verified());
}
