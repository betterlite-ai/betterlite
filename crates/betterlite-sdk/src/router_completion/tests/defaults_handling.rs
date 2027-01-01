use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::support::{
    Harness, chat_request, chunk, counts, deployment, json, lock, model_of, object, settings, text,
};
use super::{TestLookup, answer_hidden};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use crate::router_completion::ports::{CompletionTimeouts, DeploymentClients, FallbackRuns};
use crate::router_completion::support::merge_metadata;
use crate::router_completion::types::{
    AsyncAnswer, AsyncAttempt, CallCounts, Deployment, DeploymentSlot, FallbackRun, RouterError,
    SyncAnswer, SyncAttempt,
};

type Slot = Option<Box<dyn DeploymentSlot>>;

impl DeploymentClients for TestLookup {
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        let base = deployment.litellm_params["api_base"].clone();
        let fields = object(&[("api_base", base), ("team", text("deployment"))]);
        merge_metadata(request, "metadata", fields)
    }

    fn sync_client(&self, _: &Deployment, request: &RequestMap) -> Json {
        Json::Object(request.clone())
    }

    fn async_client(&self, _: &Deployment, request: &RequestMap) -> Json {
        Json::Object(request.clone())
    }

    fn slot(&self, _: &Deployment, _: &RequestMap) -> Result<Slot, RouterError> {
        Ok(None)
    }
}

#[rstest]
#[case::deployment(r#"{"timeout":5}"#, "{}", "5")]
#[case::deployment_alias(r#"{"request_timeout":6}"#, "{}", "6")]
#[case::caller(r#"{"timeout":5}"#, r#"{"timeout":2,"request_timeout":1}"#, "2")]
#[case::alias(r#"{"timeout":5}"#, r#"{"timeout":null,"request_timeout":0}"#, "0")]
#[case::stream(STREAM, r#"{"stream":true,"timeout":5}"#, "7")]
#[case::request_stream(STREAM, r#"{"stream":true,"stream_timeout":3}"#, "3")]
#[case::router_stream(r#"{"timeout":5}"#, r#"{"stream":true}"#, "20.0")]
#[case::router_timeout("{}", "{}", "12.0")]
#[tokio::test]
async fn selected_defaults(
    #[case] params: &str,
    #[case] input: &str,
    #[case] timeout: &str,
    #[values(true, false)] sync: bool,
    #[values(("[]", None), (TOOLS, Some("0")))] overrides: (&str, Option<&str>),
) {
    let mut options = settings();
    options.default_litellm_params = serde_json::from_str(DEFAULTS).unwrap();
    let mut picked = deployment("group", "dep-model");
    let extra = serde_json::from_str::<RequestMap>(params).unwrap();
    picked.litellm_params.extend(extra);
    let mut harness = Harness::new(options, picked);
    Arc::get_mut(&mut harness.router.parts).unwrap().clients = Arc::new(TestLookup);
    *lock(&harness.fallbacks.timeouts) = CompletionTimeouts {
        timeout: 12.0_f64,
        explicit_timeout: true,
        stream_timeout: Some(20.0_f64),
        request_timeout: None,
    };
    let mut call = chat_request("group");
    call.extend(serde_json::from_str::<RequestMap>(input).unwrap());
    call.insert(String::from("metadata"), json(r#"{"team":"caller"}"#));
    let (tools, temperature) = overrides;
    call.insert(String::from("tools"), json(tools));
    call.insert(String::from("tool_choice"), text("none"));
    call.extend(temperature.map(|value| (String::from("temperature"), json(value))));
    let args = run(&harness, call, sync).await.unwrap();
    assert!(matches!(&args["client"], Json::Object(lookup) if lookup["api_key"] == text("k2")));
    assert_eq!(args["model"], text("provider"));
    assert_eq!(args["api_base"], text("https://default.example"));
    assert_eq!(args["temperature"], json(temperature.unwrap_or("0.2")));
    assert!(!args.contains_key("top_p"));
    assert_eq!(args["timeout"], json(timeout));
    assert_eq!(args["tools"], json(tools));
    assert_eq!(args["tool_choice"], text("none"));
    let merged = json(r#"{"team":"router","api_base":"https://dep.example"}"#);
    assert_eq!(args["metadata"], merged);
}

const STREAM: &str = r#"{"stream_timeout":7}"#;
const TOOLS: &str = r#"[{"type":"function","function":{"name":"lookup"}}]"#;
const DEFAULTS: &str = r#"{
    "api_base":"https://default.example","model":"provider","api_key":"k2",
    "temperature":0.2,"timeout":30,"stream_timeout":10,"top_p":null,"metadata":{"team":"router"},
    "tools":[{"type":"function","function":{"name":"search"}}],"tool_choice":"auto"
}"#;

struct ModelMetadata;

#[async_trait]
impl ResponseMetadataUpdater for ModelMetadata {
    async fn update(&self, hidden: Option<&mut JsonObject>, update: MetadataUpdate<'_>) {
        let model = update.model.unwrap();
        assert_eq!(model_of(update.request), Some(model));
        hidden
            .unwrap()
            .insert(String::from("target_model"), text(model));
    }
}

fn model_override() -> Harness {
    let mut options = settings();
    options.default_litellm_params = object(&[("model", text("gpt-4o-mini"))]);
    let mut harness = Harness::new(options, deployment("group", "gpt-4o"));
    Arc::get_mut(&mut harness.router.parts).unwrap().metadata = Arc::new(ModelMetadata);
    harness
}

#[rstest]
#[case::sync(true)]
#[case::asynchronous(false)]
#[tokio::test]
async fn default_model_identifies_the_stream_and_metadata(#[case] sync: bool) {
    let harness = model_override();
    let target = if sync {
        &harness.sync_target
    } else {
        &harness.async_target
    };
    lock(&target.streams).insert(String::from("gpt-4o-mini"), vec![chunk("hi")]);
    let mut call = chat_request("group");
    call.insert(String::from("stream"), Json::Bool(true));
    let hidden = if sync {
        let answer = harness.router.completion(call, None, None).await.unwrap();
        let SyncAnswer::Stream(stream) = answer else {
            panic!("expected the target model's sync stream");
        };
        assert_eq!(stream.model(), "gpt-4o-mini");
        assert!(lock(&harness.router.counters).is_empty());
        stream.hidden_params()
    } else {
        let answer = harness.router.acompletion(call, None, None).await.unwrap();
        let AsyncAnswer::Stream(stream) = answer else {
            panic!("expected the target model's async stream");
        };
        let taken = lock(&harness.streams.takeovers);
        assert_eq!(taken[0].model, "gpt-4o-mini");
        assert_eq!(model_of(&taken[0].run.request), Some("group"));
        assert_eq!(counts(&harness.router, "gpt-4o").success, 1);
        assert_eq!(
            counts(&harness.router, "gpt-4o-mini"),
            CallCounts::default()
        );
        stream.hidden_params()
    };
    assert_eq!(hidden["target_model"], text("gpt-4o-mini"));
    assert_eq!(hidden["model_id"], text("dep-1"));
}

#[rstest]
#[case::body(CallOutcome::Response(json("{}")))]
#[case::responses_stream(CallOutcome::ResponsesStream(json("{}")))]
#[tokio::test]
async fn default_model_identifies_response_metadata(
    #[case] body: CallOutcome,
    #[values(true, false)] sync: bool,
) {
    let harness = model_override();
    let hidden = answer_hidden(&harness, body, sync).await;
    assert_eq!(hidden["target_model"], text("gpt-4o-mini"));
    if !sync {
        assert_eq!(counts(&harness.router, "gpt-4o").success, 1);
    }
}

#[tokio::test]
async fn default_model_keeps_deployment_counters() {
    let harness = model_override();
    let call = chat_request("group");
    run(&harness, call.clone(), false).await.unwrap();
    lock(&harness.async_target.failures).insert(String::from("gpt-4o-mini"));
    run(&harness, call, false).await.unwrap_err();
    let expected = CallCounts {
        total: 2,
        success: 1,
        fail: 1,
    };
    assert_eq!(counts(&harness.router, "gpt-4o"), expected);
    assert_eq!(
        counts(&harness.router, "gpt-4o-mini"),
        CallCounts::default()
    );
    assert_eq!(model_of(&lock(&harness.stamps.requests)[0]), Some("group"));
}

struct DirectWalk;

#[async_trait]
impl FallbackRuns for DirectWalk {
    fn update(&self, _: &str, _: &mut RequestMap) -> Result<(), RouterError> {
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        attempt.call(run.request).await
    }

    async fn run_sync(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        attempt.call(run.request).await
    }
}

#[rstest]
#[case::sync(true)]
#[case::asynchronous(false)]
#[tokio::test]
async fn default_timeout_precedes_param_default(#[case] sync: bool) {
    let mut options = settings();
    options.default_litellm_params = object(&[("timeout", json("30"))]);
    let mut harness = Harness::new(options, deployment("group", "dep-model"));
    let ordinary = run(&harness, chat_request("group"), sync).await.unwrap();
    assert_eq!(ordinary["timeout"], json("6000.0"));
    Arc::get_mut(&mut harness.router.parts).unwrap().fallbacks = Arc::new(DirectWalk);
    let args = run(&harness, chat_request("group"), sync).await.unwrap();
    assert_eq!(args["timeout"], json("6000.0"));
}

#[rstest]
#[case::default_stream(Json::Bool(true), None, None, "10")]
#[case::per_attempt_stream(Json::Bool(true), Some(4.0_f64), None, "4.0")]
#[case::router_stream_first(Json::Bool(true), Some(4.0_f64), Some(20.0_f64), "20.0")]
#[case::per_attempt_ordinary(Json::Bool(false), Some(4.0_f64), Some(20.0_f64), "4.0")]
#[tokio::test]
async fn router_timeout_precedence(
    #[case] stream: Json,
    #[case] request_timeout: Option<f64>,
    #[case] stream_timeout: Option<f64>,
    #[case] expected: &str,
    #[values(true, false)] sync: bool,
) {
    let mut options = settings();
    options.default_litellm_params = serde_json::from_str(DEFAULTS).unwrap();
    let harness = Harness::new(options, deployment("group", "dep-model"));
    *lock(&harness.fallbacks.timeouts) = CompletionTimeouts {
        timeout: 12.0_f64,
        explicit_timeout: true,
        request_timeout,
        stream_timeout,
    };
    let mut call = chat_request("group");
    call.insert(String::from("stream"), stream);
    let args = run(&harness, call, sync).await.unwrap();
    assert_eq!(args["timeout"], json(expected));
}

#[rstest]
#[case::sync(true)]
#[case::asynchronous(false)]
#[tokio::test]
async fn streaming_falls_back_to_current_ordinary_timeout(#[case] sync: bool) {
    let mut options = settings();
    options.default_litellm_params = object(&[("timeout", json("30"))]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("stream"), Json::Bool(true));
    lock(&harness.fallbacks.timeouts).timeout = 12.5_f64;
    let first = run(&harness, call.clone(), sync).await.unwrap();
    assert_eq!(first["timeout"], json("12.5"));
    lock(&harness.fallbacks.timeouts).timeout = 0.0_f64;
    let second = run(&harness, call, sync).await.unwrap();
    assert_eq!(second["timeout"], json("0.0"));
}

#[rstest]
#[case::sync(true)]
#[case::asynchronous(false)]
#[tokio::test]
async fn invalid_router_timeout_cannot_select_param_default(#[case] sync: bool) {
    let mut options = settings();
    options.default_litellm_params = object(&[("timeout", json("30"))]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    lock(&harness.fallbacks.timeouts).timeout = f64::INFINITY;
    let error = run(&harness, chat_request("group"), sync)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "the router timeout must be finite");
    assert!(lock(&harness.router.counters).is_empty());
    assert!(lock(&harness.sync_target.seen).is_empty());
    assert!(lock(&harness.async_target.seen).is_empty());
}

async fn run(harness: &Harness, call: RequestMap, sync: bool) -> Result<RequestMap, RouterError> {
    let target = if sync {
        harness.router.completion(call, None, None).await?;
        &harness.sync_target
    } else {
        harness.router.acompletion(call, None, None).await?;
        &harness.async_target
    };
    Ok(lock(&target.seen).pop().unwrap())
}

#[rstest]
#[case::caller_alias(r#"{"timeout":5}"#, r#"{"request_timeout":2}"#, "2")]
#[case::router_stream("{}", r#"{"stream":true,"timeout":5}"#, "20.0")]
#[case::deployment_alias(r#"{"request_timeout":4}"#, "{}", "4")]
#[case::caller_null(r#"{"timeout":5}"#, r#"{"timeout":null}"#, "5")]
#[case::router_ordinary("{}", r#"{"timeout":null}"#, "12.0")]
#[tokio::test]
async fn empty_defaults_resolve_competing_timeouts(
    #[case] params: &str,
    #[case] input: &str,
    #[case] expected: &str,
    #[values(true, false)] sync: bool,
) {
    let mut picked = deployment("group", "dep-model");
    picked
        .litellm_params
        .extend(serde_json::from_str::<RequestMap>(params).unwrap());
    let harness = Harness::new(settings(), picked);
    *lock(&harness.fallbacks.timeouts) = CompletionTimeouts {
        timeout: 12.0_f64,
        explicit_timeout: true,
        stream_timeout: Some(20.0_f64),
        request_timeout: None,
    };
    let mut call = chat_request("group");
    call.extend(serde_json::from_str::<RequestMap>(input).unwrap());
    let args = run(&harness, call, sync).await.unwrap();
    assert_eq!(args["timeout"], json(expected));
    assert!(!args.contains_key("metadata"));
}

#[rstest]
#[case::ordinary(Some(12.0_f64), None, "12.0")]
#[case::per_attempt(Some(12.0_f64), Some(4.0_f64), "4.0")]
#[case::package_with_per_attempt(None, Some(4.0_f64), "4.0")]
#[case::explicit_per_attempt(None, Some(6000.0_f64), "6000.0")]
#[case::explicit_package_value(Some(6000.0_f64), None, "6000.0")]
#[case::zero(Some(0.0_f64), None, "0.0")]
#[tokio::test]
async fn empty_defaults_keep_router_timeouts(
    #[case] timeout: Option<f64>,
    #[case] request_timeout: Option<f64>,
    #[case] expected: &str,
    #[values(true, false)] sync: bool,
) {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    *lock(&harness.fallbacks.timeouts) = CompletionTimeouts {
        timeout: timeout.unwrap_or(CompletionTimeouts::PACKAGE_DEFAULT.timeout),
        explicit_timeout: timeout.is_some(),
        request_timeout,
        stream_timeout: None,
    };
    let args = run(&harness, chat_request("group"), sync).await.unwrap();
    assert_eq!(args["timeout"], json(expected));
    assert!(!args.contains_key("metadata"));
}

#[rstest]
#[case::sync(true)]
#[case::asynchronous(false)]
#[tokio::test]
async fn empty_defaults_keep_the_global_timeout(#[case] sync: bool) {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    lock(&harness.fallbacks.timeouts).timeout = 8.5_f64;
    let args = run(&harness, chat_request("group"), sync).await.unwrap();
    assert_eq!(args["timeout"], json("8.5"));
}

#[rstest]
#[case::sync(true)]
#[case::asynchronous(false)]
#[tokio::test]
async fn empty_and_invalid_defaults(#[case] sync: bool) {
    let plain = Harness::new(settings(), deployment("group", "dep-model"));
    let call = chat_request("group");
    let args = run(&plain, call.clone(), sync).await.unwrap();
    assert!(!args.contains_key("metadata"));
    assert!(!args.contains_key("timeout"));
    let mut with_null = call.clone();
    with_null.insert(String::from("timeout"), Json::Null);
    let resolved = run(&plain, with_null, sync).await.unwrap();
    assert_eq!(resolved["timeout"], json("6000.0"));
    let mut options = settings();
    options.default_litellm_params = object(&[("metadata", text("invalid"))]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let error = run(&harness, call, sync).await.unwrap_err();
    assert_eq!(error.to_string(), "the metadata default must be an object");
    assert_eq!(error.failed_deployment_id.as_deref(), Some("group"));
    assert_eq!(*lock(&harness.clients.updates), vec![String::from("group")]);
    assert!(lock(&harness.router.counters).is_empty());
    assert!(lock(&harness.sync_target.seen).is_empty());
    assert!(lock(&harness.async_target.seen).is_empty());
}

#[rstest]
#[case::request(true, "2", "10", Some("23.5"), "2")]
#[case::deployment(true, "null", "10", Some("23.5"), "10")]
#[case::configured(true, "null", "null", Some("23.5"), "23.5")]
#[case::empty_defaults(true, "null", "10", None, "10")]
#[case::plain_call(false, "2", "10", Some("23.5"), "7")]
#[case::ordinary_stream_timeout(true, "null", "null", Some("null"), "7")]
#[tokio::test]
async fn completion_resolves_selected_stream_deadline(
    #[case] stream: bool,
    #[case] requested: &str,
    #[case] deployed: &str,
    #[case] configured: Option<&str>,
    #[case] expected: &str,
) {
    let mut options = settings();
    if let Some(value) = configured {
        options.default_litellm_params = object(&[("stream_timeout", json(value))]);
    }
    let mut picked = deployment("group", "dep-model");
    picked
        .litellm_params
        .insert(String::from("stream_timeout"), json(deployed));
    let harness = Harness::new(options, picked);
    let mut call = chat_request("group");
    call.insert(String::from("stream"), Json::Bool(stream));
    call.insert(String::from("stream_timeout"), json(requested));
    call.insert(String::from("timeout"), json("7"));
    harness.attempt(call.clone()).await.unwrap();
    harness.router.completion(call, None, None).await.unwrap();
    let effective = json(expected);
    let asynchronous = lock(&harness.async_target.seen);
    let synchronous = lock(&harness.sync_target.seen);
    assert_eq!(
        asynchronous.first().unwrap().get("timeout"),
        Some(&effective)
    );
    assert_eq!(
        synchronous.first().unwrap().get("timeout"),
        Some(&effective)
    );
}

#[tokio::test]
async fn defaults_keep_request_values_and_skip_null_defaults() {
    let mut options = settings();
    options.default_litellm_params = object(&[
        ("temperature", json("0.2")),
        ("top_p", Json::Null),
        ("max_tokens", json("0")),
    ]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("temperature"), json("0.9"));
    call.insert(String::from("max_tokens"), Json::Null);
    harness
        .router
        .update_kwargs_with_default_litellm_params(&mut call, "metadata")
        .expect("the defaults merge");
    assert_eq!(call.get("temperature"), Some(&json("0.9")));
    assert_eq!(call.get("max_tokens"), Some(&Json::Null));
    assert!(!call.contains_key("top_p"));
    assert_eq!(call.get("metadata"), Some(&Json::Object(object(&[]))));
    let mut plain = chat_request("group");
    harness
        .router
        .update_kwargs_with_default_litellm_params(&mut plain, "metadata")
        .expect("the defaults merge");
    assert_eq!(plain.get("max_tokens"), Some(&json("0")));
    assert_eq!(plain.get("temperature"), Some(&json("0.2")));
}

#[tokio::test]
async fn defaults_merge_metadata_under_the_given_key() {
    let mut options = settings();
    options.default_litellm_params = object(&[(
        "metadata",
        Json::Object(object(&[("team", text("y")), ("owner", text("z"))])),
    )]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(
        String::from("metadata"),
        Json::Object(object(&[("project", text("a")), ("team", text("x"))])),
    );
    harness
        .router
        .update_kwargs_with_default_litellm_params(&mut call, "litellm_metadata")
        .expect("the defaults merge");
    let Some(Json::Object(created)) = call.get("litellm_metadata") else {
        panic!("the custom metadata key is created");
    };
    assert_eq!(created.get("team"), Some(&text("y")));
    assert_eq!(created.get("owner"), Some(&text("z")));
    let Some(Json::Object(own)) = call.get("metadata") else {
        panic!("the request's metadata stays");
    };
    assert_eq!(own.get("team"), Some(&text("x")));
    harness
        .router
        .update_kwargs_with_default_litellm_params(&mut call, "metadata")
        .expect("the defaults merge");
    let Some(Json::Object(merged)) = call.get("metadata") else {
        panic!("the request's metadata stays an object");
    };
    assert_eq!(merged.get("project"), Some(&text("a")));
    assert_eq!(merged.get("team"), Some(&text("y")));
    assert_eq!(merged.get("owner"), Some(&text("z")));
}

#[tokio::test]
async fn defaults_treat_a_null_metadata_as_empty() {
    let mut options = settings();
    options.default_litellm_params =
        object(&[("metadata", Json::Object(object(&[("owner", text("z"))])))]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("metadata"), Json::Null);
    harness
        .router
        .update_kwargs_with_default_litellm_params(&mut call, "metadata")
        .expect("the defaults merge");
    let Some(Json::Object(merged)) = call.get("metadata") else {
        panic!("a null metadata becomes an object");
    };
    assert_eq!(merged.get("owner"), Some(&text("z")));
}

#[tokio::test]
async fn defaults_reject_non_object_metadata() {
    let mut options = settings();
    options.default_litellm_params =
        object(&[("metadata", Json::Object(object(&[("owner", text("z"))])))]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("metadata"), text("nope"));
    let error = harness
        .router
        .update_kwargs_with_default_litellm_params(&mut call, "metadata")
        .expect_err("text metadata fails");
    assert_eq!(error.to_string(), "the metadata value must be an object");
    let mut broken = settings();
    broken.default_litellm_params = object(&[("metadata", text("nope"))]);
    let broken_harness = Harness::new(broken, deployment("group", "dep-model"));
    let mut broken_call = chat_request("group");
    let broken_error = broken_harness
        .router
        .update_kwargs_with_default_litellm_params(&mut broken_call, "metadata")
        .expect_err("a text metadata default fails");
    assert_eq!(
        broken_error.to_string(),
        "the metadata default must be an object"
    );
}
