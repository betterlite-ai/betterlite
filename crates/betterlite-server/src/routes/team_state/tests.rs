#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Extension;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::{Request, StatusCode, Uri};
use axum::response::IntoResponse as _;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_prefetch::permission::lookup::ObjectPermissionCache;
use betterlite_auth::membership_load::cache::MembershipCache;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::team_fields::validation::TeamMetadataSchemaRegistry;
use betterlite_server_management::team_state::error::TeamStateError;
use betterlite_server_management::team_state::ports::{
    AvailableReads, BlockStore, MemberMeReads, ReadError,
};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use crate::auth::route_match::{RouteMatchError, admit};
use crate::management_effects::data::ManagementData;
use crate::management_effects::fixtures::harness::{Harness, actor_auth, call, parent_span};
use crate::management_effects::fixtures::journal::Effect;
use crate::routes::tests::{ReplicaPair, empty_config, state_for, state_over};
use crate::state::ServerState;

use super::live::LiveDeps;
use super::{TeamStateRoutes, failure, handlers, routes, wrap};

const TEAM_SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_TeamTable" (
    "team_id" TEXT PRIMARY KEY,
    "team_alias" TEXT,
    "blocked" BOOLEAN NOT NULL DEFAULT FALSE,
    "admins" TEXT[],
    "members" TEXT[],
    "models" TEXT[],
    "team_member_permissions" TEXT[],
    "access_group_ids" TEXT[],
    "policies" TEXT[],
    "default_team_member_models" TEXT[],
    "updated_at" TIMESTAMP
);
"#;

const TEAM_SEED: &str =
    r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias") VALUES ('team-a', 'Alpha')"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

// LiteLLM's wrapper sends the alert, then the success span, then evicts the updated team
#[tokio::test]
async fn wrapper_evicts_after_alert_and_span() {
    let harness = Harness::new().unwrap();
    let auth = actor_auth().unwrap();
    let parent = parent_span();
    let data = ManagementData::UpdateTeam("team-a");
    let result: Result<(), TeamStateError> = wrap(
        harness.deps(),
        call(Some(&data), Some(&auth), Some(&parent)),
        async { Ok::<(), TeamStateError>(()) },
    )
    .await;
    result.unwrap();
    assert_eq!(
        harness.events.entries(),
        vec![
            Effect::Alert,
            Effect::SuccessSpan,
            Effect::Delete("team-a".to_owned()),
        ]
    );
}

// a plain Exception carries no HTTP status fact, so the wrapper logs it as class Exception
#[test]
fn failure_names_the_exception_class() {
    let server = failure(TeamStateError::internal());
    assert_eq!(server.exception.class_name, "Exception");
    let client = failure(TeamStateError::detail_error(
        StatusCode::BAD_REQUEST,
        "bad team_id".to_owned(),
    ));
    assert_eq!(client.exception.class_name, "HTTPException");
}

#[tokio::test]
async fn routes_serve_the_metadata_schema() {
    let state = state_for(&empty_config());
    let response = routes(&state)
        .oneshot(
            Request::get("/team/metadata_schema")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, br#"{"fields":[]}"#);
}

// the members/me route is self-managed in LiteLLM, so the gate admits it past the route tables
#[test]
fn member_me_path_passes_the_route_gate() {
    admit("/team/team-a/members/me", "GET").unwrap();
    assert!(matches!(
        admit("/team/team-a/members/other", "GET"),
        Err(RouteMatchError::Unrecognized)
    ));
    assert!(matches!(
        admit("/team/team-a/members/me/extra", "GET"),
        Err(RouteMatchError::Unrecognized)
    ));
}

#[tokio::test]
async fn uncached_cache_reads_miss_without_a_ttl() {
    let cache = super::caches::Uncached;
    assert_eq!(
        ObjectPermissionCache::management_ttl(&cache).to_bits(),
        0.0_f64.to_bits()
    );
    assert_eq!(
        MembershipCache::management_ttl(&cache).to_bits(),
        0.0_f64.to_bits()
    );
    let read = MembershipCache::read(&cache, "user-1:team-a", false)
        .await
        .unwrap();
    assert_eq!(read, None);
}

#[test]
fn caller_identity_reads_the_key_identity() {
    let extension = Extension(caller_context(
        r#"{"user_id":"u1","user_email":"u1@example.com","user_role":"internal_user"}"#,
    ));
    let caller = handlers::caller_identity(Some(&extension)).unwrap();
    assert_eq!(caller.user_id.as_deref(), Some("u1"));
    assert_eq!(caller.user_email.as_deref(), Some("u1@example.com"));
}

#[tokio::test]
async fn handler_error_response_keeps_status_and_body() {
    let response = handlers::HandlerError::State(TeamStateError::internal()).into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        &*body,
        br#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
}

#[tokio::test]
async fn available_teams_answers_bad_request_without_a_database() {
    let state = state_for(&empty_config());
    let state_routes = team_state_routes(&state, Some(r#"{"available_teams": ["team-a"]}"#));
    let error = handlers::team_state_get(State(state_routes), None, None)
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
}

// a wrong-typed setting is a plain Exception, so the route answers the generic 500 once the database is configured
#[tokio::test]
async fn available_teams_with_a_malformed_setting_answers_internal_error() {
    let state = state_for(&config_with_database(
        "postgresql://user:pass@127.0.0.1:1/betterlite",
    ));
    let state_routes = team_state_routes(&state, Some(r#"{"available_teams": "team-a"}"#));
    let response = handlers::team_state_get(State(state_routes), None, None)
        .await
        .unwrap_err()
        .into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        &*body,
        br#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
}

// every read reports the missing database instead of inventing an empty answer
#[tokio::test]
async fn live_reads_answer_unavailable_without_a_database() {
    let state = state_for(&empty_config());
    let live = LiveDeps::resolve(&state);
    assert!(!MemberMeReads::connected(&live));
    assert!(!BlockStore::connected(&live));
    assert!(!AvailableReads::connected(&live));
    assert!(matches!(
        MemberMeReads::team(&live, "team-a").await,
        Err(ReadError::Unavailable)
    ));
    assert!(matches!(
        MemberMeReads::membership(&live, "user-1", "team-a").await,
        Err(ReadError::Unavailable)
    ));
    assert!(matches!(
        MemberMeReads::user(&live, "user-1").await,
        Err(ReadError::Unavailable)
    ));
    assert!(matches!(
        BlockStore::record(&live, "team-a").await,
        Err(ReadError::Unavailable)
    ));
    assert!(matches!(
        BlockStore::set_blocked(&live, "team-a", true).await,
        Err(ReadError::Unavailable)
    ));
    let caller = auth_source(r#"{"user_id":"admin","user_role":"proxy_admin"}"#);
    let team = team_base();
    assert!(matches!(
        BlockStore::allowed(&live, &caller, &team).await,
        Err(ReadError::Unavailable)
    ));
    assert!(matches!(
        AvailableReads::user(&live, Some("user-1")).await,
        Err(ReadError::Unavailable)
    ));
    assert!(matches!(
        AvailableReads::teams_by_ids(&live, &["team-a".to_owned()]).await,
        Err(ReadError::Unavailable)
    ));
}

// a configured URL opens the pool, and a refused connection stays a typed session failure
#[tokio::test]
async fn live_reads_connect_when_a_database_url_is_configured() {
    let state = state_for(&config_with_database(
        "postgresql://user:pass@127.0.0.1:1/betterlite",
    ));
    let live = LiveDeps::resolve(&state);
    assert!(MemberMeReads::connected(&live));
    assert!(BlockStore::connected(&live));
    assert!(AvailableReads::connected(&live));
    assert!(matches!(
        BlockStore::record(&live, "team-a").await,
        Err(ReadError::Session(_))
    ));
}

// a raw LiteLLM row leaves the array columns NULL, which the prisma model reads as [], on both reads
#[tokio::test]
async fn live_team_reads_fill_the_null_array_columns() {
    let (fixture, pool) = database().await;
    execute(&pool, TEAM_SEED).await;
    execute(
        &pool,
        r#"INSERT INTO "LiteLLM_TeamTable" ("team_id","team_alias","admins","models") VALUES ('team-b','Beta',ARRAY['alice'],ARRAY['gpt-4'])"#,
    )
    .await;
    let config = config_with_database(fixture.options.url.expose_secret());
    let state = state_for(&config);
    let live = LiveDeps::resolve(&state);
    let record = BlockStore::record(&live, "team-a").await.unwrap().unwrap();
    let teams = AvailableReads::teams_by_ids(&live, &["team-a".to_owned()])
        .await
        .unwrap();
    assert_eq!(teams, vec![record]);
    let team = teams.first().expect("the available team");
    assert!(team.fields.base.admins.is_empty());
    assert!(team.fields.base.members.is_empty());
    assert!(team.fields.base.models.is_empty());
    assert_eq!(
        team.fields.base.team_member_permissions,
        Some(Vec::<String>::new())
    );
    assert_eq!(
        team.fields.base.access_group_ids,
        Some(Vec::<String>::new())
    );
    assert_eq!(team.fields.policies, Some(Vec::<String>::new()));
    assert_eq!(
        team.fields.base.default_team_member_models,
        Some(Vec::<String>::new())
    );
    let filled = BlockStore::record(&live, "team-b").await.unwrap().unwrap();
    assert_eq!(filled.fields.base.admins, vec!["alice".to_owned()]);
    assert_eq!(filled.fields.base.models, vec!["gpt-4".to_owned()]);
    pool.close();
    fixture.close_async().await.expect("fixture close");
}

// the path picks the value LiteLLM writes, unblock clearing the flag block sets
#[tokio::test]
async fn block_and_unblock_write_the_path_flag() {
    let (fixture, pool) = database().await;
    execute(&pool, TEAM_SEED).await;
    let config = config_with_database(fixture.options.url.expose_secret());
    let state = state_for(&config);
    let state_routes = team_state_routes(&state, None);
    let caller = Some(Extension(caller_context(
        r#"{"user_id":"admin","user_role":"proxy_admin"}"#,
    )));
    let unblocked = handlers::set_block(
        State(state_routes.clone()),
        Uri::from_static("/team/unblock"),
        caller.clone(),
        Bytes::from_static(br#"{"team_id":"team-a"}"#),
    )
    .await
    .unwrap();
    assert!(!unblocked.0.team.fields.base.blocked);
    let blocked = handlers::set_block(
        State(state_routes),
        Uri::from_static("/team/block"),
        caller,
        Bytes::from_static(br#"{"team_id":"team-a"}"#),
    )
    .await
    .unwrap();
    assert!(blocked.0.team.fields.base.blocked);
    pool.close();
    fixture.close_async().await.expect("fixture close");
}

#[tokio::test]
async fn block_reads_use_the_writer() {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, blocked)
           VALUES ('team-a', 'SIDE', false)"#,
    )
    .await;
    let state = state_over(&empty_config(), Some(pair.stores.clone()));
    let live = LiveDeps::resolve(&state);
    let ids = ["team-a".to_owned()];
    let updated = live.set_blocked("team-a", true).await.unwrap().unwrap();
    assert!(updated.fields.base.blocked);
    assert_eq!(updated.fields.base.team_alias.as_deref(), Some("writer"));
    assert_eq!(live.record("team-a").await.unwrap().unwrap(), updated);
    let teams = live.teams_by_ids(&ids).await.unwrap();
    assert_eq!(teams.len(), 1);
    let replica = teams.first().unwrap();
    assert!(!replica.fields.base.blocked);
    assert_eq!(replica.fields.base.team_alias.as_deref(), Some("replica"));
    pair.degrade();
    assert_eq!(live.record("team-a").await.unwrap().unwrap(), updated);
    assert_eq!(live.teams_by_ids(&ids).await.unwrap(), [updated]);
    pair.close().await;
}

#[rstest]
#[case::block("/team/block", false)]
#[case::unblock("/team/unblock", true)]
#[tokio::test]
async fn revoked_team_admin_is_denied(#[case] path: &'static str, #[case] initial: bool) {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles)
           VALUES ('team-a', '[{"user_id":"SIDE-admin","role":"admin"}]')"#,
    )
    .await;
    let state = state_over(&empty_config(), Some(pair.stores.clone()));
    let state_routes = team_state_routes(&state, None);
    let before = state_routes
        .live
        .set_blocked("team-a", initial)
        .await
        .unwrap();
    let caller = caller_context(r#"{"user_id":"replica-admin","user_role":"internal_user"}"#);
    let error = handlers::set_block(
        State(state_routes.clone()),
        Uri::from_static(path),
        Some(Extension(caller)),
        Bytes::from_static(br#"{"team_id":"team-a"}"#),
    )
    .await
    .unwrap_err();
    assert_eq!(error.into_response().status(), StatusCode::FORBIDDEN);
    assert_eq!(state_routes.live.record("team-a").await.unwrap(), before);
    pair.close().await;
}

fn auth_source(fields: &str) -> UserAPIKeyAuth {
    let map: BTreeMap<String, JsonData> = serde_json::from_str(fields).expect("auth fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(map)).expect("auth constructs")
}

fn caller_context(fields: &str) -> AuthContext {
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","auth_method":"api_key"}"#,
    )
    .expect("test principal");
    principal.source_key = SourceKey(Some(auth_source(fields)));
    AuthContext { principal }
}

fn team_base() -> TeamBase<String> {
    let value: JsonData = serde_json::from_str(r#"{"team_id":"team-a"}"#).expect("team row");
    LiteLLMTeamTable::try_from(value)
        .expect("the typed team row")
        .fields
        .base
}

// the routes read default_internal_user_params per call, so a test stores the row the way /config/update does
fn team_state_routes(state: &Arc<ServerState>, stored: Option<&str>) -> TeamStateRoutes {
    if let Some(raw) = stored {
        let value: JsonValue = serde_json::from_str(raw).expect("the stored row");
        state
            .shared
            .config_sync
            .runtime_overrides
            .set("default_internal_user_params", value);
    }
    TeamStateRoutes {
        live: Arc::new(LiveDeps::resolve(state)),
        metadata: Arc::new(TeamMetadataSchemaRegistry::default()),
        defaults: Arc::clone(&state.creation_defaults),
    }
}

fn config_with_database(url: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("general_settings:\n  database_url: \"{url}\"\n"))
    .unwrap()
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["team-state-routes-tests"])
        .url
        .map(SecretString::from);
    let fixture =
        PostgresFixture::provision_with_statements(url.as_ref(), vec![TEAM_SCHEMA.to_owned()])
            .resolve()
            .await
            .expect("postgres fixture");
    let settings = fixture
        .options
        .url
        .expose_secret()
        .parse()
        .expect("postgres url");
    let manager = Manager::new(settings, NoTls);
    let pool = Pool::builder(manager)
        .max_size(1)
        .build()
        .expect("postgres pool");
    (fixture, pool)
}

async fn execute(pool: &Pool, sql: &str) {
    let client = pool.get().await.expect("postgres client");
    client.batch_execute(sql).await.expect("seed sql");
}
