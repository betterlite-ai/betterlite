#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::{Extra, Json};
use betterlite_router_ports::call_ports::MessagesDispatcher as _;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use futures_util::FutureExt as _;
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::globals::{PackageSettings, SettingsError, SettingsSource};
use super::{RouterMessages, router_drop_params};
use crate::completion::setup::outbound_client;
use crate::messages::session::MessagesCore;
use crate::router_call::executors::generic_executors;

const SONNET: &str = "claude-sonnet-4-5";
const OPUS: &str = "claude-opus-4-7";
const OFF: &str = r#"{"settings":{},"prompt_caching":{"enabled":false}}"#;
const ONE_HOUR: &str = r#"{"settings":{},"prompt_caching":{"enabled":true,"ttl":"1h"}}"#;
const DROP: &str =
    r#"{"settings":{"behavior":{"drop_params":true}},"prompt_caching":{"enabled":false}}"#;
const KEEP: &str =
    r#"{"settings":{"behavior":{"drop_params":false}},"prompt_caching":{"enabled":false}}"#;
const SYSTEM: &str = r#"[{"type":"text","text":"be brief"}]"#;
const TURNS: &str = r#"[{"role":"user","content":"hi"}]"#;

struct TestSettings(Arc<Mutex<String>>);

struct Detached;

#[async_trait]
impl SettingsSource for Detached {
    async fn read(&self) -> Result<String, SettingsError> {
        Err(SettingsError::NoInterpreter)
    }
}

#[async_trait]
impl SettingsSource for TestSettings {
    async fn read(&self) -> Result<String, SettingsError> {
        Ok(self.0.lock().unwrap().clone())
    }
}

fn dispatcher(text: &str) -> (RouterMessages, Arc<Mutex<String>>) {
    let wire = r#"{"environment":{
        "ANTHROPIC_API_KEY":"sk-test",
        "ANTHROPIC_API_BASE":"http://127.0.0.1:1"
    }}"#;
    let core = MessagesCore::build(wire, SecretLookup::environment_only()).unwrap();
    let environment = core.host.environment.clone();
    let source = Arc::new(Mutex::new(text.to_owned()));
    let router = RouterMessages {
        core,
        settings: Arc::new(TestSettings(Arc::clone(&source))),
        environment: Box::new(move || environment.clone()),
    };
    (router, source)
}

fn input(model: &str, forwarded: &str) -> MessagesDispatchInput {
    let payload = format!(
        r#"{{
            "request":{{
                "model":"{model}",
                "messages":{TURNS},
                "system":{SYSTEM},
                "max_tokens":2048,
                "api_base":"http://127.0.0.1:1"
            }},
            "forwarded":{forwarded}
        }}"#
    );
    serde_json::from_str(&payload).unwrap()
}

async fn posted(router: &RouterMessages, mut request: MessagesDispatchInput) -> Extra {
    let server = serve(
        reply("200 OK", &[], r#"{"type":"message"}"#),
        Duration::ZERO,
    )
    .unwrap();
    request.request.as_mut().unwrap().api_base = Some(format!("http://{}", server.address));
    router.dispatch(request).await.unwrap();
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/messages HTTP/1.1");
    serde_json::from_str(&sent.body).unwrap()
}

#[tokio::test]
async fn executor_dispatch_keeps_mock_metadata_without_python() {
    let environment = BTreeMap::new();
    let client = outbound_client(&environment).unwrap();
    let executors = generic_executors(&client, &[], &environment).unwrap();
    let request = input(
        SONNET,
        r#"{"mock_response":"ok","model_info":{"id":"primary"}}"#,
    );
    let answer = executors.messages.dispatch(request).await.unwrap();
    assert!(matches!(answer.result, MessagesNativeCallResult::Native(_)));
    assert_eq!(
        answer.source.hidden_params().get("model_id"),
        Some(&Json::Text("primary".to_owned()))
    );
    assert_eq!(answer.source.model().as_deref(), Some(SONNET));
}

#[rstest]
#[case::ordinary("{}")]
#[case::empty(r#"{"mock_response":""}"#)]
#[case::null(r#"{"mock_response":null}"#)]
#[case::wrong_type(r#"{"mock_response":true}"#)]
#[tokio::test]
async fn non_mock_dispatch_requires_the_interpreter(#[case] forwarded: &str) {
    let (mut router, _) = dispatcher(OFF);
    router.settings = Arc::new(Detached);
    let Err(failure) = router.dispatch(input("openai/gpt-4o", forwarded)).await else {
        panic!("dispatched a non-mock request without an interpreter")
    };
    assert_eq!(failure.class, "Exception");
    assert!(failure.message.contains("router_settings"));
}

#[tokio::test]
async fn mock_dispatch_propagates_invalid_package_settings() {
    let (router, _) = dispatcher(r#"{"settings":{}}"#);
    let request = input(SONNET, r#"{"mock_response":"ok"}"#);
    let Err(failure) = router.dispatch(request).await else {
        panic!("mock dispatch ignored invalid settings")
    };
    assert_eq!(failure.class, "Exception");
    assert!(failure.message.contains("prompt_caching"));
}

#[derive(Clone, Copy)]
enum Base {
    Missing,
    Empty,
    Explicit,
}

#[rstest]
#[case::key(None, Base::Explicit, "sk-current", "/v1/messages")]
#[case::base(Some("sk-call"), Base::Missing, "sk-call", "/live/v1/messages")]
#[case::empty_base(Some("sk-call"), Base::Empty, "sk-call", "/live/v1/messages")]
#[case::both(None, Base::Missing, "sk-current", "/live/v1/messages")]
#[case::neither(Some("sk-call"), Base::Explicit, "sk-call", "/v1/messages")]
#[tokio::test]
async fn only_missing_credentials_use_the_current_environment(
    #[case] key: Option<&str>,
    #[case] deployment: Base,
    #[case] expected_key: &str,
    #[case] path: &str,
) {
    let (mut router, _) = dispatcher(OFF);
    let server = serve(
        reply("200 OK", &[], r#"{"type":"message"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", server.address);
    let live = format!("{base}/live");
    let needs_environment = key.is_none() || !matches!(deployment, Base::Explicit);
    router.environment = Box::new(move || {
        assert!(needs_environment);
        BTreeMap::from([
            ("ANTHROPIC_API_KEY".to_owned(), "sk-current".to_owned()),
            ("ANTHROPIC_BASE_URL".to_owned(), live.clone()),
        ])
    });
    let mut request = input(SONNET, "{}");
    let params = request.request.as_mut().unwrap();
    params.api_key = key.map(SecretString::from);
    params.api_base = match deployment {
        Base::Missing => None,
        Base::Empty => Some(String::new()),
        Base::Explicit => Some(base),
    };
    router.dispatch(request).await.unwrap();
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, format!("POST {path} HTTP/1.1"));
    assert!(sent.head.contains(&format!("x-api-key: {expected_key}")));
}

#[tokio::test]
async fn source_enables_caching_with_environment_off() {
    let (router, _) = dispatcher(r#"{"settings":{},"prompt_caching":{"enabled":true,"ttl":"5m"}}"#);
    let request = input(SONNET, r#"{"enable_prompt_caching":false}"#);
    let body = posted(&router, request).await;
    let turns: Json = serde_json::from_str(
        r#"[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral","ttl":"5m"}}]}]"#,
    ).unwrap();
    assert_eq!(body.get("messages"), Some(&turns));
    assert!(!body.contains_key("enable_prompt_caching"));
}

#[tokio::test]
async fn each_dispatch_reads_cache_settings_and_ttl() {
    let (router, source) = dispatcher(OFF);
    let first = posted(&router, input(SONNET, "{}")).await;
    assert_eq!(
        first.get("system"),
        Some(&serde_json::from_str::<Json>(SYSTEM).unwrap())
    );
    assert_eq!(
        first.get("messages"),
        Some(&serde_json::from_str::<Json>(TURNS).unwrap())
    );
    assert!(!first.contains_key("cache_control"));

    ONE_HOUR.clone_into(&mut source.lock().unwrap());
    let second = posted(&router, input(SONNET, "{}")).await;
    let system: Json = serde_json::from_str(
        r#"[{"type":"text","text":"be brief","cache_control":{"type":"ephemeral","ttl":"1h"}}]"#,
    )
    .unwrap();
    let turns: Json = serde_json::from_str(
        r#"[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]"#,
    ).unwrap();
    assert_eq!(second.get("system"), Some(&system));
    assert_eq!(second.get("messages"), Some(&turns));
    assert!(!second.contains_key("prompt_caching"));
}

#[rstest]
#[case::short_false("f", Some(false))]
#[case::short_no("n", Some(false))]
#[case::true_letter(" T ", Some(true))]
#[case::yes_letter(" Y ", Some(true))]
#[case::false_letter(" F ", Some(false))]
#[case::no_letter(" N ", Some(false))]
#[case::shared(" on ", Some(true))]
#[case::unknown("ty", None)]
fn router_drop_strings_follow_the_declared_flag_forms(
    #[case] text: &str,
    #[case] expected: Option<bool>,
) {
    let flag = Json::Text(text.to_owned());
    assert_eq!(router_drop_params(&flag), expected);
}

#[rstest]
#[case::module(DROP, r#"{"drop_params":false}"#)]
#[case::request(KEEP, r#"{"drop_params":true}"#)]
#[case::text(KEEP, r#"{"drop_params":"true"}"#)]
#[case::short_true(KEEP, r#"{"drop_params":"t"}"#)]
#[case::short_yes(KEEP, r#"{"drop_params":"y"}"#)]
#[tokio::test]
async fn either_drop_flag_removes_unsupported_sampling(
    #[case] wire: &str,
    #[case] forwarded: &str,
) {
    let (router, _) = dispatcher(wire);
    let mut request = input(OPUS, forwarded);
    let params = request.request.as_mut().unwrap();
    params.temperature = Some(0.5_f64);
    params.top_p = Some(0.8_f64);
    params.top_k = Some(3);
    let body = posted(&router, request).await;
    assert!(!body.contains_key("temperature"));
    assert!(!body.contains_key("top_p"));
    assert!(!body.contains_key("top_k"));
}

#[tokio::test]
async fn drop_only_removes_unsupported_parameters() {
    let (router, _) = dispatcher(DROP);
    let mut request = input(OPUS, r#"{"speed":"fast"}"#);
    request.request.as_mut().unwrap().temperature = Some(1.0_f64);
    let body = posted(&router, request).await;
    assert_eq!(body.get("speed"), Some(&Json::Text("fast".to_owned())));
    assert_eq!(
        body.get("temperature"),
        Some(&serde_json::from_str::<Json>("1.0").unwrap())
    );
    let mut ordinary = input(SONNET, r#"{"speed":"fast"}"#);
    ordinary.request.as_mut().unwrap().temperature = Some(0.5_f64);
    let sonnet = posted(&router, ordinary).await;
    assert!(!sonnet.contains_key("speed"));
    assert_eq!(
        sonnet.get("temperature"),
        Some(&serde_json::from_str::<Json>("0.5").unwrap())
    );
}

#[rstest]
#[case::temperature(OPUS, "{}", "temperature")]
#[case::text(OPUS, r#"{"drop_params":"false"}"#, "temperature")]
#[case::speed(SONNET, r#"{"speed":"fast"}"#, "speed")]
#[tokio::test]
async fn unsupported_params_fail_when_dropping_is_off(
    #[case] model: &str,
    #[case] forwarded: &str,
    #[case] field: &str,
) {
    let (router, _) = dispatcher(KEEP);
    let mut request = input(model, forwarded);
    request.request.as_mut().unwrap().temperature = Some(0.5_f64);
    request.settings.behavior.drop_params = true;
    let Err(failure) = router.dispatch(request).await else {
        panic!("accepted unsupported {field}")
    };
    assert_eq!(failure.status, Some(400));
    assert_eq!(failure.class, "UnsupportedParamsError");
    assert!(failure.message.contains(field), "{}", failure.message);
}

#[tokio::test]
async fn full_settings_reader_rejects_dispatch_with_a_plain_exception() {
    let (mut router, _) = dispatcher(OFF);
    let reader = PackageSettings::default();
    let _occupied = Arc::clone(&reader.slots)
        .try_acquire_many_owned(16)
        .unwrap();
    router.settings = Arc::new(reader);
    let Err(failure) = router.dispatch(input("openai/gpt-4o", "{}")).await else {
        panic!("dispatched while all settings jobs were occupied")
    };
    assert_eq!(failure.class, "Exception");
    assert_eq!(failure.status, None);
    assert!(failure.message.contains("router_settings is overloaded"));
}

#[tokio::test]
async fn cancelled_reader_holds_capacity_until_the_job_finishes() {
    let reader = PackageSettings::default();
    let occupied = Arc::clone(&reader.slots)
        .try_acquire_many_owned(15)
        .unwrap();
    let (release, wait) = oneshot::channel();
    let pending = reader.run(move || {
        wait.blocking_recv().unwrap();
        Ok(OFF.to_owned())
    });
    assert!(pending.now_or_never().is_none());
    assert_eq!(reader.slots.available_permits(), 0);
    let failure = reader.read().await.unwrap_err();
    assert!(matches!(failure, SettingsError::Busy(_)));
    assert!(failure.to_string().contains("router_settings"));
    release.send(()).unwrap();
    reader.tasks.close();
    timeout(Duration::from_secs(5), reader.tasks.wait())
        .await
        .unwrap();
    drop(occupied);
    assert_eq!(reader.slots.available_permits(), 16);
}

#[rstest]
#[case::summarized(
    r#"{"type":"enabled","budget_tokens":1024}"#,
    r#"{"type":"enabled","budget_tokens":1024,"display":"summarized"}"#
)]
#[case::disabled(r#"{"type":"disabled"}"#, r#"{"type":"disabled"}"#)]
#[tokio::test]
async fn auto_summary_preserves_thinking_options(#[case] thinking: &str, #[case] expected: &str) {
    let (router, _) = dispatcher(
        r#"{"settings":{"behavior":{"reasoning_auto_summary":true}},"prompt_caching":{"enabled":false}}"#,
    );
    let mut request = input(SONNET, "{}");
    request.request.as_mut().unwrap().thinking = Some(serde_json::from_str(thinking).unwrap());
    let body = posted(&router, request).await;
    let value: Json = serde_json::from_str(expected).unwrap();
    assert_eq!(body.get("thinking"), Some(&value));
}

#[tokio::test]
async fn chat_url_switches_the_openai_bridge_per_dispatch() {
    let (router, source) = dispatcher(
        r#"{"settings":{"use_chat_completions_url_for_anthropic_messages":true},"prompt_caching":{"enabled":false}}"#,
    );
    let request = input("openai/gpt-4o", "{}");
    let first = router.dispatch(request.clone()).await.unwrap();
    assert!(matches!(first.result, MessagesNativeCallResult::Chat(_)));
    let responses = r#"{"settings":{"use_chat_completions_url_for_anthropic_messages":false},"prompt_caching":{"enabled":false}}"#;
    responses.clone_into(&mut source.lock().unwrap());
    let second = router.dispatch(request).await.unwrap();
    assert!(matches!(
        second.result,
        MessagesNativeCallResult::Responses(_)
    ));
}

#[rstest]
#[case::unknown(
    r#"{"settings":{},"prompt_caching":{"enabled":false},"api_key":"unexpected"}"#,
    "api_key"
)]
#[case::wrong_type(
    r#"{"settings":{"behavior":{"drop_params":"false"}},"prompt_caching":{"enabled":false}}"#,
    "settings.behavior.drop_params"
)]
#[case::missing_settings(r#"{"prompt_caching":{"enabled":false}}"#, "missing field `settings`")]
#[case::missing_caching(r#"{"settings":{}}"#, "prompt_caching")]
#[case::missing_flag(r#"{"settings":{},"prompt_caching":{}}"#, "enabled")]
#[case::trailing(r#"{"settings":{},"prompt_caching":{"enabled":false}} {}"#, "trailing")]
#[tokio::test]
async fn invalid_settings_fail_before_dispatch(#[case] wire: &str, #[case] field: &str) {
    let (router, _) = dispatcher(wire);
    let Err(failure) = router.dispatch(input("openai/gpt-4o", "{}")).await else {
        panic!("accepted invalid settings for {field}")
    };
    assert_eq!(failure.class, "Exception");
    assert_eq!(failure.status, None);
    assert!(
        failure.message.contains("router_settings"),
        "{}",
        failure.message
    );
    assert!(failure.message.contains(field), "{}", failure.message);
}
