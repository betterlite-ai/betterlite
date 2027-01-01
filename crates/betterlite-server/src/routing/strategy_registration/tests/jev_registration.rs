use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{TryRecvError, sync_channel};
use std::time::{Duration, Instant};

use betterlite_models::model_registration::JsonObject;
use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::jev_classifier::settings::SettingsError;
use betterlite_router::llm_classifier::outcome::ClassifierOutcome;
use betterlite_router::llm_classifier::service::ClassifierRequest;
use betterlite_router::strategy_registration::complexity::classifier::Classifier;
use betterlite_router::strategy_registration::complexity::gateway::GatewayError;
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::{
    ManagerSecretReader, ReaderFuture,
};
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use futures_util::FutureExt as _;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::task::yield_now;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::classifier_registration::{classified_router, installed, startup_log};
use crate::app::inference::evals::tests::capture;
use crate::routing::strategy_registration::catalog::Admission;
use crate::routing::strategy_registration::gateway_classifiers::secret_reader::{
    Pending, SecretLookupFn, SecretRead, SecretReader,
};
use crate::routing::strategy_registration::start;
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
    let classified = service.classify(&request).await.unwrap();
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

// registration reads on a blocking worker, and the key reaches it whether the lookup answers at once or yields first
async fn secret_reader_answers(yields: bool) {
    let tasks = TaskTracker::new();
    let reader = SecretReader {
        lookup: Arc::new(move |_name: &'static str| {
            async move {
                if yields {
                    yield_now().await;
                }
                Ok::<_, SecretLookupError>(Some(SecretString::from("secret-key")))
            }
            .boxed()
        }),
        runtime: Handle::current(),
        tasks: tasks.clone(),
        wait: Duration::from_secs(5_u64),
    };
    let read = tasks
        .spawn_blocking(move || reader.read("TYPESAFE_API_KEY"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.unwrap().expose_secret(), "secret-key");
}

#[tokio::test]
async fn jev_secret_reader_serves_a_lookup_that_yields() {
    secret_reader_answers(true).await;
}

// a multi-thread runtime reads an answer at once inline and hands a yielding lookup to a server task
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jev_secret_reader_on_a_multi_thread_runtime_answers(#[values(false, true)] yields: bool) {
    secret_reader_answers(yields).await;
}

// the wait ends the lookup too, so the tracker drains while the secret source never answers
async fn secret_reader_past_its_wait_drains() {
    let tasks = TaskTracker::new();
    let reader = SecretReader {
        lookup: Arc::new(|_name: &'static str| pending::<SecretRead>().boxed()),
        runtime: Handle::current(),
        tasks: tasks.clone(),
        wait: Duration::from_millis(200_u64),
    };
    let error = reader.read("TYPESAFE_API_KEY").unwrap_err();
    tasks.close();
    timeout(Duration::from_millis(100_u64), tasks.wait())
        .await
        .unwrap();
    assert!(
        matches!(
            error,
            GatewayError::SecretWait {
                name: "TYPESAFE_API_KEY",
                ..
            }
        ),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .starts_with("TYPESAFE_API_KEY was not read within the secret wait: "),
        "{error}"
    );
}

#[tokio::test]
async fn jev_secret_reader_past_its_wait_drains_on_a_current_thread_runtime() {
    secret_reader_past_its_wait_drains().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jev_secret_reader_past_its_wait_drains_on_a_multi_thread_runtime() {
    secret_reader_past_its_wait_drains().await;
}

// a worker that starts once the registration deadline has passed drops its lookup unpolled, though nothing stopped it
#[test]
fn jev_secret_worker_started_past_its_deadline_polls_nothing() {
    let polled = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&polled);
    let lookup: SecretLookupFn = Arc::new(move |_name: &'static str| {
        let mark = Arc::clone(&seen);
        async move {
            mark.store(true, Ordering::SeqCst);
            Ok::<_, SecretLookupError>(Some(SecretString::from("late-key")))
        }
        .boxed()
    });
    let (sender, receiver) = sync_channel(1);
    let worker = Pending {
        name: "TYPESAFE_API_KEY",
        deadline: Instant::now(),
        stop: CancellationToken::new(),
        sender,
    };
    worker.drive_on_own_runtime(&lookup);
    assert!(!polled.load(Ordering::SeqCst));
    assert_eq!(receiver.try_recv().unwrap_err(), TryRecvError::Disconnected);
}

// a custom manager whose read runs on a blocking worker, so its lookup yields before it answers
struct TypesafeManager {
    base: String,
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
        let result = self.sync_read_secret(secret_name, optional_params);
        Box::pin(async move { result })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        Ok(match secret_name {
            "TYPESAFE_API_KEY" => Some(SecretString::from("secret-key")),
            "TYPESAFE_API_BASE" => Some(SecretString::from(self.base.as_str())),
            _ => None,
        })
    }
}

// a Vault reader that awaits a Tokio timer before it answers, so only a runtime that keeps running finishes its lookup
struct TimedVault {
    manager: TypesafeManager,
}

impl ManagerSecretReader for TimedVault {
    fn read_secret<'call>(&'call self, secret_name: &'call str) -> ReaderFuture<'call> {
        Box::pin(async move {
            sleep(Duration::from_millis(20_u64)).await;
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
    let manager = TypesafeManager { base };
    let (client, system) = match source {
        TypesafeSource::Environment => {
            let mut environment = state.shared.live_secrets.environment.lock().await;
            environment.insert("TYPESAFE_API_KEY".to_owned(), "secret-key".to_owned());
            environment.insert("TYPESAFE_API_BASE".to_owned(), manager.base);
            drop(environment);
            return;
        }
        TypesafeSource::YieldingManager => (
            SecretManagerClient::Custom(Arc::new(manager)),
            KeyManagementSystem::Custom,
        ),
        TypesafeSource::TimedManager => (
            SecretManagerClient::Vault(Arc::new(TimedVault { manager })),
            KeyManagementSystem::HashicorpVault,
        ),
    };
    *state.shared.live_secrets.lookup.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client,
        settings: Some(SecretManagerSettings::default()),
        system: Some(system),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }));
}

// the database sync admits on the runtime thread itself when the runtime is current_thread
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
    let spec = DeploymentSpec::new(
        "jev-db".to_owned(),
        serde_json::from_str(
            r#"{"model":"auto_router/complexity_router","complexity_router_config":
            {"tiers":{"SIMPLE":"small","MEDIUM":"middle"},"classifier_type":"jev","jev_classifier_config":{}}}"#,
        )
        .unwrap(),
        serde_json::from_str(r#"{"id":"jev-db","db_model":true}"#).unwrap(),
        JsonObject::new(),
        String::new,
    )
    .unwrap();
    let live = state.shared.strategies.get().unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let started = Instant::now();
    Admission::default().admit(live, &catalog, &spec).unwrap();
    assert!(started.elapsed() < Duration::from_secs(5_u64));
    let published = live.registration.published.load_full();
    let strategy = &published.complexity.entries["jev-db"][0].strategy;
    assert!(
        matches!(strategy.classifier, Classifier::Jev(_)),
        "expected the jev classifier"
    );
}
