use std::error::Error as _;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::keys::CacheKey;
use betterlite_auth::auth_invalidation::keys::InvalidationKey;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_member_budgets::error::{
    MembershipDatabaseError, TeamMemberBudgetError,
};
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::startup_checks::stores::team_budgets::DatabaseTeamBudgets;
use crate::startup_checks::stores::tests::support::{
    Caches, Case, FIXED_EPOCH_SECONDS, FixedClock, FixedIds, admin_token, cache_contains,
    fixed_now, memory_caches, query_bool, query_decimal, query_i64, query_text, seed_stale,
};
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater as _;

const TEAM_BUDGET_ID_SQL: &str = r#"SELECT "metadata"->>'team_member_budget_id' FROM "LiteLLM_TeamTable" WHERE "team_id" = 'team-1'"#;
const BUDGET_UPDATED_SQL: &str = r#"SELECT "updated_at" = '2030-01-01 00:00:00'::timestamp FROM "LiteLLM_BudgetTable" WHERE "budget_id" = 'team-budget-1'"#;
const COUNT_TEAM_BUDGETS_SQL: &str =
    r#"SELECT COUNT(*) FROM "LiteLLM_BudgetTable" WHERE "budget_id" LIKE 'team-%'"#;

pub(super) const SEED_TEAM_SQL: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "created_by", "updated_by")
VALUES ('custom-budget', 'seed', 'seed');
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration")
VALUES ('team-1', 'Core Team', '{"owner":"ops"}'::jsonb,
    '[{"user_id":"user-new","role":"user"},{"user_id":"user-old","role":"user"}]'::jsonb, '30d');
INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id", "spend", "budget_id")
VALUES ('user-old', 'team-1', 3.5, NULL), ('user-override', 'team-1', 1.0, 'custom-budget');
"#;

pub(super) const SEED_EXISTING_TEAM_BUDGET_SQL: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget", "budget_duration", "created_by", "updated_by", "updated_at")
VALUES ('team-budget-1', 25, '30d', 'seed', 'seed', '2000-01-01');
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration")
VALUES ('team-1', 'Core Team', '{"team_member_budget_id":"team-budget-1"}'::jsonb,
    '[{"user_id":"user-new","role":"user"}]'::jsonb, '30d');
INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id", "spend", "budget_id")
VALUES ('user-new', 'team-1', 1.5, 'team-budget-1');
"#;

pub(super) const SEED_ORG_TEAM_SQL: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "created_by", "updated_by")
VALUES ('org-budget', 'seed', 'seed');
INSERT INTO "LiteLLM_OrganizationTable" ("organization_id", "organization_alias", "budget_id", "created_by", "updated_by")
VALUES ('org-1', 'Org One', 'org-budget', 'seed', 'seed');
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "organization_id", "metadata", "members_with_roles", "budget_duration")
VALUES ('team-1', 'Core Team', 'org-1', '{}'::jsonb, '[]'::jsonb, '30d');
"#;

const SEED_BACKFILL_FAILURE_TEAM_SQL: &str = r#"
INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration")
VALUES ('team-1', 'Core Team', '{"owner":"ops"}'::jsonb,
    '[{"user_id":"user-missing","role":"user"}]'::jsonb, '30d');
CREATE FUNCTION reject_membership_insert() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'membership backfill rejected';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER reject_membership_insert BEFORE INSERT ON "LiteLLM_TeamMembership"
FOR EACH ROW EXECUTE FUNCTION reject_membership_insert();
"#;

struct FixedOrgRoles {
    is_admin: bool,
}

#[async_trait]
impl OrgRoles for FixedOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(self.is_admin)
    }
}

pub(super) fn team_access(org_admin: bool) -> Arc<TeamAccess> {
    Arc::new(TeamAccess {
        org_roles: Arc::new(FixedOrgRoles {
            is_admin: org_admin,
        }),
    })
}

fn admin_caller() -> TeamCaller {
    TeamCaller {
        user_id: Some("admin".to_owned()),
        user_role: Some(UserRole::ProxyAdmin),
        team_id: None,
        team_service_account: false,
    }
}

pub(super) fn team_budgets(case: &Case, caches: &Caches) -> DatabaseTeamBudgets {
    DatabaseTeamBudgets {
        database: case.handle(),
        reset: BudgetResetSettings::default(),
        zones: TimeZoneDatabase::from_env(),
        clock: Arc::new(FixedClock(fixed_now())),
        ids: Arc::new(FixedIds { hex: "abc123" }),
        access: team_access(false),
        caller: admin_caller(),
        expected_admin_token: admin_token(),
        invalidation: Arc::clone(&caches.invalidation),
        inflight: Arc::clone(&caches.inflight),
        deadline_seconds: 5.0_f64,
    }
}

pub(super) async fn membership_budget(case: &Case, user_id: &str) -> Option<String> {
    let sql = format!(
        r#"SELECT "budget_id" FROM "LiteLLM_TeamMembership" WHERE "team_id" = 'team-1' AND "user_id" = '{user_id}'"#
    );
    query_text(&case.store, &sql).await
}

pub(super) async fn team_metadata(case: &Case, key: &str) -> Option<String> {
    let sql = format!(
        r#"SELECT "metadata"->>'{key}' FROM "LiteLLM_TeamTable" WHERE "team_id" = 'team-1'"#
    );
    query_text(&case.store, &sql).await
}

pub(super) async fn team_budget_id(case: &Case) -> String {
    query_text(&case.store, TEAM_BUDGET_ID_SQL).await.unwrap()
}

pub(super) async fn budget_decimal(case: &Case, budget_id: &str, column: &str) -> Option<Decimal> {
    let sql = format!(
        r#"SELECT "{column}"::text FROM "LiteLLM_BudgetTable" WHERE "budget_id" = '{budget_id}'"#
    );
    query_decimal(&case.store, &sql).await
}

pub(super) async fn budget_text(case: &Case, budget_id: &str, column: &str) -> Option<String> {
    let sql = format!(
        r#"SELECT "{column}" FROM "LiteLLM_BudgetTable" WHERE "budget_id" = '{budget_id}'"#
    );
    query_text(&case.store, &sql).await
}

async fn budget_reset_is_set(case: &Case, budget_id: &str) -> bool {
    let sql = format!(
        r#"SELECT "budget_reset_at" IS NOT NULL FROM "LiteLLM_BudgetTable" WHERE "budget_id" = '{budget_id}'"#
    );
    query_bool(&case.store, &sql).await
}

async fn assert_team_budget_row(case: &Case, budget_id: &str, amount: Decimal) {
    assert_eq!(
        budget_decimal(case, budget_id, "max_budget").await,
        Some(amount)
    );
    assert_eq!(
        budget_text(case, budget_id, "budget_duration")
            .await
            .as_deref(),
        Some("30d")
    );
    assert!(budget_reset_is_set(case, budget_id).await);
    assert_eq!(
        budget_text(case, budget_id, "created_by").await.as_deref(),
        Some("admin")
    );
}

pub(super) async fn refreshed_team(caches: &Caches, key: &str) -> LiteLLMTeamTableCachedObj {
    caches
        .cache
        .async_get_typed::<LiteLLMTeamTableCachedObj>(key, true)
        .await
        .unwrap()
        .expect("the refreshed team is cached")
}

pub(super) fn metadata_text<'meta>(
    team: &'meta LiteLLMTeamTableCachedObj,
    key: &str,
) -> Option<&'meta str> {
    let value = team.team.fields.base.metadata.as_ref()?.get(key)?;
    match value {
        JsonData::String(text) => Some(text.as_str()),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => None,
    }
}

#[tokio::test]
async fn default_team_budget_reaches_membership_row() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let caches = memory_caches();
    team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    assert_eq!(budget_id, "team-Core-Team-budget-abc123");
    assert_eq!(team_metadata(&case, "owner").await.as_deref(), Some("ops"));
    assert_eq!(
        membership_budget(&case, "user-new").await.as_deref(),
        Some(budget_id.as_str())
    );
    assert_eq!(
        membership_budget(&case, "user-old").await.as_deref(),
        Some(budget_id.as_str())
    );
    assert_eq!(
        membership_budget(&case, "user-override").await.as_deref(),
        Some("custom-budget")
    );
    let spend_sql =
        r#"SELECT "spend"::text FROM "LiteLLM_TeamMembership" WHERE "user_id" = 'user-old'"#;
    assert_eq!(
        query_decimal(&case.store, spend_sql).await,
        Some(Decimal::new(35, 1))
    );
    assert_team_budget_row(&case, &budget_id, Decimal::new(25, 0)).await;
    case.close().await;
}

#[tokio::test]
async fn default_team_budget_updates_the_existing_budget_row() {
    let case = Case::new().await;
    case.execute(SEED_EXISTING_TEAM_BUDGET_SQL).await;
    let caches = memory_caches();
    team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(40, 0)), &admin_token())
        .await
        .unwrap();
    assert_eq!(team_budget_id(&case).await, "team-budget-1");
    assert_eq!(
        budget_decimal(&case, "team-budget-1", "max_budget").await,
        Some(Decimal::new(40, 0))
    );
    assert_eq!(
        budget_text(&case, "team-budget-1", "updated_by")
            .await
            .as_deref(),
        Some("admin")
    );
    assert_eq!(query_i64(&case.store, COUNT_TEAM_BUDGETS_SQL).await, 1_i64);
    assert_eq!(
        membership_budget(&case, "user-new").await.as_deref(),
        Some("team-budget-1")
    );
    assert!(query_bool(&case.store, BUDGET_UPDATED_SQL).await);
    case.close().await;
}

#[tokio::test]
async fn default_team_budget_none_clears_the_budget_maximum() {
    let case = Case::new().await;
    case.execute(SEED_EXISTING_TEAM_BUDGET_SQL).await;
    let caches = memory_caches();
    team_budgets(&case, &caches)
        .update_member_budget("team-1", None, &admin_token())
        .await
        .unwrap();
    assert_eq!(
        budget_decimal(&case, "team-budget-1", "max_budget").await,
        None
    );
    assert_eq!(team_budget_id(&case).await, "team-budget-1");
    assert_eq!(
        membership_budget(&case, "user-new").await.as_deref(),
        Some("team-budget-1")
    );
    assert!(query_bool(&case.store, BUDGET_UPDATED_SQL).await);
    case.close().await;
}

#[tokio::test]
async fn default_team_budget_for_an_unknown_team_is_an_error() {
    let case = Case::new().await;
    let caches = memory_caches();
    let error = team_budgets(&case, &caches)
        .update_member_budget("missing-team", Some(Decimal::new(10, 0)), &admin_token())
        .await
        .unwrap_err();
    assert_eq!(error.message, "Team not found, passed team_id=missing-team");
    case.close().await;
}

#[tokio::test]
async fn unauthorized_admin_token_cannot_change_a_budget() {
    let case = Case::new().await;
    case.execute(SEED_EXISTING_TEAM_BUDGET_SQL).await;
    let caches = memory_caches();
    let wrong_token = SecretString::from("wrong-token".to_owned());
    let error = team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(40, 0)), &wrong_token)
        .await
        .unwrap_err();
    assert_eq!(error.message, "You do not have access to this team");
    assert_eq!(team_budget_id(&case).await, "team-budget-1");
    assert_eq!(
        budget_decimal(&case, "team-budget-1", "max_budget").await,
        Some(Decimal::new(25, 0))
    );
    case.close().await;
}

#[tokio::test]
async fn non_admin_caller_cannot_change_a_budget() {
    let case = Case::new().await;
    case.execute(SEED_EXISTING_TEAM_BUDGET_SQL).await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.caller = TeamCaller {
        user_id: Some("outsider".to_owned()),
        user_role: None,
        team_id: None,
        team_service_account: false,
    };
    let error = budgets
        .update_member_budget("team-1", Some(Decimal::new(40, 0)), &admin_token())
        .await
        .unwrap_err();
    assert_eq!(error.message, "You do not have access to this team");
    let missing_error = budgets
        .update_member_budget("missing-team", Some(Decimal::new(40, 0)), &admin_token())
        .await
        .unwrap_err();
    assert_eq!(missing_error.message, "You do not have access to this team");
    assert_eq!(
        budget_decimal(&case, "team-budget-1", "max_budget").await,
        Some(Decimal::new(25, 0))
    );
    case.close().await;
}

#[tokio::test]
async fn team_admin_cannot_change_a_budget() {
    let case = Case::new().await;
    case.execute(SEED_EXISTING_TEAM_BUDGET_SQL).await;
    case.execute(
        r#"UPDATE "LiteLLM_TeamTable" SET "members_with_roles" = '[{"user_id":"team-admin","role":"admin"}]'::jsonb WHERE "team_id" = 'team-1'"#,
    )
    .await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.caller = TeamCaller {
        user_id: Some("team-admin".to_owned()),
        user_role: None,
        team_id: None,
        team_service_account: false,
    };
    let error = budgets
        .update_member_budget("team-1", Some(Decimal::new(40, 0)), &admin_token())
        .await
        .unwrap_err();
    assert_eq!(error.message, "You do not have access to this team");
    assert_eq!(
        budget_decimal(&case, "team-budget-1", "max_budget").await,
        Some(Decimal::new(25, 0))
    );
    case.close().await;
}

#[tokio::test]
async fn org_admin_can_change_a_budget() {
    let case = Case::new().await;
    case.execute(SEED_ORG_TEAM_SQL).await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.access = team_access(true);
    budgets.caller = TeamCaller {
        user_id: Some("org-admin".to_owned()),
        user_role: None,
        team_id: None,
        team_service_account: false,
    };
    budgets
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    assert_eq!(budget_id, "team-Core-Team-budget-abc123");
    assert_eq!(
        budget_decimal(&case, &budget_id, "max_budget").await,
        Some(Decimal::new(25, 0))
    );
    assert_eq!(
        budget_text(&case, &budget_id, "created_by")
            .await
            .as_deref(),
        Some("org-admin")
    );
    assert_eq!(
        budget_text(&case, &budget_id, "updated_by")
            .await
            .as_deref(),
        Some("org-admin")
    );
    case.close().await;
}

#[tokio::test]
async fn failed_membership_backfill_leaves_team_metadata_intact() {
    let case = Case::new().await;
    case.execute(SEED_BACKFILL_FAILURE_TEAM_SQL).await;
    let caches = memory_caches();
    let error = team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(40, 0)), &admin_token())
        .await
        .unwrap_err();
    // tokio-postgres prints a database error as its kind only; the typed adapter is retained as the cause
    assert_eq!(error.message, "db error");
    let source = error
        .source()
        .expect("the backfill failure is retained as the source");
    let Some(TeamMemberBudgetError::Database(MembershipDatabaseError::Query(driver))) =
        source.downcast_ref::<TeamMemberBudgetError>()
    else {
        panic!("membership failure lost its database cause");
    };
    assert_eq!(
        driver.as_db_error().unwrap().message(),
        "membership backfill rejected"
    );
    assert_eq!(team_metadata(&case, TEAM_MEMBER_BUDGET_ID).await, None);
    assert_eq!(team_metadata(&case, "owner").await.as_deref(), Some("ops"));
    assert_eq!(membership_budget(&case, "user-missing").await, None);
    case.close().await;
}

#[tokio::test]
async fn team_budget_update_evicts_cached_membership_entries() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let caches = memory_caches();
    let membership_key = CacheKey::TeamMembershipAuth {
        team_id: "team-1",
        user_id: "user-new",
    }
    .render();
    let reservation_key = CacheKey::TeamMembershipReservation {
        user_id: "user-new",
        team_id: "team-1",
    }
    .render();
    seed_stale(&caches, &membership_key).await;
    seed_stale(&caches, &reservation_key).await;
    assert!(cache_contains(&caches, &membership_key).await);
    assert!(cache_contains(&caches, &reservation_key).await);
    team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    assert!(!cache_contains(&caches, &membership_key).await);
    assert!(!cache_contains(&caches, &reservation_key).await);
    case.close().await;
}

#[tokio::test]
async fn team_budget_update_refreshes_cached_team_and_drops_alias() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let caches = memory_caches();
    let team_key = InvalidationKey::TeamId("team-1").render();
    let alias_key = InvalidationKey::TeamAlias("Core Team").render();
    seed_stale(&caches, &team_key).await;
    seed_stale(&caches, &alias_key).await;
    team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    let entry = refreshed_team(&caches, &team_key).await;
    assert_eq!(
        metadata_text(&entry, TEAM_MEMBER_BUDGET_ID),
        Some(budget_id.as_str())
    );
    let refreshed = entry.last_refreshed_at.unwrap();
    assert!((refreshed - FIXED_EPOCH_SECONDS).abs() < 1.0_f64);
    assert!(!cache_contains(&caches, &alias_key).await);
    case.close().await;
}

#[tokio::test]
async fn team_budget_deadline_bounds_an_exhausted_pool() {
    let case = Case::new().await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.deadline_seconds = 0.05_f64;
    let held = {
        let pool = case.store.pool.as_ref().unwrap();
        let first = pool.get().await.unwrap();
        let second = pool.get().await.unwrap();
        (first, second)
    };
    let error = budgets
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .contains("team budget find team did not finish within 0.05s"),
        "{}",
        error.message
    );
    drop(held);
    case.close().await;
}

#[tokio::test]
async fn default_team_budget_without_team_duration_leaves_reset_unset() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    case.execute(
        r#"UPDATE "LiteLLM_TeamTable" SET "budget_duration" = NULL WHERE "team_id" = 'team-1'"#,
    )
    .await;
    let caches = memory_caches();
    team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let budget_id = team_budget_id(&case).await;
    assert_eq!(
        budget_decimal(&case, &budget_id, "max_budget").await,
        Some(Decimal::new(25, 0))
    );
    assert_eq!(
        budget_text(&case, &budget_id, "budget_duration").await,
        None
    );
    assert!(!budget_reset_is_set(&case, &budget_id).await);
    assert_eq!(
        budget_text(&case, &budget_id, "created_by")
            .await
            .as_deref(),
        Some("admin")
    );
    assert_eq!(
        budget_text(&case, &budget_id, "updated_by")
            .await
            .as_deref(),
        Some("admin")
    );
    case.close().await;
}

#[tokio::test]
async fn team_budget_rejects_negative_amount_on_create() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let caches = memory_caches();
    let error = team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(-5, 0)), &admin_token())
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "team_member_budget must be a non-negative finite number. Received: -5"
    );
    assert_eq!(query_i64(&case.store, COUNT_TEAM_BUDGETS_SQL).await, 0_i64);
    assert_eq!(team_metadata(&case, TEAM_MEMBER_BUDGET_ID).await, None);
    case.close().await;
}

#[tokio::test]
async fn team_budget_rejects_negative_amount_on_update() {
    let case = Case::new().await;
    case.execute(SEED_EXISTING_TEAM_BUDGET_SQL).await;
    let caches = memory_caches();
    let error = team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(-1, 0)), &admin_token())
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "team_member_budget must be a non-negative finite number. Received: -1"
    );
    assert_eq!(
        budget_decimal(&case, "team-budget-1", "max_budget").await,
        Some(Decimal::new(25, 0))
    );
    assert_eq!(team_budget_id(&case).await, "team-budget-1");
    case.close().await;
}

#[tokio::test]
async fn team_budget_rejects_invalid_duration() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    case.execute(
        r#"UPDATE "LiteLLM_TeamTable" SET "budget_duration" = 'bogus' WHERE "team_id" = 'team-1'"#,
    )
    .await;
    let caches = memory_caches();
    let error = team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "invalid budget_duration: use a format like '1h', '24h', '7d', or '30d'"
    );
    assert_eq!(query_i64(&case.store, COUNT_TEAM_BUDGETS_SQL).await, 0_i64);
    assert_eq!(team_metadata(&case, TEAM_MEMBER_BUDGET_ID).await, None);
    case.close().await;
}

#[tokio::test]
async fn team_budget_update_missing_row_is_an_error() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration")
        VALUES ('team-1', 'Core Team', '{"team_member_budget_id":"gone-budget"}'::jsonb, '[]'::jsonb, '30d')"#,
    )
    .await;
    let caches = memory_caches();
    let error = team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap_err();
    assert_eq!(error.message, "the matched budget row is missing");
    assert_eq!(team_budget_id(&case).await, "gone-budget");
    assert_eq!(query_i64(&case.store, COUNT_TEAM_BUDGETS_SQL).await, 0_i64);
    case.close().await;
}

#[tokio::test]
async fn empty_member_budget_id_updates_row_without_backfill() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget", "created_by", "updated_by")
        VALUES ('', 10, 'seed', 'seed');
        INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration")
        VALUES ('team-1', 'Core Team', '{"team_member_budget_id":""}'::jsonb, '[{"user_id":"user-new","role":"user"}]'::jsonb, '30d')"#,
    )
    .await;
    let caches = memory_caches();
    team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(15, 0)), &admin_token())
        .await
        .unwrap();
    assert_eq!(
        budget_decimal(&case, "", "max_budget").await,
        Some(Decimal::new(15, 0))
    );
    assert_eq!(membership_budget(&case, "user-new").await, None);
    assert_eq!(team_budget_id(&case).await, "");
    case.close().await;
}

#[tokio::test]
async fn empty_member_budget_id_clears_without_backfill() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget", "created_by", "updated_by")
        VALUES ('', 10, 'seed', 'seed');
        INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration")
        VALUES ('team-1', 'Core Team', '{"team_member_budget_id":""}'::jsonb, '[{"user_id":"user-new","role":"user"}]'::jsonb, '30d')"#,
    )
    .await;
    let caches = memory_caches();
    team_budgets(&case, &caches)
        .update_member_budget("team-1", None, &admin_token())
        .await
        .unwrap();
    assert_eq!(budget_decimal(&case, "", "max_budget").await, None);
    assert_eq!(membership_budget(&case, "user-new").await, None);
    case.close().await;
}

#[tokio::test]
async fn clearing_a_limit_never_links_unbudgeted_members() {
    let case = Case::new().await;
    case.execute(SEED_EXISTING_TEAM_BUDGET_SQL).await;
    case.execute(
        r#"
        UPDATE "LiteLLM_BudgetTable" SET "rpm_limit" = 8 WHERE "budget_id" = 'team-budget-1';
        UPDATE "LiteLLM_TeamTable" SET "members_with_roles" =
            '[{"user_id":"missing","role":"user"},{"user_id":"unlinked","role":"user"}]'::jsonb
            WHERE "team_id" = 'team-1';
        INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id") VALUES ('unlinked', 'team-1');
    "#,
    )
    .await;
    let caches = memory_caches();
    team_budgets(&case, &caches)
        .update_member_budget("team-1", None, &admin_token())
        .await
        .unwrap();
    let absent = r#"SELECT COUNT(*) FROM "LiteLLM_TeamMembership" WHERE "user_id" = 'missing'"#;
    assert_eq!(query_i64(&case.store, absent).await, 0_i64);
    assert_eq!(membership_budget(&case, "unlinked").await, None);
    assert_eq!(
        budget_decimal(&case, "team-budget-1", "max_budget").await,
        None
    );
    assert_eq!(
        budget_decimal(&case, "team-budget-1", "rpm_limit").await,
        Some(Decimal::new(8, 0))
    );
    case.close().await;
}
