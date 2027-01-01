use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::daily_activity_entities::EntityScopeContext;
use crate::daily_activity_entities::testing::DisabledAgents;
use crate::daily_activity_scopes::query::EntityQuery;

pub(super) const EMPTY_QUERY: EntityQuery = EntityQuery {
    entity_ids: None,
    exclude_entity_ids: Vec::new(),
    api_key_hash: None,
    start_date: None,
    end_date: None,
    model: None,
    timezone_offset_minutes: None,
    include_current_utc_day: false,
};

pub(super) const TAG_SEED: &str = r#"
INSERT INTO "LiteLLM_VerificationToken" (token, user_id) VALUES
    ('sk-owned-1', 'user-1'),
    ('sk-owned-2', 'user-1'),
    ('sk-other', 'user-2');
"#;

pub(super) const ORGANIZATION_SEED: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" (budget_id, created_by, updated_by)
    VALUES ('budget-1', 'tester', 'tester');
INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, created_by, updated_by, models)
    VALUES ('org-a', 'Alpha', 'budget-1', 'tester', 'tester', ARRAY[]::text[]),
           ('org-b', 'Beta', 'budget-1', 'tester', 'tester', ARRAY[]::text[]);
INSERT INTO "LiteLLM_UserTable" (user_id, user_email)
    VALUES ('user-1', 'first@example.com'), ('user-2', 'second@example.com');
INSERT INTO "LiteLLM_OrganizationMembership" (user_id, organization_id, user_role, spend)
    VALUES ('user-1', 'org-a', 'org_admin', 0.0), ('user-2', 'org-a', 'internal_user', 0.0);
"#;

pub(super) const CUSTOMER_SEED: &str = r#"
INSERT INTO "LiteLLM_EndUserTable" (user_id, alias) VALUES
    ('customer-a', 'Alias A'),
    ('customer-b', NULL);
"#;

pub(super) const TEAM_SEED: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id, team_alias, members_with_roles) VALUES
    ('team-a', 'Alpha', '[]'::jsonb),
    ('team-b', NULL, '[]'::jsonb);
"#;

// user_api_key_dict's fields the resolvers read, as the auth layer hands them over
pub(super) fn auth(user_id: Option<&str>, user_role: Option<&str>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    for (name, value) in [("user_id", user_id), ("user_role", user_role)] {
        if let Some(text) = value {
            fields.insert(String::from(name), JsonData::String(text.to_owned()));
        }
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn context<'caller>(
    auth: &'caller UserAPIKeyAuth,
    lookup: &'caller UserLookup,
    database: Option<Arc<PostgresStore>>,
) -> EntityScopeContext<'caller, DisabledAgents> {
    EntityScopeContext {
        agents: &DisabledAgents,
        auth,
        lookup,
        database: database.map(RoutedStores::writer_only),
    }
}

#[derive(Parser)]
struct TestEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Database {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Database {
    pub(super) async fn provision(seed: &str) -> Self {
        let url = TestEnvironment::parse_from(["daily-activity-entities-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(2).build().unwrap();
        let store = Arc::new(PostgresStore { pool: Some(pool) });
        seed_rows(&store, seed).await;
        Self { fixture, store }
    }

    pub(super) fn store(&self) -> Arc<PostgresStore> {
        Arc::clone(&self.store)
    }

    pub(super) async fn close(self) {
        if let Some(pool) = self.store.pool.as_ref() {
            pool.close();
        }
        self.fixture.close_async().await.unwrap();
    }
}

async fn seed_rows(store: &PostgresStore, seed: &str) {
    if seed.is_empty() {
        return;
    }
    store
        .session()
        .await
        .unwrap()
        .batch_execute(seed)
        .await
        .unwrap();
}
