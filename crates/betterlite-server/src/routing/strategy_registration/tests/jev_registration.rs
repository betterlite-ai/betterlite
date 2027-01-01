use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::jev_classifier::settings::SettingsError;
use betterlite_router::jev_classifier::verdict::JevClassification;
use betterlite_router::llm_classifier::outcome::ClassifierOutcome;
use betterlite_router::llm_classifier::service::ClassifierRequest;
use betterlite_router::strategy_registration::complexity::classifier::Classifier;
use betterlite_router::strategy_registration::complexity::gateway::GatewayError;
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::{
    ManagerSecretReader, ReaderFuture,
};
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use futures_util::FutureExt as _;
use futures_util::future::join;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::sync::{Notify, oneshot};
use tokio::task::yield_now;
use tokio::time::{Instant, advance, resume, timeout};
use tokio_util::task::TaskTracker;

use super::classifier_registration::{classified_router, installed, startup_log};
use super::{database_row, with_catalog};
use crate::app::inference::evals::tests::capture;
use crate::routing::strategy_registration::catalog::{Admission, CatalogError, release};
use crate::routing::strategy_registration::gateway_classifiers::secret_reader::snapshot;
use crate::routing::strategy_registration::{LiveStrategies, SECRET_WAIT, catalog_work, start};
use crate::server::ServerError;
use crate::state::ServerState;

const SYSTEMONE: &str = r#"{"model":"jev-latest","answers":{"tier":{"type":"choice","choice":"MEDIUM","confidence":0.9,"probabilities":{"MEDIUM":0.9}}},"usage":{"input_tokens":3,"output_tokens":1}}"#;
const TYPESAFE_DEPLOYMENT: &str = "  - model_name: typesafe-jev
    litellm_params:
      model: typesafe/jev-latest
      api_base: http://ADDRESS
      api_key: deployment-key
";

// the deployment branch calls the router's typesafe deployment, the direct one jev_classifier_config's or the secrets' base
#[rstest]
#[case::deployment(
    "jev_classifier_config: {deployment_name: typesafe-jev}\n",
    TYPESAFE_DEPLOYMENT,
    &[],
    "deployment-key"
)]
#[case::direct(
    "jev_classifier_config: {api_key: direct-key, api_base: 'http://ADDRESS'}\n",
    "",
    &[],
    "direct-key"
)]
#[case::secrets(
    "jev_classifier_config: {}\n",
    "",
    &[("TYPESAFE_API_KEY", "secret-key"), ("TYPESAFE_API_BASE", "http://ADDRESS")],
    "secret-key"
)]
#[case::base_secret(
    "jev_classifier_config: {api_key: direct-key}\n",
    "",
    &[("TYPESAFE_API_BASE", "http://ADDRESS")],
    "direct-key"
)]
#[tokio::test]
async fn jev_classifies_through_its_client(
    #[case] settings: &str,
    #[case] deployments: &str,
    #[case] secrets: &[(&str, &str)],
    #[case] bearer: &str,
) {
    let (state, provider) = installed(SYSTEMONE, &|address| {
        let router = classified_router("jev", settings);
        format!("{router}{deployments}").replace("ADDRESS", &address.to_string())
    });
    let address = provider.address.to_string();
    let mut environment = state.shared.live_secrets.environment.lock().await;
    environment.extend(
        secrets
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.replace("ADDRESS", &address))),
    );
    drop(environment);
    let log = startup_log(&state).await;
    assert!(!log.contains("JEV response logging is off"), "{log}");
    let classified = classify(&state).await;
    let sent = capture(provider).await.unwrap();
    assert_eq!(sent.line, "POST /v1/systemone HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(
        head.contains(&format!("authorization: bearer {bearer}")),
        "{head}"
    );
    assert!(sent.body.contains(r#""state":"#), "{}", sent.body);
    let ClassifierOutcome::Classified(outcome) = classified.outcome else {
        panic!("the jev classifier fell back");
    };
    assert_eq!(outcome.tier.name(), "MEDIUM");
    assert_eq!(outcome.cause, RoutingDecisionCause::JevClassifier);
    assert_eq!(classified.verdict.unwrap().provider, "typesafe");
}

async fn classify(state: &ServerState) -> JevClassification {
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    let strategy = &published.complexity.entries["judged"][0].strategy;
    let Classifier::Jev(service) = &strategy.classifier else {
        panic!("expected the jev classifier");
    };
    let request = ClassifierRequest {
        prompt: "Refactor the parser so the lexer and the grammar share one token table.",
        system_prompt: None,
        request_kwargs: None,
        messages: &[],
        markers: &[],
        encrypted_task: None,
    };
    service.classify(&request).await.unwrap()
}

#[tokio::test]
async fn jev_without_a_key_fails_its_registration() {
    let router = classified_router("jev", "jev_classifier_config: {}\n");
    let (state, _provider) = installed(SYSTEMONE, &|_address| router.clone());
    let ServerError::StrategyRegistration(source) = start(&state).await.unwrap_err() else {
        panic!("expected the registration error");
    };
    assert!(
        matches!(
            *source,
            RegistrationError::JevSettings(SettingsError::MissingApiKey)
        ),
        "{source}"
    );
    assert_eq!(
        source.to_string(),
        "jev_classifier_config.api_key or TYPESAFE_API_KEY is required for classifier_type 'jev'"
    );
}

#[tokio::test]
async fn jev_secret_worker_started_past_its_deadline_polls_nothing() {
    let reader = Arc::new(RecordingReader::default());
    let live = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let error = snapshot(&live, true, Instant::now()).await.unwrap_err();
    assert!(matches!(
        error,
        GatewayError::SecretExpired {
            name: "TYPESAFE_API_KEY"
        }
    ));
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn jev_expired_read_does_not_start_a_manager_after_waiting() {
    let reader = Arc::new(RecordingReader::default());
    let live = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let deadline = Instant::now().checked_add(SECRET_WAIT).unwrap();
    let mut read = pin!(snapshot(&live, true, deadline));
    let held = live.environment.lock().await;
    assert!(read.as_mut().now_or_never().is_none());
    drop(held);
    advance(Duration::from_secs(31)).await;
    assert!(matches!(
        read.await,
        Err(GatewayError::SecretWait {
            name: "TYPESAFE_API_KEY",
            ..
        })
    ));
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn jev_missing_key_skips_the_base_lookup() {
    let reader = Arc::new(RecordingReader::default());
    let live = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let deadline = Instant::now().checked_add(SECRET_WAIT).unwrap();
    let values = snapshot(&live, true, deadline).await.unwrap();
    assert!(values.api_key.is_none());
    assert!(values.api_base.is_none());
    assert_eq!(*reader.reads.lock().unwrap(), ["TYPESAFE_API_KEY"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jev_secret_reader_on_a_multi_thread_runtime_answers() {
    let reader = Arc::new(RecordingReader::default());
    let live = live_with_reader(Arc::clone(&reader), None, Arc::default());
    reader.answers.lock().unwrap().insert(
        "TYPESAFE_API_BASE".to_owned(),
        "https://example.test".to_owned(),
    );
    let deadline = Instant::now().checked_add(SECRET_WAIT).unwrap();
    let values = snapshot(&live, false, deadline).await.unwrap();
    assert_eq!(
        values.api_base.unwrap().expose_secret(),
        "https://example.test"
    );
    assert_eq!(*reader.reads.lock().unwrap(), ["TYPESAFE_API_BASE"]);
}

struct GatedVault {
    asked: Notify,
    answer: Notify,
}

impl ManagerSecretReader for GatedVault {
    fn read_secret<'call>(&'call self, _name: &'call str) -> ReaderFuture<'call> {
        Box::pin(async move {
            self.asked.notify_one();
            self.answer.notified().await;
            Some(SecretString::from("secret-key"))
        })
    }
}

#[tokio::test(start_paused = true)]
async fn jev_key_and_base_share_one_deadline() {
    let state = database_state();
    let vault = Arc::new(GatedVault {
        asked: Notify::new(),
        answer: Notify::new(),
    });
    install_manager(
        &state,
        SecretManagerClient::Vault(Arc::<GatedVault>::clone(&vault)),
        KeyManagementSystem::HashicorpVault,
    );
    let tasks = TaskTracker::new();
    let deadline = Instant::now().checked_add(SECRET_WAIT).unwrap();
    let read =
        tasks.spawn(async move { snapshot(&state.shared.live_secrets, true, deadline).await });
    vault.asked.notified().await;
    advance(Duration::from_secs(20)).await;
    vault.answer.notify_one();
    vault.asked.notified().await;
    let error = read.await.unwrap().unwrap_err();
    assert!(matches!(
        error,
        GatewayError::SecretWait {
            name: "TYPESAFE_API_BASE",
            ..
        }
    ));
    assert!(Instant::now().saturating_duration_since(deadline) < Duration::from_secs(1));
}

// Both entry points take the same receiver so the sender can detect whether a timed-out read survived.
struct BlockedRead {
    started: Arc<Notify>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

impl BlockedRead {
    fn begin(&self) -> oneshot::Receiver<()> {
        let wait = self.release.lock().unwrap().take().unwrap();
        self.started.notify_one();
        wait
    }
}

struct TypesafeManager {
    base: String,
    blocked: Option<BlockedRead>,
}

impl CustomSecretManager for TypesafeManager {
    fn secret_manager_name(&self) -> &'static str {
        "typesafe-test"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        Box::pin(async move {
            if let Some(blocked) = &self.blocked {
                let _released = blocked.begin().await;
                return Ok(None);
            }
            yield_now().await;
            self.sync_read_secret(secret_name, optional_params)
        })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        if let Some(blocked) = &self.blocked {
            let _released = blocked.begin().blocking_recv();
        }
        Ok(match secret_name {
            "TYPESAFE_API_KEY" => Some(SecretString::from("secret-key")),
            "TYPESAFE_API_BASE" => Some(SecretString::from(self.base.as_str())),
            _ => None,
        })
    }
}

// A reused connection needs its original runtime to make progress.
struct LiveVault {
    original: Handle,
    tasks: TaskTracker,
    manager: TypesafeManager,
}

impl ManagerSecretReader for LiveVault {
    fn read_secret<'call>(&'call self, secret_name: &'call str) -> ReaderFuture<'call> {
        Box::pin(async move {
            assert_eq!(Handle::current().id(), self.original.id());
            let work = self.tasks.spawn_on(yield_now(), &self.original);
            timeout(Duration::from_secs(2), work)
                .await
                .unwrap()
                .unwrap();
            self.manager.sync_read_secret(secret_name, None).unwrap()
        })
    }
}

#[derive(Clone, Copy)]
enum TypesafeSource {
    Environment,
    YieldingManager,
    TimedManager,
}

// the TYPESAFE_ secrets the admission reads, in the environment or behind a secret manager
async fn install_typesafe_secrets(state: &ServerState, source: TypesafeSource, base: String) {
    let manager = TypesafeManager {
        base,
        blocked: None,
    };
    let (client, system) = match source {
        TypesafeSource::Environment => {
            set_connection(state, "secret-key", manager.base).await;
            return;
        }
        TypesafeSource::YieldingManager => (
            SecretManagerClient::Custom(Arc::new(manager)),
            KeyManagementSystem::Custom,
        ),
        TypesafeSource::TimedManager => (
            SecretManagerClient::Vault(Arc::new(LiveVault {
                original: Handle::current(),
                tasks: TaskTracker::new(),
                manager,
            })),
            KeyManagementSystem::HashicorpVault,
        ),
    };
    install_manager(state, client, system);
}

fn install_manager(state: &ServerState, client: SecretManagerClient, system: KeyManagementSystem) {
    *state.shared.live_secrets.lookup.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client,
        settings: Some(SecretManagerSettings::default()),
        system: Some(system),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }));
}

#[rstest]
#[case::environment(TypesafeSource::Environment)]
#[case::yielding_secret_manager(TypesafeSource::YieldingManager)]
#[case::secret_manager_on_a_timer(TypesafeSource::TimedManager)]
#[tokio::test]
async fn jev_deployment_update_on_a_current_thread_runtime_registers(
    #[case] source: TypesafeSource,
) {
    let (state, provider) = installed(SYSTEMONE, &|address| {
        format!("model_list:\n{TYPESAFE_DEPLOYMENT}").replace("ADDRESS", &address.to_string())
    });
    start(&state).await.unwrap();
    install_typesafe_secrets(&state, source, format!("http://{}", provider.address)).await;
    let spec = database_row("jev-db", "jev-db", JEV_PARAMS);
    let live = state.shared.strategies.get().unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let started = Instant::now();
    let admission = Admission::prefetch(live, &catalog, &spec).await.unwrap();
    admit(live, Arc::new(admission), &catalog, spec)
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5_u64));
    assert_database_classifier(&state);
}

fn assert_database_classifier(state: &ServerState) {
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    let strategy = &published.complexity.entries["jev-db"][0].strategy;
    assert!(
        matches!(strategy.classifier, Classifier::Jev(_)),
        "expected the jev classifier"
    );
}

const JEV_PARAMS: &str = r#"{"model":"auto_router/complexity_router","complexity_router_config":
    {"tiers":{"SIMPLE":"small","MEDIUM":"middle"},"classifier_type":"jev","jev_classifier_config":{}}}"#;

fn database_state() -> Arc<ServerState> {
    with_catalog(&format!(
        r#"[{{"model_name":"jev-db","model_info":{{"id":"jev-db","db_model":true}},"litellm_params":{JEV_PARAMS}}}]"#
    ))
}

#[tokio::test]
async fn jev_database_startup_uses_the_original_runtime() {
    let state = database_state();
    install_live_vault(&state);
    start(&state).await.unwrap();
    assert_database_classifier(&state);
}

fn install_live_vault(state: &ServerState) {
    let vault = LiveVault {
        original: Handle::current(),
        tasks: TaskTracker::new(),
        manager: TypesafeManager {
            base: "https://example.test".to_owned(),
            blocked: None,
        },
    };
    install_manager(
        state,
        SecretManagerClient::Vault(Arc::new(vault)),
        KeyManagementSystem::HashicorpVault,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jev_database_edit_reads_from_the_server_runtime() {
    let state =
        with_catalog(r#"[{"model_name":"small","litellm_params":{"model":"openai/gpt-4o"}}]"#);
    start(&state).await.unwrap();
    install_live_vault(&state);
    let live = state.shared.strategies.get().unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let spec = database_row("jev-db", "jev-db", JEV_PARAMS);
    let admission = Admission::prefetch(live, &catalog, &spec).await.unwrap();
    admit(live, Arc::new(admission), &catalog, spec)
        .await
        .unwrap();
    assert_database_classifier(&state);
}

#[tokio::test(start_paused = true)]
async fn jev_registration_drains_while_custom_read_is_blocked() {
    let router = classified_router("jev", "jev_classifier_config: {}\n");
    let (state, _provider) = installed(SYSTEMONE, &|_address| router.clone());
    let tasks = state.audit_sink.parts.tasks.lock().unwrap().clone();
    let started = Arc::new(Notify::new());
    let (sender, blocked) = oneshot::channel();
    let manager = TypesafeManager {
        base: String::new(),
        blocked: Some(BlockedRead {
            started: Arc::clone(&started),
            release: Mutex::new(Some(blocked)),
        }),
    };
    install_manager(
        &state,
        SecretManagerClient::Custom(Arc::new(manager)),
        KeyManagementSystem::Custom,
    );
    let registration = tasks.spawn(async move { start(&state).await });
    started.notified().await;
    tasks.close();
    advance(Duration::from_secs(31)).await;
    resume();
    timeout(Duration::from_secs(2), tasks.wait()).await.unwrap();
    assert!(sender.is_closed(), "a read survived registration");
    let ServerError::StrategyRegistration(error) = registration.await.unwrap().unwrap_err() else {
        panic!("expected the registration error");
    };
    assert!(matches!(
        *error,
        RegistrationError::Gateway {
            source: GatewayError::SecretWait {
                name: "TYPESAFE_API_KEY",
                ..
            },
            ..
        }
    ));
}

async fn admit(
    live: &Arc<LiveStrategies>,
    admission: Arc<Admission>,
    catalog: &Arc<DeploymentCatalog>,
    spec: DeploymentSpec,
) -> Result<(), CatalogError> {
    let owned = Arc::clone(live);
    let published = Arc::clone(catalog);
    let runtime_thread = thread::current().id();
    catalog_work(&live.tasks, move || {
        assert_ne!(runtime_thread, thread::current().id());
        let router = owned.state.upgrade().unwrap().shared.router.get().unwrap();
        let _registry = router.registry.lock().unwrap();
        admission.admit(&owned, &published, &spec)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn jev_initial_catalog_worker_drains_after_sync_is_cancelled() {
    let state = database_state();
    let tasks = state.audit_sink.parts.tasks.lock().unwrap().clone();
    assert!(state.shared.strategies.get().is_none());
    let (started, running) = oneshot::channel();
    let (release, blocked) = oneshot::channel();
    let mut write = Box::pin(catalog_work(&tasks, move || {
        started.send(()).unwrap();
        blocked.blocking_recv().unwrap();
    }));
    assert!(write.as_mut().now_or_never().is_none());
    running.await.unwrap();
    drop(write);
    tasks.close();
    assert!(tasks.wait().now_or_never().is_none());
    release.send(()).unwrap();
    timeout(Duration::from_secs(2), tasks.wait()).await.unwrap();
}

#[tokio::test]
async fn jev_rollback_keeps_the_connection_when_the_manager_is_gone() {
    let state = database_state();
    install_live_vault(&state);
    start(&state).await.unwrap();
    let live = state.shared.strategies.get().unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let previous = &catalog.models[0];
    let replacement = database_row("other", "jev-db", r#"{"model":"openai/gpt-4o"}"#);
    *state.shared.live_secrets.lookup.manager.write().unwrap() = None;
    let admission = Admission::prefetch(live, &catalog, &replacement)
        .await
        .unwrap();
    release(live, previous);
    admit(live, Arc::new(admission), &catalog, previous.clone())
        .await
        .unwrap();
    assert_database_classifier(&state);
}

#[tokio::test]
async fn jev_rollback_leaves_registry_free_during_lookup() {
    let state = database_state();
    set_connection(&state, "previous", "https://example.test".to_owned()).await;
    start(&state).await.unwrap();
    let live = state.shared.strategies.get().unwrap();
    let router = state.shared.router.get().unwrap();
    let catalog = router.catalog_snapshot();
    let vault = Arc::new(GatedVault {
        asked: Notify::new(),
        answer: Notify::new(),
    });
    install_manager(
        &state,
        SecretManagerClient::Vault(Arc::<GatedVault>::clone(&vault)),
        KeyManagementSystem::HashicorpVault,
    );
    let replacement = database_row("other", "jev-db", r#"{"model":"openai/gpt-4o"}"#);
    let reader = async {
        vault.asked.notified().await;
        drop(router.registry.try_lock().unwrap());
        vault.answer.notify_one();
        vault.asked.notified().await;
        vault.answer.notify_one();
    };
    let edit = async {
        let admission = Admission::prefetch(live, &catalog, &replacement)
            .await
            .unwrap();
        let previous = &catalog.models[0];
        release(live, previous);
        admit(live, Arc::new(admission), &catalog, previous.clone())
            .await
            .unwrap();
    };
    timeout(Duration::from_secs(5), join(edit, reader))
        .await
        .unwrap();
    assert_database_classifier(&state);
}

#[rstest]
#[case::invalid_adaptive(r#"{"model":"auto_router/adaptive_router"}"#, false)]
#[case::base_without_key(
    r#"{"model":"auto_router/complexity_router","complexity_router_config":
    {"tiers":{"SIMPLE":"small","MEDIUM":"middle"},"classifier_type":"jev",
     "jev_classifier_config":{"api_base":"https://example.test"}}}"#,
    true
)]
#[tokio::test]
async fn jev_rollback_uses_the_rotated_key_and_base(
    #[case] params: &str,
    #[case] invalid_base: bool,
) {
    let (state, provider) = installed(SYSTEMONE, &|_address| {
        classified_router("jev", "jev_classifier_config: {}\n")
    });
    set_connection(&state, "previous", "http://127.0.0.1:1".to_owned()).await;
    start(&state).await.unwrap();
    let live = state.shared.strategies.get().unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let previous = &catalog.models[0];
    let replacement = database_row("invalid", previous.id().unwrap(), params);
    set_connection(&state, "rotated", format!("http://{}", provider.address)).await;
    let ready = Admission::prefetch(live, &catalog, &replacement)
        .await
        .unwrap();
    let admission = Arc::new(ready);
    release(live, previous);
    let result = admit(live, Arc::clone(&admission), &catalog, replacement).await;
    assert!(matches!(
        (result.unwrap_err(), invalid_base),
        (
            CatalogError::Registration(RegistrationError::MissingAdaptiveConfig),
            false
        ) | (CatalogError::Config(_), true)
    ));
    set_connection(&state, "later", "http://127.0.0.1:1".to_owned()).await;
    admit(live, admission, &catalog, previous.clone())
        .await
        .unwrap();
    let _outcome = classify(&state).await;
    let sent = capture(provider).await.unwrap();
    assert!(
        sent.head
            .lines()
            .any(|line| line.eq_ignore_ascii_case("authorization: bearer rotated"))
    );
}

async fn set_connection(state: &ServerState, key: &str, base: String) {
    let mut environment = state.shared.live_secrets.environment.lock().await;
    environment.insert("TYPESAFE_API_KEY".to_owned(), key.to_owned());
    environment.insert("TYPESAFE_API_BASE".to_owned(), base);
}
