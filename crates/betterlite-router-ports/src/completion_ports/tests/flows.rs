use std::slice;
use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::automatic_router_pipeline::FORWARDED_PARAMS_KEY;
use betterlite_router::tag_routing::request::ROUTING_REQUEST_TAGS_KEY;
use betterlite_sdk::call_setup::correlation::{CallOutcome, ChatStream};
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::ports::{
    DeploymentClients as _, FallbackStreamHelpers as _, Routing as _,
};
use betterlite_sdk::router_completion::types::{AsyncAnswer, SyncAnswer};
use rstest::rstest;

use super::first_deployment;
use super::support::{
    Cooldowns, Target, chat_request, clients_over, completion, fallbacks_adapter, lock,
    routing_config, text, two_deployments, with_backup,
};
use crate::completion_ports::prompts::UnmanagedPrompts;
use crate::completion_ports::routing::RoutingAdapter;
use crate::completion_ports::streams::StreamHelpersAdapter;
use crate::proxy_router::router::ProxyRouter;

fn json(source: &str) -> Json {
    serde_json::from_str(source).unwrap()
}

const BLOCKED: &str = r#"{"choices":[{"index":0,"finish_reason":"content_filter"}]}"#;

// the routing adapter's content-filter gate over one router and the configured content_policy_fallbacks
fn gate(router: Arc<ProxyRouter>, configured: &str) -> RoutingAdapter {
    let mut config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    config.content_policy_fallbacks = json(configured);
    RoutingAdapter {
        source: Arc::new(router),
        config: Arc::new(config),
    }
}

#[rstest]
#[case::listed_group(r#"[{"chat":["backup"]}]"#, BLOCKED, None, true)]
#[case::not_a_list(r#"{"chat":"backup"}"#, BLOCKED, None, false)]
#[case::wildcard(r#"[{"*":["backup"]}]"#, BLOCKED, None, true)]
#[case::model_entry(r#"[{"model":"backup"}]"#, BLOCKED, None, false)]
#[case::grouped_model(r#"[{"chat":[{"model":"backup"}]}]"#, BLOCKED, None, true)]
#[case::other_group(r#"[{"other":["backup"]}]"#, BLOCKED, None, false)]
#[case::no_chain("null", BLOCKED, None, false)]
#[case::finished(
    r#"[{"chat":["backup"]}]"#,
    r#"{"choices":[{"finish_reason":"stop"}]}"#,
    None,
    false
)]
#[case::no_choices(r#"[{"chat":["backup"]}]"#, "{}", None, true)]
#[case::empty_choices(r#"[{"chat":["backup"]}]"#, r#"{"choices":[]}"#, None, true)]
#[case::no_reason(r#"[{"chat":["backup"]}]"#, r#"{"choices":[{}]}"#, None, false)]
#[case::request_turns_off(r#"[{"chat":["backup"]}]"#, BLOCKED, Some("null"), false)]
#[case::request_chain("null", BLOCKED, Some(r#"[{"chat":["backup"]}]"#), true)]
fn content_filter_needs_a_chain(
    #[case] configured: &str,
    #[case] response: &str,
    #[case] requested: Option<&str>,
    #[case] blocked: bool,
) {
    let routing = gate(two_deployments(), configured);
    let mut request = chat_request("chat");
    if let Some(chain) = requested {
        request.insert(String::from("content_policy_fallbacks"), json(chain));
    }
    assert_eq!(routing.blocks("chat", &json(response), &request), blocked);
}

// has_unattempted_fallback_target: a hop the walk stamped is gated only while the chain still has an untried target
#[rstest]
#[case::not_stamped(None, true)]
#[case::nothing_tried(Some(Vec::new()), true)]
#[case::backup_tried(Some(vec!["backup"]), false)]
#[case::other_tried(Some(vec!["other"]), true)]
fn stamped_attempts_gate_the_chain(#[case] attempted: Option<Vec<&str>>, #[case] blocked: bool) {
    let routing = gate(with_backup(), r#"[{"chat":["backup"]}]"#);
    let mut request = chat_request("chat");
    if let Some(keys) = attempted {
        let stamp = keys.into_iter().map(text).collect();
        request.insert(String::from(ATTEMPTED_TARGETS), Json::List(stamp));
    }
    assert_eq!(routing.blocks("chat", &json(BLOCKED), &request), blocked);
}

fn hidden_of(body: &Json) -> JsonObject {
    let Json::Object(fields) = body else {
        panic!("the router answers with an object");
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("the router answer carries its deployment");
    };
    hidden.clone()
}

// _update_kwargs_with_deployment drops the marker defaults the deployment sets itself, with the key that tracked them
#[test]
fn forwarded_marker_defaults_yield_to_the_deployment() {
    let router = two_deployments();
    let mut deployment = first_deployment(&router);
    let clients = clients_over(Arc::new(router), None);
    let mut request = chat_request("chat");
    request.insert(String::from("timeout"), json("1"));
    request.insert(String::from("aws_region_name"), text("eu-west-1"));
    let forwarded = json(r#"["timeout","aws_region_name"]"#);
    request.insert(String::from(FORWARDED_PARAMS_KEY), forwarded);
    deployment
        .litellm_params
        .insert(String::from("timeout"), json("30"));
    clients.update(&deployment, &mut request).unwrap();
    assert_eq!(request.get("timeout"), None);
    assert_eq!(request.get("aws_region_name"), Some(&text("eu-west-1")));
    assert!(!request.contains_key(FORWARDED_PARAMS_KEY));
}

#[test]
fn deployment_merges_call_options() {
    let router = two_deployments();
    let mut deployment = first_deployment(&router);
    let clients = clients_over(Arc::new(router), None);
    let mut request = chat_request("chat");
    request.insert(String::from("metadata"), json(r#"{"tags":["request"]}"#));
    request.insert(String::from("tools"), json(r#"["second"]"#));
    let params = &mut deployment.litellm_params;
    params.insert(String::from("tags"), json(r#"["deployment","request"]"#));
    params.insert(String::from("tools"), json(r#"["first"]"#));
    params.insert(String::from("tool_choice"), text("auto"));
    clients.update(&deployment, &mut request).unwrap();
    let Some(Json::Object(metadata)) = request.get("metadata") else {
        panic!("missing request metadata");
    };
    assert_eq!(
        metadata.get("tags"),
        Some(&json(r#"["request","deployment"]"#))
    );
    assert!(!metadata.contains_key(ROUTING_REQUEST_TAGS_KEY));
    assert_eq!(request.get("tools"), Some(&json(r#"["first","second"]"#)));
    assert_eq!(request.get("tool_choice"), Some(&text("auto")));
    assert_eq!(
        request.get("model_info"),
        Some(&Json::Object(deployment.model_info.clone()))
    );
    let Json::Object(client) = clients.async_client(&deployment, &request) else {
        panic!("expected the deployment's async client");
    };
    assert_eq!(client.get("client_type"), Some(&text("async")));
    assert_eq!(client.get("model_id"), deployment.model_info.get("id"));
}

#[test]
fn stream_usage_and_output() {
    let helpers = StreamHelpersAdapter {
        source: Arc::new(two_deployments()),
    };
    let chunk = json(
        r#"{
        "id":"a","object":"chat.completion.chunk","created":1,"model":"gpt-4o",
        "choices":[{"index":0,"delta":{"content":"hi"}}],
        "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
    }"#,
    );
    assert!(!helpers.has_generated_content(&[]));
    assert!(helpers.has_generated_content(slice::from_ref(&chunk)));
    assert_eq!(helpers.partial_usage(&[]), None);
    let usage = helpers.partial_usage(&[chunk]).unwrap();
    assert_eq!(usage.get("total_tokens"), Some(&json("5")));
    let combined = helpers.combine_usage(&usage, &usage).unwrap();
    assert_eq!(combined.get("prompt_tokens"), Some(&json("6")));
    assert_eq!(combined.get("completion_tokens"), Some(&json("4")));
    assert_eq!(combined.get("total_tokens"), Some(&json("10")));
}

#[test]
fn stream_adopts_fallback_headers() {
    let helpers = StreamHelpersAdapter {
        source: Arc::new(two_deployments()),
    };
    let hidden =
        serde_json::from_str(r#"{"model_id":"backup","additional_headers":{"x-new":"2"}}"#)
            .unwrap();
    let prepared = helpers.prepare_hidden(hidden);
    let (adopted, base) = helpers.adopted_hidden(&prepared).unwrap();
    assert_eq!(adopted.get("model_id"), Some(&text("backup")));
    assert_eq!(base.get("response_cost"), Some(&Json::Null));
    let mut item =
        json(r#"{"_hidden_params":{"model_id":"old","additional_headers":{"x-own":"1"}}}"#);
    helpers.apply_to_item(&mut item, &prepared);
    let merged = hidden_of(&item);
    assert_eq!(merged.get("model_id"), Some(&text("backup")));
    assert_eq!(
        merged.get("additional_headers"),
        Some(&json(r#"{"x-own":"1","x-new":"2"}"#))
    );
}

#[tokio::test]
async fn blocking_walk_keeps_headers() {
    let router = two_deployments();
    let target = Arc::new(Target::default());
    let outcome = CallOutcome::Response(json(r#"{"id":"answer"}"#));
    lock(&target.answers).push_back(Ok(outcome));
    let walk = Arc::new(fallbacks_adapter(Arc::clone(&router)));
    let gateway = completion(
        router,
        Arc::clone(&target),
        walk,
        Arc::new(UnmanagedPrompts),
    );
    let answer = gateway
        .completion(chat_request("chat"), None, None)
        .await
        .unwrap();
    let SyncAnswer::Response(body) = answer else {
        panic!("the blocking attempt returns the target body");
    };
    let hidden = hidden_of(&body);
    let Some(Json::Object(headers)) = hidden.get("additional_headers") else {
        panic!("the fallback walk adds headers to the response");
    };
    assert_eq!(
        headers.get("x-litellm-attempted-fallbacks"),
        Some(&json("0"))
    );
    let sent = lock(&target.seen);
    let [request] = sent.as_slice() else {
        panic!("expected exactly one blocking attempt");
    };
    assert!(request.contains_key("litellm_trace_id"));
    let Some(Json::Object(client)) = request.get("client") else {
        panic!("the deployment supplies its blocking client");
    };
    assert_eq!(client.get("client_type"), Some(&text("sync")));
    assert_eq!(client.get("model_id"), hidden.get("model_id"));
    drop(sent);
}

#[rstest]
#[case::body(false)]
#[case::stream(true)]
#[tokio::test]
async fn acompletion_over_the_adapters(#[case] streaming: bool) {
    let router = two_deployments();
    let target = Arc::new(Target::default());
    let chunk = json(
        r#"{"id":"chunk-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}]}"#,
    );
    let outcome = if streaming {
        CallOutcome::ChatStream(ChatStream {
            model_response: Json::List(vec![chunk]),
            json_mode: false,
            converted_from_mock: false,
            additional_headers: JsonObject::new(),
        })
    } else {
        CallOutcome::Response(json(r#"{"choices":[{"index":0,"finish_reason":"stop"}]}"#))
    };
    lock(&target.answers).push_back(Ok(outcome));
    let walk = Arc::new(fallbacks_adapter(Arc::clone(&router)));
    let prompts = Arc::new(UnmanagedPrompts);
    let gateway = completion(router, Arc::clone(&target), walk, prompts);
    let mut request = chat_request("chat");
    request.insert(String::from("stream"), Json::Bool(streaming));
    let hidden = match gateway.acompletion(request, None, None).await.unwrap() {
        AsyncAnswer::Response(body) => hidden_of(&body),
        AsyncAnswer::Stream(mut stream) => {
            let Some(Json::Object(item)) = stream.next_chunk().await.unwrap() else {
                panic!("missing primary stream chunk");
            };
            assert_eq!(item.get("id"), Some(&text("chunk-1")));
            assert!(!item.contains_key("_hidden_params"));
            assert_eq!(stream.next_chunk().await.unwrap(), None);
            stream.hidden_params()
        }
    };
    let sent = lock(&target.seen).clone();
    assert_eq!(sent.len(), 1);
    let Some(Json::Text(id)) = hidden.get("model_id") else {
        panic!("the answer names the deployment that served it");
    };
    assert!(["dep-a", "dep-b"].contains(&id.as_str()));
    let picked = if id == "dep-a" {
        "openai/gpt-4o"
    } else {
        "openai/gpt-4o-mini"
    };
    assert_eq!(sent.first().unwrap().get("model"), Some(&text(picked)));
}
