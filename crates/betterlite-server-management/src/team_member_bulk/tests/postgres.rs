#![allow(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "each name states one LiteLLM behavior and asserts it end to end"
)]

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::team_state::AvailableTeams;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};

use super::support::{
    FakeLookup, OrgAdmins, access, admin_viewer, plain_user, proxy_admin, strings, team,
    team_admin_member,
};
use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::team_member_bulk::bulk_add::BulkTeamMemberAdd;
use crate::team_member_bulk::bulk_permissions::BulkTeamMemberPermissions;
use crate::team_member_bulk::permissions::TeamMemberPermissions;
use crate::team_member_bulk::ports::{AddedMembers, BulkMemberAdd, UserIdentity};
use crate::team_member_bulk::postgres::PostgresTeamPermissions;
use crate::team_member_writes::error::MemberWriteError;
use crate::team_request_contracts::bulk_add::BulkTeamMemberAddRequest;
use crate::team_request_contracts::permissions::{
    BulkPermissionUpdateRequest, PermissionUpdateRequest,
};

const TEAM_COLUMNS: &str = r#"ALTER TABLE "LiteLLM_TeamTable"
    ADD COLUMN IF NOT EXISTS "team_member_permissions" TEXT[] DEFAULT ARRAY[]::TEXT[]"#;

const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles") VALUES ($1, $2::text::jsonb)"#;
const INSERT_MEMBERSHIP: &str =
    r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id") VALUES ($1, $2)"#;
const SELECT_MEMBERSHIP: &str = r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_TeamMembership" WHERE "team_id" = $1 AND "user_id" = $2)"#;
const SELECT_PERMISSIONS: &str =
    r#"SELECT "team_member_permissions" FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const COUNT_AUDIT: &str = r#"SELECT COUNT(*) FROM "LiteLLM_AuditLog""#;
const SEED_MANY_TEAMS: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles")
    SELECT 'team-' || lpad(i::text, 4, '0'), '[]'::jsonb FROM generate_series(0, 500) AS i"#;
const FAIL_TEAM_0500: &str = r#"CREATE OR REPLACE FUNCTION b810_fail_team_0500() RETURNS TRIGGER AS $$
BEGIN
    IF NEW."team_id" = 'team-0500' THEN
        RAISE EXCEPTION 'injected page failure';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER b810_fail_team_0500 BEFORE UPDATE ON "LiteLLM_TeamTable" FOR EACH ROW EXECUTE FUNCTION b810_fail_team_0500();"#;

const ROSTER_BOSS: &str = r#"[{"user_id":"boss","role":"admin"}]"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
    store: Arc<PostgresStore>,
}

impl Harness {
    async fn open() -> Self {
        let url = Environment::parse_from(["team-member-bulk-tests"])
            .url
            .map(SecretString::from);
        let mut task = PostgresFixture::provision_with_statements(
            url.as_ref(),
            vec![BASELINE.to_owned(), TEAM_COLUMNS.to_owned()],
        );
        let fixture = task.resolve().await.unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls)).build().unwrap();
        let store = Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        });
        Self {
            fixture,
            pool,
            store,
        }
    }

    async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }

    async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.unwrap();
        client.execute(sql, params).await.unwrap();
    }

    async fn batch(&self, sql: &str) {
        let client = self.pool.get().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    async fn flag(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> bool {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, params).await.unwrap().get(0)
    }

    async fn permissions(&self, team_id: &str) -> Option<Vec<String>> {
        let client = self.pool.get().await.unwrap();
        client
            .query_one(SELECT_PERMISSIONS, &[&team_id])
            .await
            .unwrap()
            .get(0)
    }

    async fn audit_rows(&self) -> i64 {
        let client = self.pool.get().await.unwrap();
        client.query_one(COUNT_AUDIT, &[]).await.unwrap().get(0)
    }

    async fn seed_team(&self, team_id: &str, roster: &str) {
        self.exec(INSERT_TEAM, &[&team_id, &roster]).await;
    }

    async fn seed_many_teams(&self) {
        self.batch(SEED_MANY_TEAMS).await;
    }

    async fn fail_team_0500(&self) {
        self.batch(FAIL_TEAM_0500).await;
    }
}

// Writes the membership rows a real team_member_add persists, then fails after them.
struct WritingFailure {
    pool: Pool,
}

#[async_trait]
impl BulkMemberAdd for WritingFailure {
    async fn all_users(&self) -> Result<Vec<UserIdentity>, MemberWriteError> {
        Ok(Vec::new())
    }

    async fn add(
        &self,
        request: &TeamMemberAddRequest,
        _auth: &UserAPIKeyAuth,
    ) -> Result<AddedMembers, MemberWriteError> {
        let client = self.pool.get().await.unwrap();
        let members = match &request.member {
            OneOrMany::Many(entries) => entries.clone(),
            OneOrMany::One(entry) => vec![entry.clone()],
        };
        for member in &members {
            let user_id = member.base.user_id.clone().unwrap();
            client
                .execute(INSERT_MEMBERSHIP, &[&user_id, &request.team_id])
                .await
                .unwrap();
        }
        Err(MemberWriteError::Detail {
            status: 500_u16,
            message: String::from("injected delegate failure"),
        })
    }
}

pub(super) async fn bulk_failure_preserves_writes() {
    let harness = Harness::open().await;
    harness.seed_team("t1", "[]").await;
    let delegate = WritingFailure {
        pool: harness.pool.clone(),
    };
    let service = BulkTeamMemberAdd {
        member_add: Some(&delegate),
    };
    let request: BulkTeamMemberAddRequest = serde_json::from_str(
        r#"{"team_id":"t1","members":[{"user_id":"u1","role":"user"},{"user_id":"u2","role":"user"}]}"#,
    )
    .unwrap();
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.total_requested, 2);
    assert_eq!(response.successful_additions, 0);
    assert_eq!(response.failed_additions, 2);
    assert!(response.updated_team.is_none());
    assert_eq!(
        response
            .results
            .iter()
            .map(|result| result.user_id.clone().unwrap())
            .collect::<Vec<String>>(),
        strings(&["u1", "u2"])
    );
    assert!(
        response
            .results
            .iter()
            .all(|result| result.error.as_deref() == Some("injected delegate failure"))
    );
    assert!(harness.flag(SELECT_MEMBERSHIP, &[&"t1", &"u1"]).await);
    assert!(harness.flag(SELECT_MEMBERSHIP, &[&"t1", &"u2"]).await);
    harness.close().await;
}

pub(super) async fn write_scope_and_exact_list() {
    let harness = Harness::open().await;
    harness.seed_team("t1", ROSTER_BOSS).await;
    let lookup = FakeLookup::new(team("t1", &[team_admin_member("boss")], None, None));
    let tables = PostgresTeamPermissions {
        store: Arc::clone(&harness.store),
    };
    let access = access(OrgAdmins::with_admin("org-admin", "org-1"));
    let absent = AvailableTeams::Absent;
    let service = TeamMemberPermissions {
        lookup: Some(&lookup),
        tables: Some(&tables),
        access: Some(&access),
        available_teams: &absent,
    };
    let exact: PermissionUpdateRequest = serde_json::from_str(
        r#"{"team_id":"t1","team_member_permissions":["/key/health","/key/generate","/key/health"]}"#,
    )
    .unwrap();

    let error = service.update(&exact, &admin_viewer()).await.unwrap_err();
    assert_eq!(error.status(), 403);
    assert_eq!(harness.permissions("t1").await, Some(Vec::new()));

    let team_scoped: PermissionUpdateRequest =
        serde_json::from_str(r#"{"team_id":"t1","team_member_permissions":["/key/generate"]}"#)
            .unwrap();
    let returned = service
        .update(&team_scoped, &plain_user("boss"))
        .await
        .unwrap();
    // The seeded column set leaves admins, members and models NULL; Prisma reads them as empty lists.
    assert_eq!(returned.fields.base.admins, strings(&[]));
    assert_eq!(returned.fields.base.members, strings(&[]));
    assert_eq!(returned.fields.base.models, strings(&[]));
    assert_eq!(
        returned.fields.base.team_member_permissions,
        Some(strings(&["/key/generate"]))
    );
    assert_eq!(
        harness.permissions("t1").await,
        Some(strings(&["/key/generate"]))
    );

    let exact_returned = service.update(&exact, &proxy_admin()).await.unwrap();
    assert_eq!(
        exact_returned.fields.base.team_member_permissions,
        Some(strings(&["/key/health", "/key/generate", "/key/health"]))
    );
    assert_eq!(
        harness.permissions("t1").await,
        Some(strings(&["/key/health", "/key/generate", "/key/health"]))
    );
    assert_eq!(harness.audit_rows().await, 0_i64);
    harness.close().await;
}

pub(super) async fn specific_teams_append() {
    let harness = Harness::open().await;
    harness.seed_team("team-a", "[]").await;
    harness.seed_team("team-b", "[]").await;
    harness
        .exec(
            r#"UPDATE "LiteLLM_TeamTable" SET "team_member_permissions" = ARRAY['/key/health']::TEXT[] WHERE "team_id" = 'team-b'"#,
            &[],
        )
        .await;
    let tables = PostgresTeamPermissions {
        store: Arc::clone(&harness.store),
    };
    let service = BulkTeamMemberPermissions {
        tables: Some(&tables),
    };
    let request: BulkPermissionUpdateRequest =
        serde_json::from_str(r#"{"permissions":["/key/generate"],"team_ids":["team-b","team-a"]}"#)
            .unwrap();
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.message, "Team permissions updated successfully");
    assert_eq!(response.teams_updated, 2);
    assert_eq!(
        response.permissions_appended,
        Some(strings(&["/key/generate"]))
    );
    assert_eq!(
        harness.permissions("team-a").await,
        Some(strings(&["/key/generate"]))
    );
    assert_eq!(
        harness.permissions("team-b").await,
        Some(strings(&["/key/generate", "/key/health"]))
    );
    harness.close().await;
}

pub(super) async fn later_page_failure_preserves_batch() {
    let harness = Harness::open().await;
    harness.seed_many_teams().await;
    harness.fail_team_0500().await;
    let tables = PostgresTeamPermissions {
        store: Arc::clone(&harness.store),
    };
    let service = BulkTeamMemberPermissions {
        tables: Some(&tables),
    };
    let request: BulkPermissionUpdateRequest =
        serde_json::from_str(r#"{"permissions":["/key/generate"],"apply_to_all_teams":true}"#)
            .unwrap();
    let error = service.run(&request, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 500);
    assert_eq!(
        harness.permissions("team-0000").await,
        Some(strings(&["/key/generate"]))
    );
    assert_eq!(
        harness.permissions("team-0499").await,
        Some(strings(&["/key/generate"]))
    );
    assert_eq!(harness.permissions("team-0500").await, Some(Vec::new()));
    harness.close().await;
}
