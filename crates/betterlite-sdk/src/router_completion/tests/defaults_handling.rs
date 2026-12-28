use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{Harness, chat_request, deployment, json, lock, object, settings, text};
use crate::call_setup::RequestMap;

fn defaults_harness() -> Harness {
    let mut options = settings();
    options.default_litellm_params = object(&[
        ("api_base", text("https://default.example")),
        ("tool_choice", text("auto")),
        ("temperature", json("0.2")),
        ("timeout", json("40")),
        ("fallbacks", json(r#"["backup"]"#)),
        (
            "metadata",
            Json::Object(object(&[("team", text("default"))])),
        ),
    ]);
    let mut picked = deployment("group", "dep-model");
    picked
        .litellm_params
        .insert(String::from("timeout"), json("8"));
    Harness::new(options, picked)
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
    let harness = defaults_harness();
    let mut request = chat_request("group");
    if let Some(timeout) = request_timeout {
        request.insert(String::from("timeout"), json(timeout));
    }
    request.insert(String::from("tool_choice"), text("none"));
    request.insert(
        String::from("metadata"),
        Json::Object(object(&[("team", text("request")), ("trace", text("on"))])),
    );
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
    assert_provider_args(arguments, expected_timeout);
}

fn assert_provider_args(arguments: &RequestMap, expected_timeout: &str) {
    assert_eq!(
        arguments.get("api_base"),
        Some(&text("https://dep.example"))
    );
    assert_eq!(arguments.get("temperature"), Some(&json("0.2")));
    assert_eq!(arguments.get("tool_choice"), Some(&text("none")));
    assert_eq!(arguments.get("timeout"), Some(&json(expected_timeout)));
    assert!(!arguments.contains_key("fallbacks"));
    assert_eq!(
        arguments.get("metadata"),
        Some(&Json::Object(object(&[
            ("team", text("default")),
            ("trace", text("on"))
        ])))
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
