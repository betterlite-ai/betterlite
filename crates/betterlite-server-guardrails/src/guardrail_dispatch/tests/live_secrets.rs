use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::guardrail_params::records::{
    Guardrail, GuardrailDefinitionLocation,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_guardrails::presidio_actions::error::PresidioActionsError;
use betterlite_guardrails::presidio_runtime::error::PresidioRuntimeError;
use betterlite_guardrails::typesafe_runtime::error::TypeSafeRuntimeError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use tokio::sync::Mutex as AsyncMutex;

use super::test_ports::entries;
use super::{install, ports, row, runtime};
use crate::guardrail_dispatch::classes::GuardrailClasses;

const VIGIL_KEY: &str = "VIGIL_GUARD_API_KEY";
const TYPESAFE_KEY: &str = "TYPESAFE_API_KEY";
const ANALYZER_BASE: &str = "PRESIDIO_ANALYZER_API_BASE";
const HOSTED: [&str; 3] = [VIGIL_KEY, TYPESAFE_KEY, ANALYZER_BASE];
const TYPESAFE: &str = r#"{"guardrail":"typesafe","mode":"pre_call"}"#;
const PRESIDIO: &str = r#"{"guardrail":"presidio","mode":"pre_call"}"#;
const ANONYMIZER_IN_THE_MAP: &[(&str, &str)] = &[(
    "PRESIDIO_ANONYMIZER_API_BASE",
    "https://map-anonymizer.test",
)];

struct Managed {
    reader: Arc<RecordingReader>,
    secrets: LiveSecrets,
}

fn managed(hosted: &[&str], answers: &[(&str, &str)], map: &[(&str, &str)]) -> Managed {
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend(entries(answers));
    let hosted_keys = hosted.iter().map(|name| (*name).to_owned()).collect();
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(hosted_keys),
        Arc::new(AsyncMutex::new(entries(map))),
    );
    Managed { reader, secrets }
}

async fn installed(
    secrets: &LiveSecrets,
    id: &str,
    params: &str,
) -> Result<Guardrail, RegistryError> {
    let mut settings = ports();
    settings.secrets = secrets.clone();
    let (held, _store) = runtime(settings);
    initialize_guardrail(
        held.handler(),
        row(id, params),
        GuardrailDefinitionLocation::Config,
    )
    .await
}

fn class_error(installed: Result<Guardrail, RegistryError>) -> ClassBuildError {
    let Err(RegistryError::Class(error)) = installed else {
        panic!("expected the class build to fail");
    };
    *error
}

#[tokio::test]
async fn a_vigil_key_only_the_manager_holds_reaches_the_analyze_call() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"decision":"ALLOWED"}"#,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let held = managed(&HOSTED, &[(VIGIL_KEY, "vault-vigil-secret")], &[]);
    let params = format!(
        r#"{{"guardrail":"vigil_guard","mode":"pre_call","api_base":"http://{}"}}"#,
        upstream.address
    );
    let mut settings = ports();
    settings.secrets = held.secrets.clone();
    let (registry, store) = runtime(settings);
    install(&registry, "vigil", &params).await;
    let live = GuardrailClasses::new(registry, store)
        .live("vigil")
        .await
        .unwrap();
    let inputs: GuardrailApiInputs = serde_json::from_str(r#"{"texts":["hello"]}"#).unwrap();
    let mut data = BTreeMap::new();
    let applied = live
        .apply_guardrail(inputs, &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(applied.texts, Some(vec!["hello".to_owned()]));
    let request = upstream.finish().unwrap();
    let authorization = request.head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_owned())
    });
    assert_eq!(authorization.as_deref(), Some("Bearer vault-vigil-secret"));
    assert_eq!(*held.reader.reads.lock().unwrap(), [VIGIL_KEY]);
}

#[tokio::test]
async fn a_typesafe_key_only_the_manager_holds_builds_the_guardrail() {
    let unanswered = managed(&HOSTED, &[], &[]);
    let error = class_error(installed(&unanswered.secrets, "typesafe", TYPESAFE).await);
    assert!(matches!(
        error,
        ClassBuildError::TypeSafe(TypeSafeRuntimeError::MissingApiKey)
    ));
    let answered = managed(&HOSTED, &[(TYPESAFE_KEY, "vault-typesafe-key")], &[]);
    installed(&answered.secrets, "typesafe", TYPESAFE)
        .await
        .unwrap();
    let reads = answered.reader.reads.lock().unwrap().clone();
    assert!(reads.contains(&TYPESAFE_KEY.to_owned()), "{reads:?}");
}

#[tokio::test]
async fn a_presidio_analyzer_base_only_the_manager_holds_builds_the_guardrail() {
    let unanswered = managed(&HOSTED, &[], ANONYMIZER_IN_THE_MAP);
    let error = class_error(installed(&unanswered.secrets, "pii", PRESIDIO).await);
    assert!(matches!(
        error,
        ClassBuildError::Presidio(PresidioRuntimeError::Actions(
            PresidioActionsError::MissingAnalyzerApiBase
        ))
    ));
    let answers = [(ANALYZER_BASE, "https://vault-analyzer.test")];
    let answered = managed(&HOSTED, &answers, ANONYMIZER_IN_THE_MAP);
    installed(&answered.secrets, "pii", PRESIDIO).await.unwrap();
    let reads = answered.reader.reads.lock().unwrap().clone();
    assert!(reads.contains(&ANALYZER_BASE.to_owned()), "{reads:?}");
    assert!(
        !reads.contains(&"PRESIDIO_ANONYMIZER_API_BASE".to_owned()),
        "{reads:?}"
    );
}

#[tokio::test]
async fn a_typesafe_key_written_into_the_map_later_reaches_the_next_build() {
    let outside = managed(&[VIGIL_KEY, ANALYZER_BASE], &[], &[]);
    let mut settings = ports();
    settings.secrets = outside.secrets.clone();
    let (registry, _store) = runtime(settings);
    let first = initialize_guardrail(
        registry.handler(),
        row("early", TYPESAFE),
        GuardrailDefinitionLocation::Config,
    )
    .await;
    assert!(matches!(
        class_error(first),
        ClassBuildError::TypeSafe(TypeSafeRuntimeError::MissingApiKey)
    ));
    outside
        .secrets
        .environment
        .lock()
        .await
        .insert(TYPESAFE_KEY.to_owned(), "late-map-key".to_owned());
    initialize_guardrail(
        registry.handler(),
        row("late", TYPESAFE),
        GuardrailDefinitionLocation::Config,
    )
    .await
    .unwrap();
    let reads = outside.reader.reads.lock().unwrap().clone();
    assert!(reads.is_empty(), "{reads:?}");
}
