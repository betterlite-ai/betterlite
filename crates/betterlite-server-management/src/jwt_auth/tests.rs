#![cfg(test)]

mod provisioning;
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::agent_policy::ManagedAgentMode;
use betterlite_auth::auth_backend_dispatch::dispatch::dispatch_jwt;
use betterlite_auth::auth_backend_dispatch::ports::{
    AuthBackend as _, AuthError, JwtKeyMapping as _, PendingAutoRegister, Ports,
    RegistrationIdentity, RequestContext,
};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_headers::mode::{SelectedValidator, select_mode};
use betterlite_auth::jwt_claims::claims::JwtClaims;
use betterlite_auth::jwt_keys::agent::NoRegisteredAgents;
use betterlite_auth::jwt_role_claims::error::RoleClaimError;
use betterlite_config::sections::jwt_settings::records::ScopeMapping;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::SecretString;

use self::support::{
    ADMIN_CLAIMS, AdminAttachment, FakeCache, IdentityAnswer, MAPPED_CLAIMS, MAPPER_CACHE_KEY,
    NoEndUsers, NoOrgs, OPAQUE, PRESENTED, ROUTE, RecordingAgents, RecordingBackend,
    RecordingBudgets, RecordingIdentity, RecordingModels, RecordingTeam, SeenQuery, USER_CLAIMS,
    authenticated, claims_settings, context, dispatch_settings, expect_managed_denial,
    failing_mapping, jwt_authentication, jwt_backend, jwt_dispatch, jwt_flags, key_view,
    managed_agent, managed_backend, managed_setup, mapping, override_for, tenant_result,
    verification_port, verified,
};
use super::identity::{ObjectReaders, resolve_claim_identity};
use super::result::user_api_key_auth;
use super::settings::ClaimSettings;
use super::verification::Authenticator as _;

// auth_builder's standard path: the verified claim identity reaches the key the team stage resolved.
#[tokio::test]
async fn verified_jwt_request() {
    let settings = claims_settings();
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let backend = jwt_backend(
        &settings,
        verified(USER_CLAIMS, &settings),
        Arc::clone(&team),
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

#[tokio::test]
async fn admin_attaches_the_header_team_with_configured_upsert() {
    let mut settings = claims_settings();
    settings.teams.team_id_upsert = true;
    settings.routes.admin_allowed_routes = vec!["openai_routes".to_owned()];
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let mut backend = jwt_backend(
        &settings,
        verified(ADMIN_CLAIMS, &settings),
        Arc::clone(&team),
    );
    backend.attach = Some(Arc::new(AdminAttachment));
    let headers = IndexMap::from([("x-litellm-team-id".to_owned(), "team-2".to_owned())]);
    let query = JsonObject::new();
    let body = JsonObject::new();
    let request = context(&headers, &query, &body);
    let key = backend
        .jwt(SecretString::from(PRESENTED), request)
        .await
        .unwrap();
    let view = key_view(&key.token);
    assert!(key.is_proxy_admin);
    assert_eq!(view.team_id.as_deref(), Some("team-2"));
    assert_eq!(view.team_alias.as_deref(), Some("Selected"));
    assert_eq!(team.call_count(), 0);
}

#[tokio::test]
async fn scope_denial_precedes_team_authorization() {
    let mut settings = claims_settings();
    settings.scopes.enforce_scope_based_access = true;
    settings.scopes.scope_mappings = Some(vec![ScopeMapping {
        scope: "read".to_owned(),
        models: Some(vec!["allowed".to_owned()]),
        routes: None,
    }]);
    let claims = verified(r#"{"scope":"read","sub":"user-1"}"#, &settings);
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let backend = jwt_backend(&settings, claims, Arc::clone(&team));
    let body = serde_json::from_str(r#"{"model":"denied"}"#).unwrap();
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let denied_request = context(&headers, &query, &body);
    let error = backend
        .jwt(SecretString::from(PRESENTED), denied_request)
        .await
        .unwrap_err();
    let AuthError::Failure(failure) = error else {
        panic!("scope checks must reject this model");
    };
    assert!(matches!(
        *failure,
        AuthFailure::ModelAccessDenied {
            status_code: 403,
            ..
        }
    ));
    assert_eq!(team.call_count(), 0);
    let allowed = serde_json::from_str(r#"{"model":"allowed"}"#).unwrap();
    let request = context(&headers, &query, &allowed);
    backend
        .jwt(SecretString::from(PRESENTED), request)
        .await
        .unwrap();
    assert_eq!(team.first_model().as_deref(), Some("allowed"));
}

#[test]
fn team_grants_share_the_identity_document() {
    let mut result = tenant_result();
    result.team_object = Some(
        serde_json::from_str(
            r#"{"team_id":"team-1","team_alias":"Tenant","tpm_limit":123,"models":["model-a"]}"#,
        )
        .unwrap(),
    );
    let key = user_api_key_auth(&result).unwrap();
    let view = key_view(&key);
    assert_eq!(view.team_alias.as_deref(), Some("Tenant"));
    assert_eq!(view.team_tpm_limit, Some(123));
    assert_eq!(view.team_models, vec![String::from("model-a")]);
    assert_eq!(view.user_id.as_deref(), Some("user-1"));
    assert_eq!(view.team_id.as_deref(), Some("team-1"));
    assert_eq!(view.jwt_claims.unwrap().sub.as_deref(), Some("user-1"));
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
    let team = Arc::new(RecordingTeam::new(Err(denial.clone())));
    let backend = jwt_backend(
        &settings,
        verified(USER_CLAIMS, &settings),
        Arc::clone(&team),
    );
    let ports = Ports {
        backend: Some(Arc::new(backend)),
        mapping: None,
        agents: None,
        verification: None,
        users: None,
        projects: None,
        models: None,
        budgets: None,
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
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let backend = jwt_backend(&settings, verified(USER_CLAIMS, &settings), team);
    let models = Arc::new(RecordingModels::default());
    let budgets = Arc::new(RecordingBudgets::default());
    let ports = Ports {
        backend: Some(Arc::new(backend)),
        mapping: None,
        agents: None,
        verification: None,
        users: None,
        projects: None,
        models: Some(Arc::<RecordingModels>::clone(&models)),
        budgets: Some(Arc::<RecordingBudgets>::clone(&budgets)),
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
    let cache = FakeCache::new(BTreeMap::from([(
        MAPPER_CACHE_KEY.to_owned(),
        "hashed-token".to_owned(),
    )]));
    let key_mapping = mapping(&settings, cache, revoked.clone());
    let recorder = Arc::new(RecordingBackend::default());
    let ports = Ports {
        backend: Some(Arc::<RecordingBackend>::clone(&recorder)),
        mapping: Some(Arc::new(key_mapping)),
        agents: Some(Arc::new(RecordingAgents::new(None))),
        verification: Some(verification_port(verified(MAPPED_CLAIMS, &settings))),
        users: None,
        projects: None,
        models: None,
        budgets: None,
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
    let key_mapping = failing_mapping(&settings, creation.clone());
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
    let error = key_mapping
        .register_after_policy(&pending, identity)
        .await
        .unwrap_err();
    let AuthError::Failure(failure) = error else {
        panic!("a key creation failure is an auth failure");
    };
    assert_eq!(*failure, creation);
}

#[tokio::test]
async fn admin_mapping_cache_preserves_write_failure() {
    let settings = claims_settings();
    let failure = AuthFailure::Other {
        message: "cache write failed".to_owned(),
        param: Some("cache".to_owned()),
    };
    let mut cache = FakeCache::new(BTreeMap::new());
    cache.write_failure = Some(failure.clone());
    let key_mapping = mapping(&settings, cache, failure.clone());
    let error = key_mapping
        .remember_proxy_admin(MAPPER_CACHE_KEY, "__JWT_PROXY_ADMIN__", 60.0_f64)
        .await
        .unwrap_err();
    assert_eq!(error, AuthError::Failure(Box::new(failure)));
    assert_eq!(key_mapping.cache.get(MAPPER_CACHE_KEY).await, None);
}

#[tokio::test]
async fn admin_mapping_cache_records_the_sentinel() {
    let settings = claims_settings();
    let unused = AuthFailure::Other {
        message: "identity is not read for the admin sentinel".to_owned(),
        param: None,
    };
    let key_mapping = mapping(&settings, FakeCache::new(BTreeMap::new()), unused);
    key_mapping
        .remember_proxy_admin(MAPPER_CACHE_KEY, "__JWT_PROXY_ADMIN__", 60.0_f64)
        .await
        .unwrap();
    assert_eq!(
        key_mapping.cache.get(MAPPER_CACHE_KEY).await.as_deref(),
        Some("__JWT_PROXY_ADMIN__")
    );
}

// LiteLLM's OSS build answers "JWT Auth is an enterprise only feature"; the MIT rewrite authenticates.
#[tokio::test]
async fn native_license_checks_and_paid_tier_quotas_are_absent_the_mit_behavior_is_ava() {
    let mut settings = claims_settings();
    settings.routes.admin_allowed_routes = vec!["openai_routes".to_owned()];
    let team = Arc::new(RecordingTeam::new(Err(AuthFailure::Other {
        message: "an admin never reaches the team stage".to_owned(),
        param: None,
    })));
    let backend = jwt_backend(
        &settings,
        verified(ADMIN_CLAIMS, &settings),
        Arc::clone(&team),
    );
    let ports = Ports {
        backend: Some(Arc::new(backend)),
        mapping: None,
        agents: None,
        verification: None,
        users: None,
        projects: None,
        models: None,
        budgets: None,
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
    let Some(sub) = claims.as_ref().json.get("sub") else {
        panic!("the userinfo document must carry sub");
    };
    assert_eq!(sub.as_str(), Some("user-1"));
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
        other @ (AuthFailure::BudgetExceeded { .. }
        | AuthFailure::ModelAccessDenied { .. }
        | AuthFailure::Http { .. }
        | AuthFailure::Database(_)
        | AuthFailure::Other { .. }) => {
            panic!("a failed JWT decode keeps its proxy exception, got {other:?}")
        }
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

// _resolve_claim_identity keeps the canonical id the reader returned, not the id the token named.
#[tokio::test]
async fn claim_identity_uses_the_canonical_user_id() {
    let mut settings = claims_settings();
    settings.claims.user_id_upsert = true;
    settings.rbac.object_id_jwt_field = Some("oid".to_owned());
    let claim_settings = ClaimSettings::from_config(&settings);
    let claims = JwtClaims {
        claims: serde_json::from_str(
            r#"{"sub":"user-1","oid":"object-1","email":"user@example.com"}"#,
        )
        .unwrap(),
        settings: &claim_settings.auth,
        trusted_issuers: &claim_settings.trusted_issuers,
    };
    let identity_reader = Arc::new(RecordingIdentity::new(IdentityAnswer::Canonical(
        "canonical-1".to_owned(),
    )));
    let readers = ObjectReaders {
        orgs: Arc::new(NoOrgs),
        identity: Arc::<RecordingIdentity>::clone(&identity_reader),
        end_users: Arc::new(NoEndUsers),
    };
    let identity = resolve_claim_identity(&claims, &settings, &readers, &NoRegisteredAgents)
        .await
        .unwrap();
    assert_eq!(identity.user_id.as_deref(), Some("canonical-1"));
    assert!(identity.user_object.is_none());
    assert!(identity.agent_id.is_none());
    assert_eq!(
        identity_reader.seen(),
        Some(SeenQuery {
            user_id: Some("object-1".to_owned()),
            user_email: Some("user@example.com".to_owned()),
            upsert: false,
        })
    );
}

#[tokio::test]
async fn team_role_applies_object_id_only_to_the_team() {
    let mut settings = claims_settings();
    settings.rbac.object_id_jwt_field = Some("oid".to_owned());
    let claims = verified(
        r#"{"sub":"user-1","team_id":"from-claim","oid":"from-object"}"#,
        &settings,
    );
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let backend = jwt_backend(&settings, claims, Arc::clone(&team));
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let request = context(&headers, &query, &body);
    backend
        .jwt(SecretString::from(PRESENTED), request)
        .await
        .unwrap();
    assert_eq!(team.first_team_id().as_deref(), Some("from-object"));
    assert_eq!(team.first_user_id().as_deref(), Some("user-1"));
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
        identity: Arc::new(RecordingIdentity::new(IdentityAnswer::Empty)),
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
        other @ (AuthFailure::BudgetExceeded { .. }
        | AuthFailure::ModelAccessDenied { .. }
        | AuthFailure::Http { .. }
        | AuthFailure::Database(_)
        | AuthFailure::Other { .. }) => {
            panic!("a disallowed email domain keeps its proxy denial, got {other:?}")
        }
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
        identity: Arc::new(RecordingIdentity::new(IdentityAnswer::Empty)),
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
        other @ (AuthFailure::BudgetExceeded { .. }
        | AuthFailure::ModelAccessDenied { .. }
        | AuthFailure::Http { .. }
        | AuthFailure::Proxy { .. }
        | AuthFailure::Database(_)) => {
            panic!("a claim type failure stays an auth failure, got {other:?}")
        }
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
        identity: Arc::new(RecordingIdentity::new(IdentityAnswer::Empty)),
        end_users: Arc::new(NoEndUsers),
    };
    let failure = resolve_claim_identity(&claims, &settings, &readers, &NoRegisteredAgents)
        .await
        .unwrap_err();
    assert_eq!(
        *failure,
        AuthFailure::Other {
            message: RoleClaimError::ScopeType { found: "a number" }.to_string(),
            param: None,
        }
    );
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
        identity: Arc::new(RecordingIdentity::new(IdentityAnswer::Empty)),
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
        other @ (AuthFailure::BudgetExceeded { .. }
        | AuthFailure::ModelAccessDenied { .. }
        | AuthFailure::Http { .. }
        | AuthFailure::Database(_)
        | AuthFailure::Other { .. }) => {
            panic!("an unregistered agent keeps its selection denial, got {other:?}")
        }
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
        identity: Arc::new(RecordingIdentity::new(IdentityAnswer::Gone)),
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
        identity: Arc::new(RecordingIdentity::new(IdentityAnswer::Gone)),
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
        other @ (AuthFailure::BudgetExceeded { .. }
        | AuthFailure::ModelAccessDenied { .. }
        | AuthFailure::Http { .. }
        | AuthFailure::Database(_)
        | AuthFailure::Other { .. }) => {
            panic!("a gone user keeps its lookup failure, got {other:?}")
        }
    }
}

// authenticate_jwt's managed branch refuses an issuer the proxy's settings do not trust, before any evidence write.
#[tokio::test]
async fn managed_agent_requires_a_trusted_issuer() {
    let settings = claims_settings();
    let (backend, agents, team) =
        managed_setup(&settings, Some(ManagedAgentMode::Delegated), false);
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
    expect_managed_denial(
        error,
        "Managed agents require trusted JWT issuer and audience validation",
    );
    assert_eq!(team.call_count(), 0);
    assert_eq!(agents.recorded(), 0);
}

#[tokio::test]
async fn failed_agent_evidence_stops_delegation_before_the_team_stage() {
    let settings = claims_settings();
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let mut agents = RecordingAgents::new(Some(managed_agent(ManagedAgentMode::Delegated)));
    let failure = AuthError::Failure(Box::new(AuthFailure::Http {
        detail: "Agent authentication requires a binding revision".to_owned(),
        param: None,
        status_code: 403,
        invalid_virtual_key: false,
    }));
    agents.record_failure = Some(failure.clone());
    let backend = managed_backend(
        &settings,
        verified(USER_CLAIMS, &settings),
        true,
        Arc::new(agents),
        Arc::clone(&team),
    );
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let request = context(&headers, &query, &body);
    let error = backend
        .jwt(SecretString::from(PRESENTED), request)
        .await
        .unwrap_err();
    assert_eq!(error, failure);
    assert_eq!(team.call_count(), 0);
}

// A managed agent may call an inference route, and its evidence is recorded before the team stage.
#[tokio::test]
async fn managed_agent_route_is_admitted() {
    let settings = claims_settings();
    let (backend, agents, team) = managed_setup(&settings, Some(ManagedAgentMode::Delegated), true);
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let mut key = backend
        .jwt(
            SecretString::from(PRESENTED.to_owned()),
            context(&headers, &query, &body),
        )
        .await
        .unwrap();
    let view = key_view(&key.token);
    assert_eq!(view.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(view.user_id.as_deref(), Some("agent-owner"));
    assert_eq!(view.user_email, None);
    assert_eq!(view.user_role, "internal_user");
    assert!(key.token.take_delegation_verified());
    assert!(!key.token.take_delegation_verified());
    assert_eq!(team.first_user_id().as_deref(), Some("agent-owner"));
    assert_eq!(agents.recorded(), 1);
}

// authorize_jwt never checks admin access for a managed agent: an admin scope cannot turn a delegation into a proxy admin.
#[tokio::test]
async fn delegated_managed_agent_with_admin_scope_skips_the_admin_branch() {
    let mut settings = claims_settings();
    settings.routes.admin_allowed_routes = vec!["openai_routes".to_owned()];
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let agents = Arc::new(RecordingAgents::new(Some(managed_agent(
        ManagedAgentMode::Delegated,
    ))));
    let backend = managed_backend(
        &settings,
        verified(ADMIN_CLAIMS, &settings),
        true,
        Arc::clone(&agents),
        Arc::clone(&team),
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
    assert!(!key.is_proxy_admin);
    assert_eq!(team.call_count(), 1);
    assert_eq!(team.first_user_id().as_deref(), Some("agent-owner"));
    assert_eq!(team.first_agent_id().as_deref(), Some("agent-1"));
    assert!(team.first_managed());
    assert_eq!(agents.recorded(), 1);
}

// A managed agent outside the inference and discovery routes is refused before its evidence is written.
#[tokio::test]
async fn managed_agent_route_is_refused() {
    let settings = claims_settings();
    let (backend, agents, team) = managed_setup(&settings, Some(ManagedAgentMode::Delegated), true);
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
    expect_managed_denial(
        error,
        "Agent identities can only access inference and agent discovery routes",
    );
    assert_eq!(team.call_count(), 0);
    assert_eq!(agents.recorded(), 0);
}

// An autonomous managed agent returns its own identity before the team stage, with no user id.
#[tokio::test]
async fn autonomous_managed_agent_skips_the_team_stage() {
    let settings = claims_settings();
    let (backend, agents, team) =
        managed_setup(&settings, Some(ManagedAgentMode::Autonomous), true);
    let headers = IndexMap::new();
    let query = JsonObject::new();
    let body = JsonObject::new();
    let mut key = backend
        .jwt(
            SecretString::from(PRESENTED.to_owned()),
            context(&headers, &query, &body),
        )
        .await
        .unwrap();
    let view = key_view(&key.token);
    assert_eq!(view.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(view.user_id, None);
    assert!(!key.token.take_delegation_verified());
    assert_eq!(team.call_count(), 0);
    assert_eq!(agents.recorded(), 1);
}

// A token with no managed agent keeps the ordinary claim identity and records no evidence.
#[tokio::test]
async fn unmanaged_jwt_skips_the_agent_port() {
    let settings = claims_settings();
    let (backend, agents, team) = managed_setup(&settings, None, false);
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

// A database without B8646's agent identity port is a named failure: no managed agent may pass as unmanaged.
#[tokio::test]
async fn missing_agent_identity_with_a_database_is_an_explicit_failure() {
    let settings = claims_settings();
    let team = Arc::new(RecordingTeam::new(Ok(tenant_result())));
    let mut backend = jwt_backend(&settings, verified(USER_CLAIMS, &settings), team);
    backend.database = true;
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
        panic!("a database without the agent identity port must not authenticate a JWT");
    };
    let AuthError::Failure(failure) = error else {
        panic!("the missing agent identity is an auth failure");
    };
    let AuthFailure::Proxy {
        exception,
        invalid_virtual_key,
    } = *failure
    else {
        panic!("the missing agent identity is the named server error");
    };
    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.code, "500");
    assert!(exception.message.contains("agent identity implementation"));
    assert!(!invalid_virtual_key);
}
