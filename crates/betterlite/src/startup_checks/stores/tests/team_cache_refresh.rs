use crate::startup_checks::stores::tests::support::{
    Case, admin_token, cache_contains, memory_caches, query_i64, seed_stale,
};
use crate::startup_checks::stores::tests::team::{
    SEED_TEAM_SQL, budget_text, metadata_text, refreshed_team, team_budget_id, team_budgets,
};
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater as _;
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::auth_invalidation::keys::InvalidationKey;
use betterlite_models::decisions::Json;
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use rust_decimal::Decimal;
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
async fn clearing_member_budget_refreshes_stale_related_team() {
    let case = Case::new().await;
    case.execute(
        r#"
        INSERT INTO "LiteLLM_ModelTable" ("id", "created_by", "updated_by") VALUES (7, 'seed', 'seed');
        INSERT INTO "LiteLLM_ObjectPermissionTable" ("object_permission_id") VALUES ('op-1');
        INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "max_budget", "created_by", "updated_by") VALUES ('team-budget-1', 25, 'seed', 'seed');
        INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "metadata", "members_with_roles", "budget_duration", "model_id", "object_permission_id")
        VALUES ('team-1', 'Core Team', '{"team_member_budget_id":"team-budget-1"}'::jsonb, '[]'::jsonb, '30d', 7, 'op-1');
        "#,
    )
    .await;
    let caches = memory_caches();
    let team_key = InvalidationKey::TeamId("team-1").render();
    seed_stale(&caches, &team_key).await;
    team_budgets(&case, &caches)
        .update_member_budget("team-1", None, &admin_token())
        .await
        .unwrap();
    assert_eq!(
        budget_text(&case, "team-budget-1", "max_budget").await,
        None
    );
    let refreshed = refreshed_team(&caches, &team_key).await;
    assert_eq!(
        metadata_text(&refreshed, TEAM_MEMBER_BUDGET_ID),
        Some("team-budget-1")
    );
    assert_eq!(
        refreshed
            .team
            .fields
            .litellm_model_table
            .as_ref()
            .unwrap()
            .id,
        Some(7_i64)
    );
    assert_eq!(
        refreshed
            .team
            .fields
            .object_permission
            .as_ref()
            .unwrap()
            .object_permission_id,
        "op-1"
    );
    case.close().await;
}

#[tokio::test]
async fn team_budget_update_reconciles_access_group_mirror_before_refresh() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    case.execute(
        r#"
        UPDATE "LiteLLM_TeamTable" SET "access_group_ids" = ARRAY[]::TEXT[] WHERE "team_id" = 'team-1';
        INSERT INTO "LiteLLM_AccessGroupTable" ("access_group_id", "assigned_key_ids", "assigned_team_ids")
        VALUES ('group-1', ARRAY[]::TEXT[], ARRAY['team-1']::TEXT[]);
        "#,
    )
    .await;
    let caches = memory_caches();
    let group_key = InvalidationKey::AccessGroupId("group-1").render();
    caches
        .cache
        .async_set(
            Some(&group_key),
            &Json::Text("stale".to_owned()),
            WriteOptions::default(),
        )
        .await
        .unwrap();
    team_budgets(&case, &caches)
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    let client = case.store.session().await.unwrap();
    let teams: Vec<String> = client
        .query_one(
            r#"SELECT "assigned_team_ids" FROM "LiteLLM_AccessGroupTable" WHERE "access_group_id" = 'group-1'"#,
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(teams.is_empty());
    assert!(!cache_contains(&caches, &group_key).await);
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
