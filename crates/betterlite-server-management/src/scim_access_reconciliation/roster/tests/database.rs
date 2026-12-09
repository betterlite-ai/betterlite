use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;

use super::super::handle_group_membership_changes;
use super::members;
use crate::scim_access_reconciliation::membership::error::RosterWriteError;
use crate::scim_access_reconciliation::membership::ports::TeamMembershipWrite;
use crate::scim_access_reconciliation::membership::{RosterWrite, RosterWrites};
use crate::scim_access_reconciliation::tests::postgres_support::Harness;
use crate::team_member_delete::error::{MemberDeleteError, MemberDeleteRejection};
use crate::team_member_writes::error::MemberWriteError;

const INSERT_MEMBERSHIP: &str =
    r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id") VALUES ($1, $2)"#;
const DELETE_MEMBERSHIP: &str =
    r#"DELETE FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1 AND "team_id" = $2"#;
const SELECT_MEMBERS: &str = r#"SELECT COALESCE(array_agg("user_id" ORDER BY "user_id"), ARRAY[]::TEXT[]) FROM "LiteLLM_TeamMembership" WHERE "team_id" = $1"#;
const FAILURE_FUNCTION: &str = r#"CREATE OR REPLACE FUNCTION test_fail_membership_insert() RETURNS TRIGGER AS $$
BEGIN
    RAISE EXCEPTION 'injected failure at membership insert';
END;
$$ LANGUAGE plpgsql;"#;
const FAILURE_TRIGGER: &str = r#"CREATE TRIGGER test_fail_membership BEFORE INSERT ON "LiteLLM_TeamMembership" FOR EACH ROW WHEN (NEW."user_id" = 'test-user-fail') EXECUTE FUNCTION test_fail_membership_insert()"#;

struct PostgresMembershipWrites<'deps> {
    store: &'deps PostgresStore,
}

fn direction_error(write: &RosterWrite, error: DbError) -> RosterWriteError {
    match write {
        RosterWrite::Add { .. } => RosterWriteError::Add(MemberWriteError::Database(error)),
        RosterWrite::Remove { .. } => RosterWriteError::Remove(MemberDeleteError::Database(error)),
    }
}

#[async_trait]
impl TeamMembershipWrite for PostgresMembershipWrites<'_> {
    async fn write_member(
        &self,
        write: &RosterWrite,
        _auth: &UserAPIKeyAuth,
    ) -> Result<(), RosterWriteError> {
        let client = self
            .store
            .session()
            .await
            .map_err(|error| direction_error(write, error))?;
        match write {
            RosterWrite::Add { user_id, team_id } => {
                client
                    .execute(INSERT_MEMBERSHIP, &[user_id, team_id])
                    .await
                    .map_err(|error| {
                        RosterWriteError::Add(MemberWriteError::Database(backend(error)))
                    })?;
            }
            RosterWrite::Remove { user_id, team_id } => {
                let removed = client
                    .execute(DELETE_MEMBERSHIP, &[user_id, team_id])
                    .await
                    .map_err(|error| {
                        RosterWriteError::Remove(MemberDeleteError::Database(backend(error)))
                    })?;
                if removed == 0 {
                    return Err(RosterWriteError::Remove(MemberDeleteError::Rejection(
                        MemberDeleteRejection::UserNotInTeam,
                    )));
                }
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_group_add_keeps_the_successful_memberships() {
    let harness = Harness::open().await;
    harness.batch(FAILURE_FUNCTION).await;
    harness.batch(FAILURE_TRIGGER).await;
    let team_id = "test-team-a";
    let existing = "test-user-b";
    harness
        .exec(INSERT_MEMBERSHIP, &[&existing, &team_id])
        .await;
    let port = PostgresMembershipWrites {
        store: &harness.store,
    };
    let batch = RosterWrites { writes: &port };
    let error = handle_group_membership_changes(
        &batch,
        team_id,
        &members(&[existing]),
        &members(&["test-user-a", "test-user-fail"]),
    )
    .await
    .expect_err("the injected add fails");
    assert_eq!(error.attempted, 3);
    assert_eq!(error.failures.len(), 1);
    assert!(
        error.failures[0]
            .description
            .starts_with("add test-user-fail to test-team-a: ")
    );
    assert_eq!(error.status_code(), 500);
    let remaining: Vec<String> = harness.one(SELECT_MEMBERS, &[&team_id]).await;
    assert_eq!(remaining, vec![String::from("test-user-a")]);
    harness.close().await;
}
