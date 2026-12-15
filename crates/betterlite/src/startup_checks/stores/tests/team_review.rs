use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::auth_cache::keys::{CacheKey, NO_TEAM_MEMBERSHIP};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::keys::InvalidationKey;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, DeferredDelete, RedisMarker,
};
use betterlite_auth::auth_invalidation::registry::InflightLoad;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::user_roles::UserRole;
use betterlite_cache::backend::BackendError;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use rust_decimal::Decimal;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;

use crate::startup_checks::stores::tests::support::{
    Caches, Case, admin_token, cache_contains, memory_caches, query_i64,
};
use crate::startup_checks::stores::tests::team::{
    SEED_ORG_TEAM_SQL, SEED_TEAM_SQL, budget_text, membership_budget, metadata_text,
    refreshed_team, team_budget_id, team_budgets, team_metadata,
};
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater as _;

const SEED_LINKED_TEAM_SQL: &str = r#"
INSERT INTO "LiteLLM_ModelTable" ("id", "created_by", "updated_by") VALUES (7, 'seed', 'seed');
INSERT INTO "LiteLLM_ObjectPermissionTable" ("object_permission_id") VALUES ('op-1');
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration", "model_id", "object_permission_id")
VALUES ('team-1', 'Core Team', '{}'::jsonb, '[]'::jsonb, '30d', 7, 'op-1');
"#;

const SEED_RENAMING_TEAM_SQL: &str = r#"
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration")
VALUES ('team-1', 'Core Team', '{}'::jsonb, '[]'::jsonb, '30d');
CREATE FUNCTION rename_team_on_update() RETURNS trigger AS $$
BEGIN
    NEW."team_id" := 'renamed-team';
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER rename_team_on_update BEFORE UPDATE ON "LiteLLM_TeamTable"
FOR EACH ROW EXECUTE FUNCTION rename_team_on_update();
"#;

struct StalledOrgRoles;

#[async_trait]
impl OrgRoles for StalledOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        pending::<Result<bool, TeamAccessError>>().await
    }
}

struct StalledRefreshCache {
    inner: Arc<dyn AuthInvalidationCache>,
}

#[async_trait]
impl AuthInvalidationCache for StalledRefreshCache {
    fn redis_handle(&self, key: &str) -> Option<Arc<dyn RedisMarker>> {
        self.inner.redis_handle(key)
    }

    fn management_ttl(&self) -> f64 {
        self.inner.management_ttl()
    }

    async fn write_management(
        &self,
        _key: &str,
        _payload: &Json,
        _ttl: Option<f64>,
    ) -> Result<(), InvalidationError> {
        pending::<Result<(), InvalidationError>>().await
    }

    fn delete_sync(&self, key: &str) -> Result<(), InvalidationError> {
        self.inner.delete_sync(key)
    }

    async fn delete_async(&self, key: &str) -> Result<(), InvalidationError> {
        self.inner.delete_async(key).await
    }

    async fn delete_pre_call(&self, key: &str) -> Result<DeferredDelete, InvalidationError> {
        self.inner.delete_pre_call(key).await
    }

    fn delete_memory(&self, key: &str) -> Result<(), BackendError> {
        self.inner.delete_memory(key)
    }

    fn delete_redis(&self, key: &str) -> Result<(), RedisAdminError> {
        self.inner.delete_redis(key)
    }
}

fn stalled_refresh(caches: &Caches) -> Arc<AuthInvalidation> {
    let auth: Arc<dyn AuthInvalidationCache> = Arc::new(StalledRefreshCache {
        inner: Arc::clone(&caches.invalidation.auth),
    });
    let invalidation = &caches.invalidation;
    Arc::new(AuthInvalidation {
        auth,
        usage: invalidation.usage.clone(),
        spend: Arc::clone(&invalidation.spend),
        transport: Arc::clone(&invalidation.transport),
        clock: Arc::clone(&invalidation.clock),
        access_group_ttl: invalidation.access_group_ttl,
    })
}

fn proxy_admin_caller(user_id: Option<String>) -> TeamCaller {
    TeamCaller {
        user_id,
        user_role: Some(UserRole::ProxyAdmin),
        team_id: None,
        team_service_account: false,
    }
}

#[tokio::test]
async fn named_caller_is_recorded_as_budget_actor() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.caller = proxy_admin_caller(Some("operator-1".to_owned()));
    budgets
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    assert_eq!(
        budget_text(&case, &budget_id, "created_by")
            .await
            .as_deref(),
        Some("operator-1")
    );
    assert_eq!(
        budget_text(&case, &budget_id, "updated_by")
            .await
            .as_deref(),
        Some("operator-1")
    );
    budgets
        .update_member_budget("team-1", Some(Decimal::new(35, 0)), &admin_token())
        .await
        .unwrap();
    assert_eq!(
        budget_text(&case, &budget_id, "updated_by")
            .await
            .as_deref(),
        Some("operator-1")
    );
    case.close().await;
}

#[tokio::test]
async fn caller_without_user_id_is_recorded_as_proxy_admin() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.caller = proxy_admin_caller(None);
    budgets
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    assert_eq!(
        budget_text(&case, &budget_id, "created_by")
            .await
            .as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
    assert_eq!(
        budget_text(&case, &budget_id, "updated_by")
            .await
            .as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
    budgets.caller = proxy_admin_caller(Some(String::new()));
    budgets
        .update_member_budget("team-1", Some(Decimal::new(35, 0)), &admin_token())
        .await
        .unwrap();
    assert_eq!(
        budget_text(&case, &budget_id, "updated_by")
            .await
            .as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
    case.close().await;
}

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
        matches!(stored, Some(Json::Text(ref text)) if text.as_str() == NO_TEAM_MEMBERSHIP),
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
    let (result, _) = timeout(Duration::from_secs(3), joined)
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
async fn team_budget_deadline_bounds_the_org_role_lookup() {
    let case = Case::new().await;
    case.execute(SEED_ORG_TEAM_SQL).await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.access = Arc::new(TeamAccess {
        org_roles: Arc::new(StalledOrgRoles),
    });
    budgets.caller = TeamCaller {
        user_id: Some("org-admin".to_owned()),
        user_role: None,
        team_id: None,
        team_service_account: false,
    };
    budgets.deadline_seconds = 0.5_f64;
    let error = timeout(
        Duration::from_secs(2),
        budgets.update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token()),
    )
    .await
    .expect("the org role lookup stops at the deadline")
    .unwrap_err();
    assert_eq!(
        error.message,
        "team budget authorization did not finish within 0.5s"
    );
    assert_eq!(team_metadata(&case, TEAM_MEMBER_BUDGET_ID).await, None);
    case.close().await;
}

#[tokio::test]
async fn team_budget_deadline_bounds_the_cache_refresh() {
    let case = Case::new().await;
    case.execute(SEED_ORG_TEAM_SQL).await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.invalidation = stalled_refresh(&caches);
    budgets.deadline_seconds = 0.5_f64;
    let error = timeout(
        Duration::from_secs(2),
        budgets.update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token()),
    )
    .await
    .expect("the cache refresh stops at the deadline")
    .unwrap_err();
    assert_eq!(
        error.message,
        "team budget cache refresh did not finish within 0.5s"
    );
    assert_eq!(team_budget_id(&case).await, "team-Core-Team-budget-abc123");
    case.close().await;
}

#[tokio::test]
async fn team_budget_update_refreshes_cached_team_with_relations() {
    let case = Case::new().await;
    case.execute(SEED_LINKED_TEAM_SQL).await;
    let caches = memory_caches();
    let team_key = InvalidationKey::TeamId("team-1").render();
    let budgets = team_budgets(&case, &caches);
    budgets
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    let entry = refreshed_team(&caches, &team_key).await;
    assert_eq!(
        metadata_text(&entry, TEAM_MEMBER_BUDGET_ID),
        Some(budget_id.as_str())
    );
    let model = entry
        .team
        .fields
        .litellm_model_table
        .as_ref()
        .expect("the refreshed team keeps its model relation");
    assert_eq!(model.id, Some(7_i64));
    assert_eq!(model.created_by, "seed");
    let permission = entry
        .team
        .fields
        .object_permission
        .as_ref()
        .expect("the refreshed team keeps its object permission relation");
    assert_eq!(permission.object_permission_id, "op-1");
    case.close().await;
}

#[tokio::test]
async fn team_budget_update_missing_returned_team_is_an_error() {
    let case = Case::new().await;
    case.execute(SEED_RENAMING_TEAM_SQL).await;
    let caches = memory_caches();
    let team_key = InvalidationKey::TeamId("team-1").render();
    let error = team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap_err();
    assert_eq!(error.message, "Team doesn't exist. Got=None");
    assert!(!cache_contains(&caches, &team_key).await);
    let renamed_sql =
        r#"SELECT COUNT(*) FROM "LiteLLM_TeamTable" WHERE "team_id" = 'renamed-team'"#;
    assert_eq!(query_i64(&case.store, renamed_sql).await, 1_i64);
    case.close().await;
}
