#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "the postgres table tests walk whole table lifecycles against one fixture"
)]

use std::sync::{Arc, Mutex};

use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyOrder, PolicySort, PolicyTable as _, PolicyTableSource as _,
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
        PostgresPolicyTables::new(Some(client), recording_publisher(&self.journal))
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

#[tokio::test]
async fn postgres_sources_read_seeded_rows_with_clause_filters() {
    let case = Case::start().await;
    case.seed(POLICY_SEED).await;
    case.seed(ATTACHMENT_SEED).await;
    let tables = case.tables();
    let policy = tables.policy_table();
    let found_policy = policy
        .find_unique(clause(r#"{"policy_id": "p-1"}"#))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found_policy.policy_name, "pii");
    assert_eq!(found_policy.version_status.as_deref(), Some("production"));
    assert_eq!(found_policy.parent_version_id, None);
    assert_eq!(found_policy.inherit.as_deref(), Some("base"));
    assert_eq!(found_policy.description.as_deref(), Some("masks pii"));
    assert_eq!(
        found_policy.guardrails_add,
        Some(vec![String::from("presidio")])
    );
    assert_eq!(
        found_policy.guardrails_remove,
        Some(vec![String::from("legacy")])
    );
    assert_eq!(
        found_policy.condition,
        Some(JsonObject::from([(
            String::from("model"),
            JsonValue::String(String::from("gpt-4")),
        )]))
    );
    assert_eq!(found_policy.pipeline, None);
    assert_eq!(found_policy.created_at, at("2026-01-01T00:00:00Z"));
    assert_eq!(found_policy.published_at, Some(at("2026-01-01T00:00:00Z")));
    assert_eq!(found_policy.production_at, Some(at("2026-01-01T00:00:00Z")));
    assert!(
        policy
            .find_unique(clause(r#"{"policy_id": "missing"}"#))
            .await
            .unwrap()
            .is_none()
    );
    let policy_listed = policy
        .find_many(
            Some(clause(
                r#"{"version_status": {"in": ["production", "draft"]}}"#,
            )),
            Some(ordered("created_at", PolicySort::Desc)),
        )
        .await
        .unwrap();
    let policy_ids: Vec<&str> = policy_listed
        .iter()
        .map(|row| row.policy_id.as_str())
        .collect();
    assert_eq!(policy_ids, ["p-2", "p-1"]);
    let latest = policy
        .find_many(Some(clause(r#"{"is_latest": true}"#)), None)
        .await
        .unwrap();
    assert_eq!(latest.len(), 1);
    let unset = policy
        .find_many(Some(clause(r#"{"inherit": null}"#)), None)
        .await
        .unwrap();
    assert_eq!(unset[0].policy_id, "p-2");
    assert!(
        policy
            .find_many(Some(clause(r#"{"version_status": {"in": []}}"#)), None)
            .await
            .unwrap()
            .is_empty()
    );
    let all = policy
        .find_many(Some(PolicyClause::new()), Some(PolicyOrder::new()))
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert!(entries(&case.journal).is_empty());
    let attachment = tables.attachment_table();
    let found_attachment = attachment
        .find_unique(clause(r#"{"attachment_id": "a-1"}"#))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found_attachment.policy_name, "pii");
    assert_eq!(found_attachment.scope.as_deref(), Some("team"));
    assert_eq!(found_attachment.teams, vec![String::from("team-a")]);
    assert_eq!(found_attachment.keys, Vec::<String>::new());
    assert_eq!(found_attachment.models, vec![String::from("gpt-4")]);
    assert_eq!(found_attachment.tags, vec![String::from("prod")]);
    assert_eq!(found_attachment.priority, Some(5_i32));
    assert!(found_attachment.is_default);
    assert_eq!(found_attachment.created_at, at("2026-01-02T00:00:00Z"));
    let attachment_listed = attachment
        .find_many(None, Some(ordered("created_at", PolicySort::Desc)))
        .await
        .unwrap();
    let attachment_ids: Vec<&str> = attachment_listed
        .iter()
        .map(|row| row.attachment_id.as_str())
        .collect();
    assert_eq!(attachment_ids, ["a-1", "a-2"]);
    let defaults = attachment
        .find_many(Some(clause(r#"{"is_default": true}"#)), None)
        .await
        .unwrap();
    assert_eq!(defaults.len(), 1);
    assert!(entries(&case.journal).is_empty());
    case.close().await;
}

#[tokio::test]
async fn postgres_policy_table_creates_updates_and_deletes_rows() {
    let case = Case::start().await;
    let tables = case.tables();
    let policy = tables.policy_table();
    let created = policy
        .create(clause(
            r#"{"policy_id": "p-created", "policy_name": "created", "version_number": 1,
                "version_status": "production", "is_latest": true,
                "guardrails_add": ["guard-a"], "guardrails_remove": [],
                "condition": {"model": "gpt-4"},
                "created_at": "2026-03-01T10:00:00Z", "updated_at": "2026-03-01T10:00:00Z",
                "created_by": "creator", "updated_by": "creator"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(created.policy_id, "p-created");
    assert_eq!(created.description, None);
    assert_eq!(created.updated_by.as_deref(), Some("creator"));
    assert_eq!(
        entries(&case.journal),
        vec![String::from("litellm_policytable")]
    );
    let generated = policy
        .create(clause(
            r#"{"policy_name": "generated", "created_at": "2026-03-01T10:00:00Z",
                "updated_at": "2026-03-01T10:00:00Z"}"#,
        ))
        .await
        .unwrap();
    assert!(!generated.policy_id.is_empty());
    assert_eq!(generated.version_number, Some(1_i32));
    assert_eq!(generated.version_status.as_deref(), Some("production"));
    assert_eq!(generated.is_latest, Some(true));
    assert_eq!(generated.condition, Some(JsonObject::new()));
    assert_eq!(generated.guardrails_add, Some(Vec::new()));
    assert_eq!(generated.guardrails_remove, Some(Vec::new()));
    let updated = policy
        .update(
            clause(r#"{"policy_id": "p-created"}"#),
            clause(r#"{"description": "updated", "updated_by": null, "is_latest": false}"#),
        )
        .await
        .unwrap();
    assert_eq!(updated.description.as_deref(), Some("updated"));
    assert_eq!(updated.updated_by, None);
    assert_eq!(updated.is_latest, Some(false));
    let error = policy
        .update(
            clause(r#"{"policy_id": "missing"}"#),
            clause(r#"{"description": "x"}"#),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        PostgresTableError::Table(TableError::MissingRow)
    ));
    let changed = policy
        .update_many(
            clause(r#"{"policy_name": "generated"}"#),
            clause(r#"{"is_latest": false}"#),
        )
        .await
        .unwrap();
    assert_eq!(changed, 1);
    let deleted = policy
        .delete(clause(r#"{"policy_id": "p-created"}"#))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deleted.policy_id, "p-created");
    assert!(
        policy
            .delete(clause(r#"{"policy_id": "missing"}"#))
            .await
            .unwrap()
            .is_none()
    );
    let removed = policy
        .delete_many(clause(r#"{"policy_name": "generated"}"#))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(policy.find_many(None, None).await.unwrap().is_empty());
    assert_eq!(
        entries(&case.journal),
        vec![String::from("litellm_policytable"); 6]
    );
    case.close().await;
}

#[tokio::test]
async fn postgres_attachment_table_creates_updates_and_deletes_rows() {
    let case = Case::start().await;
    let tables = case.tables();
    let attachment = tables.attachment_table();
    let created = attachment
        .create(clause(
            r#"{"attachment_id": "a-created", "policy_name": "pii", "scope": null,
                "teams": ["team-a"], "keys": [], "models": [], "tags": ["prod"],
                "priority": 3, "is_default": true,
                "created_at": "2026-03-01T10:00:00Z", "updated_at": "2026-03-01T10:00:00Z",
                "created_by": "creator", "updated_by": null}"#,
        ))
        .await
        .unwrap();
    assert_eq!(created.attachment_id, "a-created");
    assert_eq!(created.teams, vec![String::from("team-a")]);
    assert!(created.is_default);
    assert_eq!(
        entries(&case.journal),
        vec![String::from("litellm_policyattachmenttable")]
    );
    let generated = attachment
        .create(clause(
            r#"{"policy_name": "auto", "teams": [], "keys": [], "models": [], "tags": [],
                "is_default": false, "created_at": "2026-03-01T10:00:00Z",
                "updated_at": "2026-03-01T10:00:00Z"}"#,
        ))
        .await
        .unwrap();
    assert!(!generated.attachment_id.is_empty());
    assert_eq!(generated.scope, None);
    assert_eq!(generated.priority, None);
    assert!(!generated.is_default);
    let updated = attachment
        .update(
            clause(r#"{"attachment_id": "a-created"}"#),
            clause(r#"{"tags": [], "priority": null, "is_default": false}"#),
        )
        .await
        .unwrap();
    assert!(updated.tags.is_empty());
    assert_eq!(updated.priority, None);
    assert!(!updated.is_default);
    let error = attachment
        .update(
            clause(r#"{"attachment_id": "missing"}"#),
            clause(r#"{"priority": 1}"#),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        PostgresTableError::Table(TableError::MissingRow)
    ));
    let changed = attachment
        .update_many(
            clause(r#"{"policy_name": "auto"}"#),
            clause(r#"{"priority": 4}"#),
        )
        .await
        .unwrap();
    assert_eq!(changed, 1);
    let deleted = attachment
        .delete(clause(r#"{"attachment_id": "a-created"}"#))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deleted.attachment_id, "a-created");
    assert!(
        attachment
            .delete(clause(r#"{"attachment_id": "missing"}"#))
            .await
            .unwrap()
            .is_none()
    );
    let removed = attachment
        .delete_many(clause(r#"{"policy_name": "auto"}"#))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(attachment.find_many(None, None).await.unwrap().is_empty());
    assert_eq!(
        entries(&case.journal),
        vec![String::from("litellm_policyattachmenttable"); 6]
    );
    case.close().await;
}

#[tokio::test]
async fn postgres_tables_report_connection_clause_and_manifest_errors() {
    let journal = Arc::new(Mutex::new(Vec::new()));
    let tables = PostgresPolicyTables::new(None, recording_publisher(&journal));
    let policy = tables.policy_table();
    let attachment = tables.attachment_table();
    let policy_error = policy.find_many(None, None).await.unwrap_err();
    assert!(matches!(
        policy_error,
        PostgresTableError::Table(TableError::Database(DbError::NoDbConnected))
    ));
    let attachment_error = attachment
        .find_unique(clause(r#"{"attachment_id": "a-1"}"#))
        .await
        .unwrap_err();
    assert!(matches!(
        attachment_error,
        PostgresTableError::Table(TableError::Database(DbError::NoDbConnected))
    ));
    assert!(matches!(
        policy
            .find_many(Some(clause(r#"{"version_number": 1}"#)), None)
            .await,
        Err(PostgresTableError::UnsupportedClause { clause }) if clause == "version_number"
    ));
    assert!(matches!(
        policy
            .find_many(Some(clause(r#"{"bad-column": "x"}"#)), None)
            .await,
        Err(PostgresTableError::UnsupportedClause { clause }) if clause == "bad-column"
    ));
    assert!(matches!(
        policy
            .find_many(Some(clause(r#"{"version_status": {"not": "x"}}"#)), None)
            .await,
        Err(PostgresTableError::UnsupportedClause { clause }) if clause == "version_status"
    ));
    assert!(matches!(
        policy
            .find_many(Some(clause(r#"{"version_status": {"in": [1]}}"#)), None)
            .await,
        Err(PostgresTableError::UnsupportedClause { clause }) if clause == "version_status"
    ));
    assert!(matches!(
        policy
            .find_many(
                Some(clause(
                    r#"{"version_status": {"in": ["a"], "extra": ["b"]}}"#
                )),
                None
            )
            .await,
        Err(PostgresTableError::UnsupportedClause { .. })
    ));
    assert!(matches!(
        policy
            .find_many(Some(clause(r#"{"version_status": {}}"#)), None)
            .await,
        Err(PostgresTableError::UnsupportedClause { .. })
    ));
    assert!(matches!(
        policy
            .find_many(Some(clause(r#"{"version_status": {"in": "a"}}"#)), None)
            .await,
        Err(PostgresTableError::UnsupportedClause { .. })
    ));
    assert!(matches!(
        policy.find_many(Some(PolicyClause::new()), Some(ordered("bad-column", PolicySort::Asc))).await,
        Err(PostgresTableError::UnsupportedClause { clause }) if clause == "bad-column"
    ));
    assert!(matches!(
        policy
            .update(PolicyClause::new(), clause(r#"{"description": "x"}"#))
            .await,
        Err(PostgresTableError::MissingFilter)
    ));
    assert!(matches!(
        policy.delete(PolicyClause::new()).await,
        Err(PostgresTableError::MissingFilter)
    ));
    assert!(matches!(
        policy
            .update(clause(r#"{"policy_id": "x"}"#), PolicyClause::new())
            .await,
        Err(PostgresTableError::NoColumns)
    ));
    assert!(matches!(
        attachment
            .update(clause(r#"{"attachment_id": "x"}"#), PolicyClause::new())
            .await,
        Err(PostgresTableError::NoColumns)
    ));
    assert!(matches!(
        super::clauses::insert_sql("T", &PolicyClause::new(), "x"),
        Err(PostgresTableError::NoColumns)
    ));
    assert!(matches!(
        attachment.delete(PolicyClause::new()).await,
        Err(PostgresTableError::MissingFilter)
    ));
    assert!(entries(&journal).is_empty());
}

#[tokio::test]
async fn postgres_sources_feed_policy_and_attachment_sync() {
    let case = Case::start().await;
    case.seed(POLICY_SEED).await;
    case.seed(ATTACHMENT_SEED).await;
    let tables = case.tables();
    let policies = Mutex::new(PolicyRegistry::default());
    let policy_store = PolicyStore {
        client: &tables,
        registry: &policies,
        now: fixed_now,
    };
    sync_policies_from_db(&policy_store).await.unwrap();
    {
        let loaded_policies = policies.lock().unwrap();
        assert!(loaded_policies.initialized);
        assert_eq!(loaded_policies.policies.len(), 1);
        assert_eq!(
            loaded_policies.policies["pii"].description.as_deref(),
            Some("masks pii")
        );
        assert!(loaded_policies.policies_by_id.contains_key("p-2"));
        drop(loaded_policies);
    };
    let attachments = Mutex::new(AttachmentRegistry::default());
    let attachment_store = AttachmentStore {
        client: &tables,
        registry: &attachments,
        now: fixed_now,
    };
    sync_attachments_from_db(&attachment_store).await.unwrap();
    {
        let loaded_attachments = attachments.lock().unwrap();
        assert!(loaded_attachments.initialized);
        assert_eq!(loaded_attachments.attachments.len(), 2);
        assert_eq!(loaded_attachments.attachments[0].policy, "pii");
        assert_eq!(loaded_attachments.attachments[0].priority, Some(5_i32));
        assert!(loaded_attachments.attachments[0].default);
        assert_eq!(
            loaded_attachments.attachments[0].scope.as_deref(),
            Some("team")
        );
        assert_eq!(
            loaded_attachments.attachments[0].teams,
            Some(vec![String::from("team-a")])
        );
        drop(loaded_attachments);
    };
    case.close().await;
}
