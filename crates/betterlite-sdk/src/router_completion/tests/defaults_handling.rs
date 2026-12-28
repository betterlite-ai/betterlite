use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{Harness, chat_request, deployment, json, lock, object, settings, text};
use crate::call_setup::RequestMap;
use crate::router_completion::support::ClientKind;
use crate::router_completion::types::RouterError;

async fn recorded_arguments(
    harness: &Harness,
    kind: ClientKind,
    call: RequestMap,
) -> Result<RequestMap, RouterError> {
    let target = match kind {
        ClientKind::Sync => {
            harness.router.completion(call, None, None).await?;
            &harness.sync_target
        }
        ClientKind::Async => {
            harness.router.acompletion(call, None, None).await?;
            &harness.async_target
        }
    };
    let mut seen = lock(&target.seen);
    assert_eq!(seen.len(), 1);
    Ok(seen.pop().unwrap())
}

#[rstest]
#[case::completion(ClientKind::Sync)]
#[case::acompletion(ClientKind::Async)]
#[tokio::test]
async fn defaults_follow_the_deployment_update_and_precede_client_selection(
    #[case] kind: ClientKind,
) {
    let mut options = settings();
    options.default_litellm_params = object(&[
        ("temperature", json("0.2")),
        ("top_p", Json::Null),
        ("api_base", text("https://default.example")),
        ("api_key", text("k2")),
        ("timeout", json("30")),
        ("metadata", json(r#"{"team":"router","owner":"ops"}"#)),
    ]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let cached = json(r#"{"api_key":"k1"}"#);
    *lock(&harness.clients.sync_client_body) = cached.clone();
    *lock(&harness.clients.async_client_body) = cached;
    let mut call = chat_request("group");
    call.insert(String::from("timeout"), json("5"));
    let metadata = json(r#"{"team":"caller","project":"a"}"#);
    call.insert(String::from("metadata"), metadata);
    let args = recorded_arguments(&harness, kind, call).await.unwrap();
    assert_eq!(args.get("temperature"), Some(&json("0.2")));
    assert!(!args.contains_key("top_p"));
    assert_eq!(args.get("api_base"), Some(&text("https://dep.example")));
    assert_eq!(args.get("timeout"), Some(&json("5")));
    assert_eq!(args.get("client"), Some(&Json::Null));
    let merged = json(r#"{"team":"router","project":"a","owner":"ops"}"#);
    assert_eq!(args.get("metadata"), Some(&merged));
}

#[rstest]
#[case::empty(json("[]"))]
#[case::populated(json(r#"[{"type":"function","function":{"name":"lookup"}}]"#))]
#[tokio::test]
async fn defaults_keep_zero_temperature_and_explicit_tool_settings(
    #[case] tools: Json,
    #[values(ClientKind::Sync, ClientKind::Async)] kind: ClientKind,
) {
    let mut options = settings();
    let defaults = json(r#"[{"type":"function","function":{"name":"search"}}]"#);
    options.default_litellm_params = object(&[
        ("temperature", json("0.2")),
        ("top_p", Json::Null),
        ("tools", defaults),
        ("tool_choice", text("auto")),
    ]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("temperature"), json("0"));
    call.insert(String::from("tools"), tools.clone());
    call.insert(String::from("tool_choice"), text("none"));
    let args = recorded_arguments(&harness, kind, call).await.unwrap();
    assert_eq!(args.get("temperature"), Some(&json("0")));
    assert!(!args.contains_key("top_p"));
    assert_eq!(args.get("tools"), Some(&tools));
    assert_eq!(args.get("tool_choice"), Some(&text("none")));
    assert_eq!(args.get("metadata"), Some(&json("{}")));
}

#[rstest]
#[case::completion(ClientKind::Sync)]
#[case::acompletion(ClientKind::Async)]
#[tokio::test]
async fn invalid_defaults_stop_the_call_after_the_deployment_update(#[case] kind: ClientKind) {
    let mut options = settings();
    options.default_litellm_params = object(&[("metadata", text("invalid"))]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let call = chat_request("group");
    let error = recorded_arguments(&harness, kind, call).await.unwrap_err();
    assert_eq!(error.to_string(), "the metadata default must be an object");
    assert_eq!(error.failed_deployment_id.as_deref(), Some("group"));
    assert_eq!(*lock(&harness.clients.updates), vec![String::from("group")]);
    assert!(lock(&harness.sync_target.seen).is_empty());
    assert!(lock(&harness.async_target.seen).is_empty());
}

#[rstest]
#[case::completion(ClientKind::Sync)]
#[case::acompletion(ClientKind::Async)]
#[tokio::test]
async fn empty_defaults_leave_metadata_absent(#[case] kind: ClientKind) {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let call = chat_request("group");
    let args = recorded_arguments(&harness, kind, call).await.unwrap();
    assert!(!args.contains_key("metadata"));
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
