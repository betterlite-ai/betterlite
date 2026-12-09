#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_paths::paths::Document;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_management::scim_access_reconciliation::membership::RosterWrite;
use betterlite_server_management::scim_access_reconciliation::membership::error::RosterWriteError;
use betterlite_server_management::scim_access_reconciliation::membership::ports::TeamMembershipWrite;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::SecretString;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::rule::{JwtProvisioningClaims, JwtProvisioningRule};
use crate::auth::auth_identity::credential_stages::CredentialStage;
use crate::auth::auth_identity::{AuthBackend, AuthContext, INSTALLED_STAGES, dispatch};
use crate::auth::{prefetch_stage, resolver_for, stage_input};
use crate::auth_context::testing::{MASTER_TEXT, master_caller};
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::jwt_provisioning::{ServerWrites, Services};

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

// ServerState holds this slot, so its Debug marker names the type without printing the ports.
#[test]
fn services_debug_names_the_type() {
    let debugged = services(Arc::new(ProbedIdentity {
        reached: Arc::new(AtomicBool::new(false)),
    }));
    assert_eq!(format!("{debugged:?}"), "Services");
}

// The add runs through B808's service with the team the stage selected.
#[tokio::test]
async fn member_add_delegates_to_the_service() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let writes = unpooled_writes(&events);
    let team: LiteLLMTeamTable =
        serde_json::from_str(r#"{"team_id":"team-1"}"#).expect("the team decodes");
    writes
        .add_team_member("user-1", &team, &service_principal())
        .await
        .unwrap();
    assert_eq!(recorded_events(&events), ["add user-1 to team-1"]);
}

// raise_on_error=False: the roster patch attempts every add and remove and reports nothing.
#[tokio::test]
async fn roster_patch_attempts_every_write() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let writes = unpooled_writes(&events);
    let add = vec![String::from("team-1")];
    let remove = vec![String::from("team-2")];
    writes.patch_team_membership("user-1", &add, &remove).await;
    assert_eq!(
        recorded_events(&events),
        ["add user-1 to team-1", "remove user-1 from team-2"]
    );
}

// The role write lands in the one column and answers Ok.
#[tokio::test]
async fn role_write_updates_the_column() {
    let (fixture, pool) = role_database().await;
    let writes = pooled_writes(&pool);
    writes
        .update_user_role("user-1", "proxy_admin")
        .await
        .unwrap();
    let client = pool.get().await.expect("the pool connects");
    let row = client
        .query_one(
            r#"SELECT user_role FROM "LiteLLM_UserTable" WHERE user_id = 'user-1'"#,
            &[],
        )
        .await
        .expect("the row reads");
    let role: Option<String> = row.get(0);
    assert_eq!(role.as_deref(), Some("proxy_admin"));
    pool.close();
    fixture.close_async().await.unwrap();
}

// A role update that matched no row is the 401 auth_error _as_proxy_exception gives an untyped failure.
#[tokio::test]
async fn role_write_missing_user_fails() {
    let (fixture, pool) = role_database().await;
    let writes = pooled_writes(&pool);
    let error = writes
        .update_user_role("missing", "proxy_admin")
        .await
        .unwrap_err();
    let exception = error.into_proxy_exception();
    assert_eq!(exception.code, "401");
    assert_eq!(exception.error_type, "auth_error");
    assert!(
        exception.message.contains("no user row for missing"),
        "{}",
        exception.message
    );
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn role_database() -> (PostgresFixture, Pool) {
    let configured = Environment::parse_from(["jwt-provisioning-writes"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(
        configured.as_ref(),
        vec![
            String::from(
                r#"CREATE TABLE "LiteLLM_UserTable" (user_id text PRIMARY KEY, user_role text)"#,
            ),
            String::from(
                r#"INSERT INTO "LiteLLM_UserTable" (user_id, user_role) VALUES ('user-1', NULL)"#,
            ),
        ],
    )
    .resolve()
    .await
    .unwrap();
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .max_size(2)
        .build()
        .unwrap();
    (fixture, pool)
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn pooled_writes(pool: &Pool) -> ServerWrites {
    ServerWrites {
        members: Arc::new(RecordingMembers::new(Arc::new(Mutex::new(Vec::new())))),
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
    }
}

fn unpooled_writes(events: &Arc<Mutex<Vec<String>>>) -> ServerWrites {
    ServerWrites {
        members: Arc::new(RecordingMembers::new(Arc::clone(events))),
        store: Arc::new(PostgresStore { pool: None }),
    }
}

fn service_principal() -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert(
        String::from("user_role"),
        JsonData::String(UserRole::ProxyAdmin.to_string()),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the service principal builds")
}

struct RecordingMembers {
    writes: Arc<Mutex<Vec<String>>>,
}

impl RecordingMembers {
    fn new(writes: Arc<Mutex<Vec<String>>>) -> Self {
        Self { writes }
    }
}

#[async_trait]
impl TeamMembershipWrite for RecordingMembers {
    async fn write_member(
        &self,
        write: &RosterWrite,
        _auth: &UserAPIKeyAuth,
    ) -> Result<(), RosterWriteError> {
        self.writes.lock().unwrap().push(write.label());
        Ok(())
    }
}

fn recorded_events(events: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    events.lock().unwrap().clone()
}
