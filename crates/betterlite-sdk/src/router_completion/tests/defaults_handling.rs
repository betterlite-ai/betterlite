use std::sync::Arc;

use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{Harness, chat_request, deployment, json, lock, object, settings, text};
use crate::call_setup::RequestMap;
use crate::router_completion::completion::routed_target;
use crate::router_completion::ports::DeploymentClients;
use crate::router_completion::support::merge_metadata;
use crate::router_completion::types::{Deployment, DeploymentSlot, RouterError, SyncAnswer};

struct MetadataClients(Arc<dyn DeploymentClients>);

impl DeploymentClients for MetadataClients {
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        let base = deployment
            .litellm_params
            .get("api_base")
            .cloned()
            .unwrap_or(Json::Null);
        if let Some(choice) = deployment.litellm_params.get("tool_choice") {
            request
                .entry(String::from("tool_choice"))
                .or_insert_with(|| choice.clone());
        }
        merge_metadata(request, "metadata", object(&[("api_base", base)]))
    }

    fn sync_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        self.0.sync_client(deployment, request)
    }

    fn async_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        self.0.async_client(deployment, request)
    }

    fn slot(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        self.0.slot(deployment, request)
    }
}

fn defaults_harness(api_base: Option<&str>, deployment_deadline: Option<&str>) -> Harness {
    let mut options = settings();
    options.default_litellm_params = object(&[
        ("tool_choice", text("auto")),
        ("temperature", json("0.2")),
        ("timeout", json("40")),
        ("stream_timeout", json("4")),
        ("fallbacks", json(r#"["backup"]"#)),
        (
            "metadata",
            Json::Object(object(&[("team", text("default"))])),
        ),
    ]);
    if let Some(base) = api_base {
        options
            .default_litellm_params
            .insert(String::from("api_base"), text(base));
    }
    let mut picked = deployment("group", "dep-model");
    picked
        .litellm_params
        .insert(String::from("timeout"), json("8"));
    picked
        .litellm_params
        .insert(String::from("tool_choice"), Json::Null);
    if let Some(timeout) = deployment_deadline {
        picked
            .litellm_params
            .insert(String::from("stream_timeout"), json(timeout));
    }
    let mut harness = Harness::new(options, picked);
    let parts = Arc::get_mut(&mut harness.router.parts).unwrap();
    parts.clients = Arc::new(MetadataClients(Arc::clone(&parts.clients)));
    harness
}

#[rstest]
#[case::sync_deployment(false, None, "8")]
#[case::async_deployment(true, None, "8")]
#[case::sync_explicit(false, Some("15"), "15")]
#[case::async_explicit(true, Some("15"), "15")]
#[tokio::test]
async fn completion_merges_defaults_after_deployment(
    #[case] asynchronous: bool,
    #[case] request_timeout: Option<&str>,
    #[case] expected_timeout: &str,
) {
    let harness = defaults_harness(Some("https://default.example"), None);
    let mut request = chat_request("group");
    if let Some(timeout) = request_timeout {
        request.insert(String::from("timeout"), json(timeout));
    }
    request.insert(String::from("tool_choice"), text("none"));
    request.insert(
        String::from("metadata"),
        Json::Object(object(&[("team", text("request")), ("trace", text("on"))])),
    );
    let arguments = capture_args(&harness, request, asynchronous).await;
    assert_provider_args(&arguments, expected_timeout);
}

async fn capture_args(harness: &Harness, request: RequestMap, asynchronous: bool) -> RequestMap {
    let target = if asynchronous {
        let _answer = harness
            .router
            .acompletion(request, None, None)
            .await
            .unwrap();
        &harness.async_target
    } else {
        let _answer = harness
            .router
            .completion(request, None, None)
            .await
            .unwrap();
        &harness.sync_target
    };
    let calls = lock(&target.seen);
    let [arguments] = calls.as_slice() else {
        panic!("expected one provider call")
    };
    arguments.clone()
}

fn assert_provider_args(arguments: &RequestMap, expected_timeout: &str) {
    assert_eq!(
        arguments.get("api_base"),
        Some(&text("https://default.example"))
    );
    assert_eq!(arguments.get("temperature"), Some(&json("0.2")));
    assert_eq!(arguments.get("tool_choice"), Some(&text("none")));
    assert_eq!(arguments.get("timeout"), Some(&json(expected_timeout)));
    assert_eq!(arguments.get("fallbacks"), Some(&json(r#"["backup"]"#)));
    assert_eq!(
        arguments.get("metadata"),
        Some(&Json::Object(object(&[
            ("team", text("default")),
            ("trace", text("on")),
            ("api_base", text("https://dep.example"))
        ])))
    );
}

#[rstest]
#[case::sync_default(false, None, None, "4")]
#[case::async_default(true, None, None, "4")]
#[case::sync_deployment(false, None, Some("5"), "5")]
#[case::async_request(true, Some("6"), Some("5"), "6")]
#[tokio::test]
async fn stream_deadline_precedes_call_timeout(
    #[case] asynchronous: bool,
    #[case] requested: Option<&str>,
    #[case] deployed: Option<&str>,
    #[case] expected: &str,
) {
    let harness = defaults_harness(None, deployed);
    let mut request = chat_request("group");
    request.insert(String::from("stream"), Json::Bool(true));
    request.insert(String::from("timeout"), json("7"));
    if let Some(deadline) = requested {
        request.insert(String::from("stream_timeout"), json(deadline));
    }
    let arguments = capture_args(&harness, request, asynchronous).await;
    assert_eq!(arguments.get("timeout"), Some(&json(expected)));
    assert_eq!(
        arguments.get("api_base"),
        Some(&text("https://dep.example"))
    );
}

#[rstest]
#[case::absent(None, r#""auto""#)]
#[case::explicit_null(Some("null"), "null")]
#[tokio::test]
async fn default_choice_fills_only_missing_deployment_choice(
    #[case] requested: Option<&str>,
    #[case] expected: &str,
) {
    let harness = defaults_harness(None, None);
    let mut request = chat_request("group");
    if let Some(choice) = requested {
        request.insert(String::from("tool_choice"), json(choice));
    }
    let arguments = capture_args(&harness, request, false).await;
    assert_eq!(arguments.get("tool_choice"), Some(&json(expected)));
}

#[tokio::test]
async fn mock_failure_skips_the_provider_target() {
    let harness = mock_harness(json(
        r#"{"kind":"failure","status":500,"message":"mock failure"}"#,
    ));
    let Err(error) = harness
        .router
        .acompletion(chat_request("group"), None, None)
        .await
    else {
        panic!("the selected mock must fail")
    };
    assert!(matches!(error.class, ErrorClass::InternalServer(_)));
    assert!(error.to_string().contains("mock failure"));
    assert!(lock(&harness.async_target.seen).is_empty());
}

#[tokio::test]
async fn mock_target_retries_with_the_same_error() {
    let harness = mock_harness(json(
        r#"{"kind":"failure","status":500,"message":"mock failure"}"#,
    ));
    let mut arguments = chat_request("openai/gpt-4o");
    arguments.extend(harness.router.settings.default_litellm_params.clone());
    let target = routed_target(harness.router.parts.sync_target.as_ref(), &arguments);
    assert_eq!(target.name(), "completion");
    let failure = target.retry(arguments, None).await.unwrap_err();
    assert!(matches!(failure.class, ErrorClass::InternalServer(_)));
}

fn mock_harness(mock: Json) -> Harness {
    let mut options = settings();
    options.default_litellm_params = object(&[(
        "mock_response",
        Json::Object(object(&[("_betterlite_router_mock", mock)])),
    )]);
    Harness::new(options, deployment("group", "openai/gpt-4o"))
}

#[rstest]
#[case::stream(true)]
#[case::response(false)]
#[tokio::test]
async fn mock_reply_uses_the_selected_model(#[case] streaming: bool) {
    let harness = mock_harness(json(
        r#"{
        "kind":"reply", "body":{"id":"mock"}, "chunks":[{"id":"mock"},{"id":"mock"}]
    }"#,
    ));
    let mut request = chat_request("group");
    request.insert(String::from("stream"), Json::Bool(streaming));
    let answer = harness
        .router
        .completion(request, None, None)
        .await
        .unwrap();
    assert!(lock(&harness.sync_target.seen).is_empty());
    match answer {
        SyncAnswer::Stream(mut stream) => {
            assert!(streaming);
            let chunk = json(r#"{"id":"mock","model":"openai/gpt-4o"}"#);
            assert_eq!(stream.next_chunk().unwrap().unwrap(), chunk);
            assert_eq!(stream.next_chunk().unwrap().unwrap(), chunk);
            assert!(stream.next_chunk().is_none());
        }
        SyncAnswer::Response(body) => {
            assert!(!streaming);
            let Json::Object(fields) = *body else {
                panic!("expected a mock completion object")
            };
            assert_eq!(fields.get("id"), Some(&text("mock")));
            assert_eq!(fields.get("model"), Some(&text("openai/gpt-4o")));
        }
    }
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
