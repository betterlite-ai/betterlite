use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, DeferredDelete, RedisMarker,
};
use betterlite_cache::backend::BackendError;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use rust_decimal::Decimal;
use tokio::time::timeout;

use crate::startup_checks::stores::tests::support::{Caches, Case, admin_token, memory_caches};
use crate::startup_checks::stores::tests::team::{
    SEED_ORG_TEAM_SQL, team_budget_id, team_budgets, team_metadata,
};
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater as _;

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
