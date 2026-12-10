#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Extension;
use axum::Router;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationSystemClock;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_management::management_effects::fixtures::harness::parent_span;
use betterlite_server_management::user_info::source::{
    AdminRows, UserInfoStore, UserInfoStoreError,
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::usage::CountersSource;
use super::{Projection, RouteState, V1_PATH, V2_PATH, user_info};
use crate::auth_context::testing::master_caller;
use crate::mcp_toolsets_and_sessions::RequestParentSpan;
use crate::routes::tests::{empty_config, state_for};
use crate::shadow_evaluation::pipeline::{JobSpendFuture, JobSpendReader};

const USER_FIXTURE: &str = r#"{
    "user_id": "u1",
    "user_email": "u1@example.com",
    "model_max_budget": {"gpt-4": {"max_budget": 100, "budget_duration": "1h"}}
}"#;

struct Store {
    row: LiteLLMUserTable,
}

#[async_trait]
impl UserInfoStore for Store {
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        Ok((self.row.user_id == user_id).then(|| self.row.clone()))
    }

    async fn user_with_object_permission(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        Ok((self.row.user_id == user_id).then(|| self.row.clone()))
    }

    async fn keys(
        &self,
        _user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UserInfoStoreError> {
        Ok(Vec::new())
    }

    async fn teams(
        &self,
        _team_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamTable>, UserInfoStoreError> {
        Ok(Vec::new())
    }

    async fn admin_rows(&self) -> Result<AdminRows, UserInfoStoreError> {
        Ok(AdminRows::default())
    }
}

struct SpendReader {
    spend: Decimal,
    keys: Mutex<Vec<String>>,
}

impl SpendReader {
    fn recorded(&self) -> Vec<String> {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl JobSpendReader for SpendReader {
    fn read_spend<'reader>(
        &'reader self,
        counter_key: &'reader str,
        _fallback_spend: Decimal,
        _max_budget: Decimal,
    ) -> JobSpendFuture<'reader> {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(counter_key.to_owned());
        let spend = self.spend;
        Box::pin(async move { Ok(spend) })
    }
}

struct FixedCounters {
    reader: Arc<dyn JobSpendReader>,
}

impl CountersSource for FixedCounters {
    fn counters(&self) -> Option<Arc<dyn JobSpendReader>> {
        Some(Arc::clone(&self.reader))
    }
}

struct Hours;

impl DurationParser for Hours {
    fn seconds(&self, spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        (spec == "1h").then_some(3600)
    }
}

#[derive(Deserialize)]
struct V2Body {
    model_max_budget_usage: BTreeMap<String, ModelUsage>,
}

#[derive(Deserialize)]
struct ModelUsage {
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    current_spend: Decimal,
}

fn route_state(reader: Arc<dyn JobSpendReader>) -> RouteState {
    let config = empty_config();
    let server = state_for(&config);
    let store: Arc<dyn UserInfoStore> = Arc::new(Store {
        row: serde_json::from_str(USER_FIXTURE).expect("the user fixture decodes"),
    });
    let counters: Arc<dyn CountersSource> = Arc::new(FixedCounters { reader });
    let durations: Arc<dyn DurationParser + Send + Sync> = Arc::new(Hours);
    RouteState {
        server,
        database: None,
        store: Some(store),
        lookup: None,
        counters,
        clock: Arc::new(InvalidationSystemClock),
        durations,
    }
}

fn application(state: RouteState) -> Router {
    Router::new()
        .route(V1_PATH, get(user_info))
        .route(V2_PATH, get(user_info))
        .with_state(state)
        .layer(Extension(master_caller()))
        .layer(Extension(TaskTracker::new()))
}

// The V2 projection reads the limiter's own counter through the shared spend services, not a database row.
#[tokio::test]
async fn v2_projection_reads_the_limiter_spend_counter() {
    let reader = Arc::new(SpendReader {
        spend: Decimal::TWO,
        keys: Mutex::new(Vec::new()),
    });
    let concrete = Arc::clone(&reader);
    let spend_reader: Arc<dyn JobSpendReader> = concrete;
    let response = application(route_state(spend_reader))
        .oneshot(
            Request::get("/v2/user/info?user_id=u1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let parsed: V2Body = serde_json::from_slice(&body).expect("the v2 body decodes");
    let usage = parsed
        .model_max_budget_usage
        .get("gpt-4")
        .expect("the gpt-4 usage entry");
    assert_eq!(usage.current_spend, Decimal::TWO);
    assert_eq!(
        reader.recorded(),
        vec![String::from("user_model_spend:u1:gpt-4:1h")]
    );
}

// The route hands the caller's span to the management wrapper, which times the projection on it.
#[test]
fn management_call_carries_the_callers_parent_span() {
    let parent = Extension(RequestParentSpan(parent_span()));
    let call = super::support::management_call(Projection::V1, None, Some(&parent));
    assert!(call.parent_otel_span.is_some());
}

// A route without the auth extension answers the auth layer's 401 before the projection runs.
#[tokio::test]
async fn missing_credentials_answer_unauthorized() {
    let reader = Arc::new(SpendReader {
        spend: Decimal::ZERO,
        keys: Mutex::new(Vec::new()),
    });
    let spend_reader: Arc<dyn JobSpendReader> = reader;
    let gateway = Router::new()
        .route(V1_PATH, get(user_info))
        .route(V2_PATH, get(user_info))
        .with_state(route_state(spend_reader))
        .layer(Extension(TaskTracker::new()));
    let response = gateway
        .oneshot(Request::get("/user/info").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
