#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::sync::{Arc, Mutex};

use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_analytics::daily_metrics::{DailySpendMetadata, DailySpendPage};
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::auth_context::{
    AuthContext,
    testing::{caller_through_key_stage, master_caller},
};
use rstest::rstest;
use tower::ServiceExt as _;

use super::{AgentActivityQuery, AgentPages, PATH, parse_agent_query, router};
use crate::agent_daily_activity::scope::AgentMetadata;
use crate::agent_daily_activity::scope::tests::{Gate, Grants, Resolver, Rows, resolver, strings};

#[derive(Debug)]
struct Call {
    table: DailyActivityTable,
    query: AgentActivityQuery,
    metadata: BTreeMap<String, AgentMetadata>,
}

#[derive(Default)]
struct Pages {
    calls: Mutex<Vec<Call>>,
    fail: bool,
}

impl AgentPages for Pages {
    fn page(
        &self,
        table: DailyActivityTable,
        query: AgentActivityQuery,
        metadata: BTreeMap<String, AgentMetadata>,
    ) -> impl Future<Output = Result<DailySpendPage, Box<Response>>> + Send {
        self.calls.lock().unwrap().push(Call {
            table,
            query,
            metadata,
        });
        if self.fail {
            return ready(Err(Box::new(
                (StatusCode::BAD_GATEWAY, "page source failed").into_response(),
            )));
        }
        ready(Ok(DailySpendPage {
            results: Vec::new(),
            metadata: DailySpendMetadata::default(),
        }))
    }
}

fn user() -> AuthContext {
    caller_through_key_stage(r#"{"user_id":"alice","user_role":"internal_user"}"#)
}

async fn get(
    scope: &Arc<Resolver>,
    pages: Option<&Arc<Pages>>,
    auth: Option<AuthContext>,
    query: &str,
) -> (StatusCode, String) {
    let mut app = router::<Grants, Rows, Gate, Pages>(pages.map(Arc::clone))
        .layer(Extension(Arc::clone(scope)));
    if let Some(context) = auth {
        app = app.layer(Extension(context));
    }
    assert_eq!(PATH, "/agent/daily/activity");
    let response = app
        .oneshot(
            Request::get(format!("{PATH}?{query}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some("agent_ids=&exclude_agent_ids="))]
fn query_defaults(#[case] raw: Option<&str>) {
    let query = parse_agent_query(raw).unwrap();
    assert_eq!(
        query,
        AgentActivityQuery {
            agent_ids: None,
            exclude_agent_ids: None,
            start_date: None,
            end_date: None,
            model: None,
            api_key_hash: None,
            page: 1,
            page_size: 10,
        }
    );
}

#[test]
fn query_keeps_empty_components() {
    let query = parse_agent_query(Some(
        "agent_ids=a,,b,+b,a&exclude_agent_ids=%2C&page=0&page_size=-8",
    ))
    .unwrap();
    assert_eq!(query.agent_ids, Some(strings(&["a", "", "b", " b", "a"])));
    assert_eq!(query.exclude_agent_ids, Some(strings(&["", ""])));
    assert_eq!((query.page, query.page_size), (0, -8));
}

#[tokio::test]
async fn requires_authentication() {
    let scope = Arc::new(resolver(None));
    let (status, _) = get(&scope, None, None, "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(*scope.features.calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn bad_page_is_validation_error() {
    let scope = Arc::new(resolver(None));
    let (status, body) = get(&scope, None, Some(user()), "page=no&page_size=abc").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains(r#""loc":["query","page"]"#));
    assert!(body.contains(r#""loc":["query","page_size"]"#));
    assert_eq!(*scope.features.calls.lock().unwrap(), 0);
}

#[rstest]
#[case::before_database(1, None)]
#[case::inside_resolver(2, Some(Arc::new(Pages::default())))]
#[tokio::test]
async fn feature_denial_wins(#[case] denied: usize, #[case] pages: Option<Arc<Pages>>) {
    let mut service = resolver(None);
    service.features.deny_on = Some(denied);
    let scope = Arc::new(service);
    let (status, body) = get(&scope, pages.as_ref(), Some(user()), "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        r#"{"detail":{"error":"Access to agents is disabled for your role. Contact your proxy admin."}}"#
    );
    assert_eq!(*scope.features.calls.lock().unwrap(), denied);
    assert!(!*scope.grants.asked.lock().unwrap());
}

#[tokio::test]
async fn missing_db_after_first_check() {
    let scope = Arc::new(resolver(None));
    let (status, body) = get(&scope, None, Some(user()), "").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let message = CommonProxyErrors::DbNotConnectedError.as_str();
    assert_eq!(body, format!(r#"{{"detail":{{"error":"{message}"}}}}"#));
    assert_eq!(*scope.features.calls.lock().unwrap(), 1);
    assert!(!*scope.grants.asked.lock().unwrap());
}

#[tokio::test]
async fn empty_page_skips_spend() {
    let scope = Arc::new(resolver(Some(AgentAccess::Unrestricted)));
    let pages = Arc::new(Pages::default());
    let (status, body) = get(&scope, Some(&pages), Some(user()), "agent_ids=,&page=-7").await;
    assert_eq!(status, StatusCode::OK);
    let mut result: DailySpendPage = serde_json::from_str(&body).unwrap();
    assert!(result.results.is_empty());
    assert_eq!(result.metadata.page, -7);
    assert_eq!(result.metadata.total_pages, 0);
    let defaults = DailySpendMetadata::default();
    result.metadata.page = defaults.page;
    result.metadata.total_pages = defaults.total_pages;
    assert_eq!(result.metadata, defaults);
    assert!(pages.calls.lock().unwrap().is_empty());
    assert_eq!(*scope.features.calls.lock().unwrap(), 2);
}

#[tokio::test]
async fn scoped_query_reaches_spend() {
    let ids = BTreeSet::from_iter(strings(&["a", "unknown", "z"]));
    let scope = Arc::new(resolver(Some(AgentAccess::Restricted(ids))));
    let pages = Arc::new(Pages::default());
    let raw = "agent_ids=z,x,unknown,a,z&exclude_agent_ids=z,,+a&start_date=2026-02-01&end_date=2026-02-03&model=foo&api_key=hash&page=4&page_size=31";
    let (status, body) = get(&scope, Some(&pages), Some(user()), raw).await;
    assert_eq!(status, StatusCode::OK);
    let page: DailySpendPage = serde_json::from_str(&body).unwrap();
    assert_eq!(page.metadata, DailySpendMetadata::default());
    assert_eq!(*scope.features.calls.lock().unwrap(), 2);
    let mut calls = pages.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let call = calls.pop().unwrap();
    assert_eq!(call.table.metadata().table_name, "litellm_dailyagentspend");
    assert_eq!(call.table.metadata().entity_field, "agent_id");
    assert_eq!(
        call.query,
        AgentActivityQuery {
            agent_ids: Some(strings(&["z", "unknown", "a", "z"])),
            exclude_agent_ids: Some(strings(&["z", "", " a"])),
            start_date: Some("2026-02-01".to_owned()),
            end_date: Some("2026-02-03".to_owned()),
            model: Some("foo".to_owned()),
            api_key_hash: Some("hash".to_owned()),
            page: 4,
            page_size: 31,
        }
    );
    assert_eq!(call.metadata.len(), 2);
    assert_eq!(call.metadata["a"].agent_name, "agent a");
}

#[tokio::test]
async fn all_agents_and_page_error() {
    let scope = Arc::new(resolver(None));
    let pages = Arc::new(Pages {
        fail: true,
        calls: Mutex::default(),
    });
    let (status, body) = get(&scope, Some(&pages), Some(master_caller()), "").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body, "page source failed");
    let call = pages.calls.lock().unwrap().pop().unwrap();
    assert_eq!(call.query.agent_ids, None);
    assert_eq!(call.metadata.len(), 2);
}

#[tokio::test]
async fn grant_failure_keeps_detail() {
    let scope = Arc::new(resolver(None));
    let pages = Arc::new(Pages::default());
    let (status, body) = get(&scope, Some(&pages), Some(user()), "").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        r#"{"detail":"Agent invocation policy is unavailable"}"#
    );
    assert!(pages.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn row_failure_hides_store_error() {
    let mut service = resolver(None);
    service.rows.fail = true;
    let scope = Arc::new(service);
    let pages = Arc::new(Pages::default());
    let (status, body) = get(&scope, Some(&pages), Some(master_caller()), "agent_ids=a").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
    assert!(pages.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::head(Method::HEAD)]
#[case::post(Method::POST)]
#[tokio::test]
async fn only_get_runs_the_handler(#[case] method: Method) {
    let scope = Arc::new(resolver(None));
    let app = router::<Grants, Rows, Gate, Pages>(None)
        .layer(Extension(Arc::clone(&scope)))
        .layer(Extension(user()));
    let request = Request::builder()
        .method(method)
        .uri(PATH)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()["allow"], "GET");
    assert_eq!(*scope.features.calls.lock().unwrap(), 0);
}

#[tokio::test]
async fn pool_outage_is_unavailable() {
    let mut service = resolver(None);
    service.rows.outage = true;
    let scope = Arc::new(service);
    let pages = Arc::new(Pages::default());
    let (status, body) = get(&scope, Some(&pages), Some(master_caller()), "").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        r#"{"error":{"message":"Service Unavailable, the authentication database is temporarily unreachable. Please retry shortly.","type":"no_db_connection","param":"None","code":"503"}}"#
    );
    assert!(pages.calls.lock().unwrap().is_empty());
}
