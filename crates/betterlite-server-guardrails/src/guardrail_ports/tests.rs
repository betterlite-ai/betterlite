#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_db::tool_records::records::{ToolInputPolicy, ToolOutputPolicy};
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::callback::CallbackSpec;
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_registry::rows::{
    GuardrailRow, GuardrailRows, GuardrailUpdate, NewGuardrailRow, RowsError,
};
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::tool_policy::{RequestToolNames as _, ToolPolicyLookup as _};
use betterlite_server_base::registry_read_through::lookup::GuardrailLookup as _;
use betterlite_server_base::registry_read_through::resyncs::{
    DbObjects, GuardrailSync as _, ObjectType,
};
use chrono::{DateTime, Utc};
use futures_util::future::join_all;
use rstest::rstest;
use tokio::time::advance;

use super::read_through::{RuntimeGuardrailLookup, RuntimeGuardrailSync, guardrail_read_through};
use super::tool_policy::{AuthToolNames, StoreToolPolicies};

#[test]
fn tool_policy_tracks_refresh() {
    let registry = Arc::new(Mutex::new(ToolPolicyRegistry::default()));
    let policies = StoreToolPolicies {
        registry: Arc::clone(&registry),
    };
    assert!(!policies.is_initialized());
    assert_eq!(policies.output_policy("search"), "untrusted");
    {
        let mut state = registry.lock().unwrap();
        state.initialized = true;
        state
            .output_policies
            .insert("search".to_owned(), ToolOutputPolicy::Trusted);
        state
            .input_policies
            .insert("write".to_owned(), ToolInputPolicy::Trusted);
    }
    assert!(policies.is_initialized());
    assert_eq!(policies.output_policy("search"), "trusted");
    assert_eq!(policies.output_policy("write"), "untrusted");
    assert_eq!(
        policies.effective_policies(&["write".to_owned(), "search".to_owned()], None, None),
        BTreeMap::from([
            ("write".to_owned(), "trusted".to_owned()),
            ("search".to_owned(), "untrusted".to_owned()),
        ])
    );
}

#[test]
fn tool_policy_permission_blocks() {
    let mut registry = ToolPolicyRegistry::default();
    registry
        .input_policies
        .insert("send".to_owned(), ToolInputPolicy::Trusted);
    registry
        .input_policies
        .insert("delete".to_owned(), ToolInputPolicy::Blocked);
    registry
        .blocked_tools_by_permission
        .insert("key".to_owned(), vec!["send".to_owned()]);
    registry
        .blocked_tools_by_permission
        .insert("team".to_owned(), vec!["fetch".to_owned()]);
    let policies = StoreToolPolicies {
        registry: Arc::new(Mutex::new(registry)),
    };
    let tools = ["send", "fetch", "delete"].map(str::to_owned);
    assert_eq!(
        policies.effective_policies(&tools, Some(" key "), Some("team")),
        BTreeMap::from([
            ("send".to_owned(), "blocked".to_owned()),
            ("fetch".to_owned(), "blocked".to_owned()),
            ("delete".to_owned(), "blocked".to_owned()),
        ])
    );
    assert_eq!(
        policies.effective_policies(&tools, None, None),
        BTreeMap::from([
            ("send".to_owned(), "trusted".to_owned()),
            ("fetch".to_owned(), "untrusted".to_owned()),
            ("delete".to_owned(), "blocked".to_owned()),
        ])
    );
}

#[rstest]
#[case::chat("/v1/chat/completions", &["nested", "legacy", "legacy"])]
#[case::deployment("/openai/deployments/test/chat/completions", &["nested", "legacy", "legacy"])]
#[case::responses("/v1/responses", &["top", "server"])]
#[case::anthropic("/v1/messages", &["top", "nested"])]
#[case::gemini("/v1beta/models/gemini:generateContent", &["declared"])]
#[case::mcp("/mcp/call_tool", &["direct"])]
#[case::other("/v1/embeddings", &[])]
#[case::unknown("/unknown", &[])]
fn tool_policy_route_names(#[case] route: &str, #[case] expected: &[&str]) {
    let data: BTreeMap<String, GuardrailValue> = serde_json::from_str(
        r#"{
        "tools":[
            {"type":"function","name":"top","function":{"name":"nested"}},
            {"type":"mcp","server_label":"server"},
            {"functionDeclarations":[{"name":"declared"}]}
        ],
        "functions":[{"name":"legacy"},{"name":"legacy"}],
        "name":"direct"
    }"#,
    )
    .unwrap();
    let names = AuthToolNames::new().unwrap();
    assert_eq!(names.names(route, &data), expected);
}

#[test]
fn tool_policy_bad_tool_list() {
    let names = AuthToolNames::new().unwrap();
    let data = BTreeMap::from([("tools".to_owned(), GuardrailValue::Boolean(true))]);
    assert!(names.names("/v1/chat/completions", &data).is_empty());
}

#[test]
fn tool_policy_oversized_route() {
    let names = AuthToolNames::new().unwrap();
    let data = BTreeMap::from([("name".to_owned(), GuardrailValue::Text("tool".to_owned()))]);
    assert!(names.names(&"x".repeat(4097), &data).is_empty());
}

struct Database {
    enabled: bool,
}

impl DbObjects for Database {
    fn has_client(&self) -> bool {
        true
    }

    fn store_model_in_db(&self) -> bool {
        true
    }

    fn should_load(&self, object_type: ObjectType) -> bool {
        assert_eq!(object_type, ObjectType::Guardrails);
        self.enabled
    }
}

#[derive(Clone, Default)]
struct Rows {
    entries: Arc<Mutex<Vec<GuardrailRow>>>,
    reads: Arc<AtomicUsize>,
}

impl GuardrailRows for Rows {
    fn create(
        &self,
        _row: NewGuardrailRow,
    ) -> impl Future<Output = Result<GuardrailRow, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }

    fn delete(&self, _id: &str) -> impl Future<Output = Result<(), RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }

    fn update(
        &self,
        _id: &str,
        _row: GuardrailUpdate,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }

    fn find_active(&self) -> impl Future<Output = Result<Vec<GuardrailRow>, RowsError>> + Send {
        self.reads.fetch_add(1, Ordering::Relaxed);
        ready(Ok(self
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|row| row.status == "active")
            .cloned()
            .collect()))
    }

    fn find_by_id(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }

    fn find_by_name(
        &self,
        _name: &str,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }
}

fn runtime(rows: &Rows) -> Arc<GuardrailRuntime<Rows>> {
    let factories = GuardrailFactories::new(
        Arc::new(StoreToolPolicies {
            registry: Arc::new(Mutex::new(ToolPolicyRegistry::default())),
        }),
        Arc::new(AuthToolNames::new().unwrap()),
    );
    let handler = InMemoryGuardrailHandler::new(
        factories,
        Box::new(BTreeMap::new()),
        HandlerSettings::default(),
    );
    Arc::new(GuardrailRuntime::new(
        handler,
        GuardrailRegistry::new(rows.clone()),
    ))
}

fn active(name: &str) -> GuardrailRow {
    let stamp = Timestamp::Naive(DateTime::<Utc>::UNIX_EPOCH.naive_utc());
    GuardrailRow {
        guardrail_id: format!("id-{name}"),
        guardrail_name: name.to_owned(),
        litellm_params: Some(r#"{"guardrail":"tool_policy","mode":"post_call"}"#.to_owned()),
        guardrail_info: None,
        team_id: Some("ops".to_owned()),
        status: "active".to_owned(),
        created_at: stamp,
        updated_at: stamp,
    }
}

#[tokio::test]
async fn read_through_active_name() {
    let rows = Rows::default();
    let runtime = runtime(&rows);
    let mut pending = active("pending");
    pending.status = "pending_review".to_owned();
    let mut wanted = active("wanted");
    wanted.guardrail_info = Some(r#"{"label":"keep"}"#.to_owned());
    rows.entries
        .lock()
        .unwrap()
        .extend([pending, active("other"), wanted]);
    let sync = RuntimeGuardrailSync {
        runtime: Arc::clone(&runtime),
    };
    assert!(sync.find_active("pending").await.unwrap().is_none());
    assert!(sync.find_active("id-wanted").await.unwrap().is_none());
    let row = sync.find_active("wanted").await.unwrap().unwrap();
    assert_eq!(row.guardrail_name, "wanted");
    assert_eq!(row.guardrail_id, "id-wanted");
    assert_eq!(row.team_id.as_deref(), Some("ops"));
    assert_eq!(row.status, "active");
    assert_eq!(row.guardrail_info.as_deref(), Some(r#"{"label":"keep"}"#));
    assert!(sync.load_row(row).await);
    let lookup = RuntimeGuardrailLookup::read(&runtime).await;
    assert!(lookup.initialized("other").is_none());
    let found = lookup.initialized("wanted").unwrap();
    assert!(matches!(&found.spec, CallbackSpec::ToolPolicy(_)));
    drop(lookup);
    assert_eq!(
        runtime.handler().read().await.get_source("id-wanted"),
        Some(GuardrailDefinitionLocation::Db)
    );
}

#[tokio::test]
async fn read_through_no_callback() {
    let sync = RuntimeGuardrailSync {
        runtime: runtime(&Rows::default()),
    };
    let mut row = active("no-id");
    row.guardrail_id.clear();
    assert!(sync.load_row(active("other")).await);
    assert!(!sync.load_row(row).await);
}

#[tokio::test]
async fn read_through_failed_load() {
    let sync = RuntimeGuardrailSync {
        runtime: runtime(&Rows::default()),
    };
    assert!(sync.load_row(active("held")).await);
    let mut broken = active("held");
    broken.litellm_params = Some(r#"{"guardrail":"unknown","mode":"pre_call"}"#.to_owned());
    assert!(!sync.load_row(broken).await);
    let mut malformed = active("bad");
    malformed.litellm_params = None;
    assert!(!sync.load_row(malformed).await);
}

#[tokio::test(start_paused = true)]
async fn read_through_retries_failure() {
    let rows = Rows::default();
    let runtime = runtime(&rows);
    let reader = guardrail_read_through(Arc::clone(&runtime), Database { enabled: true });
    let mut broken = active("new");
    broken.litellm_params = Some(r#"{"guardrail":"unsupported","mode":"pre_call"}"#.to_owned());
    rows.entries.lock().unwrap().push(broken);
    assert!(!reader.attempt("new").await);
    *rows.entries.lock().unwrap() = vec![active("new")];
    assert!(reader.attempt("new").await);
    assert_eq!(rows.reads.load(Ordering::Relaxed), 2);
    assert!(
        RuntimeGuardrailLookup::read(&runtime)
            .await
            .initialized("new")
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn read_through_retries_no_callback() {
    let rows = Rows::default();
    let reader = guardrail_read_through(runtime(&rows), Database { enabled: true });
    let mut broken = active("new");
    broken.guardrail_id.clear();
    rows.entries.lock().unwrap().push(broken);
    assert!(!reader.attempt("new").await);
    *rows.entries.lock().unwrap() = vec![active("new")];
    assert!(reader.attempt("new").await);
}

#[tokio::test(start_paused = true)]
async fn read_through_retries_bad_data() {
    let rows = Rows::default();
    let reader = guardrail_read_through(runtime(&rows), Database { enabled: true });
    let mut broken = active("new");
    broken.litellm_params = None;
    rows.entries.lock().unwrap().push(broken);
    assert!(!reader.attempt("new").await);
    *rows.entries.lock().unwrap() = vec![active("new")];
    assert!(reader.attempt("new").await);
}

#[tokio::test(start_paused = true)]
async fn read_through_caches_misses() {
    let rows = Rows::default();
    let reader = guardrail_read_through(runtime(&rows), Database { enabled: true });
    assert!(!reader.attempt("new").await);
    rows.entries.lock().unwrap().push(active("new"));
    advance(Duration::from_secs(2)).await;
    assert!(!reader.attempt("new").await);
    assert_eq!(rows.reads.load(Ordering::Relaxed), 1);
    advance(Duration::from_millis(1)).await;
    assert!(reader.attempt("new").await);
}

#[tokio::test]
async fn read_through_disabled() {
    let rows = Rows::default();
    rows.entries.lock().unwrap().push(active("live"));
    let reader = guardrail_read_through(runtime(&rows), Database { enabled: false });
    assert!(!reader.attempt("live").await);
    assert_eq!(rows.reads.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn read_through_resync_window() {
    let rows = Rows::default();
    rows.entries.lock().unwrap().push(active("known"));
    let reader = guardrail_read_through(runtime(&rows), Database { enabled: true });
    let attempts = join_all((0_u8..20).map(|_index| reader.attempt("known"))).await;
    assert_eq!(attempts, vec![true; 20]);
    advance(Duration::from_millis(4999)).await;
    assert!(!reader.attempt("known").await);
    assert_eq!(rows.reads.load(Ordering::Relaxed), 20);
    advance(Duration::from_millis(1)).await;
    assert!(reader.attempt("known").await);
}
