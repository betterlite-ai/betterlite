#![cfg(test)]

use super::super::budgets::MemberBudgets;
use super::super::state::SignupState;
use super::Fixture;
use betterlite_config::sections::{budget_reset::BudgetResetSettings, team_fields::Settings};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["signup-tests"])
        .url
        .map(SecretString::from);
    let schema = "CREATE TABLE \"LiteLLM_TeamTable\" (team_id TEXT PRIMARY KEY, budget TEXT); INSERT INTO \"LiteLLM_TeamTable\" VALUES ('a',NULL),('b',NULL),('c',NULL); CREATE TABLE \"LiteLLM_OrganizationTable\" (organization_id TEXT PRIMARY KEY); INSERT INTO \"LiteLLM_OrganizationTable\" VALUES ('org');";
    let database =
        PostgresFixture::provision_with_statements(url.as_ref(), vec![schema.to_owned()])
            .resolve()
            .await
            .unwrap();
    let pool = Pool::builder(Manager::new(
        database.options.url.expose_secret().parse().unwrap(),
        NoTls,
    ))
    .max_size(2)
    .build()
    .unwrap();
    (database, pool)
}

pub(crate) async fn stored_budgets(pool: &Pool) -> Vec<Option<Decimal>> {
    let client = pool.get().await.unwrap();
    let rows = client
        .query(
            "SELECT budget FROM \"LiteLLM_TeamTable\" ORDER BY team_id",
            &[],
        )
        .await
        .unwrap();
    rows.iter()
        .map(|row| {
            row.get::<usize, Option<String>>(0)
                .map(|amount| amount.parse::<Decimal>().unwrap())
        })
        .collect()
}

pub(crate) fn attach_budgets(routes: &mut SignupState, store: PostgresStore, fake: &Arc<Fixture>) {
    routes.references = Some(Arc::new(store));
    routes.budgets = Arc::new(MemberBudgets {
        effects: Arc::<Fixture>::clone(fake),
        general: GeneralSettingsMap {
            entries: BTreeMap::new(),
        },
        fields: Settings::default(),
        reset: BudgetResetSettings::default(),
        timezone: TimeZoneDatabase::from_env(),
        now: Utc::now,
    });
}
