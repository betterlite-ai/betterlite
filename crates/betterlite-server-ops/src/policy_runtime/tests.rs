#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_config::sections::guardrail_params::records::{
    Guardrail, GuardrailDefinitionLocation,
};
use betterlite_config::sections::policy_engine::{Settings, decode_policy_settings};
use betterlite_db::policy_persistence::attachment_row::{AttachmentRow, AttachmentTableSource};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::registry::PolicySource;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyOrder, PolicyRow, PolicyTable, PolicyTableSource,
};
use betterlite_policy::startup::{PolicyInitOptions, PolicyStartupError};
use betterlite_policy::validation::lookup::GuardrailRegistry as _;
use betterlite_policy::values::PolicyAttachment;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use betterlite_server_guardrails::guardrail_ports::tool_policy::{
    AuthToolNames, StoreToolPolicies,
};
use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use indexmap::IndexMap;

use super::PolicyRuntime;
use super::PolicyRuntimeError;
use super::persistence::{Database, PolicyStorage};
use super::validator::LiveGuardrails;
use crate::policy_inspect_routes::PolicyInspectState;

const BEDROCK: &str = r#"{"guardrail":"bedrock","mode":"pre_call"}"#;
const POLICIES: &str = "model_list: []\npolicies:\n  strict:\n    description: strict checks\n    guardrails:\n      add: [pii]\n  legacy:\n    guardrails: [pii]\npolicy_attachments:\n  - policy: strict\n    scope: '*'\n";
const DB_POLICY: &str = r#"{"policy_id":"db-1","policy_name":"db-only","version_status":"production","guardrails_add":["pii"],"created_at":"2026-01-02T03:04:05Z","updated_at":"2026-01-02T03:04:05Z"}"#;

type Runtime = PolicyRuntime<DatabaseGuardrailRows, RecordingTables>;
type Reader = PolicyInspectState<LiveGuardrails<DatabaseGuardrailRows>, Arc<RecordingTables>>;

#[derive(Debug, thiserror::Error)]
#[error("the recording table only lists rows")]
struct ListOnly;

// the database refresh only lists rows: production policies by status, then the draft and published ones by id
struct RecordingTables {
    policies: Vec<PolicyRow>,
    attachments: Vec<AttachmentRow>,
}

struct RecordingTable<Row> {
    rows: Vec<Row>,
}

impl PolicyStorage for RecordingTables {
    fn tables(&self) -> impl PolicyTableSource + AttachmentTableSource {
        self
    }
}

impl PolicyTableSource for &RecordingTables {
    type Table = RecordingTable<PolicyRow>;

    fn policy_table(&self) -> Self::Table {
        RecordingTable {
            rows: self.policies.clone(),
        }
    }
}

impl AttachmentTableSource for &RecordingTables {
    type Table = RecordingTable<AttachmentRow>;

    fn attachment_table(&self) -> Self::Table {
        RecordingTable {
            rows: self.attachments.clone(),
        }
    }
}

impl<Row> PolicyTable<Row> for RecordingTable<Row>
where
    Row: Clone + Send + Sync + 'static,
{
    type Failure = ListOnly;

    fn create(&self, _data: PolicyClause) -> impl Future<Output = Result<Row, ListOnly>> + Send {
        ready(Err(ListOnly))
    }

    fn find_unique(
        &self,
        _filter: PolicyClause,
    ) -> impl Future<Output = Result<Option<Row>, ListOnly>> + Send {
        ready(Err(ListOnly))
    }

    fn find_many(
        &self,
        filter: Option<PolicyClause>,
        _order: Option<PolicyOrder>,
    ) -> impl Future<Output = Result<Vec<Row>, ListOnly>> + Send {
        let status = filter
            .as_ref()
            .and_then(|clause| clause.get("version_status"));
        if matches!(status, Some(JsonValue::Object(_))) {
            return ready(Ok(Vec::new()));
        }
        ready(Ok(self.rows.clone()))
    }

    fn update(
        &self,
        _filter: PolicyClause,
        _data: PolicyClause,
    ) -> impl Future<Output = Result<Row, ListOnly>> + Send {
        ready(Err(ListOnly))
    }

    fn update_many(
        &self,
        _filter: PolicyClause,
        _data: PolicyClause,
    ) -> impl Future<Output = Result<usize, ListOnly>> + Send {
        ready(Err(ListOnly))
    }

    fn delete(
        &self,
        _filter: PolicyClause,
    ) -> impl Future<Output = Result<Option<Row>, ListOnly>> + Send {
        ready(Err(ListOnly))
    }

    fn delete_many(
        &self,
        _filter: PolicyClause,
    ) -> impl Future<Output = Result<usize, ListOnly>> + Send {
        ready(Err(ListOnly))
    }
}

fn guardrail_runtime() -> Arc<GuardrailRuntime<DatabaseGuardrailRows>> {
    let policies = Arc::new(StoreToolPolicies {
        registry: Arc::default(),
    });
    let factories = GuardrailFactories::new(policies, Arc::new(AuthToolNames::new().unwrap()));
    let handler = InMemoryGuardrailHandler::new(
        factories,
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
        HandlerSettings {
            strict_modes: true,
            global_skip_tool_message: false,
        },
    );
    let rows = DatabaseGuardrailRows::new(
        Arc::default(),
        Arc::default(),
        Arc::default(),
        redis_config_change_publisher(None),
    );
    Arc::new(GuardrailRuntime::new(handler, GuardrailRegistry::new(rows)))
}

async fn register(guardrails: &GuardrailRuntime<DatabaseGuardrailRows>, name: &str) {
    let guardrail = Guardrail {
        guardrail_id: None,
        guardrail_name: name.to_owned(),
        litellm_params: decode_litellm_params(BEDROCK.as_bytes()).unwrap(),
        guardrail_info: None,
        policy_template: None,
        created_at: None,
        updated_at: None,
        team_id: None,
    };
    initialize_guardrail(
        guardrails.handler(),
        guardrail,
        GuardrailDefinitionLocation::Config,
    )
    .await
    .unwrap();
}

async fn runtime_with(guardrail: &str, persistence: Option<Arc<RecordingTables>>) -> Runtime {
    let guardrails = guardrail_runtime();
    register(&guardrails, guardrail).await;
    PolicyRuntime::new(guardrails, persistence)
}

fn settings(source: &str) -> Settings {
    decode_policy_settings(source.as_bytes(), &BTreeMap::<String, String>::new()).unwrap()
}

// a reader built the way a route state is, from clones of the runtime's handles
fn reader(runtime: &Runtime) -> Reader {
    PolicyInspectState::new(
        Arc::clone(&runtime.policies),
        Arc::clone(&runtime.attachments),
        runtime.validator.clone(),
        runtime.persistence.as_ref().map(Arc::clone),
    )
}

fn policy_names(reader: &Reader) -> Vec<String> {
    let registry = reader
        .policies
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    registry.policies.keys().cloned().collect()
}

fn attachments(reader: &Reader) -> Vec<PolicyAttachment> {
    let registry = reader
        .attachments
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    registry.attachments.clone()
}

fn attachment(policy: &str, scope: Option<&str>) -> PolicyAttachment {
    PolicyAttachment {
        policy: policy.to_owned(),
        scope: scope.map(str::to_owned),
        teams: None,
        keys: None,
        models: None,
        tags: None,
        priority: None,
        default: false,
    }
}

fn instant() -> DateTime<Utc> {
    DateTime::from_timestamp(1_767_323_045, 0).unwrap()
}

fn stored_attachment() -> AttachmentRow {
    AttachmentRow {
        attachment_id: "attachment-1".to_owned(),
        policy_name: "db-only".to_owned(),
        scope: None,
        teams: vec!["eng".to_owned()],
        keys: Vec::new(),
        models: Vec::new(),
        tags: Vec::new(),
        priority: None,
        is_default: false,
        created_at: instant(),
        updated_at: instant(),
        created_by: None,
        updated_by: None,
    }
}

#[tokio::test]
async fn startup_and_reader_share_state() {
    let runtime = runtime_with("pii", None).await;
    let before = reader(&runtime);
    let validation = runtime.init_policies(&settings(POLICIES)).await.unwrap();
    assert!(validation.valid);
    assert_eq!(policy_names(&before), ["legacy", "strict"]);
    let registry = before
        .policies
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let strict = &registry.policies["strict"];
    assert_eq!(strict.guardrails.add, Some(vec!["pii".to_owned()]));
    assert_eq!(strict.description.as_deref(), Some("strict checks"));
    let legacy = &registry.policies["legacy"];
    assert_eq!(legacy.guardrails.add, Some(vec!["pii".to_owned()]));
    assert_eq!(registry.sources.get("strict"), Some(&PolicySource::Config));
    assert!(registry.initialized);
    drop(registry);
    assert_eq!(attachments(&before), [attachment("strict", Some("*"))]);
    let after = reader(&runtime);
    assert_eq!(policy_names(&after), ["legacy", "strict"]);
}

#[tokio::test]
async fn guardrail_reads_live_names() {
    let runtime = runtime_with("other", None).await;
    let error = runtime
        .init_policies(&settings(POLICIES))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            PolicyRuntimeError::Startup {
                source: PolicyStartupError::ValidationFailed { count: 2, .. }
            }
        ),
        "{error:?}"
    );
    assert!(policy_names(&reader(&runtime)).is_empty());
    let guardrails = Arc::clone(&runtime.validator.guardrails.runtime);
    register(&guardrails, "pii").await;
    let names = runtime.validator.get_available_guardrails();
    assert_eq!(
        names,
        BTreeSet::from(["other".to_owned(), "pii".to_owned()])
    );
    runtime.init_policies(&settings(POLICIES)).await.unwrap();
    assert_eq!(policy_names(&reader(&runtime)), ["legacy", "strict"]);
    let writing = guardrails.handler().write().await;
    runtime
        .validator
        .guardrails
        .list_guardrail_names()
        .unwrap_err();
    drop(writing);
}

#[tokio::test]
async fn startup_waits_for_guardrail_writes() {
    let runtime = runtime_with("other", None).await;
    let handler = runtime.validator.guardrails.runtime.handler();
    let writing = handler.write().await;
    assert!(runtime.startup().now_or_never().is_none());
    drop(writing);
    let startup = runtime.startup().await;
    let mut queued = Box::pin(handler.write());
    assert!(queued.as_mut().now_or_never().is_none());
    assert_eq!(
        startup.validator.get_available_guardrails(),
        BTreeSet::from(["other".to_owned()])
    );
}

#[tokio::test]
async fn refresh_reuses_handles() {
    let tables = RecordingTables {
        policies: vec![serde_json::from_str(DB_POLICY).unwrap()],
        attachments: vec![stored_attachment()],
    };
    let runtime = runtime_with("pii", Some(Arc::new(tables))).await;
    let before = reader(&runtime);
    runtime.init_policies(&settings(POLICIES)).await.unwrap();
    assert!(before.validator.database.is_some());
    assert!(before.validator.router.is_none());
    let startup = runtime.startup().await;
    assert!(Arc::ptr_eq(
        startup.validator.database.as_ref().unwrap(),
        before.validator.database.as_ref().unwrap()
    ));
    assert!(startup.validator.router.is_none());
    drop(startup);
    let sync = before.sync.as_ref().unwrap();
    sync.sync_policies().await.unwrap();
    assert_eq!(policy_names(&before), ["db-only", "legacy", "strict"]);
    assert_eq!(attachments(&before), [attachment("strict", Some("*"))]);
    sync.sync_attachments().await.unwrap();
    assert_eq!(policy_names(&before), ["db-only", "legacy", "strict"]);
    let registry = before
        .policies
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(registry.sources.get("db-only"), Some(&PolicySource::Db));
    assert_eq!(registry.sources.get("strict"), Some(&PolicySource::Config));
    drop(registry);
    let mut synced = attachment("db-only", None);
    synced.teams = Some(vec!["eng".to_owned()]);
    assert_eq!(
        attachments(&before),
        [attachment("strict", Some("*")), synced]
    );
}

#[tokio::test]
async fn no_database_keeps_config() {
    let runtime = runtime_with("pii", None).await;
    assert!(runtime.persistence.is_none());
    assert!(runtime.validator.database.is_none());
    assert!(runtime.validator.router.is_none());
    let validation = runtime.init_policies(&settings(POLICIES)).await.unwrap();
    assert!(validation.valid);
    let before = reader(&runtime);
    assert_eq!(policy_names(&before), ["legacy", "strict"]);
    let configured: Vec<_> = {
        let registry = before
            .policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        registry.config_policies.keys().cloned().collect()
    };
    assert_eq!(configured, ["legacy", "strict"]);
    assert_eq!(attachments(&before), [attachment("strict", Some("*"))]);
    let empty = runtime
        .init_policies(&settings("model_list: []\n"))
        .await
        .unwrap();
    assert!(empty.valid);
    assert!(policy_names(&before).is_empty());
    assert_eq!(attachments(&before), [attachment("strict", Some("*"))]);
}

#[tokio::test]
async fn attachment_failure_keeps_state() {
    let runtime = runtime_with("pii", None).await;
    let before = reader(&runtime);
    runtime.init_policies(&settings(POLICIES)).await.unwrap();
    let replacement =
        IndexMap::from([("replacement".to_owned(), JsonValue::Object(BTreeMap::new()))]);
    let broken = [JsonValue::Object(BTreeMap::from([(
        "policy".to_owned(),
        JsonValue::Bool(true),
    )]))];
    let options = PolicyInitOptions {
        validate_db: false,
        fail_on_error: true,
    };
    let error = runtime
        .startup()
        .await
        .init_policies(&replacement, Some(&broken), options)
        .unwrap_err();
    assert!(
        matches!(error, PolicyStartupError::LoadAttachments { .. }),
        "{error:?}"
    );
    assert_eq!(policy_names(&before), ["replacement"]);
    assert_eq!(attachments(&before), [attachment("strict", Some("*"))]);
}

#[tokio::test]
async fn disconnected_store_reports_both_refresh_failures() {
    let database = Database {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::default(),
    };
    let runtime = PolicyRuntime::new(guardrail_runtime(), Some(Arc::new(database)));
    let sync = runtime.persistence.as_ref().unwrap();
    let policy = sync.sync_policies().await.unwrap_err();
    assert!(
        policy.to_string().contains("syncing policies from DB"),
        "{policy}"
    );
    let attachment = sync.sync_attachments().await.unwrap_err();
    assert!(
        attachment
            .to_string()
            .contains("syncing attachments from DB"),
        "{attachment}"
    );
}
