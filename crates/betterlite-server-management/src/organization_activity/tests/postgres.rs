use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::PACKAGED_CATALOGS;
use betterlite_db::migration_ledger::baseline::catalog_statements;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::Manager;
use deadpool_postgres::Pool;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use tokio_postgres::NoTls;

use super::super::scope::OrganizationActivityStore;
use super::super::scope::OrganizationMembershipRow;
use super::super::scope::OrganizationMetadataRow;
use super::super::store::PostgresActivityStore;

const SEED: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" (budget_id, created_by, updated_by)
    VALUES ('budget-1', 'tester', 'tester');
INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, created_by, updated_by)
    VALUES ('org-a', 'Alpha', 'budget-1', 'tester', 'tester'),
           ('org-b', 'Beta', 'budget-1', 'tester', 'tester');
INSERT INTO "LiteLLM_UserTable" (user_id, user_email)
    VALUES ('user-1', 'first@example.com'), ('user-2', 'second@example.com');
INSERT INTO "LiteLLM_OrganizationMembership" (user_id, organization_id, user_role, spend)
    VALUES ('user-1', 'org-a', 'org_admin', 0.0), ('user-2', 'org-b', 'internal_user', 0.0);
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Fixture {
    postgres: PostgresFixture,
    store: PostgresStore,
    availability: Availability,
}

impl Fixture {
    async fn database(seed: &str) -> Self {
        let url = Environment::parse_from(["organization-activity-store-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
        let postgres = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let manager = Manager::new(postgres.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(4).build().unwrap();
        if !seed.is_empty() {
            pool.get().await.unwrap().batch_execute(seed).await.unwrap();
        }
        Self {
            postgres,
            store: PostgresStore { pool: Some(pool) },
            availability: Availability::default(),
        }
    }

    fn activity_store(&self) -> PostgresActivityStore<'_> {
        PostgresActivityStore {
            client: PrismaClient {
                writer: &self.store,
                reader: &self.store,
                availability: &self.availability,
            },
        }
    }

    async fn close(self) {
        if let Some(pool) = self.store.pool.as_ref() {
            pool.close();
        }
        self.postgres.close_async().await.unwrap();
    }
}

#[tokio::test]
async fn memberships_read_only_the_users_rows() {
    let fixture = Fixture::database(SEED).await;
    let store = fixture.activity_store();
    let rows = store.memberships("user-1").await.unwrap();
    assert_eq!(
        rows,
        vec![OrganizationMembershipRow {
            organization_id: "org-a".to_owned(),
            user_role: Some("org_admin".to_owned()),
        }]
    );
    fixture.close().await;
}

#[tokio::test]
async fn organizations_filter_by_ids_and_read_every_row_without_them() {
    let fixture = Fixture::database(SEED).await;
    let store = fixture.activity_store();
    let subset = store
        .organizations(Some(&[String::from("org-a")]))
        .await
        .unwrap();
    assert_eq!(
        subset,
        vec![OrganizationMetadataRow {
            organization_id: Some("org-a".to_owned()),
            organization_alias: Some("Alpha".to_owned()),
        }]
    );
    let all = store.organizations(None).await.unwrap();
    let mut ids: Vec<Option<String>> = all.into_iter().map(|row| row.organization_id).collect();
    ids.sort();
    assert_eq!(
        ids,
        vec![Some("org-a".to_owned()), Some("org-b".to_owned())]
    );
    fixture.close().await;
}
