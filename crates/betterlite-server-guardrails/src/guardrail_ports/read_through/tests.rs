#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::future::{Future, ready};
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_registry::rows::{
    GuardrailRow, GuardrailRows, GuardrailUpdate, NewGuardrailRow, RowsError,
};
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::tool_policy::{RequestToolNames, ToolPolicyLookup};
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use betterlite_server_base::registry_read_through::lookup::GuardrailLookup as _;
use betterlite_server_base::registry_read_through::resyncs::{
    DbObjects, GuardrailSync as _, ObjectType,
};
use betterlite_server_base::registry_read_through::{Resync as _, ResyncError};
use chrono::NaiveDateTime;
use tokio::time::advance;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};

use super::{
    RuntimeGuardrailLookup, RuntimeGuardrailResync, RuntimeGuardrailSync, guardrail_read_through,
};

const BEDROCK_PARAMS: &str = r#"{"guardrail":"bedrock","mode":"pre_call"}"#;
const GRAYSWAN_PARAMS: &str = r#"{"guardrail":"grayswan","mode":"pre_call"}"#;

struct NoPolicies;

impl ToolPolicyLookup for NoPolicies {
    fn is_initialized(&self) -> bool {
        false
    }

    fn effective_policies(
        &self,
        _tool_names: &[String],
        _key_permission_id: Option<&str>,
        _team_permission_id: Option<&str>,
    ) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    fn output_policy(&self, _tool_name: &str) -> String {
        String::new()
    }
}

struct NoNames;

impl RequestToolNames for NoNames {
    fn names(&self, _route: &str, _request_data: &BTreeMap<String, GuardrailValue>) -> Vec<String> {
        Vec::new()
    }
}

fn handler() -> InMemoryGuardrailHandler {
    let factories = GuardrailFactories::new(Arc::new(NoPolicies), Arc::new(NoNames));
    let settings = HandlerSettings {
        strict_modes: true,
        global_skip_tool_message: false,
    };
    InMemoryGuardrailHandler::new(
        factories,
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
        settings,
    )
}

fn stamp(value: &str) -> Timestamp {
    Timestamp::Naive(NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S").expect("a stamp"))
}

fn row(id: &str, name: &str, params: &str, status: &str) -> GuardrailRow {
    GuardrailRow {
        guardrail_id: id.to_owned(),
        guardrail_name: name.to_owned(),
        litellm_params: Some(params.to_owned()),
        guardrail_info: Some("{}".to_owned()),
        team_id: None,
        status: status.to_owned(),
        created_at: stamp("2026-01-02T03:04:05"),
        updated_at: stamp("2026-01-02T03:04:05"),
    }
}

struct FakeRows {
    by_name: Mutex<VecDeque<Result<Option<GuardrailRow>, RowsError>>>,
    active: Vec<GuardrailRow>,
    queries: Arc<Mutex<Vec<String>>>,
    active_reads: Arc<AtomicUsize>,
}

impl GuardrailRows for FakeRows {
    fn create(
        &self,
        _row: NewGuardrailRow,
    ) -> impl Future<Output = Result<GuardrailRow, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }

    fn delete(&self, _guardrail_id: &str) -> impl Future<Output = Result<(), RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }

    fn update(
        &self,
        _guardrail_id: &str,
        _row: GuardrailUpdate,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }

    fn find_active(&self) -> impl Future<Output = Result<Vec<GuardrailRow>, RowsError>> + Send {
        self.active_reads.fetch_add(1, Ordering::SeqCst);
        ready(Ok(self.active.clone()))
    }

    fn find_by_id(
        &self,
        _guardrail_id: &str,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }

    fn find_by_name(
        &self,
        guardrail_name: &str,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        self.queries.lock().unwrap().push(guardrail_name.to_owned());
        ready(
            self.by_name
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted find_by_name"),
        )
    }
}

type ScriptedRows = Vec<Result<Option<GuardrailRow>, RowsError>>;
type TestRuntime = Arc<GuardrailRuntime<FakeRows>>;
type RecordedQueries = Arc<Mutex<Vec<String>>>;
type ActiveReads = Arc<AtomicUsize>;
type RuntimeFixture = (TestRuntime, RecordedQueries, ActiveReads);

fn runtime_with(responses: ScriptedRows) -> RuntimeFixture {
    runtime_with_active(responses, Vec::new())
}

fn runtime_with_active(responses: ScriptedRows, active: Vec<GuardrailRow>) -> RuntimeFixture {
    let queries = Arc::new(Mutex::new(Vec::new()));
    let active_reads = Arc::new(AtomicUsize::new(0));
    let rows = FakeRows {
        by_name: Mutex::new(VecDeque::from(responses)),
        active,
        queries: Arc::clone(&queries),
        active_reads: Arc::clone(&active_reads),
    };
    let runtime = Arc::new(GuardrailRuntime::new(
        handler(),
        GuardrailRegistry::new(rows),
    ));
    (runtime, queries, active_reads)
}

fn runtime_sync(runtime: &TestRuntime) -> RuntimeGuardrailSync<FakeRows> {
    RuntimeGuardrailSync {
        runtime: Arc::clone(runtime),
    }
}

fn runtime_lookup(runtime: &TestRuntime) -> RuntimeGuardrailLookup<FakeRows> {
    RuntimeGuardrailLookup {
        runtime: Arc::clone(runtime),
    }
}

#[derive(Clone, Copy)]
enum DbMode {
    Enabled,
    Disabled,
}

struct FakeDbObjects {
    mode: DbMode,
    checked: Arc<Mutex<Vec<ObjectType>>>,
}

impl FakeDbObjects {
    fn new(mode: DbMode) -> (Self, Arc<Mutex<Vec<ObjectType>>>) {
        let checked = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                mode,
                checked: Arc::clone(&checked),
            },
            checked,
        )
    }
}

impl DbObjects for FakeDbObjects {
    fn has_client(&self) -> bool {
        true
    }

    fn store_model_in_db(&self) -> bool {
        true
    }

    fn should_load(&self, object_type: ObjectType) -> bool {
        self.checked.lock().unwrap().push(object_type);
        matches!(self.mode, DbMode::Enabled)
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_poisoned| io::Error::other("poisoned"))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture() -> (Captured, DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (captured, set_default(subscriber))
}

fn logged(captured: &Captured) -> String {
    String::from_utf8(captured.0.lock().unwrap().clone()).unwrap()
}

#[tokio::test]
async fn read_through_find_active_returns_the_active_row() {
    let stored = row("g-1", "pii-guard", BEDROCK_PARAMS, "active");
    let (runtime, queries, active_reads) = runtime_with(vec![Ok(Some(stored.clone()))]);
    let sync = RuntimeGuardrailSync { runtime };
    let found = sync.find_active("pii-guard").await.unwrap();
    assert_eq!(found, Some(stored));
    assert_eq!(
        queries.lock().unwrap().clone(),
        vec!["pii-guard".to_owned()]
    );
    assert_eq!(active_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn read_through_find_active_answers_none_for_an_inactive_row() {
    let stored = row("g-1", "pii-guard", BEDROCK_PARAMS, "inactive");
    let (runtime, queries, _) = runtime_with(vec![Ok(Some(stored))]);
    let sync = RuntimeGuardrailSync { runtime };
    let found = sync.find_active("pii-guard").await.unwrap();
    assert!(found.is_none());
    assert_eq!(queries.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn read_through_find_active_answers_none_for_a_missing_row() {
    let (runtime, queries, _) = runtime_with(vec![Ok(None)]);
    let sync = RuntimeGuardrailSync { runtime };
    let found = sync.find_active("pii-guard").await.unwrap();
    assert!(found.is_none());
    assert_eq!(queries.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn read_through_find_active_maps_a_rows_failure() {
    let (runtime, queries, _) = runtime_with(vec![Err(RowsError::MissingRow)]);
    let sync = RuntimeGuardrailSync { runtime };
    let error = sync.find_active("pii-guard").await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "the registry resync failed: Error getting guardrail from DB: guardrail row is missing"
    );
    let ResyncError::Guardrail { source } = error else {
        panic!("a rows failure keeps its typed registry source");
    };
    assert!(matches!(&source, RegistryError::Database { .. }));
    assert_eq!(
        Error::source(&source)
            .expect("the rows error stays in the source chain")
            .to_string(),
        "guardrail row is missing"
    );
    assert_eq!(queries.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn read_through_malformed_other_row_does_not_hide_the_active_row() {
    let good = row("g-1", "pii-guard", BEDROCK_PARAMS, "active");
    let broken = row("g-2", "broken-guard", "{not json", "active");
    let (runtime, queries, active_reads) = runtime_with_active(vec![Ok(Some(good))], vec![broken]);
    let (db_objects, checked) = FakeDbObjects::new(DbMode::Enabled);
    let read_through = guardrail_read_through(Arc::clone(&runtime), db_objects);
    assert!(read_through.attempt("pii-guard").await);
    assert_eq!(queries.lock().unwrap().len(), 1);
    assert_eq!(active_reads.load(Ordering::SeqCst), 0);
    assert_eq!(
        checked.lock().unwrap().clone(),
        vec![ObjectType::Guardrails]
    );
    assert!(
        RuntimeGuardrailLookup { runtime }
            .initialized("pii-guard")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn read_through_load_row_synchronizes_and_finds_the_callback() {
    let (runtime, _, _) = runtime_with(Vec::new());
    let stored = row("g-1", "pii-guard", BEDROCK_PARAMS, "active");
    assert!(runtime_sync(&runtime).load_row(stored).await);
    let held = runtime.handler().read().await;
    let guardrail = held.get_guardrail_by_id("g-1").unwrap();
    assert_eq!(guardrail.guardrail_name, "pii-guard");
    assert_eq!(
        held.get_source("g-1"),
        Some(GuardrailDefinitionLocation::Db)
    );
    let initialized = runtime
        .registry()
        .get_initialized_guardrail_callback(&held, "pii-guard");
    drop(held);
    assert!(initialized.is_some());
}

#[tokio::test]
async fn read_through_load_row_logs_a_decode_error_and_answers_false() {
    let (runtime, _, _) = runtime_with(Vec::new());
    let broken = row("g-1", "pii-guard", "{not json", "active");
    let (captured, _guard) = capture();
    assert!(!runtime_sync(&runtime).load_row(broken).await);
    let written = logged(&captured);
    assert!(written.contains("WARN"));
    assert!(written.contains("guardrail_name=pii-guard"));
    assert!(written.contains("could not decode"));
    let held = runtime.handler().read().await;
    assert!(held.get_guardrail_by_id("g-1").is_none());
    assert_eq!(held.all_callbacks().count(), 0);
}

#[tokio::test]
async fn read_through_load_row_logs_a_sync_error_and_answers_false() {
    let (runtime, _, _) = runtime_with(Vec::new());
    let unsupported = row("g-1", "pii-guard", GRAYSWAN_PARAMS, "active");
    let (captured, _guard) = capture();
    assert!(!runtime_sync(&runtime).load_row(unsupported).await);
    let written = logged(&captured);
    assert!(written.contains("WARN"));
    assert!(written.contains("guardrail_name=pii-guard"));
    assert!(written.contains("could not synchronize"));
    let held = runtime.handler().read().await;
    assert_eq!(held.list_in_memory_guardrails().len(), 0);
    assert_eq!(held.all_callbacks().count(), 0);
}

#[tokio::test]
async fn read_through_load_row_answers_false_without_an_initialized_callback() {
    let (runtime, _, _) = runtime_with(Vec::new());
    let unidentified = row("", "pii-guard", BEDROCK_PARAMS, "active");
    assert!(!runtime_sync(&runtime).load_row(unidentified).await);
    let held = runtime.handler().read().await;
    let callback = runtime
        .registry()
        .get_initialized_guardrail_callback(&held, "pii-guard");
    drop(held);
    assert!(callback.is_none());
}

#[tokio::test]
async fn read_through_lookup_returns_the_initialized_callback_arc() {
    let (runtime, _, _) = runtime_with(Vec::new());
    let stored = row("g-1", "pii-guard", BEDROCK_PARAMS, "active");
    assert!(runtime_sync(&runtime).load_row(stored).await);
    let lookup = runtime_lookup(&runtime);
    let callback = lookup.initialized("pii-guard").await.unwrap();
    let stored_callback = {
        let held = runtime.handler().read().await;
        runtime
            .registry()
            .get_initialized_guardrail_callback(&held, "pii-guard")
            .unwrap()
    };
    assert!(Arc::ptr_eq(&callback, &stored_callback));
    assert_eq!(
        callback.base.settings.guardrail_name.as_deref(),
        Some("pii-guard")
    );
    assert!(lookup.initialized("other").await.is_none());
}

#[tokio::test]
async fn read_through_lookup_releases_the_handler_read_lock() {
    let (runtime, _, _) = runtime_with(Vec::new());
    let stored = row("g-1", "pii-guard", BEDROCK_PARAMS, "active");
    assert!(runtime_sync(&runtime).load_row(stored).await);
    let callback = runtime_lookup(&runtime)
        .initialized("pii-guard")
        .await
        .unwrap();
    let guard = runtime.handler().try_write().unwrap();
    assert_eq!(
        callback.base.settings.guardrail_name.as_deref(),
        Some("pii-guard")
    );
    drop(guard);
}

#[tokio::test]
async fn read_through_attempt_loads_the_active_row_and_the_lookup_finds_it() {
    let stored = row("g-1", "pii-guard", BEDROCK_PARAMS, "active");
    let (runtime, queries, active_reads) = runtime_with(vec![Ok(Some(stored))]);
    let (db_objects, checked) = FakeDbObjects::new(DbMode::Enabled);
    let read_through = guardrail_read_through(Arc::clone(&runtime), db_objects);
    assert!(read_through.attempt("pii-guard").await);
    assert_eq!(
        queries.lock().unwrap().clone(),
        vec!["pii-guard".to_owned()]
    );
    assert_eq!(active_reads.load(Ordering::SeqCst), 0);
    assert_eq!(
        checked.lock().unwrap().clone(),
        vec![ObjectType::Guardrails]
    );
    let callback = RuntimeGuardrailLookup { runtime }
        .initialized("pii-guard")
        .await
        .unwrap();
    assert_eq!(
        callback.base.settings.guardrail_name.as_deref(),
        Some("pii-guard")
    );
}

#[tokio::test]
async fn read_through_attempt_skips_the_database_when_disabled() {
    let stored = row("g-1", "pii-guard", BEDROCK_PARAMS, "active");
    let (runtime, queries, _) = runtime_with(vec![Ok(Some(stored))]);
    let (db_objects, checked) = FakeDbObjects::new(DbMode::Disabled);
    let read_through = guardrail_read_through(Arc::clone(&runtime), db_objects);
    assert!(!read_through.attempt("pii-guard").await);
    assert!(queries.lock().unwrap().is_empty());
    assert_eq!(
        checked.lock().unwrap().clone(),
        vec![ObjectType::Guardrails]
    );
    assert!(
        RuntimeGuardrailLookup { runtime }
            .initialized("pii-guard")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn read_through_attempt_does_not_load_an_inactive_row() {
    let inactive = row("g-1", "pii-guard", BEDROCK_PARAMS, "inactive");
    let (runtime, queries, _) = runtime_with(vec![Ok(Some(inactive))]);
    let (db_objects, _) = FakeDbObjects::new(DbMode::Enabled);
    let read_through = guardrail_read_through(Arc::clone(&runtime), db_objects);
    assert!(!read_through.attempt("pii-guard").await);
    assert_eq!(queries.lock().unwrap().len(), 1);
    let held = runtime.handler().read().await;
    assert_eq!(held.list_in_memory_guardrails().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn read_through_attempt_retries_after_a_decode_error() {
    let broken = row("g-1", "pii-guard", "{not json", "active");
    let corrected = row("g-1", "pii-guard", BEDROCK_PARAMS, "active");
    let (runtime, queries, _) = runtime_with(vec![Ok(Some(broken)), Ok(Some(corrected))]);
    let (db_objects, _) = FakeDbObjects::new(DbMode::Enabled);
    let read_through = guardrail_read_through(Arc::clone(&runtime), db_objects);
    let (captured, _guard) = capture();
    assert!(!read_through.attempt("pii-guard").await);
    assert_eq!(queries.lock().unwrap().len(), 1);
    let written = logged(&captured);
    assert!(written.contains("WARN"));
    assert!(written.contains("guardrail_name=pii-guard"));
    assert!(written.contains("could not decode"));
    assert!(read_through.attempt("pii-guard").await);
    assert_eq!(queries.lock().unwrap().len(), 2);
    assert!(
        RuntimeGuardrailLookup { runtime }
            .initialized("pii-guard")
            .await
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn read_through_attempt_retries_after_a_sync_error() {
    let unsupported = row("g-1", "pii-guard", GRAYSWAN_PARAMS, "active");
    let corrected = row("g-1", "pii-guard", BEDROCK_PARAMS, "active");
    let (runtime, queries, _) = runtime_with(vec![Ok(Some(unsupported)), Ok(Some(corrected))]);
    let (db_objects, _) = FakeDbObjects::new(DbMode::Enabled);
    let read_through = guardrail_read_through(Arc::clone(&runtime), db_objects);
    let (captured, _guard) = capture();
    assert!(!read_through.attempt("pii-guard").await);
    assert_eq!(queries.lock().unwrap().len(), 1);
    let written = logged(&captured);
    assert!(written.contains("WARN"));
    assert!(written.contains("guardrail_name=pii-guard"));
    assert!(written.contains("could not synchronize"));
    assert!(read_through.attempt("pii-guard").await);
    assert_eq!(queries.lock().unwrap().len(), 2);
    assert!(
        RuntimeGuardrailLookup { runtime }
            .initialized("pii-guard")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn read_through_resync_keeps_the_typed_decode_error() {
    let broken = row("g-1", "pii-guard", "{not json", "active");
    let (runtime, _, _) = runtime_with(vec![Ok(Some(broken))]);
    let (db_objects, _) = FakeDbObjects::new(DbMode::Enabled);
    let adapter = RuntimeGuardrailResync {
        sync: RuntimeGuardrailSync { runtime },
        db: db_objects,
    };
    let error = adapter.resync("pii-guard").await.unwrap_err();
    let ResyncError::Guardrail { source } = error else {
        panic!("a decode failure keeps its typed registry source");
    };
    assert!(matches!(&source, RegistryError::Params(_)));
}

#[tokio::test]
async fn read_through_resync_keeps_the_typed_sync_error() {
    let unsupported = row("g-1", "pii-guard", GRAYSWAN_PARAMS, "active");
    let (runtime, _, _) = runtime_with(vec![Ok(Some(unsupported))]);
    let (db_objects, _) = FakeDbObjects::new(DbMode::Enabled);
    let adapter = RuntimeGuardrailResync {
        sync: RuntimeGuardrailSync { runtime },
        db: db_objects,
    };
    let error = adapter.resync("pii-guard").await.unwrap_err();
    let ResyncError::Guardrail { source } = error else {
        panic!("a sync failure keeps its typed registry source");
    };
    assert!(matches!(&source, RegistryError::InitFailed { .. }));
    assert_eq!(
        Error::source(&source)
            .expect("the unsupported guardrail error stays in the source chain")
            .to_string(),
        "Unsupported guardrail: grayswan"
    );
}

#[tokio::test(start_paused = true)]
async fn read_through_missing_row_is_remembered_for_the_default_ttl() {
    let stored = row("g-1", "pii-guard", BEDROCK_PARAMS, "active");
    let (runtime, queries, _) = runtime_with(vec![Ok(None), Ok(Some(stored))]);
    let (db_objects, _) = FakeDbObjects::new(DbMode::Enabled);
    let read_through = guardrail_read_through(Arc::clone(&runtime), db_objects);
    assert!(!read_through.attempt("pii-guard").await);
    advance(Duration::from_millis(1999)).await;
    assert!(!read_through.attempt("pii-guard").await);
    assert_eq!(queries.lock().unwrap().len(), 1);
    advance(Duration::from_millis(2)).await;
    assert!(read_through.attempt("pii-guard").await);
    assert_eq!(queries.lock().unwrap().len(), 2);
    assert!(
        RuntimeGuardrailLookup { runtime }
            .initialized("pii-guard")
            .await
            .is_some()
    );
}
