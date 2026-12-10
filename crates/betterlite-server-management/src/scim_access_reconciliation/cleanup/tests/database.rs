use super::super::delete_rows_referencing_user;
use super::super::error::ScimCleanupError;
use super::super::postgres::PostgresScimUserReferences;
use crate::scim_access_reconciliation::tests::postgres_support::Harness;

const SEED: &str = r#"
INSERT INTO "LiteLLM_UserTable" ("user_id") VALUES ('test-user-a'), ('test-user-b');
INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "created_by", "updated_by") VALUES ('budget-1', 'seed', 'seed');
INSERT INTO "LiteLLM_OrganizationTable" ("organization_id", "organization_alias", "budget_id", "created_by", "updated_by") VALUES ('org-1', 'org-1', 'budget-1', 'test-user-b', 'test-user-b');
INSERT INTO "LiteLLM_InvitationLink" ("id", "user_id", "expires_at", "created_at", "created_by", "updated_at", "updated_by") VALUES ('inv-user', 'test-user-a', NOW(), NOW(), 'test-user-b', NOW(), 'test-user-b'), ('inv-created', 'test-user-b', NOW(), NOW(), 'test-user-a', NOW(), 'test-user-b'), ('inv-updated', 'test-user-b', NOW(), NOW(), 'test-user-b', NOW(), 'test-user-a'), ('inv-other', 'test-user-b', NOW(), NOW(), 'test-user-b', NOW(), 'test-user-b');
INSERT INTO "LiteLLM_OrganizationMembership" ("user_id", "organization_id") VALUES ('test-user-a', 'org-1'), ('test-user-b', 'org-1');
INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id") VALUES ('test-user-a', 'team-1'), ('test-user-b', 'team-1');
"#;
const COUNT_INVITATIONS: &str = r#"SELECT COUNT(*) FROM "LiteLLM_InvitationLink" WHERE "user_id" = $1 OR "created_by" = $1 OR "updated_by" = $1"#;
const COUNT_ORGANIZATION_MEMBERSHIPS: &str =
    r#"SELECT COUNT(*) FROM "LiteLLM_OrganizationMembership" WHERE "user_id" = $1"#;
const COUNT_TEAM_MEMBERSHIPS: &str =
    r#"SELECT COUNT(*) FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1"#;
const DELETE_USER: &str = r#"DELETE FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#;
const FAILURE_FUNCTION: &str =
    "CREATE OR REPLACE FUNCTION test_fail_membership_delete() RETURNS TRIGGER AS $$
BEGIN
    RAISE EXCEPTION 'injected failure at organization membership delete';
END;
$$ LANGUAGE plpgsql;";
const FAILURE_TRIGGER: &str = r#"CREATE TRIGGER test_fail_membership BEFORE DELETE ON "LiteLLM_OrganizationMembership" FOR EACH ROW EXECUTE FUNCTION test_fail_membership_delete()"#;

async fn count(harness: &Harness, sql: &str, user_id: &str) -> i64 {
    harness.one(sql, &[&user_id]).await
}

#[tokio::test]
async fn cleanup_clears_every_reference_and_lets_the_user_row_go() {
    let harness = Harness::open().await;
    harness.batch(SEED).await;
    let references = PostgresScimUserReferences {
        store: &harness.store,
    };
    delete_rows_referencing_user(&references, "test-user-a")
        .await
        .expect("the cleanup deletes");
    assert_eq!(count(&harness, COUNT_INVITATIONS, "test-user-a").await, 0);
    assert_eq!(
        count(&harness, COUNT_ORGANIZATION_MEMBERSHIPS, "test-user-a").await,
        0
    );
    assert_eq!(
        count(&harness, COUNT_TEAM_MEMBERSHIPS, "test-user-a").await,
        0
    );
    assert_eq!(count(&harness, COUNT_INVITATIONS, "test-user-b").await, 1);
    assert_eq!(
        count(&harness, COUNT_ORGANIZATION_MEMBERSHIPS, "test-user-b").await,
        1
    );
    assert_eq!(
        count(&harness, COUNT_TEAM_MEMBERSHIPS, "test-user-b").await,
        1
    );
    let user_id = "test-user-a";
    harness.exec(DELETE_USER, &[&user_id]).await;
    harness.close().await;
}

#[tokio::test]
async fn a_failed_organization_delete_keeps_the_invitations_deleted_and_the_rest_untouched() {
    let harness = Harness::open().await;
    harness.batch(SEED).await;
    harness.batch(FAILURE_FUNCTION).await;
    harness.batch(FAILURE_TRIGGER).await;
    let references = PostgresScimUserReferences {
        store: &harness.store,
    };
    let error = delete_rows_referencing_user(&references, "test-user-a")
        .await
        .expect_err("the membership delete fails");
    assert!(matches!(
        error,
        ScimCleanupError::OrganizationMemberships(_)
    ));
    assert_eq!(count(&harness, COUNT_INVITATIONS, "test-user-a").await, 0);
    assert_eq!(
        count(&harness, COUNT_ORGANIZATION_MEMBERSHIPS, "test-user-a").await,
        1
    );
    assert_eq!(
        count(&harness, COUNT_TEAM_MEMBERSHIPS, "test-user-a").await,
        1
    );
    harness.close().await;
}
