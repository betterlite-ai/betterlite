#![cfg(test)]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_models::decisions::Json;
use betterlite_server_management::user_activity::pages::UserActivityPageRequest;
use betterlite_server_spend::daily_activity::pages::read::EntityMetadataResolver;
use betterlite_server_spend::daily_activity::pages::record::DailySpendRecord;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::auth_context::testing::master_caller;
use crate::routes::team_activity::routed::read_activity;
use crate::routes::tests::{ReplicaPair, empty_config, state_over};

use super::{PageUsers, page_request, routes};

const USERS: &str = r#"
    INSERT INTO "LiteLLM_DailyUserSpend" (id, user_id, date, api_key, model, updated_at)
    VALUES ('row', 'user', '2026-08-01', 'SIDE-key', 'model', NOW());
    INSERT INTO "LiteLLM_UserTable" (user_id, user_email, user_alias)
    VALUES ('user', 'SIDE@example.org', 'SIDE-alias');
"#;

#[rstest]
#[case::healthy(false, "replica")]
#[case::reader_down(true, "writer")]
#[tokio::test]
async fn user_metadata_checks_health_after_daily_rows(#[case] degrade: bool, #[case] side: &str) {
    let pair = ReplicaPair::open().await;
    pair.seed(USERS).await;
    let users = Arc::new(PageUsers {
        stores: pair.stores.clone(),
        failure: Mutex::new(None),
    });
    let lookup = Arc::clone(&users).resolver();
    let stores = pair.stores.clone();
    let resolve = move |records: &[DailySpendRecord]| {
        assert_eq!(records.first().unwrap().api_key, "replica-key");
        if degrade {
            stores
                .availability
                .reader_unavailable
                .store(true, Ordering::SeqCst);
            stores.reader.pool.as_ref().unwrap().close();
        }
        lookup(records)
    };
    let page = user_page(&pair.stores, &resolve).await;
    assert!(users.failure.lock().unwrap().is_none());
    let fields = &page.results[0].breakdown.entities["user"].metadata;
    assert_eq!(
        fields["user_email"],
        Json::Text(format!("{side}@example.org"))
    );
    assert_eq!(fields["user_alias"], Json::Text(format!("{side}-alias")));
    pair.close().await;
}

async fn user_page(stores: &RoutedStores, resolve: &EntityMetadataResolver) -> DailySpendPage {
    let query = UserActivityPageRequest {
        entity_ids: None,
        start_date: "2026-08-01".to_owned(),
        end_date: "2026-08-01".to_owned(),
        model: None,
        api_key_hash: None,
        page: 1,
        page_size: 10,
        timezone_offset_minutes: None,
        include_current_utc_day: false,
    };
    let request = page_request(&query, resolve);
    Box::pin(read_activity(stores, &request)).await.unwrap()
}

#[tokio::test]
async fn metadata_lookup_failure_reaches_the_user_route() {
    let pair = ReplicaPair::open().await;
    pair.seed(USERS).await;
    pair.stores
        .reader
        .session()
        .await
        .unwrap()
        .batch_execute(r#"ALTER TABLE "LiteLLM_UserTable" RENAME TO "missing_users""#)
        .await
        .unwrap();
    let server = state_over(&empty_config(), Some(pair.stores.clone()));
    let app = routes(&server);
    let request = Request::get("/user/daily/activity?start_date=2026-08-01&end_date=2026-08-01")
        .extension(master_caller())
        .extension(server)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    pair.close().await;
}
