use std::sync::mpsc::RecvTimeoutError;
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
use futures_util::future::join;
use rstest::rstest;
use tokio::runtime::Handle;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;

use super::classifier_registration::{classified_router, installed, startup_log};
use crate::app::inference::evals::tests::capture;
use crate::routing::strategy_registration::catalog::Admission;
use crate::routing::strategy_registration::gateway_classifiers::SecretReader;
use crate::routing::strategy_registration::start;
use crate::server::ServerError;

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

// the lookup runs on the server runtime, so a secret manager that yields still answers the registration
#[tokio::test]
async fn jev_secret_read_that_yields_still_registers() {
    let router = classified_router("jev", "jev_classifier_config: {}\n");
    let (state, provider) = installed(SYSTEMONE, &|_address| router.clone());
    let mut held = state.shared.live_secrets.environment.lock().await;
    held.insert("TYPESAFE_API_KEY".to_owned(), "secret-key".to_owned());
    held.insert(
        "TYPESAFE_API_BASE".to_owned(),
        format!("http://{}", provider.address),
    );
    let release = async move {
        sleep(Duration::from_millis(50_u64)).await;
        drop(held);
    };
    let (result, ()) = join(start(&state), release).await;
    result.unwrap();
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    let strategy = &published.complexity.entries["judged"][0].strategy;
    assert!(
        matches!(strategy.classifier, Classifier::Jev(_)),
        "expected the jev classifier"
    );
}

// the lookup carries its own deadline, so the tracker drains while the secret source stays unavailable
#[tokio::test]
async fn jev_secret_reader_past_its_wait_answers_secret_wait_and_drains() {
    let router = classified_router("jev", "jev_classifier_config: {}\n");
    let (state, _provider) = installed(SYSTEMONE, &|_address| router.clone());
    let reader = SecretReader {
        secrets: state.shared.live_secrets.clone(),
        runtime: Handle::current(),
        tasks: TaskTracker::new(),
        wait: Duration::from_millis(10_u64),
    };
    let held = state.shared.live_secrets.environment.lock().await;
    let error = reader.read("TYPESAFE_API_KEY").unwrap_err();
    reader.tasks.close();
    timeout(Duration::from_secs(5_u64), reader.tasks.wait())
        .await
        .unwrap();
    drop(held);
    assert!(
        matches!(
            error,
            GatewayError::SecretWait {
                name: "TYPESAFE_API_KEY",
                source: RecvTimeoutError::Timeout
            }
        ),
        "{error}"
    );
    assert_eq!(
        error.to_string(),
        "TYPESAFE_API_KEY was not read within the secret wait: timed out waiting on channel"
    );
}

// the database sync admits on the runtime thread itself when the runtime is current_thread
#[tokio::test]
async fn jev_deployment_update_on_a_current_thread_runtime_reads_its_secrets_at_once() {
    let (state, provider) = installed(SYSTEMONE, &|address| {
        format!("model_list:\n{TYPESAFE_DEPLOYMENT}").replace("ADDRESS", &address.to_string())
    });
    start(&state).await.unwrap();
    let mut environment = state.shared.live_secrets.environment.lock().await;
    environment.insert("TYPESAFE_API_KEY".to_owned(), "secret-key".to_owned());
    environment.insert(
        "TYPESAFE_API_BASE".to_owned(),
        format!("http://{}", provider.address),
    );
    drop(environment);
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
