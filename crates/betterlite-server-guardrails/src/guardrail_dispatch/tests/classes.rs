#![cfg(test)]

use std::future::ready;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::{Json, Router, body::Bytes, extract::State, routing::post};
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_guardrails::guardrail_initializers::presidio::initialize_presidio;
use betterlite_guardrails::guardrail_registry::callback::{CallbackSpec, GuardrailCallback};
use betterlite_guardrails::guardrail_registry::classes::{ClassBuildError, ClassBuilder as _};
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::guardrail_registry::handler::InMemoryGuardrailHandler;
use betterlite_guardrails::guardrail_startup::reconcile::GuardrailReconcile as _;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tempfile::{TempDir, tempdir};
use tokio::fs;
use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;

use super::super::classes::{ClassStore, GuardrailClasses};
use super::super::live::LiveGuardrail;
use super::{PERMISSION, POLICY, caller, install, install_named, ports, row, row_named, runtime};

#[tokio::test]
async fn classes_presidio_resolution_rolls_back_every_callback_after_one_failure() {
    let (held, store) = runtime(ports());
    install(&held, "pii", PERMISSION).await;
    let classes = GuardrailClasses::new(held, Arc::clone(&store));
    let previous = classes.selected("guard-pii").await.unwrap();
    let update = row("pii", r#"{"guardrail":"presidio","mode":"pre_call"}"#);
    let roles = initialize_presidio(&update.litellm_params, Some("guard-pii")).unwrap();
    let mut group: Vec<_> = roles
        .into_iter()
        .map(|args| GuardrailCallback {
            base: previous.base.as_ref().clone(),
            spec: CallbackSpec::Presidio(args),
            scoping: previous.scoping,
        })
        .collect();
    let CallbackSpec::Presidio(last) = &mut group[1].spec else {
        panic!("missing mask");
    };
    let directory = tempdir().unwrap();
    last.presidio_ad_hoc_recognizers = Some(directory.path().join("missing").display().to_string());
    assert!(matches!(
        store.build(&update, &group),
        Err(ClassBuildError::Presidio(_))
    ));
    assert!(Arc::ptr_eq(
        &previous,
        &classes.selected("guard-pii").await.unwrap()
    ));
}

#[tokio::test]
async fn classes_presidio_failed_input_only_update_keeps_output_hooks() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","output_parse_pii":true}"#,
    )
    .await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let source = classes.callbacks();
    let initial = source.callbacks().await;
    assert_eq!(initial.len(), 3);
    let directory = tempdir().unwrap();
    let path = directory.path().join("recognizers.json");
    let file = serde_json::to_string(&path).unwrap();
    let params = format!(
        r#"{{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input","presidio_ad_hoc_recognizers":{file}}}"#
    );
    let broken = row("pii", &params);
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&broken, GuardrailDefinitionLocation::Db)
        .unwrap_err();
    let restored = source.callbacks().await;
    assert_eq!(restored.len(), 3);
    fs::write(&path, "[]").await.unwrap();
    let later = source.callbacks().await;
    assert_eq!(later.len(), 3);
    assert!(
        restored
            .iter()
            .zip(&later)
            .all(|(old, current)| Arc::ptr_eq(old, current))
    );
}

#[tokio::test]
async fn classes_repeated_updates_release_superseded_instances() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "tools", PERMISSION).await;
    let classes = GuardrailClasses::new(Arc::clone(&held), store);
    let first = Arc::downgrade(&classes.live("tools").await.unwrap());
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&row("tools", POLICY), GuardrailDefinitionLocation::Db)
        .unwrap();
    let second = Arc::downgrade(&classes.live("tools").await.unwrap());
    let registered = {
        let handler = held.handler().read().await;
        held.registry()
            .get_initialized_guardrail_callback(&handler, "guard-tools")
            .unwrap()
    };
    let old_registration = Arc::downgrade(&registered);
    drop(registered);
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&row("tools", PERMISSION), GuardrailDefinitionLocation::Db)
        .unwrap();
    let current = classes.live("tools").await.unwrap();
    assert!(current.overrides().request.pre_call);
    assert!(old_registration.upgrade().is_none());
    assert!(first.upgrade().is_none());
    assert!(second.upgrade().is_none());
}

#[tokio::test]
async fn classes_duplicate_replacements_keep_their_own_revisions() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install_named(&held, "first", "shared", PERMISSION).await;
    install_named(&held, "second", "shared", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let first = classes.live("first").await.unwrap();
    let original = classes.live("second").await.unwrap();
    let updated = row_named(
        "second",
        "shared",
        r#"{"guardrail":"presidio","mode":"pre_call","output_parse_pii":true}"#,
    );
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&updated, GuardrailDefinitionLocation::Db)
        .unwrap();
    let current = classes.live("second").await.unwrap();
    assert!(!Arc::ptr_eq(&original, &current));
    assert!(Arc::ptr_eq(
        &current,
        &classes.live("second").await.unwrap()
    ));
    assert!(Arc::ptr_eq(
        &first,
        &classes.by_name("shared").await.unwrap()
    ));
    let listed = classes.callbacks().callbacks().await;
    assert_eq!(listed.len(), 4);
    assert_eq!(listed[0].class_name(), "ToolPermissionGuardrail");
    assert_eq!(listed[3].class_name(), "_OPTIONAL_PresidioPIIMasking");
}

#[tokio::test]
async fn classes_reinitialize_appends_rebuilt_guardrail_behind_shared_name() {
    let (held, store) = runtime(ports());
    install_named(&held, "first", "shared", PERMISSION).await;
    install_named(&held, "second", "shared", POLICY).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let before = classes.by_name("shared").await.unwrap();
    assert!(matches!(before.as_ref(), LiveGuardrail::ToolPermission(_)));
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(
            &row_named(
                "first",
                "shared",
                r#"{"guardrail":"presidio","mode":"pre_call","output_parse_pii":true}"#,
            ),
            GuardrailDefinitionLocation::Db,
        )
        .unwrap();
    let rebuilt = classes.live("first").await.unwrap();
    assert!(matches!(rebuilt.as_ref(), LiveGuardrail::Presidio(_)));
    let after = classes.by_name("shared").await.unwrap();
    assert!(matches!(after.as_ref(), LiveGuardrail::ToolPolicy(_)));
}

#[rstest]
#[case::add_key("", r#","api_key":"key-a""#)]
#[case::rotate_key(r#","api_key":"key-a""#, r#","api_key":"key-b""#)]
#[case::add_credentials(
    r#","api_key":"key-b""#,
    r#","api_key":"key-b","credentials":"credential-a""#
)]
#[case::rotate_credentials(
    r#","api_key":"key-b","credentials":"credential-a""#,
    r#","api_key":"key-b","credentials":"credential-b""#
)]
#[case::remove_key(
    r#","api_key":"key-b","credentials":"credential-b""#,
    r#","credentials":"credential-b""#
)]
#[case::remove_credentials(r#","credentials":"credential-b""#, "")]
#[tokio::test]
async fn classes_credential_rotation_replaces_only_changed_instances(
    #[case] before: &str,
    #[case] after: &str,
) {
    let settings = ports();
    let (held, store) = runtime(settings);
    let config =
        |fields: &str| format!(r#"{{"guardrail":"tool_policy","mode":"pre_call"{fields}}}"#);
    install(&held, "guard", &config(before)).await;
    let classes = GuardrailClasses::new(Arc::clone(&held), store);
    let previous = classes.live("guard").await.unwrap();
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(
            &row("guard", &config(after)),
            GuardrailDefinitionLocation::Db,
        )
        .unwrap();
    let current = classes.live("guard").await.unwrap();
    assert!(!Arc::ptr_eq(&previous, &current));
    assert!(Arc::ptr_eq(&current, &classes.live("guard").await.unwrap()));
}

#[tokio::test]
async fn classes_presidio_explicit_retry_enables_output_masking() {
    let settings = ports();
    let (held, store) = runtime(settings);
    let input_only =
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input"}"#;
    install(&held, "pii", input_only).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let source = classes.callbacks();
    let initial = source.callbacks().await;
    assert_eq!(initial.len(), 1);
    let directory = tempdir().unwrap();
    let path = directory.path().join("recognizers.json");
    let update = row("pii", &recognizer_params(&path));
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&update, GuardrailDefinitionLocation::Db)
        .unwrap_err();
    let rejected = source.callbacks().await;
    assert_eq!(rejected.len(), 1);
    fs::write(&path, "[]").await.unwrap();
    assert_eq!(source.callbacks().await.len(), 1);
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&update, GuardrailDefinitionLocation::Db)
        .unwrap();
    let retried = source.callbacks().await;
    assert_eq!(retried.len(), 2);
    assert!(!Arc::ptr_eq(&initial[0], &retried[0]));
    assert!(retried[1].overrides().post_call.success);
    assert!(Arc::ptr_eq(&retried[1], &source.callbacks().await[1]));
}

fn recognizer_params(path: &Path) -> String {
    let file = serde_json::to_string(path).unwrap();
    format!(
        r#"{{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"both","presidio_ad_hoc_recognizers":{file}}}"#
    )
}

#[tokio::test]
async fn classes_presidio_failed_update_restores_and_identical_retry_rebuilds() {
    let (held, store) = runtime(ports());
    let input = r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input"}"#;
    install(&held, "pii", input).await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let source = classes.callbacks();
    let directory = tempdir().unwrap();
    let path = directory.path().join("recognizers.json");
    let update = row("pii", &recognizer_params(&path));
    let failure = held
        .handler()
        .write()
        .await
        .sync_guardrail_from_db(update.clone())
        .unwrap_err();
    assert!(matches!(failure, RegistryError::InitFailed { .. }));
    let handler = held.handler().read().await;
    assert_input_only(&handler);
    drop(handler);
    fs::write(&path, "[]").await.unwrap();
    assert_eq!(source.callbacks().await.len(), 1);
    held.handler()
        .write()
        .await
        .sync_guardrail_from_db(update)
        .unwrap()
        .unwrap();
    let retried = source.callbacks().await;
    assert_eq!(retried.len(), 2);
    assert!(retried[1].overrides().post_call.success);
    assert_eq!(
        held.handler().read().await.get_source("pii"),
        Some(GuardrailDefinitionLocation::Db)
    );
}

#[tokio::test]
async fn classes_duplicate_name_identical_retry_rebuilds_second_id() {
    let (held, store) = runtime(ports());
    install_named(&held, "first", "shared", PERMISSION).await;
    install_named(&held, "second", "shared", POLICY).await;
    let classes = GuardrailClasses::new(Arc::clone(&held), store);
    let first = classes.by_name("shared").await.unwrap();
    let directory = tempdir().unwrap();
    let path = directory.path().join("recognizers.json");
    let update = row_named("second", "shared", &recognizer_params(&path));
    let failure = held
        .handler()
        .write()
        .await
        .sync_guardrail_from_db(update.clone())
        .unwrap_err();
    assert!(matches!(failure, RegistryError::InitFailed { .. }));
    let restored = classes.live("second").await.unwrap();
    assert!(matches!(restored.as_ref(), LiveGuardrail::ToolPolicy(_)));
    fs::write(&path, "[]").await.unwrap();
    held.handler()
        .write()
        .await
        .sync_guardrail_from_db(update)
        .unwrap()
        .unwrap();
    let retried = classes.live("second").await.unwrap();
    assert!(matches!(retried.as_ref(), LiveGuardrail::Presidio(_)));
    assert!(Arc::ptr_eq(
        &first,
        &classes.by_name("shared").await.unwrap()
    ));
    assert!(Arc::ptr_eq(
        &retried,
        &classes.live("second").await.unwrap()
    ));
}

#[derive(Deserialize)]
struct Analysis {
    ad_hoc_recognizers: Vec<Recognizer>,
}

#[derive(Deserialize)]
struct Recognizer {
    name: String,
}

async fn analyze(State(calls): State<Arc<Mutex<Vec<String>>>>, body: Bytes) -> Json<Vec<String>> {
    let request: Analysis = serde_json::from_slice(&body).unwrap();
    calls
        .lock()
        .unwrap()
        .push(request.ad_hoc_recognizers[0].name.clone());
    Json(Vec::new())
}

async fn scan(live: &LiveGuardrail) {
    let mut data =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"check me"}]}"#).unwrap();
    live.pre_call(&caller(), &mut data, "completion")
        .await
        .unwrap();
}

struct PresidioServer {
    calls: Arc<Mutex<Vec<String>>>,
    path: PathBuf,
    params: String,
    server: JoinSet<io::Result<()>>,
    _directory: TempDir,
}

async fn presidio_server() -> PresidioServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let app = Router::new()
        .route("/analyze", post(analyze))
        .with_state(Arc::clone(&calls));
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, app).into_future());
    let directory = tempdir().unwrap();
    let path = directory.path().join("recognizers.json");
    let file = serde_json::to_string(&path).unwrap();
    let params = format!(
        r#"{{"guardrail":"presidio","mode":"pre_call","default_on":true,"presidio_filter_scope":"input","presidio_analyzer_api_base":"http://{address}","presidio_ad_hoc_recognizers":{file}}}"#
    );
    PresidioServer {
        calls,
        path,
        params,
        server,
        _directory: directory,
    }
}

#[tokio::test]
async fn classes_presidio_reinitialize_same_config_reloads_recognizer_file() {
    let (held, store) = runtime(ports());
    let mut probe = presidio_server().await;
    fs::write(&probe.path, r#"[{"name":"old"}]"#).await.unwrap();
    install(&held, "pii", &probe.params).await;
    fs::write(&probe.path, r#"[{"name":"new"}]"#).await.unwrap();
    let classes = GuardrailClasses::new(Arc::clone(&held), store);
    let original = classes.live("pii").await.unwrap();
    scan(&original).await;
    held.handler()
        .write()
        .await
        .reinitialize_guardrail(&row("pii", &probe.params), GuardrailDefinitionLocation::Db)
        .unwrap();
    fs::remove_file(&probe.path).await.unwrap();
    let current = classes.live("pii").await.unwrap();
    scan(&current).await;
    assert_eq!(*probe.calls.lock().unwrap(), ["old", "new"]);
    probe.server.shutdown().await;
}

#[tokio::test]
async fn classes_presidio_failed_restore_keeps_previous_guardrail_enforcing() {
    let (held, store) = runtime(ports());
    let mut probe = presidio_server().await;
    fs::write(&probe.path, r#"[{"name":"old"}]"#).await.unwrap();
    install(&held, "pii", &probe.params).await;
    let classes = GuardrailClasses::new(Arc::clone(&held), store);
    let original = classes.live("pii").await.unwrap();
    fs::remove_file(&probe.path).await.unwrap();
    let updated = probe.params.replace(
        r#""presidio_filter_scope":"input""#,
        r#""presidio_filter_scope":"both""#,
    );
    let mut handler = held.handler().write().await;
    let failure = handler
        .reinitialize_guardrail(&row("pii", &updated), GuardrailDefinitionLocation::Db)
        .unwrap_err();
    assert!(matches!(failure, RegistryError::InitFailed { .. }));
    assert_eq!(
        handler.get_source("pii"),
        Some(GuardrailDefinitionLocation::Config)
    );
    assert_eq!(handler.all_callbacks().count(), 1);
    assert_eq!(
        handler
            .get_guardrail_by_id("pii")
            .unwrap()
            .litellm_params
            .guardrail,
        "presidio"
    );
    drop(handler);
    let current = classes.live("pii").await.unwrap();
    assert!(Arc::ptr_eq(&original, &current));
    scan(&current).await;
    assert_eq!(*probe.calls.lock().unwrap(), ["old"]);
    probe.server.shutdown().await;
}

fn assert_input_only(handler: &InMemoryGuardrailHandler) {
    let restored = handler.get_guardrail_by_id("pii").unwrap();
    let extra = &restored.litellm_params.base.extra.0;
    assert!(!extra.contains_key("presidio_ad_hoc_recognizers"));
    assert_eq!(
        handler.get_source("pii"),
        Some(GuardrailDefinitionLocation::Config)
    );
}

#[test]
fn classes_require_an_assigned_id() {
    let mut unregistered = row("tools", POLICY);
    unregistered.guardrail_id = None;
    let store = ClassStore::new(ports());
    assert!(matches!(
        store.build(&unregistered, &[]),
        Err(ClassBuildError::MissingId)
    ));
}

#[tokio::test]
async fn classes_delete_releases_group_without_a_lookup() {
    let (held, store) = runtime(ports());
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","output_parse_pii":true}"#,
    )
    .await;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&held), store));
    let callbacks = classes.callbacks().callbacks().await;
    assert_eq!(callbacks.len(), 3);
    let references: Vec<_> = callbacks.iter().map(Arc::downgrade).collect();
    drop(callbacks);
    held.handler()
        .write()
        .await
        .delete_in_memory_guardrail("pii");
    assert!(
        references
            .iter()
            .all(|reference| reference.upgrade().is_none())
    );
}

struct TrackedLookup(TaskTracker);

impl SecretLookup for TrackedLookup {
    fn get_secret_str(&self, _name: &str) -> Option<SecretString> {
        // Tokio rejects a nested block_on unless the worker has handed off its executor duties.
        Handle::current().block_on(ready(()));
        assert_eq!(self.0.len(), 1);
        Some(SecretString::from("https://example.test"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn classes_file_build_and_restore_are_tracked_off_executor() {
    let mut settings = ports();
    let tracker = settings.client.tracker.clone();
    settings.secrets = Arc::new(TrackedLookup(tracker.clone()));
    let (held, store) = runtime(settings);
    let directory = tempdir().unwrap();
    let path = directory.path().join("valid.json");
    fs::write(&path, "[]").await.unwrap();
    let prior = recognizer_params(&path);
    let broken = row(
        "pii",
        &recognizer_params(&directory.path().join("missing.json")),
    );
    let classes = GuardrailClasses::new(Arc::clone(&held), store);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        install(&held, "pii", &prior).await;
        held.handler()
            .write()
            .await
            .sync_guardrail_from_db(broken)
            .unwrap_err()
    });
    let failure = tasks.join_next().await.unwrap().unwrap();
    assert!(matches!(failure, RegistryError::InitFailed { .. }));
    assert!(tracker.is_empty());
    assert!(classes.live("pii").await.is_some());
}
