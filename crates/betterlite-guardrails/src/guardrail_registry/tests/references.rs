use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::guardrail_params::records::{
    Guardrail, GuardrailDefinitionLocation,
};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use futures_util::future::BoxFuture;
use rstest::rstest;
use secrecy::ExposeSecret;
use tokio::sync::{Mutex as AsyncMutex, RwLock};

use super::super::callback::GuardrailCallback;
use super::super::classes::{ClassBuildError, ClassBuilder};
use super::super::error::RegistryError;
use super::super::handler::locked::{initialize_guardrail, reinitialize_guardrail};
use super::super::handler::{HandlerSettings, InMemoryGuardrailHandler};
use super::{factories, guardrail};

const VAULT_NAME: &str = "GUARD_VAULT_KEY";

// the api_key each class build saw, which is the value the registry resolved before the build
#[derive(Default)]
struct SeenKeys(Mutex<Vec<String>>);

impl ClassBuilder for SeenKeys {
    fn build<'build>(
        &'build self,
        guardrail: &'build Guardrail,
        _callbacks: &'build [GuardrailCallback],
    ) -> BoxFuture<'build, Result<(), ClassBuildError>> {
        let fields = &guardrail.litellm_params.base.fields;
        let key = fields.api_key.as_ref().map(ExposeSecret::expose_secret);
        self.0
            .lock()
            .unwrap()
            .push(key.unwrap_or_default().to_owned());
        Box::pin(ready(Ok(())))
    }

    fn remove(&self, _guardrail_id: &str) {}
}

struct Referenced {
    reader: Arc<RecordingReader>,
    seen: Arc<SeenKeys>,
    handler: RwLock<InMemoryGuardrailHandler>,
}

// hosted_keys sends only GUARD_VAULT_KEY to the reader, so every other name reads the live map
fn referenced() -> Referenced {
    let reader = Arc::new(RecordingReader::default());
    let answers = [(VAULT_NAME.to_owned(), "vault-key".to_owned())];
    reader.answers.lock().unwrap().extend(answers);
    let map = BTreeMap::from([
        ("GUARD_BASE".to_owned(), "https://guard.example".to_owned()),
        ("GUARD_EMPTY".to_owned(), String::new()),
        ("GUARD_FLAG".to_owned(), "true".to_owned()),
    ]);
    let hosted = Some(vec![VAULT_NAME.to_owned()]);
    let secrets = live_with_reader(Arc::clone(&reader), hosted, Arc::new(AsyncMutex::new(map)));
    let seen = Arc::new(SeenKeys::default());
    let factories = factories().with_classes(Arc::<SeenKeys>::clone(&seen));
    let handler = InMemoryGuardrailHandler::new(factories, secrets, HandlerSettings::default());
    Referenced {
        reader,
        seen,
        handler: RwLock::new(handler),
    }
}

fn lakera(fields: &str) -> Guardrail {
    let params = format!(r#"{{"guardrail":"lakera","mode":"pre_call",{fields}}}"#);
    guardrail(Some("vault-ref"), "vault-ref", &params)
}

async fn initialized(setup: &Referenced, fields: &str) -> Result<Guardrail, RegistryError> {
    let source = GuardrailDefinitionLocation::Db;
    initialize_guardrail(&setup.handler, lakera(fields), source).await
}

fn stored_key(stored: &Guardrail) -> Option<&str> {
    let fields = &stored.litellm_params.base.fields;
    fields.api_key.as_ref().map(ExposeSecret::expose_secret)
}

#[tokio::test]
async fn reference_a_hosted_api_key_comes_from_the_reader_and_reaches_the_class_build() {
    let setup = referenced();
    let stored = initialized(&setup, r#""api_key":"os.environ/GUARD_VAULT_KEY""#)
        .await
        .unwrap();
    assert_eq!(stored_key(&stored), Some("vault-key"));
    assert_eq!(*setup.seen.0.lock().unwrap(), ["vault-key"]);
    assert_eq!(*setup.reader.reads.lock().unwrap(), [VAULT_NAME]);
}

#[tokio::test]
async fn reference_an_unhosted_api_base_comes_from_the_map_without_a_reader_read() {
    let setup = referenced();
    let fields = r#""api_key":"sk-plain","api_base":"os.environ/GUARD_BASE""#;
    let stored = initialized(&setup, fields).await.unwrap();
    let base = stored.litellm_params.base.fields.api_base.as_deref();
    assert_eq!(base, Some("https://guard.example"));
    assert!(setup.reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reference_a_plain_api_key_asks_the_lookup_for_nothing() {
    let setup = referenced();
    let stored = initialized(&setup, r#""api_key":"sk-plain""#)
        .await
        .unwrap();
    assert_eq!(stored_key(&stored), Some("sk-plain"));
    assert_eq!(*setup.seen.0.lock().unwrap(), ["sk-plain"]);
    assert!(setup.reader.reads.lock().unwrap().is_empty());
}

#[rstest]
#[case::a_name_nobody_holds(r#""api_key":"os.environ/GUARD_MISSING""#)]
#[case::an_empty_map_value(r#""api_key":"os.environ/GUARD_EMPTY""#)]
#[tokio::test]
async fn reference_without_a_text_answer_stores_the_none_text(#[case] fields: &str) {
    let setup = referenced();
    let stored = initialized(&setup, fields).await.unwrap();
    assert_eq!(stored_key(&stored), Some("None"));
}

#[tokio::test]
async fn reference_a_boolean_map_value_is_not_text() {
    let setup = referenced();
    let error = initialized(&setup, r#""api_key":"os.environ/GUARD_FLAG""#)
        .await
        .unwrap_err();
    assert!(
        matches!(error, RegistryError::ReferenceNotText { field: "api_key" }),
        "{error}"
    );
    assert!(setup.seen.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reference_an_unsupported_oidc_provider_fails_the_read() {
    let setup = referenced();
    let error = initialized(&setup, r#""api_key":"os.environ/oidc/unsupported/x""#)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            RegistryError::Reference {
                field: "api_key",
                ..
            }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn reference_a_reinitialize_reads_the_changed_answer() {
    let setup = referenced();
    let fields = r#""api_key":"os.environ/GUARD_VAULT_KEY""#;
    initialized(&setup, fields).await.unwrap();
    let rotated = [(VAULT_NAME.to_owned(), "rotated-key".to_owned())];
    setup.reader.answers.lock().unwrap().extend(rotated);
    let source = GuardrailDefinitionLocation::Db;
    let rebuilt = reinitialize_guardrail(&setup.handler, &lakera(fields), source)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_key(&rebuilt), Some("rotated-key"));
    assert_eq!(*setup.seen.0.lock().unwrap(), ["vault-key", "rotated-key"]);
}
