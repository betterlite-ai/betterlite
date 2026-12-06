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

use super::super::scope::OrganizationActivityStore as _;
use super::super::scope::OrganizationMembershipRow;
use super::super::scope::OrganizationMetadataRow;
use super::super::store::PostgresActivityStore;

const SEED: &str = r#"
INSERT INTO "LiteLLM_BudgetTable" (budget_id, created_by, updated_by)
    VALUES ('budget-1', 'tester', 'tester');
INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, created_by, updated_by, models)
    VALUES ('org-a', 'Alpha', 'budget-1', 'tester', 'tester', ARRAY[]::text[]),
           ('org-b', 'Beta', 'budget-1', 'tester', 'tester', ARRAY[]::text[]);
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

async fn database() -> (PostgresFixture, PostgresStore) {
    let url = Environment::parse_from(["organization-activity-store-tests"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(4).build().unwrap();
    pool.get().await.unwrap().batch_execute(SEED).await.unwrap();
    (fixture, PostgresStore { pool: Some(pool) })
}

#[tokio::test]
async fn the_store_reads_the_users_memberships_and_the_organization_rows() {
    let (postgres, store) = database().await;
    let availability = Availability::default();
    let client = PrismaClient {
        writer: &store,
        reader: &store,
        availability: &availability,
    };
    let activity_store = PostgresActivityStore { client };
    let memberships = activity_store.memberships("user-1").await.unwrap();
    assert_eq!(
        memberships,
        vec![OrganizationMembershipRow {
            organization_id: "org-a".to_owned(),
            user_role: Some("org_admin".to_owned()),
        }]
    );
    let subset = activity_store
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
    let all = activity_store.organizations(None).await.unwrap();
    let mut ids: Vec<Option<String>> = all.into_iter().map(|row| row.organization_id).collect();
    ids.sort();
    assert_eq!(
        ids,
        vec![Some("org-a".to_owned()), Some("org-b".to_owned())]
    );
    if let Some(raw_pool) = store.pool.as_ref() {
        raw_pool.close();
    }
    postgres.close_async().await.unwrap();
}
