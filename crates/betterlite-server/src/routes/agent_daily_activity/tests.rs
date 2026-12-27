#![cfg(test)]

use std::collections::BTreeMap;

use super::{ReportAgents, resolver};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_spend::daily_activity_entities::query::{
    AgentQueryParams, agent_entity_query,
};
use betterlite_server_spend::daily_activity_entities::{EntityScopeContext, resolve_entity_scope};
use betterlite_server_spend::daily_activity_scopes::build::ResolvedScope;
use betterlite_server_spend::daily_activity_scopes::resolvers::Entity;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::app::spend::mount;
use crate::routes::tests::{ReplicaPair, empty_config, router, state_for, state_over};

const PATH: &str = "/agent/daily/activity";

#[rstest]
#[case::unauthenticated(None, StatusCode::UNAUTHORIZED)]
#[case::master(Some("Bearer sk-master"), StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn mounted_behind_auth(#[case] auth: Option<&str>, #[case] status: StatusCode) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-master}")
    .unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let mut request = Request::get(PATH);
    if let Some(value) = auth {
        request = request.header("authorization", value);
    }
    let response = app
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status);
}

const SEED: &str = r#"
INSERT INTO "LiteLLM_AgentsTable" (agent_id,agent_name,agent_card_params,created_by,updated_by)
VALUES ('a','Alpha SIDE','{}','alice','alice'),('b','Beta SIDE','{}','bob','bob');
INSERT INTO "LiteLLM_DailyAgentSpend" (id,agent_id,date,api_key,api_requests,updated_at)
VALUES ('1','a','2026-03-01','',11,NOW()),('2','b','2026-03-01','',23,NOW());"#;
const OWNER: &str = r#"{"user_id":"alice","user_role":"internal_user"}"#;
const GRANTED: &str = r#"{"user_id":"alice","user_role":"internal_user","object_permission":{"object_permission_id":"perm","agents":["b"]}}"#;
const ADMIN: &str = r#"{"user_role":"proxy_admin"}"#;

#[rstest]
#[case::owned(OWNER, "", "a", "Alpha replica", 11)]
#[case::only_granted(GRANTED, "&agent_ids=a,b", "b", "Beta replica", 23)]
#[case::admin_excludes(ADMIN, "&exclude_agent_ids=a", "b", "Beta replica", 23)]
#[tokio::test]
async fn real_agent_spend(
    #[case] caller: &str,
    #[case] filter: &str,
    #[case] id: &str,
    #[case] name: &str,
    #[case] requests: i64,
) {
    let database = ReplicaPair::open().await;
    database.seed(SEED).await;
    let state = state_over(&empty_config(), Some(database.stores.clone()));
    let app = mount(Router::new(), &state).layer(Extension(caller_through_key_stage(caller)));
    let uri = format!("{PATH}?start_date=2026-03-01&end_date=2026-03-01{filter}");
    let response = app
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let page: DailySpendPage = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(page.metadata.total_api_requests, requests);
    let entities = &page.results.first().unwrap().breakdown.entities;
    assert_eq!(entities.len(), 1);
    assert_eq!(
        entities[id].metadata["agent_name"],
        Json::Text(name.to_owned())
    );
    database.close().await;
}

const ROSTER: &str = r#"
INSERT INTO "LiteLLM_UserTable" (user_id, user_role, teams)
VALUES ('alice','internal_user','{ops}'), ('bob','internal_user','{ops}');
INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles)
VALUES ('ops','[{"role":"admin","user_id":"alice"},{"role":"user","user_id":"bob"}]');"#;

#[rstest]
#[case::member(
    r#"{"user_id":"bob","user_role":"internal_user"}"#,
    StatusCode::FORBIDDEN
)]
#[case::team_admin(OWNER, StatusCode::OK)]
#[case::proxy_admin(ADMIN, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn team_admin_exemption(#[case] fields: &str, #[case] status: StatusCode) {
    let database = ReplicaPair::open().await;
    database.seed(ROSTER).await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }.load("general_settings: {disable_agents_for_internal_users: true, allow_agents_for_team_admins: true}").unwrap();
    let state = state_over(&config, Some(database.stores.clone()));
    let app = mount(Router::new(), &state).layer(Extension(caller_through_key_stage(fields)));
    let response = app
        .oneshot(Request::get(PATH).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status);
    database.close().await;
}

#[rstest]
#[case::plain("")]
#[case::aggregate("/aggregated")]
#[case::keys("/aggregated/keys")]
#[case::top_keys("/aggregated/model_top_keys")]
#[case::search("/aggregated/search")]
#[case::export("/export")]
#[tokio::test]
async fn all_reports_check_agents(#[case] suffix: &str) {
    let database = ReplicaPair::open().await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {disable_agents_for_internal_users: true}")
    .unwrap();
    let state = state_over(&config, Some(database.stores.clone()));
    let app = mount(Router::new(), &state).layer(Extension(caller_through_key_stage(OWNER)));
    let uri = format!(
        "{PATH}{suffix}?start_date=2026-03-01&end_date=2026-03-01&search=alias&model_group=gpt-4"
    );
    let response = app
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(
        bytes,
        r#"{"detail":{"error":"Access to agents is disabled for your role. Contact your proxy admin."}}"#
    );
    database.close().await;
}

#[rstest]
#[case::dates("", StatusCode::BAD_REQUEST, "Please provide start_date and end_date")]
#[case::size(
    "?start_date=2026-03-01&end_date=2026-03-01&page_size=0",
    StatusCode::INTERNAL_SERVER_ERROR,
    "Failed to fetch analytics: pagination arithmetic is out of range"
)]
#[tokio::test]
async fn page_errors_pass_through(
    #[case] query: &str,
    #[case] status: StatusCode,
    #[case] message: &str,
) {
    let database = ReplicaPair::open().await;
    let state = state_over(&empty_config(), Some(database.stores.clone()));
    let app = mount(Router::new(), &state).layer(Extension(caller_through_key_stage(ADMIN)));
    let uri = format!("{PATH}{query}");
    let response = app
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(body, format!(r#"{{"detail":{{"error":"{message}"}}}}"#));
    database.close().await;
}

#[rstest]
#[case::ordinary(
    "private diagnostic",
    StatusCode::INTERNAL_SERVER_ERROR,
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
)]
#[case::stale_plan(
    "cached plan must not change result type",
    StatusCode::SERVICE_UNAVAILABLE,
    r#"{"error":{"message":"Service Unavailable, the authentication database is temporarily unreachable. Please retry shortly.","type":"no_db_connection","param":"None","code":"503"}}"#
)]
#[tokio::test]
async fn agent_query_failure(
    #[case] diagnostic: &str,
    #[case] status: StatusCode,
    #[case] body: &str,
) {
    let database = ReplicaPair::open().await;
    // Both errors have the same SQLSTATE. Only the server diagnostic identifies a stale plan.
    let fault = format!(
        r#"
        ALTER TABLE "LiteLLM_AgentsTable" RENAME TO saved_agents;
        CREATE FUNCTION broken_name() RETURNS text LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION '{diagnostic}'; END; $$;
        CREATE VIEW "LiteLLM_AgentsTable" AS
            SELECT 'a'::text AS agent_id, broken_name() AS agent_name;
    "#
    );
    database.seed(&fault).await;
    let state = state_over(&empty_config(), Some(database.stores.clone()));
    let app = mount(Router::new(), &state).layer(Extension(caller_through_key_stage(ADMIN)));
    let response = app
        .oneshot(Request::get(PATH).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(to_bytes(response.into_body(), 8192).await.unwrap(), body);
    database.close().await;
}

async fn report_scope(fields: &str, raw: &str) -> ResolvedScope {
    let database = ReplicaPair::open().await;
    database.seed(SEED).await;
    let state = state_over(&empty_config(), Some(database.stores.clone()));
    let lookup = state.auth_key_validation.user_lookup(&state, None).unwrap();
    let agents = ReportAgents(resolver(&state, Some(&lookup)));
    let caller = caller_through_key_stage(fields);
    let inputs = EntityScopeContext {
        auth: caller.principal.source_key.0.as_ref().unwrap(),
        lookup: &lookup,
        database: Some(database.stores.clone()),
        agents: &agents,
    };
    let params: AgentQueryParams = serde_json::from_str(raw).unwrap();
    let query = agent_entity_query(&params);
    let result = Box::pin(resolve_entity_scope(Entity::Agent, &inputs, &query))
        .await
        .unwrap();
    database.close().await;
    result
}

#[tokio::test]
async fn agent_resolves_owned_rows() {
    let result = Box::pin(report_scope(
        OWNER,
        r#"{"agent_ids":"b,a,a","exclude_agent_ids":"x","api_key":"filter"}"#,
    ))
    .await;
    let input = result.scope.as_ref();
    assert_eq!(input.table, DailyActivityTable::Agent);
    assert_eq!(input.entity_id_field, "agent_id");
    assert_eq!(input.entity_ids, Some(vec!["a".to_owned(), "a".to_owned()]));
    assert_eq!(input.exclude_entity_ids, ["x"]);
    assert_eq!(input.api_keys, Some(vec!["filter".to_owned()]));
    let metadata = result.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 1);
    assert_eq!(
        metadata["a"]["agent_name"],
        Json::Text("Alpha replica".to_owned())
    );
}

#[tokio::test]
async fn agent_admin_reads_all_names() {
    let result = Box::pin(report_scope(ADMIN, "{}")).await;
    assert_eq!(result.scope.as_ref().entity_ids, None);
    let metadata = result.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 2);
    assert_eq!(
        metadata["b"]["agent_name"],
        Json::Text("Beta replica".to_owned())
    );
}
