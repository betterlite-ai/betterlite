#![cfg(test)]

use std::sync::{Arc, Mutex, MutexGuard};

use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;
use betterlite_policy::registry::{PolicyRegistry, PolicySource};
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyOrder, PolicyRow, PolicySort, PolicyTable as _, PolicyTableSource as _,
};
use betterlite_policy::values::{Policy, PolicyGuardrails};
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{GenericClient as _, Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use crate::policy_versions::PolicyVersions;
use crate::policy_versions::fixtures::database::TestPolicyTables;

pub(super) use crate::policy_versions::fixtures::rows::{
    SEED_NOW as NOW, SEED_START as START, version_row as row,
};

pub(super) fn fixed_now() -> DateTime<Utc> {
    NOW.parse().unwrap()
}

pub(super) fn start() -> DateTime<Utc> {
    START.parse().unwrap()
}

pub(super) fn condition(model: &str) -> JsonObject {
    JsonObject::from([(String::from("model"), JsonValue::String(model.to_owned()))])
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Case {
    fixture: PostgresFixture,
    pub(super) tables: TestPolicyTables,
    pub(super) registry: Arc<Mutex<PolicyRegistry>>,
}

impl Case {
    pub(super) async fn start() -> Self {
        let url = Environment::parse_from(["policy-version-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the catalogs are UTF-8");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("a Postgres database fixture");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .build()
            .expect("the fixture pool builds");
        Self {
            fixture,
            tables: TestPolicyTables { pool },
            registry: Arc::new(Mutex::new(PolicyRegistry::default())),
        }
    }

    pub(super) fn service(&self) -> PolicyVersions<TestPolicyTables> {
        PolicyVersions {
            client: TestPolicyTables {
                pool: self.tables.pool.clone(),
            },
            registry: Arc::clone(&self.registry),
            now: fixed_now,
        }
    }

    pub(super) async fn insert(&self, fields: JsonObject) {
        let inserted = self
            .tables
            .policy_table()
            .create(fields)
            .await
            .expect("the seed row inserts");
        assert!(!inserted.policy_id.is_empty());
    }

    pub(super) async fn rows(&self, name: &str) -> Vec<PolicyRow> {
        let filter = PolicyClause::from([(
            String::from("policy_name"),
            JsonValue::String(name.to_owned()),
        )]);
        let order = PolicyOrder::from([(String::from("version_number"), PolicySort::Desc)]);
        self.tables
            .policy_table()
            .find_many(Some(filter), Some(order))
            .await
            .expect("the rows read")
    }

    pub(super) async fn row(&self, policy_id: &str) -> PolicyRow {
        let filter = PolicyClause::from([(
            String::from("policy_id"),
            JsonValue::String(policy_id.to_owned()),
        )]);
        self.tables
            .policy_table()
            .find_unique(filter)
            .await
            .expect("the row query runs")
            .expect("the row exists")
    }

    pub(super) async fn drop_policy_table(&self) {
        let client = self.tables.pool.get().await.expect("a fixture connection");
        client
            .batch_execute(r#"DROP TABLE "LiteLLM_PolicyTable""#)
            .await
            .expect("the policy table drops");
    }

    pub(super) fn registry(&self) -> MutexGuard<'_, PolicyRegistry> {
        self.registry.lock().unwrap()
    }

    pub(super) fn with_config_policy(&self, name: &str, policy: Policy) {
        self.registry()
            .add_policy(name, policy, PolicySource::Config);
    }

    pub(super) async fn close(self) {
        self.tables.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

pub(super) fn config_policy(description: &str) -> Policy {
    Policy {
        inherit: None,
        description: Some(description.to_owned()),
        guardrails: PolicyGuardrails::default(),
        condition: None,
        pipeline: None,
    }
}

pub(super) fn with_dates(fields: &mut JsonObject, published_at: &str, production_at: &str) {
    fields.insert(
        String::from("published_at"),
        JsonValue::String(published_at.to_owned()),
    );
    fields.insert(
        String::from("production_at"),
        JsonValue::String(production_at.to_owned()),
    );
}
