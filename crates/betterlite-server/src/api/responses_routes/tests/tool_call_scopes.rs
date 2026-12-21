use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::responses_tool_results::tool_output::store_tool_calls;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_tokenizer::count::runtime::runtime_counter;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    BARE_RESPONSE, TEXT_DELTA, assert_terminal_usage, cached_call_write, estimate_stream,
    master_view, post_events, terminal_usage,
};
use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const CHAT_PLAIN: &str = r#"{"id":"chat_ok","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;

const CHAT_TOOL: &str = r#"{"id":"chat_tool","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;

const CHAT_TOOL_STREAM: &str = concat!(
    "data: {\"id\":\"chat_tool\",\"object\":\"chat.completion.chunk\",\"created\":1741476542,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"chat_tool\",\"object\":\"chat.completion.chunk\",\"created\":1741476542,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3,\"total_tokens\":5}}\n\n",
    "data: [DONE]\n\n",
);

fn config_for(address: Option<SocketAddr>, master_key: bool) -> Config {
    let model = address.map_or_else(String::new, |address| {
        format!(
            "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{address}/v1', api_key: sk-provider}}\n"
        )
    });
    let general = if master_key {
        "general_settings:\n  master_key: sk-test-master\n"
    } else {
        ""
    };
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("{model}{general}"))
    .expect("the config loads")
}

fn tool_fixture(streaming: bool) -> Serving {
    let (content_type, body) = if streaming {
        ("text/event-stream", CHAT_TOOL_STREAM)
    } else {
        ("application/json", CHAT_TOOL)
    };
    serve(
        reply("200 OK", &[("content-type", content_type)], body),
        Duration::ZERO,
    )
    .expect("the fixture serves")
}

fn other_key_view(state: &ServerState, api_key: &str) -> Arc<DualLocalCache> {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        String::from("api_key"),
        JsonData::String(api_key.to_owned()),
    )])))
    .expect("the key auth builds");
    caller_tool_calls(
        &state.shared.tool_calls,
        state.config.general_settings.master_key.is_some(),
        Some(&auth),
    )
}

fn assistant_call_ids(body: &str) -> Vec<String> {
    let Ok(Json::Object(sent)) = serde_json::from_str::<Json>(body) else {
        panic!("expected the upstream chat request");
    };
    let Some(Json::List(messages)) = sent.get("messages") else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for message in messages {
        let Json::Object(fields) = message else {
            continue;
        };
        if !matches!(fields.get("role"), Some(Json::Text(role)) if role == "assistant") {
            continue;
        }
        let Some(Json::List(calls)) = fields.get("tool_calls") else {
            continue;
        };
        for call in calls {
            let Json::Object(call) = call else {
                continue;
            };
            if let Some(Json::Text(id)) = call.get("id") {
                ids.push(id.clone());
            }
        }
    }
    ids
}

#[rstest]
#[case::body(false)]
#[case::stream(true)]
#[tokio::test]
async fn bridge_stores_under_the_callers_key(#[case] streaming: bool) {
    let upstream = tool_fixture(streaming);
    let state = state_for(&config_for(Some(upstream.address), true));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"model":"gpt-4o","input":"hello","stream":{streaming},"use_chat_completions_api":true,"tools":[{{"type":"function","name":"lookup","parameters":{{"type":"object"}}}}]}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    if streaming {
        let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
        assert!(from_utf8(&bytes).unwrap().contains("response.completed"));
    }
    assert!(master_view(&state).get("call_1").is_some());
    upstream.finish().expect("the upstream request");
}

async fn replay_exchange(seed_master: bool) -> String {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            CHAT_PLAIN,
        ),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let state = state_for(&config_for(Some(upstream.address), true));
    if seed_master {
        store_tool_calls(master_view(&state).as_ref(), vec![cached_call_write()]);
    } else {
        store_tool_calls(
            other_key_view(&state, "sk-second-key").as_ref(),
            vec![cached_call_write()],
        );
    }
    let app = router(state, Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"call_1","output":"x"}],"use_chat_completions_api":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let captured = upstream.finish().expect("the upstream request");
    assert_eq!(captured.line, "POST /v1/chat/completions HTTP/1.1");
    captured.body
}

#[tokio::test]
async fn bridge_never_replays_another_keys_call() {
    let other = replay_exchange(false).await;
    assert!(!assistant_call_ids(&other).contains(&String::from("call_1")));
    let own = replay_exchange(true).await;
    assert!(assistant_call_ids(&own).contains(&String::from("call_1")));
}

async fn input_tokens_exchange(seed_master: bool) -> i64 {
    let state = state_for(&config_for(None, true));
    if seed_master {
        store_tool_calls(master_view(&state).as_ref(), vec![cached_call_write()]);
    } else {
        store_tool_calls(
            other_key_view(&state, "sk-second-key").as_ref(),
            vec![cached_call_write()],
        );
    }
    let app = router(state, Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses/input_tokens")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"call_1","output":"x"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let answer: Json = serde_json::from_slice(&bytes).unwrap();
    let Json::Object(fields) = answer else {
        panic!("expected an input token count");
    };
    let Some(Json::Number(count)) = fields.get("input_tokens") else {
        panic!("expected input_tokens");
    };
    count.as_i64().expect("an integer token count")
}

#[tokio::test]
async fn input_tokens_count_only_the_callers_calls() {
    let other = input_tokens_exchange(false).await;
    assert!(other < 16, "expected no replayed call, got {other}");
    let own = input_tokens_exchange(true).await;
    assert_eq!(own, 16);
}

#[tokio::test]
async fn unauthenticated_input_tokens_share_one_cache() {
    let state = state_for(&config_for(None, false));
    let shared = caller_tool_calls(&state.shared.tool_calls, false, None);
    store_tool_calls(shared.as_ref(), vec![cached_call_write()]);
    let app = router(state, Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses/input_tokens")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"call_1","output":"x"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let answer: Json = serde_json::from_slice(&bytes).unwrap();
    let Json::Object(fields) = answer else {
        panic!("expected an input token count");
    };
    let Some(Json::Number(count)) = fields.get("input_tokens") else {
        panic!("expected input_tokens");
    };
    assert_eq!(count.as_i64().expect("an integer token count"), 16);
}

async fn stream_estimate_exchange(seed_master: bool) -> Vec<Json> {
    let stream = estimate_stream("response.completed", Some(TEXT_DELTA), BARE_RESPONSE);
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &stream),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let config = config_for(Some(upstream.address), true);
    let state = state_for(&config);
    if seed_master {
        store_tool_calls(master_view(&state).as_ref(), vec![cached_call_write()]);
    } else {
        store_tool_calls(
            other_key_view(&state, "sk-second-key").as_ref(),
            vec![cached_call_write()],
        );
    }
    let counter = Arc::new(
        runtime_counter(
            &config,
            &Arc::new(state.executor.client.clone()),
            &BundledCatalog::default().get(),
        )
        .unwrap(),
    );
    let app = router(Arc::clone(&state), Router::new(), Router::new())
        .layer(Extension(Arc::clone(&counter)));
    let events = post_events(
        app,
        r#"{"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"call_1","output":"x"}],"stream":true}"#,
    )
    .await;
    upstream.finish().expect("the upstream request");
    events
}

#[tokio::test]
async fn stream_estimate_reads_only_the_callers_calls() {
    let other = stream_estimate_exchange(false).await;
    let other_usage = terminal_usage(&other);
    let other_input = match other_usage.get("input_tokens") {
        Some(Json::Number(number)) => number.as_i64().expect("an integer token count"),
        _ => panic!("expected input_tokens"),
    };
    assert!(
        other_input < 16,
        "expected no replayed call, got {other_input}"
    );
    let own = stream_estimate_exchange(true).await;
    assert_terminal_usage(&own, 16, 1, "0.00005");
}

#[tokio::test]
async fn unauthenticated_proxy_shares_one_cache() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            CHAT_PLAIN,
        ),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let state = state_for(&config_for(Some(upstream.address), false));
    let shared = caller_tool_calls(&state.shared.tool_calls, false, None);
    store_tool_calls(shared.as_ref(), vec![cached_call_write()]);
    let app = router(state, Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"call_1","output":"x"}],"use_chat_completions_api":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let captured = upstream.finish().expect("the upstream request");
    assert!(assistant_call_ids(&captured.body).contains(&String::from("call_1")));
}
