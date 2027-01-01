#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each scenario states one pinned database effect end to end"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::member_row_write::Settings as MemberRowWriteSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser as _;
use deadpool_postgres::{Client, Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::organization_members::service::{MemberCaller, MemberDefaults};
use crate::organization_members::store::postgres::PostgresMemberStore;
use crate::organization_read::store::PostgresOrganizationStore;
use crate::team_org_move::auto_add::B828MemberAdd;
use crate::team_org_move::fetch::{OrganizationFetch, fetch_and_validate_organization};
use crate::team_org_move::model_table::{PostgresModelAliasRows, update_model_table};

use super::support::{ADMIN, EmptyRouter, member, team};

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    stores: RoutedStores,
    fixture: PostgresFixture,
}

impl Database {
    async fn provision() -> Self {
        let url = Environment::parse_from(["team-org-move-postgres-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the database fixture");
        let manager = Manager::new(
            fixture
                .options
                .url
                .expose_secret()
                .parse()
                .expect("the url"),
            NoTls,
        );
        let pool = Pool::builder(manager)
            .max_size(4)
            .build()
            .expect("the database pool");
        Self {
            stores: RoutedStores::writer_only(Arc::new(PostgresStore { pool: Some(pool) })),
            fixture,
        }
    }

    async fn client(&self) -> Client {
        self.stores
            .writer
            .session()
            .await
            .expect("a database session")
    }

    async fn execute(&self, sql: &str) {
        let client = self.client().await;
        let run = client.batch_execute(sql).await;
        run.expect("the seed statement");
    }

    async fn scalar_text(&self, sql: &str) -> String {
        let row = self.client().await.query_one(sql, &[]).await;
        row.expect("the scalar query").get(0)
    }

    async fn scalar_i64(&self, sql: &str) -> i64 {
        let row = self.client().await.query_one(sql, &[]).await;
        row.expect("the count query").get(0)
    }

    async fn close(self) {
        if let Some(pool) = self.stores.writer.pool.as_ref() {
            pool.close();
        }
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

const SEED_ORGANIZATION: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, created_by, updated_by)
VALUES ('budget-org-1', 100, 'seed', 'seed');
INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, models, created_by, updated_by)
VALUES ('org-1', 'Org One', 'budget-org-1', ARRAY['gpt-4']::text[], 'seed', 'seed');
INSERT INTO "LiteLLM_UserTable" (user_id, user_email, user_role, teams)
VALUES ('u-existing', 'existing@example.com', 'user', ARRAY[]::text[]);
INSERT INTO "LiteLLM_OrganizationMembership" (user_id, organization_id, user_role)
VALUES ('u-existing', 'org-1', 'user');
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, admins, members, members_with_roles, models, organization_id)
VALUES ('team-child', 'Child', ARRAY[]::text[], ARRAY[]::text[], '[]'::jsonb, ARRAY[]::text[], 'org-1');
INSERT INTO "LiteLLM_ModelTable" (aliases, created_by, updated_by)
VALUES ('"seed"'::jsonb, 'seed-row', 'seed-row');
"#;

const SEED_ORG_ONLY: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, created_by, updated_by)
VALUES ('budget-org-1', 100, 'seed', 'seed');
INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, models, created_by, updated_by)
VALUES ('org-1', 'Org One', 'budget-org-1', ARRAY['gpt-4']::text[], 'seed', 'seed');
"#;

const BLOCK_MEMBER_SQL: &str = r#"
CREATE OR REPLACE FUNCTION team_org_move_block_member() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW."user_id" = 'u-blocked' THEN
        RAISE EXCEPTION 'injected membership failure';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER team_org_move_block_member BEFORE INSERT ON "LiteLLM_OrganizationMembership"
FOR EACH ROW EXECUTE FUNCTION team_org_move_block_member();
"#;

const BLOCK_MODEL_SQL: &str = r#"
CREATE OR REPLACE FUNCTION team_org_move_block_model() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'injected model failure';
END $$;
CREATE TRIGGER team_org_move_block_model BEFORE INSERT OR UPDATE ON "LiteLLM_ModelTable"
FOR EACH ROW EXECUTE FUNCTION team_org_move_block_model();
"#;

fn member_caller() -> MemberCaller {
    MemberCaller {
        user_id: Some("admin".to_owned()),
        user_role: Some("proxy_admin".to_owned()),
        admin_view: true,
    }
}

async fn model_table_text(database: &Database, id: i64) -> String {
    let sql = format!(
        r#"SELECT concat_ws('|', "created_by", "updated_by", jsonb_typeof("aliases"), ("aliases" #>> '{{}}')) FROM "LiteLLM_ModelTable" WHERE "id" = {id}"#
    );
    database.scalar_text(&sql).await
}

pub(super) async fn pinned_rows() {
    let database = Database::provision().await;
    database.execute(SEED_ORGANIZATION).await;
    let organizations = PostgresOrganizationStore {
        store: Arc::clone(&database.stores.writer),
    };
    let member_store = PostgresMemberStore::new(&database.stores);
    let identity = member_caller();
    let defaults = MemberDefaults {
        settings: MemberRowWriteSettings::default(),
        params: None,
    };
    let add = B828MemberAdd {
        store: &member_store,
        caller: &identity,
        defaults: &defaults,
    };
    let fetch = OrganizationFetch {
        organizations: &organizations,
        members: &add,
    };
    let mut team_fixture = team("team-a");
    team_fixture.models = vec!["gpt-4"];
    team_fixture.members = vec![
        member(Some(ADMIN), None),
        member(Some("u-new"), None),
        member(Some("u-new"), None),
    ];
    let row = team_fixture.build();
    let router = EmptyRouter::default();
    let port = router.port();
    let found = fetch_and_validate_organization(
        "org-1",
        &row,
        Some(UserRole::ProxyAdmin),
        Some(&port),
        &fetch,
    )
    .await
    .expect("the move validates");
    assert_eq!(found.members.len(), 1);
    assert_eq!(found.members[0].user_id, "u-existing");
    assert_eq!(found.teams.len(), 1);
    assert_eq!(found.teams[0].fields.base.team_id, "team-child");
    assert_eq!(found.table.models, vec!["gpt-4"]);
    assert_eq!(
        found
            .table
            .litellm_budget_table
            .as_ref()
            .and_then(|budget| budget.max_budget),
        Some(Decimal::from(100_i64))
    );
    assert_eq!(
        database
            .scalar_i64(
                r#"SELECT count(*) FROM "LiteLLM_OrganizationMembership" WHERE "organization_id" = 'org-1' AND "user_id" = 'u-new'"#,
            )
            .await,
        1
    );
    assert_eq!(
        database
            .scalar_i64(
                r#"SELECT count(*) FROM "LiteLLM_OrganizationMembership" WHERE "organization_id" = 'org-1' AND "user_id" = 'default_user_id'"#,
            )
            .await,
        0
    );
    let rows = PostgresModelAliasRows {
        store: database.stores.writer.as_ref(),
    };
    let mut aliases: BTreeMap<String, JsonData> = BTreeMap::new();
    aliases.insert(
        "gpt-4".to_owned(),
        JsonData::String("gpt-4-turbo".to_owned()),
    );
    let created = update_model_table(Some(&aliases), None, Some("caller-user"), ADMIN, &rows)
        .await
        .expect("the alias row is created")
        .expect("the created row id");
    assert_eq!(
        model_table_text(&database, created).await,
        r#"caller-user|caller-user|string|{"gpt-4":"gpt-4-turbo"}"#
    );
    aliases.insert("gpt-4".to_owned(), JsonData::String("gpt-4o".to_owned()));
    let updated = update_model_table(Some(&aliases), Some(created), None, ADMIN, &rows)
        .await
        .expect("the alias row is upserted");
    assert_eq!(updated, Some(created));
    assert_eq!(
        model_table_text(&database, created).await,
        r#"default_user_id|default_user_id|string|{"gpt-4":"gpt-4o"}"#
    );
    database.close().await;
}

pub(super) async fn failure_effects() {
    let database = Database::provision().await;
    database.execute(SEED_ORG_ONLY).await;
    let organizations = PostgresOrganizationStore {
        store: Arc::clone(&database.stores.writer),
    };
    let member_store = PostgresMemberStore::new(&database.stores);
    let identity = member_caller();
    let defaults = MemberDefaults {
        settings: MemberRowWriteSettings::default(),
        params: None,
    };
    let add = B828MemberAdd {
        store: &member_store,
        caller: &identity,
        defaults: &defaults,
    };
    let fetch = OrganizationFetch {
        organizations: &organizations,
        members: &add,
    };
    database.execute(BLOCK_MEMBER_SQL).await;
    let mut team_fixture = team("team-a");
    team_fixture.models = vec!["gpt-4"];
    team_fixture.members = vec![member(Some("u-blocked"), None), member(Some("u-ok"), None)];
    let row = team_fixture.build();
    let router = EmptyRouter::default();
    let port = router.port();
    let found = fetch_and_validate_organization(
        "org-1",
        &row,
        Some(UserRole::ProxyAdmin),
        Some(&port),
        &fetch,
    )
    .await
    .expect("a failed auto-add does not reject the move");
    assert!(found.members.is_empty());
    assert_eq!(
        database
            .scalar_i64(
                r#"SELECT count(*) FROM "LiteLLM_OrganizationMembership" WHERE "organization_id" = 'org-1' AND "user_id" = 'u-ok'"#,
            )
            .await,
        1
    );
    assert_eq!(
        database
            .scalar_i64(
                r#"SELECT count(*) FROM "LiteLLM_OrganizationMembership" WHERE "organization_id" = 'org-1' AND "user_id" = 'u-blocked'"#,
            )
            .await,
        0
    );
    let rows = PostgresModelAliasRows {
        store: database.stores.writer.as_ref(),
    };
    let mut aliases: BTreeMap<String, JsonData> = BTreeMap::new();
    aliases.insert("gpt-4".to_owned(), JsonData::String("start".to_owned()));
    let stored = update_model_table(Some(&aliases), None, Some("seed-user"), ADMIN, &rows)
        .await
        .expect("the alias row is created")
        .expect("the created row id");
    database.execute(BLOCK_MODEL_SQL).await;
    aliases.insert("gpt-4".to_owned(), JsonData::String("blocked".to_owned()));
    let create_error = update_model_table(Some(&aliases), None, Some("seed-user"), ADMIN, &rows)
        .await
        .expect_err("the model insert fails");
    assert_eq!(create_error.to_string(), "the model table write failed");
    let upsert_error = update_model_table(
        Some(&aliases),
        Some(stored),
        Some("seed-user"),
        ADMIN,
        &rows,
    )
    .await
    .expect_err("the model update fails");
    assert_eq!(upsert_error.to_string(), "the model table write failed");
    assert_eq!(
        database
            .scalar_i64(
                r#"SELECT count(*) FROM "LiteLLM_OrganizationMembership" WHERE "organization_id" = 'org-1' AND "user_id" = 'u-ok'"#,
            )
            .await,
        1
    );
    assert_eq!(
        model_table_text(&database, stored).await,
        r#"seed-user|seed-user|string|{"gpt-4":"start"}"#
    );
    database.close().await;
}
