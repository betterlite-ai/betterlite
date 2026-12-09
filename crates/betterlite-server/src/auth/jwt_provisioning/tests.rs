#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserRequest};
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::identity_grants::records::{IdentityLoadError, ResolvedIdentity, UserQuery};
use betterlite_auth::jwt_claims::settings::JwtAuthSettings;
use betterlite_auth::jwt_provisioning::ProvisioningRequest;
use betterlite_auth::jwt_provisioning::error::ProvisioningError;
use betterlite_auth::jwt_provisioning::objects::{IdentityReader, OrgReader};
use betterlite_auth::jwt_provisioning::ports::{EndUserRead, ProvisioningWrites};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_paths::paths::Document;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::rule::{JwtProvisioningClaims, JwtProvisioningRule};
use crate::auth::auth_identity::credential_stages::CredentialStage;
use crate::auth::auth_identity::{AuthBackend, AuthContext, INSTALLED_STAGES, dispatch};
use crate::auth::{prefetch_stage, resolver_for, stage_input};
use crate::auth_context::testing::{MASTER_TEXT, master_caller};
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::jwt_provisioning::Services;

const CHAT_ROUTE: &str = "/v1/chat/completions";

fn config() -> Config {
    let yaml = format!("general_settings:\n  master_key: {MASTER_TEXT}\n");
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .expect("the test config loads")
}

fn claims_settings() -> JwtAuthSettings {
    JwtAuthSettings {
        user_id_jwt_field: Some(String::from("sub")),
        user_email_jwt_field: Some(String::from("email")),
        // ast-grep-ignore: no-default-struct-update - only the two claim fields matter here
        ..JwtAuthSettings::default()
    }
}

// The enforced domain with no email claim: get_user_info validates the absent email and get_objects denies it.
fn enforced_settings() -> JwtAuthSettings {
    let mut settings = claims_settings();
    settings.user_email_jwt_field = None;
    settings.user_allowed_email_domain = Some(String::from("example.com"));
    settings
}

fn handover(text: &str, settings: JwtAuthSettings) -> JwtProvisioningClaims {
    JwtProvisioningClaims {
        claims: Document {
            json: serde_json::from_str(text).expect("the claims decode"),
        },
        settings,
        trusted_issuers: Vec::new(),
        request: ProvisioningRequest::default(),
    }
}

// The reads the stage installs: no organization is claimed, so the fake is never asked.
struct UnusedOrgs;

#[async_trait]
impl OrgReader for UnusedOrgs {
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

struct ProbedIdentity {
    reached: Arc<AtomicBool>,
}

#[async_trait]
impl IdentityReader for ProbedIdentity {
    async fn resolve_identity(
        &self,
        query: &UserQuery,
        _team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        self.reached.store(true, Ordering::Release);
        Ok(ResolvedIdentity {
            user: None,
            membership: None,
            effective_user_id: query.user_id.clone(),
        })
    }
}

// The denial happens before this read, so a reached reader fails the test.
struct ReachedIdentity;

#[async_trait]
impl IdentityReader for ReachedIdentity {
    async fn resolve_identity(
        &self,
        _query: &UserQuery,
        _team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        panic!("the domain denial happens before the identity read")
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

struct NoWrites;

#[async_trait]
impl ProvisioningWrites for NoWrites {
    async fn update_user_role(&self, _user_id: &str, _role: &str) -> Result<(), ProvisioningError> {
        Ok(())
    }

    async fn add_team_member(
        &self,
        _user_id: &str,
        _team: &LiteLLMTeamTable,
        _principal: &UserAPIKeyAuth,
    ) -> Result<(), ProvisioningError> {
        Ok(())
    }

    async fn patch_team_membership(
        &self,
        _user_id: &str,
        _teams_to_add: &[String],
        _teams_to_remove: &[String],
    ) {
    }
}

struct NoCache;

#[async_trait]
impl UserCache for NoCache {
    async fn read(&self, _key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _user: &LiteLLMUserTable,
        _ttl: f64,
    ) -> Result<(), UserCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
}

fn services(identity: Arc<dyn IdentityReader>) -> Services {
    Services {
        orgs: Arc::new(UnusedOrgs),
        identity,
        end_users: Arc::new(NoEndUsers),
        writes: Arc::new(NoWrites),
        cache: Arc::new(NoCache),
        database_connected: false,
    }
}

fn stage_position(stage: AuthBackend) -> usize {
    INSTALLED_STAGES
        .iter()
        .position(|installed| *installed == stage)
        .expect("the stage is installed")
}

// the production pipeline a verified JWT claim walks: the installed stage provisions and hands the principal on
async fn run_stage(services: Services, handover: JwtProvisioningClaims) -> AuthContext {
    let state = state_for(&config());
    *state.jwt_provisioning.services.lock().unwrap() = Some(Arc::new(services));
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(Arc::new(JwtProvisioningRule));
    request.extensions_mut().insert(handover);
    request.extensions_mut().insert(Arc::clone(&state));
    let caller = master_caller();
    let staged = stage_input(
        AuthBackend::Credential(CredentialStage::JwtProvisioning),
        &request,
        Some(&caller),
        &resolver_for(&request),
        None,
    )
    .unwrap();
    let ready = prefetch_stage(staged).await.unwrap();
    let master = SecretString::from(MASTER_TEXT.to_owned());
    dispatch(
        AuthBackend::Credential(CredentialStage::JwtProvisioning),
        &ready,
        &master,
    )
    .unwrap()
}

#[tokio::test]
async fn stage_is_registered() {
    let provisioning = AuthBackend::Credential(CredentialStage::JwtProvisioning);
    assert!(INSTALLED_STAGES.contains(&provisioning));
    assert!(stage_position(AuthBackend::JwtDbTeams) < stage_position(provisioning));
    assert!(stage_position(provisioning) < stage_position(AuthBackend::AuthKeyLookup));
    let reached = Arc::new(AtomicBool::new(false));
    let identity = ProbedIdentity {
        reached: Arc::clone(&reached),
    };
    let context = run_stage(
        services(Arc::new(identity)),
        handover(
            r#"{"sub":"user-1","email":"a@example.com"}"#,
            claims_settings(),
        ),
    )
    .await;
    assert!(
        reached.load(Ordering::Acquire),
        "the production stage ran its identity read"
    );
    assert_eq!(context.principal.subject, master_caller().principal.subject);
}

#[tokio::test]
async fn failure_stops_downstream() {
    let state = state_for(&config());
    *state.jwt_provisioning.services.lock().unwrap() =
        Some(Arc::new(services(Arc::new(ReachedIdentity))));
    let reached = Arc::new(AtomicBool::new(false));
    let request = request(&reached);
    let application = routes::router(
        Arc::clone(&state),
        Arc::new(AtomicBool::new(false)),
        Router::new().route(CHAT_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(Arc::new(JwtProvisioningRule)))
    .layer(Extension(handover(
        r#"{"sub":"user-1"}"#,
        enforced_settings(),
    )));
    let response = application
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    let (status, text) = rendered(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(text.contains("\"type\":\"auth_error\""), "{text}");
    assert!(text.contains("\"code\":\"403\""), "{text}");
    assert!(text.contains("\"param\":\"user_email\""), "{text}");
    assert!(
        !reached.load(Ordering::Acquire),
        "the downstream handler is not called"
    );
}

fn request(reached: &Arc<AtomicBool>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_TEXT}"))
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(Arc::clone(reached));
    request
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

async fn rendered(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    (status, text)
}
