#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{StoreAnswer, TeamCache, TeamCacheError, TeamStore};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_auth::membership_load::cache::MembershipCache;
use betterlite_auth::membership_load::error::MembershipReadFailure;
use betterlite_auth::membership_load::index::SharedMembershipIndex;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::membership_load::rows::TeamMembershipRows;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::ErrorType;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_models::decisions::Json;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{FallbackOperation, JwtDbTeamsRule, JwtDbTeamsStageInput};
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageFailure, StageInput, dispatch,
};
use crate::routes;
use crate::routes::tests::state_for;

const MODEL_ROUTE: &str = "/v1/chat/completions";

// every team id the stage asked the store for, so a test can see the header it read
#[derive(Default)]
struct TeamRows {
    requests: Mutex<Vec<String>>,
}

impl TeamRows {
    fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl TeamCache for TeamRows {
    async fn read_team(
        &self,
        _key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        Ok(None)
    }

    async fn write_team(
        &self,
        _key: &str,
        _team: &LiteLLMTeamTableCachedObj,
        _ttl: f64,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn cache_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn read_access_group(
        &self,
        _key: &str,
    ) -> Result<Option<AccessGroupTable>, TeamCacheError> {
        Ok(None)
    }

    async fn cache_access_group(
        &self,
        _access_group_id: &str,
        _table: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}

#[async_trait]
impl TeamStore for TeamRows {
    async fn find_team(&self, team_id: &str, _use_writer: bool) -> StoreAnswer<Option<JsonData>> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(team_id.to_owned());
        let row = match team_id {
            "team-a" => Some(
                serde_json::from_str(r#"{"team_id": "team-a", "models": ["model-a"]}"#)
                    .expect("the team fixture is valid JSON"),
            ),
            _ => None,
        };
        Ok(row)
    }

    async fn find_by_alias(&self, _team_alias: &str) -> StoreAnswer<Vec<JsonData>> {
        Ok(Vec::new())
    }

    async fn find_access_group(
        &self,
        _access_group_id: &str,
        _use_writer: bool,
    ) -> StoreAnswer<Option<JsonData>> {
        Ok(None)
    }
}

#[async_trait]
impl ObjectPermissionStore for TeamRows {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}

#[async_trait]
impl ObjectPermissionCache for TeamRows {
    async fn read(&self, _key: &str) -> PermissionAnswer {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _permission: &LiteLLMObjectPermissionTable,
        _ttl: f64,
    ) -> Result<(), PermissionCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0
    }
}

fn lookup() -> (Arc<TeamLookup>, Arc<TeamRows>) {
    let fake = Arc::new(TeamRows::default());
    let cache: Arc<dyn TeamCache> = Arc::clone(&fake);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::clone(&fake);
    let store: Arc<dyn TeamStore> = Arc::clone(&fake);
    let permission_reader: Arc<dyn ObjectPermissionStore> = Arc::clone(&fake);
    let permission_writer: Arc<dyn ObjectPermissionStore> = Arc::clone(&fake);
    let lookup = Arc::new(TeamLookup {
        cache,
        permission_cache,
        database: Some(TeamDatabase {
            store,
            permission_reader,
            permission_writer,
        }),
        provisioner: None,
        cadence: Arc::new(Cadence::new(1024, Arc::new(WallClock))),
        in_memory_ttl: 0,
    });
    (lookup, fake)
}

struct MissingCache;

#[async_trait]
impl MembershipCache for MissingCache {
    fn management_ttl(&self) -> f64 {
        0.0
    }

    async fn read(&self, _key: &str, _local_only: bool) -> Result<Option<Json>, AuthCacheError> {
        Ok(None)
    }

    async fn write_membership(
        &self,
        _key: &str,
        _membership: &LiteLLMTeamMembership,
        _ttl: Option<f64>,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }

    async fn write_absent(&self, _key: &str, _ttl: Option<f64>) -> Result<(), AuthCacheError> {
        Ok(())
    }
}

struct OutageRows;

#[async_trait]
impl TeamMembershipRows for OutageRows {
    async fn find_membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipReadFailure> {
        Err(MembershipReadFailure::Table {
            source: Box::new(AuthReadError::Lookup(DbLookupError::Database(DbError {
                error_type: ErrorType::Connect,
                message: "the membership read failed".to_owned(),
                code: None,
                meta_code: None,
                traceback_modules: Vec::new(),
                cause: None,
            }))),
        })
    }
}

fn outage_memberships() -> MembershipLookup {
    MembershipLookup {
        cache: Arc::new(MissingCache),
        rows: Some(Arc::new(OutageRows)),
        index: Arc::new(SharedMembershipIndex::new(Arc::new(MembershipInflight::<
            MembershipLoad,
        >::default()))),
        tasks: TaskTracker::new(),
    }
}

fn rule(operation: FallbackOperation, lookup: Arc<TeamLookup>) -> Arc<JwtDbTeamsRule> {
    Arc::new(JwtDbTeamsRule {
        operation,
        user_teams: vec!["team-a".to_owned()],
        user_id: Some("user-1".to_owned()),
        team_id_upsert: None,
        lookup,
        memberships: Arc::new(outage_memberships()),
        header_value: None,
        resolved_team_id: None,
    })
}

fn header_rule(lookup: Arc<TeamLookup>) -> Arc<JwtDbTeamsRule> {
    Arc::new(JwtDbTeamsRule {
        operation: FallbackOperation::HeaderMembership,
        user_teams: vec!["team-other".to_owned()],
        user_id: Some("user-1".to_owned()),
        team_id_upsert: None,
        lookup,
        memberships: Arc::new(outage_memberships()),
        header_value: Some("my-alias".to_owned()),
        resolved_team_id: Some("team-a".to_owned()),
    })
}

// the manual Debug renders the stage because the lookup behind it has no Debug
#[test]
fn rule_debug_names_the_stage() {
    let (lookup, _team_rows) = lookup();
    let text = format!("{:?}", rule(FallbackOperation::SingleTeam, lookup));
    assert!(text.contains("JwtDbTeamsRule"), "{text}");
}

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let input = StageInput::MasterKey(Some(master_key.clone()));
    let Ok(context) = dispatch(AuthBackend::MasterKey, &input, master_key) else {
        panic!("the master key stage authenticates");
    };
    context
}

#[tokio::test]
async fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::JwtDbTeams));

    let master_key = SecretString::from("secret-master-key".to_owned());
    let input = StageInput::JwtDbTeams(Box::new(JwtDbTeamsStageInput {
        context: master_context(&master_key),
        rule: None,
        settings: None,
        headers: BTreeMap::new(),
        route: MODEL_ROUTE.to_owned(),
        request_method: Some("POST".to_owned()),
    }));
    let Ok(forwarded) = dispatch(AuthBackend::JwtDbTeams, &input, &master_key) else {
        panic!("the B732 constructor dispatches to the production DB-team stage");
    };
    assert_eq!(forwarded.principal.subject, "master_key");

    let wrong_stage = StageInput::MasterKey(Some(master_key.clone()));
    assert!(matches!(
        dispatch(AuthBackend::JwtDbTeams, &wrong_stage, &master_key),
        Err(StageFailure::Authentication(_))
    ));
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

fn request_to(reached: &Arc<AtomicBool>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(MODEL_ROUTE)
        .header(header::AUTHORIZATION, "Bearer secret-master-key")
        .header("x-litellm-team-id", "missing-team")
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(reached));
    request
}

async fn run_request(config: &Config, rule: Arc<JwtDbTeamsRule>) -> (StatusCode, String, bool) {
    let reached = Arc::new(AtomicBool::new(false));
    let application = routes::router(
        state_for(config),
        Arc::new(AtomicBool::new(false)),
        Router::new().route(MODEL_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(rule));
    let response = application
        .oneshot(request_to(&reached))
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    (status, text, reached.load(Ordering::Acquire))
}

// an admin lookup failure warns and the request continues without team attribution
#[tokio::test]
async fn native_admin_lookup_warning_continues() {
    let (lookup, team_rows) = lookup();
    let (status, body, reached) =
        run_request(&config(), rule(FallbackOperation::AdminAttachment, lookup)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        reached,
        "the admin request continues after the lookup warning"
    );
    assert_eq!(
        team_rows.requests(),
        vec!["missing-team".to_owned()],
        "the stage read the request's x-litellm-team-id value"
    );
}

// a provisional header team outside the user's stored ids is denied with the value the caller sent
#[tokio::test]
async fn native_header_membership_denial() {
    let (lookup, _team_rows) = lookup();
    let (status, body, reached) = run_request(&config(), header_rule(lookup)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("\"type\":\"auth_error\""), "{body}");
    assert!(body.contains("\"code\":\"403\""), "{body}");
    assert!(body.contains("x-litellm-team-id 'my-alias'"), "{body}");
    assert!(!reached);
}

// a membership outage answers the projection's 503 before any downstream handler runs
#[tokio::test]
async fn native_membership_outage_stops_downstream() {
    let (lookup, _team_rows) = lookup();
    let (status, body, reached) =
        run_request(&config(), rule(FallbackOperation::SingleTeam, lookup)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("no_db_connection"), "{body}");
    assert!(!reached);
}

// the stage's public error translation keeps the denial's status, type, param and message
#[tokio::test]
async fn failure_stops_downstream() {
    let (lookup, _team_rows) = lookup();
    let (status, body, reached) = run_request(&config(), header_rule(lookup)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("\"type\":\"auth_error\""), "{body}");
    assert!(body.contains("\"param\":\"None\""), "{body}");
    assert!(body.contains("\"code\":\"403\""), "{body}");
    assert!(
        body.contains(
            "does not resolve to a team id or a unique team alias among your team memberships"
        ),
        "{body}"
    );
    assert!(!reached);
}
