#![cfg(test)]

use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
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
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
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

#[tokio::test]
async fn team_admin_exemption() {
    let database = ReplicaPair::open().await;
    database.seed(ROSTER).await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }.load("general_settings: {disable_agents_for_internal_users: true, allow_agents_for_team_admins: true}").unwrap();
    let state = state_over(&config, Some(database.stores.clone()));
    let app = mount(Router::new(), &state);
    for (fields, status) in [
        (
            r#"{"user_id":"bob","user_role":"internal_user"}"#,
            StatusCode::FORBIDDEN,
        ),
        (OWNER, StatusCode::OK),
        (ADMIN, StatusCode::BAD_REQUEST),
    ] {
        let response = app
            .clone()
            .layer(Extension(caller_through_key_stage(fields)))
            .oneshot(Request::get(PATH).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{fields}");
    }
    database.close().await;
}

#[tokio::test]
async fn all_reports_check_agents() {
    let database = ReplicaPair::open().await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {disable_agents_for_internal_users: true}")
    .unwrap();
    let state = state_over(&config, Some(database.stores.clone()));
    let app = mount(Router::new(), &state).layer(Extension(caller_through_key_stage(OWNER)));
    for suffix in [
        "",
        "/aggregated",
        "/aggregated/keys",
        "/aggregated/model_top_keys",
        "/aggregated/search",
        "/export",
    ] {
        let uri = format!(
            "{PATH}{suffix}?start_date=2026-03-01&end_date=2026-03-01&search=alias&model_group=gpt-4"
        );
        let response = app
            .clone()
            .oneshot(Request::get(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        assert_eq!(&bytes[..], br#"{"detail":{"error":"Access to agents is disabled for your role. Contact your proxy admin."}}"#, "{uri}");
    }
    database.close().await;
}

#[tokio::test]
async fn page_errors_pass_through() {
    let database = ReplicaPair::open().await;
    let state = state_over(&empty_config(), Some(database.stores.clone()));
    let app = mount(Router::new(), &state).layer(Extension(caller_through_key_stage(ADMIN)));
    for (query, status, message) in [
        (
            "",
            StatusCode::BAD_REQUEST,
            "Please provide start_date and end_date",
        ),
        (
            "?start_date=2026-03-01&end_date=2026-03-01&page_size=0",
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to fetch analytics: pagination arithmetic is out of range",
        ),
    ] {
        let uri = format!("{PATH}{query}");
        let response = app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        assert_eq!(bytes, format!(r#"{{"detail":{{"error":"{message}"}}}}"#));
    }
    database.close().await;
}
