use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::{reply::reply, server::serve as serve_http};
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use futures_util::stream::{self, StreamExt as _};
use rstest::rstest;
use tower::ServiceExt as _;

use super::hosted::{HOSTED_TEXT_REPLY, TEXT_OPENAI, exchange, sent_json};
use crate::app::inference::evals::tests::capture;
use crate::cache_settings_update::manager::{CacheParams, CacheReinit as _};
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::chat::call_hooks::tests::{hooked_app, posted};
use crate::routes::embeddings::tests::router_logging_calls::routed_app;
use crate::state::ServerState;

// a local cache on the booted gateway, and the router built again over it
pub(super) fn with_local_cache(state: &ServerState) {
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    state.shared.cache_reinit.init_cache(&params).unwrap();
    let construction = RouterConstruction::default();
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, true, construction);
    assert!(installed.unwrap());
}

// the deployment's default joins the cache arguments, so a caller naming the same value hits
#[rstest]
#[case::best_of("best_of", "2")]
#[case::echo_on("echo", "true")]
#[case::echo_off("echo", "false")]
#[tokio::test(flavor = "multi_thread")]
async fn deployment_defaults_join_the_cache_key(#[case] field: &str, #[case] value: &str) {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_TEXT_REPLY,
    );
    let served = serve_http(response, Duration::ZERO).unwrap();
    let extra = format!("      {field}: {value}\n");
    let (app, state, _test) = hooked_app(TEXT_OPENAI, served.address, &extra).await;
    with_local_cache(&state);
    let plain = posted("/v1/completions", r#"{"model":"routed","prompt":"hello"}"#);
    let first = exchange(app.clone(), plain, served).await.unwrap();
    let expected: JsonValue = serde_json::from_str(value).unwrap();
    assert_eq!(sent_json(Ok(first))[field], expected);
    let writes = &state.shared.cache_writes.tasks;
    writes.close();
    writes.wait().await;
    writes.reopen();
    let named = format!(r#"{{"model":"routed","prompt":"hello","{field}":{value}}}"#);
    let second = app
        .oneshot(posted("/v1/completions", &named))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    assert!(second.headers().contains_key("x-litellm-cache-key"));
}

// two deployments of one group differ only in one default, so each one's answer is cached under its own key
#[rstest]
#[case::best_of("best_of", ["2", "3"])]
#[case::echo("echo", ["true", "false"])]
#[tokio::test(flavor = "multi_thread")]
async fn deployment_defaults_split_the_cache_by_deployment(
    #[case] field: &str,
    #[case] values: [&str; 2],
) {
    let served = ["alpha", "beta"].map(|text| {
        let answer =
            HOSTED_TEXT_REPLY.replace(r#""text":"answer""#, &format!(r#""text":"{text}""#));
        let response = reply("200 OK", &[("content-type", "application/json")], &answer);
        serve_http(response, Duration::ZERO).unwrap()
    });
    let [alpha, beta] = served;
    let [low, high] = values;
    let extra = format!(
        "      {field}: {low}\n      timeout: 5\n  - model_name: routed\n    litellm_params:\n      model: {TEXT_OPENAI}\n      api_key: sk-test\n      api_base: http://{}/v1\n      {field}: {high}\n      timeout: 5\n",
        beta.address
    );
    let (app, state, _test) = hooked_app(TEXT_OPENAI, alpha.address, &extra).await;
    with_local_cache(&state);
    // the shuffle picks a deployment at random, so repeated rounds reach both and repeat each
    let shared: &ServerState = &state;
    let rounds = stream::iter(0_u8..24).then(move |_round| cached_round(app.clone(), shared));
    let answers: Vec<(String, Option<String>)> = rounds.collect().await;
    let keys = answers.into_iter().fold(
        BTreeMap::<String, BTreeSet<String>>::new(),
        |mut grouped, (text, named)| {
            grouped.entry(text).or_default().extend(named);
            grouped
        },
    );
    let (Some(first), Some(second)) = (keys.get("alpha"), keys.get("beta")) else {
        panic!("one deployment's answer was served for both: {keys:?}");
    };
    assert_eq!((first.len(), second.len()), (1, 1), "{keys:?}");
    assert_ne!(first, second);
    let sent = [capture(alpha).await.unwrap(), capture(beta).await.unwrap()];
    let defaults = sent.map(|request| sent_json(Ok(request))[field].clone());
    let expected = values.map(|value| serde_json::from_str::<JsonValue>(value).unwrap());
    assert_eq!(defaults, expected);
}

// one plain request's answer text and cache key, read once the cache writes it started have landed
async fn cached_round(app: Router, state: &ServerState) -> (String, Option<String>) {
    let plain = posted("/v1/completions", r#"{"model":"routed","prompt":"hello"}"#);
    let response = app.oneshot(plain).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let key = response.headers().get("x-litellm-cache-key");
    let named = key.map(|value| value.to_str().unwrap().to_owned());
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let answer: JsonValue = serde_json::from_slice(&body).unwrap();
    let writes = &state.shared.cache_writes.tasks;
    writes.close();
    writes.wait().await;
    writes.reopen();
    let text = answer["choices"][0]["text"].as_str().unwrap().to_owned();
    (text, named)
}

// the request data each during-call and success hook was handed, in call order
#[derive(Default)]
struct DataHooks {
    seen: Mutex<Vec<JsonMap>>,
}

impl ProxyHooks for DataHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        Box::pin(ready(Ok(call.data)))
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        self.seen.lock().unwrap().push(call.data.clone());
        Box::pin(ready(Ok(())))
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        self.seen.lock().unwrap().push(call.data.clone());
        Box::pin(ready(Ok(call.response)))
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        _input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        Box::pin(ready(None))
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(ready(BTreeMap::new()))
    }

    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}

// common_request_processing hands the callbacks the request data, and the router merges the defaults only for the model call
#[tokio::test]
async fn callbacks_keep_the_caller_data() {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_TEXT_REPLY,
    );
    let served = serve_http(response, Duration::ZERO).unwrap();
    let extra = "      best_of: 2\n      echo: true\n      allowed_openai_params: [temperature]\n";
    let (app, _state, test) = routed_app(TEXT_OPENAI, served.address, extra).await;
    let hooks = Arc::new(DataHooks::default());
    let installed: Arc<dyn ProxyHooks> = Arc::<DataHooks>::clone(&hooks);
    install_hooks_service(&test.logging, installed);
    let plain = posted("/v1/completions", r#"{"model":"routed","prompt":"hello"}"#);
    let payload = sent_json(exchange(app, plain, served).await);
    assert_eq!(payload["best_of"], JsonValue::from(2_i64), "{payload}");
    assert_eq!(payload["echo"], JsonValue::Bool(true), "{payload}");
    let seen = hooks.seen.lock().unwrap().clone();
    assert!(
        seen.len() >= 2,
        "the during-call and success hooks ran: {seen:?}"
    );
    let defaults = ["best_of", "echo", "allowed_openai_params"];
    let leaked = seen
        .iter()
        .any(|data| defaults.iter().any(|name| data.contains_key(*name)));
    assert!(!leaked, "a callback saw a deployment default: {seen:?}");
}
