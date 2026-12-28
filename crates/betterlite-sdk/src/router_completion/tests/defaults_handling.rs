use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{Harness, chat_request, deployment, json, lock, object, settings, text};

#[rstest]
#[case::request(true, "2", "10", "23.5", "2")]
#[case::deployment(true, "null", "10", "23.5", "10")]
#[case::configured(true, "null", "null", "23.5", "23.5")]
#[case::plain_call(false, "2", "10", "23.5", "7")]
#[case::ordinary_stream_timeout(true, "null", "null", "null", "7")]
#[tokio::test]
async fn completion_resolves_selected_stream_deadline(
    #[case] stream: bool,
    #[case] requested: &str,
    #[case] deployed: &str,
    #[case] configured: &str,
    #[case] expected: &str,
) {
    let mut options = settings();
    options.default_litellm_params = object(&[("stream_timeout", json(configured))]);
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
