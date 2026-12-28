#![cfg(test)]
use std::sync::{Arc, Mutex};

use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::records::JsonObject;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyOrder, PolicyRow, PolicySort, PolicyTable, PolicyTableSource as _,
};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::config_sync::publish::{PublishChange, PublishFuture};
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{GenericClient as _, Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;

use crate::auxiliary_repository::repository::{PrismaClient, TableError};
use crate::database_replica::availability::Availability;
use crate::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use crate::policy_persistence::attachment_row::AttachmentTableSource as _;
use crate::policy_persistence::attachment_sync::sync_attachments_from_db;
use crate::policy_persistence::policy_sync::sync_policies_from_db;
use crate::policy_persistence::postgres_tables::{PostgresPolicyTables, PostgresTableError};
use crate::policy_persistence::{AttachmentStore, PolicyStore};
use crate::postgres_store::errors::DbError;
use crate::postgres_store::session::PostgresStore;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Case {
    fixture: PostgresFixture,
    store: PostgresStore,
    availability: Availability,
    journal: Arc<Mutex<Vec<String>>>,
}

impl Case {
    async fn start() -> Self {
        let url = Environment::parse_from(["policy-postgres-tables-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .build()
            .unwrap();
        Self {
            fixture,
            store: PostgresStore { pool: Some(pool) },
            availability: Availability::default(),
            journal: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn tables(&self) -> PostgresPolicyTables<'_> {
        let client = PrismaClient {
            writer: &self.store,
            reader: &self.store,
            availability: &self.availability,
        };
        PostgresPolicyTables {
            client: Some(client),
            publish: recording_publisher(&self.journal),
        }
    }

    async fn seed(&self, sql: &str) {
        let client = self.store.session().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    async fn close(self) {
        self.store.pool.unwrap().close();
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

fn recording_publisher(journal: &Arc<Mutex<Vec<String>>>) -> PublishChange<TableError> {
    let entries = Arc::clone(journal);
    Arc::new(move |object_type: &str| -> PublishFuture<TableError> {
        entries.lock().unwrap().push(object_type.to_owned());
        Box::pin(async { Ok(()) })
    })
}

fn clause(json: &str) -> PolicyClause {
    serde_json::from_str(json).unwrap()
}

fn at(value: &str) -> DateTime<Utc> {
    value.parse().unwrap()
}

fn fixed_now() -> DateTime<Utc> {
    at("2026-03-01T10:00:00Z")
}

fn entries(journal: &Mutex<Vec<String>>) -> Vec<String> {
    journal.lock().unwrap().clone()
}

fn ordered(column: &str, sort: PolicySort) -> PolicyOrder {
    PolicyOrder::from([(column.to_owned(), sort)])
}

fn assert_policy_sync(policies: &Mutex<PolicyRegistry>) {
    let loaded = policies.lock().unwrap();
    assert!(loaded.initialized);
    assert_eq!(loaded.policies.len(), 1);
    assert_eq!(
        loaded.policies["pii"].description.as_deref(),
        Some("masks pii")
    );
    assert!(loaded.policies_by_id.contains_key("p-2"));
    drop(loaded);
}

fn assert_attachment_sync(attachments: &Mutex<AttachmentRegistry>) {
    let loaded = attachments.lock().unwrap();
    assert!(loaded.initialized);
    assert_eq!(loaded.attachments.len(), 2);
    assert_eq!(loaded.attachments[0].policy, "pii");
    assert_eq!(loaded.attachments[0].priority, Some(5_i32));
    assert!(loaded.attachments[0].default);
    assert_eq!(loaded.attachments[0].scope.as_deref(), Some("team"));
}

async fn assert_unsupported_clause<T>(policy: &T, filter: PolicyClause, name: &str)
where
    T: PolicyTable<PolicyRow, Failure = PostgresTableError>,
{
    assert!(matches!(
        policy.find_many(Some(filter), None).await,
        Err(PostgresTableError::UnsupportedClause { clause }) if clause == name
    ));
}

const POLICY_SEED: &str = r#"INSERT INTO "LiteLLM_PolicyTable"
    ("policy_id", "policy_name", "version_number", "version_status", "is_latest",
     "inherit", "description", "guardrails_add", "guardrails_remove", "condition",
     "pipeline", "created_at", "updated_at", "created_by", "updated_by",
     "published_at", "production_at")
    VALUES
    ('p-1', 'pii', 1, 'production', true, 'base', 'masks pii',
     ARRAY['presidio'], ARRAY['legacy'], '{"model": "gpt-4"}'::jsonb, NULL,
     '2026-01-01 00:00:00', '2026-01-01 00:00:00', 'admin', 'admin',
     '2026-01-01 00:00:00', '2026-01-01 00:00:00'),
    ('p-2', 'draft', 2, 'draft', false, NULL, NULL,
     ARRAY[]::TEXT[], ARRAY[]::TEXT[], '{}'::jsonb, NULL,
     '2026-01-03 00:00:00', '2026-01-03 00:00:00', NULL, NULL, NULL, NULL)"#;

const ATTACHMENT_SEED: &str = r#"INSERT INTO "LiteLLM_PolicyAttachmentTable"
    ("attachment_id", "policy_name", "scope", "teams", "keys", "models", "tags",
     "priority", "is_default", "created_at", "updated_at", "created_by", "updated_by")
    VALUES
    ('a-1', 'pii', 'team', ARRAY['team-a'], ARRAY[]::TEXT[], ARRAY['gpt-4'],
     ARRAY['prod'], 5, true, '2026-01-02 00:00:00', '2026-01-02 00:00:00', 'admin', NULL),
    ('a-2', 'pii', '*', ARRAY[]::TEXT[], ARRAY[]::TEXT[], ARRAY[]::TEXT[],
     ARRAY[]::TEXT[], NULL, false, '2026-01-01 00:00:00', '2026-01-01 00:00:00', NULL, NULL)"#;

async fn seeded_case() -> Case {
    let case = Case::start().await;
    case.seed(POLICY_SEED).await;
    case.seed(ATTACHMENT_SEED).await;
    case
}

#[tokio::test]
async fn postgres_policy_find_unique_reads_seeded_fields() {
    let case = seeded_case().await;
    let tables = case.tables();
    let policy = tables.policy_table();
    let found = policy
        .find_unique(clause(r#"{"policy_id":"p-1"}"#))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.policy_name, "pii");
    assert_eq!(found.version_status.as_deref(), Some("production"));
    assert_eq!(found.description.as_deref(), Some("masks pii"));
    assert_eq!(found.guardrails_add, Some(vec![String::from("presidio")]));
    assert_eq!(found.guardrails_remove, Some(vec![String::from("legacy")]));
    assert_eq!(found.created_at, at("2026-01-01T00:00:00Z"));
    assert_eq!(found.published_at, Some(at("2026-01-01T00:00:00Z")));
    assert!(
        policy
            .find_unique(clause(r#"{"policy_id":"missing"}"#))
            .await
            .unwrap()
            .is_none()
    );
    assert!(entries(&case.journal).is_empty());
    case.close().await;
}

#[tokio::test]
async fn postgres_policy_in_filter_sorts_seeded_rows() {
    let case = seeded_case().await;
    let tables = case.tables();
    let policy = tables.policy_table();
    let found = policy
        .find_many(
            Some(clause(
                r#"{"version_status":{"in":["production","draft"]}}"#,
            )),
            Some(ordered("created_at", PolicySort::Desc)),
        )
        .await
        .unwrap();
    assert_eq!(
        found
            .iter()
            .map(|row| row.policy_id.as_str())
            .collect::<Vec<_>>(),
        ["p-2", "p-1"]
    );
    assert!(entries(&case.journal).is_empty());
    case.close().await;
}

#[tokio::test]
async fn postgres_policy_null_and_empty_filters_select_expected_rows() {
    let case = seeded_case().await;
    let policy = case.tables().policy_table();
    assert_eq!(
        policy
            .find_many(Some(clause(r#"{"is_latest":true}"#)), None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        policy
            .find_many(Some(clause(r#"{"inherit":null}"#)), None)
            .await
            .unwrap()[0]
            .policy_id,
        "p-2"
    );
    assert!(
        policy
            .find_many(Some(clause(r#"{"version_status":{"in":[]}}"#)), None)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(policy.find_many(None, None).await.unwrap().len(), 2);
    case.close().await;
}

#[tokio::test]
async fn postgres_attachment_find_unique_reads_seeded_fields() {
    let case = seeded_case().await;
    let tables = case.tables();
    let attachments = tables.attachment_table();
    let found = attachments
        .find_unique(clause(r#"{"attachment_id":"a-1"}"#))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.policy_name, "pii");
    assert_eq!(found.scope.as_deref(), Some("team"));
    assert_eq!(found.teams, vec![String::from("team-a")]);
    assert_eq!(found.models, vec![String::from("gpt-4")]);
    assert_eq!(found.tags, vec![String::from("prod")]);
    assert_eq!(found.priority, Some(5_i32));
    assert!(found.is_default);
    let listed = attachments
        .find_many(None, Some(ordered("created_at", PolicySort::Desc)))
        .await
        .unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|row| row.attachment_id.as_str())
            .collect::<Vec<_>>(),
        ["a-1", "a-2"]
    );
    assert_eq!(
        attachments
            .find_many(Some(clause(r#"{"is_default":true}"#)), None)
            .await
            .unwrap()
            .len(),
        1
    );
    case.close().await;
}

#[tokio::test]
async fn postgres_policy_create_applies_defaults_and_publishes() {
    let case = Case::start().await;
    let tables = case.tables();
    let policy = tables.policy_table();
    let created = policy.create(clause(r#"{"policy_id":"p-created","policy_name":"created","version_number":1,"version_status":"production","is_latest":true,"guardrails_add":["guard-a"],"created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    assert_eq!(created.policy_id, "p-created");
    assert_eq!(created.description, None);
    assert_eq!(
        entries(&case.journal),
        vec![String::from("litellm_policytable")]
    );
    let generated = policy.create(clause(r#"{"policy_name":"generated","created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    assert!(!generated.policy_id.is_empty());
    assert_eq!(generated.version_number, Some(1_i32));
    assert_eq!(generated.version_status.as_deref(), Some("production"));
    assert_eq!(generated.is_latest, Some(true));
    assert_eq!(generated.condition, Some(JsonObject::new()));
    assert_eq!(generated.guardrails_add, Some(Vec::new()));
    assert_eq!(generated.guardrails_remove, Some(Vec::new()));
    case.close().await;
}

#[tokio::test]
async fn postgres_policy_update_and_bulk_delete_return_rows_and_counts() {
    let case = Case::start().await;
    let policy = case.tables().policy_table();
    policy.create(clause(r#"{"policy_id":"p-1","policy_name":"pii","created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    policy.create(clause(r#"{"policy_id":"p-2","policy_name":"pii","version_number":2,"created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    let updated = policy
        .update(
            clause(r#"{"policy_id":"p-1"}"#),
            clause(r#"{"description":"updated","updated_by":null,"is_latest":false}"#),
        )
        .await
        .unwrap();
    assert_eq!(updated.description.as_deref(), Some("updated"));
    assert_eq!(updated.updated_by, None);
    assert_eq!(
        policy
            .update_many(
                clause(r#"{"policy_name":"pii"}"#),
                clause(r#"{"is_latest":true}"#)
            )
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        policy
            .delete_many(clause(r#"{"policy_name":"pii"}"#))
            .await
            .unwrap(),
        2
    );
    case.close().await;
}

#[tokio::test]
async fn postgres_policy_delete_and_bulk_delete_return_rows_and_counts() {
    let case = Case::start().await;
    let policy = case.tables().policy_table();
    policy.create(clause(r#"{"policy_id":"p-1","policy_name":"pii","created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    policy.create(clause(r#"{"policy_id":"p-2","policy_name":"bulk","created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    assert_eq!(
        policy
            .delete(clause(r#"{"policy_id":"p-1"}"#))
            .await
            .unwrap()
            .unwrap()
            .policy_id,
        "p-1"
    );
    assert!(
        policy
            .delete(clause(r#"{"policy_id":"missing"}"#))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        policy
            .delete_many(clause(r#"{"policy_name":"bulk"}"#))
            .await
            .unwrap(),
        1
    );
    case.close().await;
}

#[tokio::test]
async fn postgres_attachment_create_applies_id_and_publishes() {
    let case = Case::start().await;
    let tables = case.tables();
    let attachments = tables.attachment_table();
    let created = attachments.create(clause(r#"{"attachment_id":"a-created","policy_name":"pii","teams":["team-a"],"keys":[],"models":[],"tags":["prod"],"priority":3,"is_default":true,"created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    assert_eq!(created.attachment_id, "a-created");
    assert_eq!(created.teams, vec![String::from("team-a")]);
    assert!(created.is_default);
    assert_eq!(
        entries(&case.journal),
        vec![String::from("litellm_policyattachmenttable")]
    );
    let generated = attachments.create(clause(r#"{"policy_name":"auto","teams":[],"keys":[],"models":[],"tags":[],"is_default":false,"created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    assert!(!generated.attachment_id.is_empty());
    assert_eq!(generated.scope, None);
    assert_eq!(generated.priority, None);
    case.close().await;
}

#[tokio::test]
async fn postgres_attachment_update_and_bulk_update_return_rows() {
    let case = Case::start().await;
    let attachments = case.tables().attachment_table();
    attachments.create(clause(r#"{"attachment_id":"a-1","policy_name":"pii","teams":[],"keys":[],"models":[],"tags":[],"created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    let updated = attachments
        .update(
            clause(r#"{"attachment_id":"a-1"}"#),
            clause(r#"{"tags":[],"priority":null,"is_default":false}"#),
        )
        .await
        .unwrap();
    assert!(updated.tags.is_empty());
    assert_eq!(updated.priority, None);
    assert_eq!(
        attachments
            .update_many(
                clause(r#"{"policy_name":"pii"}"#),
                clause(r#"{"priority":4}"#)
            )
            .await
            .unwrap(),
        1
    );
    case.close().await;
}

#[tokio::test]
async fn postgres_attachment_delete_and_bulk_delete_return_rows_and_counts() {
    let case = Case::start().await;
    let attachments = case.tables().attachment_table();
    attachments.create(clause(r#"{"attachment_id":"a-1","policy_name":"pii","teams":[],"keys":[],"models":[],"tags":[],"created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    attachments.create(clause(r#"{"attachment_id":"a-2","policy_name":"bulk","teams":[],"keys":[],"models":[],"tags":[],"created_at":"2026-03-01T10:00:00Z","updated_at":"2026-03-01T10:00:00Z"}"#)).await.unwrap();
    assert_eq!(
        attachments
            .delete(clause(r#"{"attachment_id":"a-1"}"#))
            .await
            .unwrap()
            .unwrap()
            .attachment_id,
        "a-1"
    );
    assert!(
        attachments
            .delete(clause(r#"{"attachment_id":"missing"}"#))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        attachments
            .delete_many(clause(r#"{"policy_name":"bulk"}"#))
            .await
            .unwrap(),
        1
    );
    case.close().await;
}

#[tokio::test]
async fn postgres_missing_connection_and_unsupported_clauses_are_reported() {
    let journal = Arc::new(Mutex::new(Vec::new()));
    let tables = PostgresPolicyTables {
        client: None,
        publish: recording_publisher(&journal),
    };
    assert!(matches!(
        tables.policy_table().find_many(None, None).await,
        Err(PostgresTableError::Table(TableError::Database(
            DbError::NoDbConnected
        )))
    ));
    let policy = tables.policy_table();
    assert_unsupported_clause(&policy, clause(r#"{"version_number":1}"#), "version_number").await;
    assert_unsupported_clause(&policy, clause(r#"{"bad-column":"x"}"#), "bad-column").await;
    assert_unsupported_clause(
        &policy,
        clause(r#"{"version_status":{"not":"x"}}"#),
        "version_status",
    )
    .await;
    assert_unsupported_clause(
        &policy,
        clause(r#"{"version_status":{"in":[1]}}"#),
        "version_status",
    )
    .await;
    assert!(entries(&journal).is_empty());
}

#[tokio::test]
async fn postgres_empty_clauses_and_filters_are_rejected() {
    let case = Case::start().await;
    let tables = case.tables();
    let policy = tables.policy_table();
    let attachment = tables.attachment_table();
    assert!(matches!(
        policy
            .update(PolicyClause::new(), clause(r#"{"description":"x"}"#))
            .await,
        Err(PostgresTableError::MissingFilter)
    ));
    assert!(matches!(
        policy.delete(PolicyClause::new()).await,
        Err(PostgresTableError::MissingFilter)
    ));
    assert!(matches!(
        policy
            .update(clause(r#"{"policy_id":"x"}"#), PolicyClause::new())
            .await,
        Err(PostgresTableError::NoColumns)
    ));
    assert!(matches!(
        attachment
            .update(clause(r#"{"attachment_id":"x"}"#), PolicyClause::new())
            .await,
        Err(PostgresTableError::NoColumns)
    ));
    assert!(matches!(
        attachment.delete(PolicyClause::new()).await,
        Err(PostgresTableError::MissingFilter)
    ));
    assert!(matches!(
        super::clauses::insert_sql("T", &PolicyClause::new(), "x"),
        Err(PostgresTableError::NoColumns)
    ));
    case.close().await;
}

#[tokio::test]
async fn postgres_policy_sync_loads_seeded_rows() {
    let case = seeded_case().await;
    let tables = case.tables();
    let policies = Mutex::new(PolicyRegistry::default());
    let store = PolicyStore {
        client: &tables,
        registry: &policies,
        now: fixed_now,
    };
    sync_policies_from_db(&store).await.unwrap();
    assert_policy_sync(&policies);
    case.close().await;
}

#[tokio::test]
async fn postgres_attachment_sync_loads_seeded_rows() {
    let case = seeded_case().await;
    let tables = case.tables();
    let attachments = Mutex::new(AttachmentRegistry::default());
    let store = AttachmentStore {
        client: &tables,
        registry: &attachments,
        now: fixed_now,
    };
    sync_attachments_from_db(&store).await.unwrap();
    assert_attachment_sync(&attachments);
    case.close().await;
}
