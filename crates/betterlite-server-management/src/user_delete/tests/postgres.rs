use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditTaskSpawner, TrackerSpawner,
};
use betterlite_server_base::audit_events::sink::AuditEventSink;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};
use tokio_util::task::TaskTracker;

use super::support::audit::{FixedClock, NoCallbacks, StaticAuditSettings};
use super::support::fakes::{FakeJwt, Log, RecordingAudit, RecordingInvalidation, key_event_audit};
use super::support::rows::auth;
use crate::audit::repository::PostgresAuditLogRepository;
use crate::key_events::audit::KeyEventAudit;
use crate::user_delete::audit::{SinkUserAudit, UserAudit};
use crate::user_delete::error::UserDeleteError;
use crate::user_delete::hook::CreatedUserDirectory as _;
use crate::user_delete::postgres::{PostgresCreatedUserDirectory, PostgresUserDelete};
use crate::user_delete::service::UserDelete;
use crate::user_delete::session::UserDeleteSession as _;

const ROSTER_U1_U2: &str = r#"[{"user_id":"u1","role":"user"},{"user_id":"u2","role":"user"}]"#;

// a named stage in test_failures makes one ordered delete raise, so the writes before it are read back
const TRIGGERS: &str = r#"CREATE TABLE IF NOT EXISTS test_failures ("stage" TEXT NOT NULL);
CREATE OR REPLACE FUNCTION test_fail_delete() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = TG_ARGV[0]) THEN
        RAISE EXCEPTION 'injected failure at %', TG_ARGV[0];
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_key_delete BEFORE DELETE ON "LiteLLM_VerificationToken" FOR EACH ROW EXECUTE FUNCTION test_fail_delete('key-delete');
CREATE TRIGGER test_fail_user_delete BEFORE DELETE ON "LiteLLM_UserTable" FOR EACH ROW EXECUTE FUNCTION test_fail_delete('user-delete');
CREATE TRIGGER test_fail_team_membership BEFORE DELETE ON "LiteLLM_TeamMembership" FOR EACH ROW EXECUTE FUNCTION test_fail_delete('team-membership');"#;

const INSERT_USER: &str =
    r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "teams") VALUES ($1, $2, $3)"#;
const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles") VALUES ($1, to_jsonb($2::TEXT))"#;
const INSERT_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id", "key_name") VALUES ($1, $2, $1)"#;
const INSERT_MEMBERSHIP: &str =
    r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id") VALUES ($1, $2)"#;
const INSERT_BUDGET: &str = r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "created_by", "updated_by") VALUES ($1, 'seed', 'seed')"#;
const INSERT_ORGANIZATION: &str = r#"INSERT INTO "LiteLLM_OrganizationTable" ("organization_id", "organization_alias", "budget_id", "created_by", "updated_by") VALUES ($1, $1, $2, 'seed', 'seed')"#;
const INSERT_ORG_MEMBERSHIP: &str = r#"INSERT INTO "LiteLLM_OrganizationMembership" ("user_id", "organization_id", "user_role") VALUES ($1, $2, $3)"#;
const SELECT_ORG_MEMBERSHIP_EXISTS: &str = r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_OrganizationMembership" WHERE "user_id" = $1 AND "organization_id" = $2)"#;
const INSERT_INVITATION: &str = r#"INSERT INTO "LiteLLM_InvitationLink" ("id", "user_id", "expires_at", "created_at", "created_by", "updated_at", "updated_by") VALUES ($1, $2, NOW() + INTERVAL '1 day', NOW(), $3, NOW(), $4)"#;
const SELECT_ROSTER: &str =
    r#"SELECT ("members_with_roles" #>> '{}') FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_ROSTER_TYPE: &str =
    r#"SELECT jsonb_typeof("members_with_roles") FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_USER_EXISTS: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_UserTable" WHERE "user_id" = $1)"#;
const SELECT_MEMBERSHIP_EXISTS: &str = r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_TeamMembership" WHERE "team_id" = $1 AND "user_id" = $2)"#;
const SELECT_KEY_COUNT: &str = r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_VerificationToken""#;
const SELECT_INVITATIONS: &str = r#"SELECT "id" FROM "LiteLLM_InvitationLink" ORDER BY "id""#;
const SELECT_AUDIT_COUNT: &str = r#"SELECT COUNT(*)::BIGINT FROM "LiteLLM_AuditLog" WHERE "action" = $1 AND "table_name" = $2 AND "object_id" = $3"#;
const SELECT_AUDIT_CHANGED_BY: &str =
    r#"SELECT "changed_by" FROM "LiteLLM_AuditLog" WHERE "object_id" = $1"#;
const INSERT_FAILURE: &str = r#"INSERT INTO test_failures ("stage") VALUES ($1)"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
}

impl Harness {
    async fn open() -> Self {
        let url = Environment::parse_from(["user-delete-tests"])
            .url
            .map(SecretString::from);
        let mut task = PostgresFixture::provision_with_statements(
            url.as_ref(),
            vec![BASELINE.to_owned(), TRIGGERS.to_owned()],
        );
        let fixture = task.resolve().await.unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(6)
            .build()
            .unwrap();
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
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

    async fn count(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> i64 {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, params).await.unwrap().get(0)
    }

    async fn flag(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> bool {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, params).await.unwrap().get(0)
    }

    async fn text(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> String {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, params).await.unwrap().get(0)
    }

    async fn texts(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Vec<String> {
        let client = self.pool.get().await.unwrap();
        client
            .query(sql, params)
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    async fn seed_user(&self, user_id: &str, teams: &[&str]) {
        let assigned: Vec<String> = teams.iter().map(|team| (*team).to_owned()).collect();
        let email = format!("{user_id}@example.com");
        let params: [&(dyn ToSql + Sync); 3] = [&user_id, &email, &assigned];
        self.exec(INSERT_USER, &params).await;
    }

    async fn seed_team(&self, team_id: &str, roster: &str) {
        self.exec(INSERT_TEAM, &[&team_id, &roster]).await;
    }

    async fn seed_key(&self, token: &str, user_id: &str) {
        self.exec(INSERT_KEY, &[&token, &user_id]).await;
    }

    async fn seed_membership(&self, team_id: &str, user_id: &str) {
        self.exec(INSERT_MEMBERSHIP, &[&user_id, &team_id]).await;
    }

    async fn seed_org_membership(&self, user_id: &str, organization_id: &str, role: &str) {
        self.exec(INSERT_ORG_MEMBERSHIP, &[&user_id, &organization_id, &role])
            .await;
    }

    async fn seed_organization(&self, organization_id: &str) {
        let budget_id = format!("{organization_id}-budget");
        self.exec(INSERT_BUDGET, &[&budget_id]).await;
        self.exec(INSERT_ORGANIZATION, &[&organization_id, &budget_id])
            .await;
    }

    async fn seed_invitation(&self, id: &str, user_id: &str, created_by: &str, updated_by: &str) {
        self.exec(
            INSERT_INVITATION,
            &[&id, &user_id, &created_by, &updated_by],
        )
        .await;
    }

    async fn fail(&self, stage: &str) {
        self.exec(INSERT_FAILURE, &[&stage]).await;
    }

    async fn roster(&self, team_id: &str) -> Vec<String> {
        let value: JsonValue =
            serde_json::from_str(&self.text(SELECT_ROSTER, &[&team_id]).await).unwrap();
        let entries = value.as_array().cloned().unwrap_or_default();
        entries
            .iter()
            .filter_map(|entry| {
                entry
                    .get("user_id")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned)
            })
            .collect()
    }

    async fn user_exists(&self, user_id: &str) -> bool {
        self.flag(SELECT_USER_EXISTS, &[&user_id]).await
    }

    async fn has_membership(&self, team_id: &str, user_id: &str) -> bool {
        self.flag(SELECT_MEMBERSHIP_EXISTS, &[&team_id, &user_id])
            .await
    }

    async fn has_org_membership(&self, user_id: &str, organization_id: &str) -> bool {
        self.flag(SELECT_ORG_MEMBERSHIP_EXISTS, &[&user_id, &organization_id])
            .await
    }

    async fn invitations(&self) -> Vec<String> {
        self.texts(SELECT_INVITATIONS, &[]).await
    }

    async fn key_count(&self) -> i64 {
        self.count(SELECT_KEY_COUNT, &[]).await
    }
}

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

async fn delete_with(
    store: &PostgresStore,
    audit: &dyn UserAudit,
    key_audit: &KeyEventAudit,
    caller: &UserAPIKeyAuth,
    user_ids: &[String],
) -> Result<u64, UserDeleteError> {
    let session = PostgresUserDelete { store: Some(store) };
    let log = Log::default();
    let invalidation = RecordingInvalidation { log };
    let jwt = FakeJwt;
    let service = UserDelete {
        session: &session,
        invalidation: &invalidation,
        jwt: &jwt,
        audit,
        key_audit,
    };
    service.delete_users(Some(user_ids), caller, None).await
}

async fn delete(
    store: &PostgresStore,
    audit: &dyn UserAudit,
    user_ids: &[String],
) -> Result<u64, UserDeleteError> {
    let key_audit = key_event_audit(&Log::default(), false);
    delete_with(
        store,
        audit,
        &key_audit,
        &auth(Some("admin-user"), "proxy_admin"),
        user_ids,
    )
    .await
}

fn postgres_audit(store: &PostgresStore) -> (SinkUserAudit, TaskTracker) {
    let tasks = TaskTracker::new();
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
        tasks: tasks.clone(),
    });
    let counter = Arc::new(AtomicUsize::new(0));
    let next_id = Arc::clone(&counter);
    let sink = AuditEventSink {
        settings: Arc::new(StaticAuditSettings { enabled: true }),
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoCallbacks),
            Arc::clone(&spawner),
        )),
        repository: Arc::new(PostgresAuditLogRepository {
            store: store.clone(),
        }),
        clock: Arc::new(FixedClock),
        new_id: Arc::new(move || {
            let id = next_id.fetch_add(1, Ordering::SeqCst);
            format!("audit-{id}")
        }),
    };
    (
        SinkUserAudit {
            sink: Arc::new(sink),
            spawner,
            litellm_proxy_admin_name: Some(String::from("LiteLLM Proxy Admin")),
        },
        tasks,
    )
}

#[tokio::test]
async fn earlier_roster_write_survives() {
    let harness = Harness::open().await;
    harness.seed_user("u1", &["t1"]).await;
    harness.seed_team("t1", ROSTER_U1_U2).await;
    harness.seed_key("k1", "u1").await;
    harness.fail("key-delete").await;
    let log = Log::default();
    let audit = RecordingAudit {
        log,
        enabled: false,
    };
    let error = delete(&harness.store, &audit, &ids(&["u1"]))
        .await
        .expect_err("the key delete is the injected failure");
    assert!(matches!(error, UserDeleteError::Database(_)), "{error:?}");
    assert_eq!(harness.roster("t1").await, ids(&["u2"]));
    // /team/info decodes the stored value as a list, so the write keeps an array and not LiteLLM's JSON string
    assert_eq!(
        harness.text(SELECT_ROSTER_TYPE, &[&"t1"]).await,
        "array",
        "the rewritten roster is stored as a JSON array"
    );
    assert!(harness.user_exists("u1").await);
    assert_eq!(harness.key_count().await, 1);
    harness.close().await;
}

#[tokio::test]
async fn audit_scheduled_before_later_error() {
    let harness = Harness::open().await;
    harness.seed_user("u1", &[]).await;
    harness.fail("user-delete").await;
    let (audit, tasks) = postgres_audit(&harness.store);
    let error = delete(&harness.store, &audit, &ids(&["u1"]))
        .await
        .expect_err("the user delete is the injected failure");
    assert!(matches!(error, UserDeleteError::Database(_)), "{error:?}");
    tasks.close();
    tasks.wait().await;
    assert!(harness.user_exists("u1").await);
    let count = harness
        .count(
            SELECT_AUDIT_COUNT,
            &[&"deleted", &"LiteLLM_UserTable", &"u1"],
        )
        .await;
    assert_eq!(count, 1, "the audit lands although the delete failed");
    assert_eq!(
        harness.text(SELECT_AUDIT_CHANGED_BY, &[&"u1"]).await,
        "admin-user"
    );
    harness.close().await;
}

#[tokio::test]
async fn invitation_related_actors() {
    let harness = Harness::open().await;
    harness.seed_user("u1", &[]).await;
    harness.seed_user("u2", &[]).await;
    harness.seed_invitation("own", "u1", "u2", "u2").await;
    harness.seed_invitation("created", "u2", "u1", "u2").await;
    harness.seed_invitation("updated", "u2", "u2", "u1").await;
    harness.seed_invitation("unrelated", "u2", "u2", "u2").await;
    let log = Log::default();
    let audit = RecordingAudit {
        log,
        enabled: false,
    };
    delete(&harness.store, &audit, &ids(&["u1"]))
        .await
        .expect("the target is deleted");
    assert_eq!(harness.invitations().await, ids(&["unrelated"]));
    assert!(!harness.user_exists("u1").await);
    assert!(harness.user_exists("u2").await);
    harness.close().await;
}

#[test]
fn a_missing_store_is_not_connected() {
    let session = PostgresUserDelete { store: None };
    assert!(!session.database_connected());
}

#[test]
fn a_present_store_is_connected() {
    let store = PostgresStore { pool: None };
    let session = PostgresUserDelete {
        store: Some(&store),
    };
    assert!(session.database_connected());
}

#[tokio::test]
async fn created_user_directory_reads_the_seeded_row() {
    let harness = Harness::open().await;
    harness.seed_user("u1", &[]).await;
    let directory = PostgresCreatedUserDirectory {
        store: &harness.store,
    };
    let found = directory
        .find_by_id("u1")
        .await
        .expect("the directory read succeeds")
        .expect("the seeded user is found");
    assert_eq!(found.user_id, "u1");
    assert_eq!(found.user_email.as_deref(), Some("u1@example.com"));
    assert!(
        directory
            .find_by_id("u2")
            .await
            .expect("the directory read succeeds")
            .is_none()
    );
    harness.close().await;
}

#[tokio::test]
async fn org_admin_deletes_a_member_of_its_organization() {
    let harness = Harness::open().await;
    harness.seed_user("u1", &[]).await;
    harness.seed_user("org-admin", &[]).await;
    harness.seed_organization("org-a").await;
    harness
        .seed_org_membership("org-admin", "org-a", "org_admin")
        .await;
    harness
        .seed_org_membership("u1", "org-a", "internal_user")
        .await;
    let log = Log::default();
    let audit = RecordingAudit {
        log,
        enabled: false,
    };
    let caller = auth(Some("org-admin"), "org_admin");
    let key_audit = key_event_audit(&Log::default(), false);
    let count = delete_with(&harness.store, &audit, &key_audit, &caller, &ids(&["u1"]))
        .await
        .expect("an org admin deletes a member of its own organization");
    assert_eq!(count, 1);
    assert!(!harness.user_exists("u1").await);
    assert!(!harness.has_org_membership("u1", "org-a").await);
    harness.close().await;
}

#[tokio::test]
async fn deleted_keys_are_audited() {
    let harness = Harness::open().await;
    harness.seed_user("u1", &[]).await;
    harness.seed_key("sk-u1", "u1").await;
    let log = Log::default();
    let audit = RecordingAudit {
        log: log.clone(),
        enabled: false,
    };
    let key_audit = key_event_audit(&log, true);
    let count = delete_with(
        &harness.store,
        &audit,
        &key_audit,
        &auth(Some("admin-user"), "proxy_admin"),
        &ids(&["u1"]),
    )
    .await
    .expect("the proxy admin deletes the key's owner");
    assert_eq!(count, 1);
    assert_eq!(harness.key_count().await, 0);
    assert!(
        log.entries().iter().any(|entry| entry == "key_audit:sk-u1"),
        "the deleted key is audited: {:?}",
        log.entries()
    );
    harness.close().await;
}

#[tokio::test]
async fn deletion_failure_prefix() {
    let harness = Harness::open().await;
    harness.seed_user("u1", &[]).await;
    harness.seed_membership("t1", "u1").await;
    harness.seed_invitation("invite-1", "u1", "u1", "u1").await;
    harness.fail("team-membership").await;
    let log = Log::default();
    let audit = RecordingAudit {
        log,
        enabled: false,
    };
    let error = delete(&harness.store, &audit, &ids(&["u1"]))
        .await
        .expect_err("the team membership delete is the injected failure");
    assert!(matches!(error, UserDeleteError::Database(_)), "{error:?}");
    assert!(harness.invitations().await.is_empty());
    assert!(harness.has_membership("t1", "u1").await);
    assert!(harness.user_exists("u1").await);
    harness.close().await;
}
