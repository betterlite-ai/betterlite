use std::future::pending;
use std::time::Duration;

use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::auth_cache::keys::{CacheKey, NO_TEAM_MEMBERSHIP};
use betterlite_auth::auth_invalidation::registry::InflightLoad;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;

use crate::startup_checks::stores::tests::support::{
    Caches, Case, admin_token, cache_contains, memory_caches,
};
use crate::startup_checks::stores::tests::team::{
    SEED_TEAM_SQL, membership_budget, team_budget_id, team_budgets,
};
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater as _;

async fn install_negative_membership(
    caches: &Caches,
    tasks: &TaskTracker,
    reservation_key: &str,
) -> (JoinHandle<()>, watch::Sender<Option<MembershipLoad>>) {
    let sentinel = Json::Text(NO_TEAM_MEMBERSHIP.to_owned());
    caches
        .cache
        .async_set(Some(reservation_key), &sentinel, WriteOptions::default())
        .await
        .unwrap();
    let in_flight = tasks.spawn(pending::<()>());
    let id = in_flight.id();
    let (completion, receiver) = watch::channel(None::<MembershipLoad>);
    caches.inflight.install(
        reservation_key,
        InflightLoad {
            id,
            completion: receiver,
        },
    );
    (in_flight, completion)
}

async fn complete_inflight_negative_membership(
    caches: &Caches,
    reservation_key: &str,
    completion: &watch::Sender<Option<MembershipLoad>>,
) {
    timeout(Duration::from_secs(1), async {
        while caches.inflight.get(reservation_key).is_some() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the update reaches the membership eviction");
    let stored = caches.cache.async_get(reservation_key, true).await;
    assert!(
        matches!(stored, Some(Json::Text(text)) if text.as_str() == NO_TEAM_MEMBERSHIP),
        "the negative membership sentinel stays cached while the lookup is in flight"
    );
    let previous = completion.send_replace(Some(MembershipLoad::Absent));
    assert!(previous.is_none());
}

#[tokio::test]
async fn team_budget_update_waits_for_inflight_negative_membership() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let caches = memory_caches();
    let reservation_key = CacheKey::TeamMembershipReservation {
        user_id: "user-new",
        team_id: "team-1",
    }
    .render();
    let tasks = TaskTracker::new();
    let (in_flight, completion) =
        install_negative_membership(&caches, &tasks, &reservation_key).await;
    let budgets = team_budgets(&case, &caches);
    let token = admin_token();
    let update = budgets.update_member_budget("team-1", Some(Decimal::new(25, 0)), &token);
    let driver = complete_inflight_negative_membership(&caches, &reservation_key, &completion);
    let joined = async move { tokio::join!(update, driver) };
    let (result, ()) = timeout(Duration::from_secs(3), joined)
        .await
        .expect("the update finishes once the membership load completes");
    result.unwrap();
    assert!(!cache_contains(&caches, &reservation_key).await);
    let budget_id = team_budget_id(&case).await;
    assert_eq!(
        membership_budget(&case, "user-new").await.as_deref(),
        Some(budget_id.as_str())
    );
    in_flight.abort();
    tasks.close();
    tasks.wait().await;
    case.close().await;
}

#[tokio::test]
async fn membership_backfill_lock_failure_rolls_back_after_release() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let mut lock_client = case.store.session().await.unwrap();
    let lock = lock_client.transaction().await.unwrap();
    lock.query_one(
        r#"SELECT "user_id" FROM "LiteLLM_TeamMembership" WHERE "team_id" = 'team-1' AND "user_id" = 'user-old' FOR UPDATE"#,
        &[],
    )
    .await
    .unwrap();
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.deadline_seconds = 0.05_f64;
    assert!(
        budgets
            .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
            .await
            .is_err()
    );
    lock.rollback().await.unwrap();
    assert_eq!(membership_budget(&case, "user-old").await, None);
    assert_eq!(membership_budget(&case, "user-new").await, None);
    case.close().await;
}

#[tokio::test]
async fn membership_backfill_inserts_only_missing_roster_members() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    case.execute(
        r#"
        CREATE FUNCTION check_new_member() RETURNS trigger AS $$
        BEGIN
            IF NEW.user_id <> 'user-new' THEN
                RAISE EXCEPTION 'membership already exists';
            END IF;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER check_new_member BEFORE INSERT ON "LiteLLM_TeamMembership"
        FOR EACH ROW EXECUTE FUNCTION check_new_member();
        "#,
    )
    .await;
    let caches = memory_caches();
    team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    assert_eq!(
        membership_budget(&case, "user-new").await.as_ref(),
        Some(&budget_id)
    );
    assert_eq!(
        membership_budget(&case, "user-old").await.as_ref(),
        Some(&budget_id)
    );
    case.close().await;
}
