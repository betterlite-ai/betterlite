use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;

use super::chat::{arm_call, run};
use super::embedding;
use super::support::{Fixture, Recorder, secret, secret_text};
use crate::gateway_provider_dispatch::chat::resolve;
use crate::gateway_provider_dispatch::context::{DispatchContext, EdenLookup};
use crate::gateway_provider_dispatch::error::DispatchError;
use crate::gateway_provider_dispatch::models::{self, ModelsCatalog};

const OPENROUTER: &str = "OPENROUTER_API_KEY";
const VERCEL: &str = "VERCEL_AI_GATEWAY_API_KEY";
const VERCEL_BASE: &str = "VERCEL_AI_GATEWAY_API_BASE";
const OIDC: &str = "VERCEL_OIDC_TOKEN";
const EDENAI: &str = "EDENAI_API_KEY";

fn managed(hosted: Option<&str>) -> (Fixture, Arc<RecordingReader>) {
    let reader = Arc::new(RecordingReader::default());
    let mut fixture = Fixture::new();
    fixture.secrets = live_with_reader(
        Arc::clone(&reader),
        hosted.map(|name| vec![name.to_owned()]),
        Arc::default(),
    );
    (fixture, reader)
}

#[test]
fn live_openrouter_rotates() {
    let (mut fixture, reader) = managed(Some(OPENROUTER));
    fixture.set(OPENROUTER, "fallback");
    fixture.set("OR_SITE_URL", "https://local");
    reader
        .answers
        .lock()
        .unwrap()
        .insert(OPENROUTER.to_owned(), "first".to_owned());
    let first = arm_call(ChatConfigTag::Openrouter, &fixture);
    assert_eq!(
        secret_text(first.api_key.as_ref()).as_deref(),
        Some("first")
    );
    assert_eq!(first.headers.unwrap()["HTTP-Referer"], "https://local");
    reader
        .answers
        .lock()
        .unwrap()
        .insert(OPENROUTER.to_owned(), "next".to_owned());
    let next = arm_call(ChatConfigTag::Openrouter, &fixture);
    assert_eq!(secret_text(next.api_key.as_ref()).as_deref(), Some("next"));
    assert_eq!(*reader.reads.lock().unwrap(), [OPENROUTER, OPENROUTER]);
}

#[tokio::test]
async fn live_map_after_context() {
    let mut fixture = Fixture::new();
    fixture.set(OPENROUTER, "true");
    fixture.set("OR_API_KEY", "alias");
    let context = DispatchContext::from(&fixture);
    let first = resolve(ChatConfigTag::Openrouter, &context)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        secret_text(first.api_key.as_ref()).as_deref(),
        Some("alias")
    );
    fixture
        .secrets
        .environment
        .lock()
        .await
        .insert(OPENROUTER.to_owned(), "later".to_owned());
    let second = resolve(ChatConfigTag::Openrouter, &context)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        secret_text(second.api_key.as_ref()).as_deref(),
        Some("later")
    );
}

#[rstest]
#[case::passed(Some("passed"), None, None, "passed", &["OR_SITE_URL", "OR_APP_NAME"])]
#[case::global(Some(""), Some("global"), None, "global", &["OR_SITE_URL", "OR_APP_NAME"])]
#[case::router(None, Some(""), Some("router"), "router", &["OR_SITE_URL", "OR_APP_NAME"])]
#[case::manager(None, None, Some(""), "hosted", &[OPENROUTER, "OR_SITE_URL", "OR_APP_NAME"])]
fn live_openrouter_order(
    #[case] passed: Option<&str>,
    #[case] global: Option<&str>,
    #[case] router: Option<&str>,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let (mut fixture, reader) = managed(None);
    fixture.api_key = passed.map(secret);
    fixture.settings.api_key = global.map(secret);
    fixture.settings.openrouter_key = router.map(secret);
    fixture.settings.api_base = Some("https://global".to_owned());
    fixture.headers = Some(BTreeMap::from([(
        "HTTP-Referer".to_owned(),
        "caller".to_owned(),
    )]));
    reader
        .answers
        .lock()
        .unwrap()
        .insert(OPENROUTER.to_owned(), "hosted".to_owned());
    let call = arm_call(ChatConfigTag::Openrouter, &fixture);
    assert_eq!(
        secret_text(call.api_key.as_ref()).as_deref(),
        Some(expected)
    );
    assert_eq!(call.headers.unwrap()["HTTP-Referer"], "caller");
    assert_eq!(*reader.reads.lock().unwrap(), reads);
}

#[test]
fn live_embedding_alias_order() {
    let (fixture, reader) = managed(None);
    *reader.answers.lock().unwrap() = BTreeMap::from([
        (
            "OPENROUTER_API_BASE".to_owned(),
            "https://hosted".to_owned(),
        ),
        ("OR_API_KEY".to_owned(), "alias".to_owned()),
        ("OR_APP_NAME".to_owned(), "app".to_owned()),
    ]);
    let call = embedding::resolve(ProviderId::Openrouter, &embedding::call(), &fixture);
    assert_eq!(call.api_base.as_deref(), Some("https://hosted"));
    assert_eq!(secret_text(call.api_key.as_ref()).as_deref(), Some("alias"));
    assert_eq!(call.headers.unwrap()["X-Title"], "app");
    assert_eq!(
        *reader.reads.lock().unwrap(),
        [
            "OPENROUTER_API_BASE",
            OPENROUTER,
            "OR_API_KEY",
            "OR_SITE_URL",
            "OR_APP_NAME"
        ]
    );
}

#[rstest]
#[case::primary("key", "key", &[VERCEL])]
#[case::empty("", "token", &[VERCEL, OIDC])]
#[case::boolean("True", "token", &[VERCEL, OIDC])]
fn live_vercel_embedding(#[case] primary: &str, #[case] expected: &str, #[case] reads: &[&str]) {
    let (mut fixture, reader) = managed(None);
    fixture.settings.api_base = Some("global".to_owned());
    *reader.answers.lock().unwrap() = BTreeMap::from([
        (VERCEL.to_owned(), primary.to_owned()),
        (OIDC.to_owned(), "token".to_owned()),
    ]);
    let call = embedding::resolve(ProviderId::VercelAiGateway, &embedding::call(), &fixture);
    assert_eq!(
        secret_text(call.api_key.as_ref()).as_deref(),
        Some(expected)
    );
    assert_eq!(*reader.reads.lock().unwrap(), reads);
}

#[test]
fn live_vercel_chat_skips_oidc() {
    let (fixture, reader) = managed(None);
    let call = arm_call(ChatConfigTag::VercelAiGateway, &fixture);
    assert!(call.api_key.is_none());
    assert_eq!(*reader.reads.lock().unwrap(), [VERCEL_BASE, VERCEL]);
}

#[rstest]
#[case::base(Some("https://passed"), None, &[VERCEL])]
#[case::key(None, Some("passed"), &[VERCEL_BASE])]
fn live_vercel_partial_inputs(
    #[case] base: Option<&str>,
    #[case] key: Option<&str>,
    #[case] reads: &[&str],
) {
    let (mut fixture, reader) = managed(None);
    *reader.answers.lock().unwrap() = BTreeMap::from([
        (VERCEL_BASE.to_owned(), "https://hosted".to_owned()),
        (VERCEL.to_owned(), "hosted".to_owned()),
    ]);
    fixture.api_base = base.map(str::to_owned);
    fixture.api_key = key.map(secret);
    let chat = arm_call(ChatConfigTag::VercelAiGateway, &fixture);
    assert_eq!(chat.api_base.as_deref(), base.or(Some("https://hosted")));
    assert_eq!(
        secret_text(chat.api_key.as_ref()).as_deref(),
        key.or(Some("hosted"))
    );
    assert_eq!(*reader.reads.lock().unwrap(), reads);

    reader.reads.lock().unwrap().clear();
    let mut request = embedding::call();
    request.api_base.clone_from(&fixture.api_base);
    request.api_key.clone_from(&fixture.api_key);
    let embedded = embedding::resolve(ProviderId::VercelAiGateway, &request, &fixture);
    assert_eq!(embedded.api_base, chat.api_base);
    assert_eq!(
        secret_text(embedded.api_key.as_ref()),
        secret_text(chat.api_key.as_ref())
    );
    assert_eq!(*reader.reads.lock().unwrap(), reads);
}

#[rstest]
#[case::site(ChatConfigTag::Openrouter, "OR_SITE_URL")]
#[case::app(ChatConfigTag::Openrouter, "OR_APP_NAME")]
#[case::vercel(ChatConfigTag::VercelAiGateway, VERCEL)]
fn live_non_text(#[case] tag: ChatConfigTag, #[case] variable: &str) {
    let mut fixture = Fixture::new();
    fixture.set(variable, "true");
    let handler = Recorder::succeeding();
    let (result, _state) = run(tag, &fixture, &handler);
    let error = result.unwrap().unwrap_err();
    assert_eq!(error.status(), None);
    assert!(matches!(error, DispatchError::NotText { name } if name == variable));
    assert!(handler.calls().is_empty());
}

#[test]
fn live_lookup_error_keeps_name() {
    let failure = SecretTextError::Lookup {
        name: VERCEL.to_owned(),
        source: SecretLookupError::UnsupportedOidcProvider,
    };
    let error = DispatchError::from(failure);
    assert_eq!(error.status(), None);
    assert!(
        matches!(error, DispatchError::Secret { name, source: SecretLookupError::UnsupportedOidcProvider } if name == VERCEL)
    );
}

#[rstest]
#[case::vercel(ModelsCatalog::Vercel, VERCEL_BASE)]
#[case::eden(ModelsCatalog::EdenAi, "EDENAI_API_BASE")]
#[tokio::test]
async fn live_listing_base(#[case] catalog: ModelsCatalog, #[case] name: &str) {
    let (fixture, reader) = managed(None);
    reader
        .answers
        .lock()
        .unwrap()
        .insert(name.to_owned(), "https://hosted".to_owned());
    let passed = models::resolve::<Infallible>(catalog, Some("https://passed"), &fixture.secrets)
        .await
        .unwrap();
    assert_eq!(passed.url, "https://passed/models");
    assert!(reader.reads.lock().unwrap().is_empty());
    let hosted = models::resolve::<Infallible>(catalog, None, &fixture.secrets)
        .await
        .unwrap();
    assert_eq!(hosted.url, "https://hosted/models");
    assert_eq!(*reader.reads.lock().unwrap(), [name]);
}

#[test]
fn live_edenai_rotates() {
    let (mut fixture, reader) = managed(Some(EDENAI));
    fixture.set(EDENAI, "map");
    reader
        .answers
        .lock()
        .unwrap()
        .insert(EDENAI.to_owned(), "first".to_owned());
    let first = arm_call(ChatConfigTag::EdenAiChat, &fixture);
    assert_eq!(
        secret_text(first.api_key.as_ref()).as_deref(),
        Some("first")
    );
    assert_eq!(first.api_base.as_deref(), Some("https://api.edenai.run/v3"));
    reader
        .answers
        .lock()
        .unwrap()
        .insert(EDENAI.to_owned(), "next".to_owned());
    let next = arm_call(ChatConfigTag::EdenAiChat, &fixture);
    assert_eq!(secret_text(next.api_key.as_ref()).as_deref(), Some("next"));
    assert_eq!(*reader.reads.lock().unwrap(), [EDENAI, EDENAI]);
}

#[rstest]
#[case::passed(Some("own"), "own")]
#[case::global(Some(""), "global")]
fn live_edenai_skips_manager(#[case] key: Option<&str>, #[case] expected: &str) {
    let (mut fixture, reader) = managed(None);
    fixture.api_key = key.map(secret);
    fixture.api_base = Some("https://passed".to_owned());
    fixture.settings.api_key = Some(secret("global"));
    let call = arm_call(ChatConfigTag::EdenAiChat, &fixture);
    assert_eq!(
        secret_text(call.api_key.as_ref()).as_deref(),
        Some(expected)
    );
    assert_eq!(call.api_base, fixture.api_base);
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[test]
fn live_edenai_empty_values() {
    let (mut fixture, reader) = managed(None);
    fixture.api_key = Some(secret(""));
    fixture.api_base = Some(String::new());
    fixture.settings.api_key = Some(secret(""));
    *reader.answers.lock().unwrap() = BTreeMap::from([
        (EDENAI.to_owned(), "True".to_owned()),
        ("EDENAI_API_BASE".to_owned(), "https://hosted".to_owned()),
    ]);
    let call = arm_call(ChatConfigTag::EdenAiChat, &fixture);
    assert!(call.api_key.is_none());
    assert_eq!(call.api_base.as_deref(), Some("https://hosted"));
    assert_eq!(*reader.reads.lock().unwrap(), ["EDENAI_API_BASE", EDENAI]);
}

#[rstest]
#[case::chat(EdenLookup::Chat, Some("own"), None)]
#[case::chat_global(EdenLookup::Chat, None, Some("global"))]
#[case::authenticated(EdenLookup::Authenticated, Some("own"), None)]
#[case::authenticated_global(EdenLookup::Authenticated, Some(""), Some("global"))]
#[tokio::test]
async fn live_edenai_keyed_base(
    #[case] lookup: EdenLookup,
    #[case] key: Option<&str>,
    #[case] expected_global: Option<&str>,
) {
    let (fixture, reader) = managed(None);
    reader
        .answers
        .lock()
        .unwrap()
        .insert("EDENAI_API_BASE".to_owned(), "https://hosted".to_owned());
    let passed = key.map(secret);
    let global = secret("global");
    let env = lookup
        .environment(&fixture.secrets, passed.as_ref(), Some(&global), None)
        .await
        .unwrap();
    assert_eq!(env.api_base.as_deref(), Some("https://hosted"));
    assert_eq!(
        secret_text(env.global_api_key.as_ref()).as_deref(),
        expected_global
    );
    assert!(env.api_key.is_none());
    assert_eq!(*reader.reads.lock().unwrap(), ["EDENAI_API_BASE"]);
}
