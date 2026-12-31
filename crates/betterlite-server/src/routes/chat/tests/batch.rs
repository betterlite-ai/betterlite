use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::{SocketAddr, TcpListener as BlockingListener};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use axum::Router;
use axum::body::to_bytes;
use axum::http::{HeaderMap, StatusCode};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::read_request;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tower::ServiceExt as _;

use crate::app::inference::router_routing::batch::tests::{chunk, scripted, throttled};
use crate::app::inference::router_routing::completion::router_answer;
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::proxy_logging::testing::TestProxyLogging;
use crate::routes::chat::call_hooks::tests::{hooked_app, posted};
use crate::routes::completions::streaming::chunks::first_answer;
use crate::sse_data_generator::types::{CleanupOutcome, StreamCleanup, StreamSource};
use crate::state::ServerState;

const REJECTED_TEXT: &str = "litellm.BadRequestError: litellm.RejectedRequestError: no";

const ANSWER: &str = r#"{"id":"chatcmpl-oracle","object":"chat.completion","created":1700000000,"model":"oracle-model","choices":[{"index":0,"message":{"role":"assistant","content":"Hello!"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const BAD_REQUEST: &str =
    r#"{"error":{"message":"bad input","type":"invalid_request_error","param":null,"code":null}}"#;
const RATE_LIMITED: &str = r#"{"error":{"message":"Rate limit reached for requests","type":"requests","param":null,"code":"rate_limit_exceeded"}}"#;
const PATH: &str = "/v1/chat/completions";
// one chunk and no end, so the stream stays open until the gateway drops it
const OPEN_STREAM: &str = concat!(
    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n",
    r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"oracle-model","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}]}"#,
    "\n\n"
);

struct Answered {
    status: StatusCode,
    headers: HeaderMap,
    // null for a stream's frames, which text holds
    body: JsonValue,
    text: String,
}

// a gateway whose router holds alpha and beta, both on the upstream, with no retries
async fn routed_app(upstream: SocketAddr, install: bool) -> (Router, Arc<ServerState>) {
    let (app, state, _test) = Box::pin(limited_app(upstream, install, "")).await;
    (app, state)
}

// the same gateway with the general_settings it is given
async fn limited_app(
    upstream: SocketAddr,
    install: bool,
    general: &str,
) -> (Router, Arc<ServerState>, TestProxyLogging) {
    let extra = format!(
        "  - model_name: alpha\n    litellm_params:\n      model: openai/oracle-model\n      api_key: sk-test\n      api_base: http://{upstream}/v1\n  - model_name: beta\n    litellm_params:\n      model: openai/oracle-model\n      api_key: sk-test\n      api_base: http://{upstream}/v1\nrouter_settings:\n  num_retries: 0\n{general}"
    );
    let (app, state, test) = hooked_app("openai/oracle-model", upstream, &extra).await;
    if install {
        let installed = state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap();
        assert!(installed);
    }
    (app, state, test)
}

async fn answered(app: Router, body: &str) -> Answered {
    let response = app.oneshot(posted(PATH, body)).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Answered {
        status,
        headers,
        body: serde_json::from_slice(&bytes).unwrap_or_default(),
        text: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

fn chat(model: &str, extra: &str) -> String {
    format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}]{extra}}}"#)
}

#[tokio::test]
async fn a_comma_model_answers_the_json_list_of_every_model() {
    let answer = reply("200 OK", &JSON_HEADERS, ANSWER);
    let upstream = serve_each(vec![answer.clone(), answer]).unwrap();
    let (app, _state) = routed_app(upstream.address, true).await;
    let got = answered(app, &chat("alpha, beta", "")).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.body);
    assert_eq!(got.headers["content-type"], "application/json");
    assert!(
        !got.headers
            .contains_key("x-litellm-fastest_response_batch_completion")
    );
    let JsonValue::Array(items) = &got.body else {
        panic!("a list answer, got {}", got.body);
    };
    let [first, second] = items.as_slice() else {
        panic!("two models answer two items, got {}", items.len());
    };
    // both groups run the same deployment on the same answer
    assert_eq!(first, second);
    assert_eq!(first["model"], "oracle-model");
    assert!(first.get("_hidden_params").is_none(), "{first}");
    let message = &first["choices"][0]["message"];
    assert_eq!(message["content"], "Hello!");
    let dumped = [
        first.get("system_fingerprint"),
        first.get("moderation"),
        first.get("service_tier"),
        first["usage"].get("prompt_tokens_details"),
        message.get("tool_calls"),
    ];
    let null = JsonValue::Null;
    assert_eq!(dumped, [Some(&null); 5], "{first}");
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

// _override_openai_response_model skips a list, so each item names the model the provider answered with
#[tokio::test]
async fn a_list_item_keeps_the_model_the_provider_answered_with() {
    let renamed = ANSWER.replace(r#""model":"oracle-model""#, r#""model":"oracle-model-v2""#);
    let answer = reply("200 OK", &JSON_HEADERS, &renamed);
    let upstream = serve_each(vec![answer.clone(), answer]).unwrap();
    let (app, _state) = routed_app(upstream.address, true).await;
    let got = answered(app, &chat("alpha,beta", "")).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    assert_eq!(got.body[0]["model"], "oracle-model-v2", "{}", got.text);
    assert_eq!(got.body[1]["model"], "oracle-model-v2", "{}", got.text);
    assert!(got.body[0].get("_hidden_params").is_none(), "{}", got.text);
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

// a detail object the provider sent keeps its values and gains every field its wrapper declares, as null
#[tokio::test]
async fn a_list_item_fills_the_fields_of_each_token_detail_object_it_carries() {
    let partial = ANSWER.replace(
        r#""total_tokens":7}"#,
        r#""total_tokens":7,"prompt_tokens_details":{"cached_tokens":1},"completion_tokens_details":{"reasoning_tokens":2}}"#,
    );
    let answer = reply("200 OK", &JSON_HEADERS, &partial);
    let upstream = serve_each(vec![answer.clone(), answer]).unwrap();
    let (app, _state) = routed_app(upstream.address, true).await;
    let got = answered(app, &chat("alpha,beta", "")).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    let usage = &got.body[0]["usage"];
    let prompt = &usage["prompt_tokens_details"];
    let completion = &usage["completion_tokens_details"];
    assert_eq!(prompt["cached_tokens"], 1_u8, "{usage}");
    assert_eq!(completion["reasoning_tokens"], 2_u8, "{usage}");
    let null = JsonValue::Null;
    let prompt_filled = [
        "audio_tokens",
        "text_tokens",
        "image_tokens",
        "video_tokens",
    ]
    .map(|name| prompt.get(name));
    assert_eq!(prompt_filled, [Some(&null); 4], "{usage}");
    let completion_filled = [
        "accepted_prediction_tokens",
        "audio_tokens",
        "rejected_prediction_tokens",
        "text_tokens",
        "image_tokens",
        "video_tokens",
    ]
    .map(|name| completion.get(name));
    assert_eq!(completion_filled, [Some(&null); 6], "{usage}");
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

// the wrapper sets each exception's timeout to the attempt's, which the router resolved from its settings
#[tokio::test]
async fn a_failed_item_carries_the_timeout_its_attempt_ran_with() {
    let failure = reply("400 Bad Request", &JSON_HEADERS, BAD_REQUEST);
    let upstream = serve_each(vec![failure.clone(), failure]).unwrap();
    let (app, _state, _test) = limited_app(upstream.address, true, "  timeout: 7\n").await;
    let got = answered(app, &chat("alpha,beta", "")).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    assert_eq!(got.body[0]["status_code"], 400_u16, "{}", got.text);
    assert_eq!(got.body[0]["timeout"], 7.0_f64, "{}", got.text);
    assert_eq!(got.body[1]["timeout"], 7.0_f64, "{}", got.text);
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

// exception_type() classifies on the provider's answer, so a 400 naming a rate limit fails its slot as a RateLimitError
#[tokio::test]
async fn a_provider_400_naming_a_rate_limit_fails_its_item_as_a_429() {
    let failure = reply("400 Bad Request", &JSON_HEADERS, RATE_LIMITED);
    let upstream = serve(failure, Duration::ZERO).unwrap();
    let (app, _state) = routed_app(upstream.address, true).await;
    let got = answered(app, &chat("alpha,nope", "")).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    let item = &got.body[0];
    assert_eq!(item["status_code"], 429_u16, "{item}");
    assert_eq!(item["type"], "throttling_error", "{item}");
    assert_eq!(item["param"], JsonValue::Null, "{item}");
    assert_eq!(item["code"], "429", "{item}");
    assert_eq!(item["body"]["code"], "rate_limit_exceeded", "{item}");
    upstream.finish().unwrap();
}

struct Unlogged;

impl StreamCleanup<UserAPIKeyAuth> for Unlogged {
    fn finalize(&self, _outcome: CleanupOutcome<UserAPIKeyAuth>) {}
}

// create_response reads the first frame, so a 429 the router stream raises first answers as its JSON error
#[tokio::test]
async fn a_router_stream_that_raises_a_429_first_answers_the_429_error() {
    let (_app, state) = routed_app(SocketAddr::from(([127, 0, 0, 1], 9)), true).await;
    let (answer, _closed) = scripted(vec![Err(throttled()), chunk(r#"{"id":"never"}"#)]);
    let outcome = router_answer(answer).await.unwrap();
    let MessagesOutcome::Stream { source, .. } = outcome else {
        panic!("a router stream answers a stream");
    };
    let generator = stream_generator(&state, Arc::new(Unlogged), None).await;
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str("{}").unwrap()));
    let frames = generator.generate(GeneratorInput {
        response: StreamSource {
            items: source.items,
            hidden: JsonObject::new(),
            snapshot: None,
        },
        key: key.unwrap(),
        request_data: BTreeMap::new(),
        request: None,
        responses_stream_errors: false,
    });
    let response = first_answer(frames, &HeaderMap::new(), false).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    let error = &body["error"];
    assert_eq!(error["type"], "throttling_error", "{body}");
    assert_eq!(error["param"], JsonValue::Null, "{body}");
    assert_eq!(error["code"], "429", "{body}");
}

#[tokio::test]
async fn fastest_response_answers_the_winner_with_its_header_and_group() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, ANSWER), Duration::ZERO).unwrap();
    let (app, _state) = routed_app(upstream.address, true).await;
    let got = answered(app, &chat("nope,alpha", r#","fastest_response":true"#)).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.body);
    assert_eq!(
        got.headers["x-litellm-fastest_response_batch_completion"],
        "True"
    );
    assert_eq!(got.headers["x-litellm-model-group"], "alpha");
    // the deployment name comes from the request's logging object, which the batch call filled
    assert!(
        got.headers.contains_key("x-litellm-model-name"),
        "{:?}",
        got.headers
    );
    assert_eq!(got.body["model"], "alpha");
    assert_eq!(got.body["id"], "chatcmpl-oracle");
    upstream.finish().unwrap();
}

// answers one connection with the content of the request's message, so each row shows which list it answered
fn echoed(listener: &BlockingListener) -> String {
    let (mut stream, _peer) = listener.accept().unwrap();
    let request = read_request(&mut stream).unwrap();
    let sent: JsonValue = serde_json::from_str(&request.body).unwrap();
    let content = sent["messages"][0]["content"].as_str().unwrap().to_owned();
    let body = ANSWER.replace("Hello!", &content);
    let answer = reply("200 OK", &JSON_HEADERS, &body);
    stream.write_all(&answer).unwrap();
    content
}

#[tokio::test]
async fn a_list_of_message_lists_answers_one_list_each_with_the_failed_model_in_its_slot() {
    let listener = BlockingListener::bind("127.0.0.1:0").unwrap();
    let (app, _state) = routed_app(listener.local_addr().unwrap(), true).await;
    let upstream = thread::spawn(move || [echoed(&listener), echoed(&listener)]);
    let lists = r#"{"model":"alpha,nope","messages":[[{"role":"user","content":"first"}],[{"role":"user","content":"second"}]]}"#;
    let got = answered(app, lists).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    let Some([first, second]) = got.body.as_array().map(Vec::as_slice) else {
        panic!("one list per message list, got {}", got.text);
    };
    // each row answers its own message list, whichever call the upstream served first
    assert_eq!(
        first[0]["choices"][0]["message"]["content"], "first",
        "{first}"
    );
    assert_eq!(
        second[0]["choices"][0]["message"]["content"], "second",
        "{second}"
    );
    assert_eq!(first[0]["object"], "chat.completion", "{first}");
    assert_eq!(first[1]["status_code"], 400_u16, "{first}");
    assert_eq!(first[1]["model"], "nope");
    assert_eq!(second[1]["model"], "nope");
    assert!(first[1].get("response").is_none(), "{first}");
    let mut served = upstream.join().unwrap();
    served.sort_unstable();
    assert_eq!(served, ["first", "second"]);
}

// a refusal during the calls answers with the hooked data's model and stream flag, since a list of message lists is no ChatRequest
#[rstest]
#[case::json(false, StatusCode::OK)]
#[case::stream(true, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn a_during_hook_refusal_answers_a_list_of_message_lists(
    #[case] stream: bool,
    #[case] status: StatusCode,
) {
    let answer = reply("200 OK", &JSON_HEADERS, ANSWER);
    let upstream = serve_each(vec![answer.clone(), answer]).unwrap();
    let (app, _state, test) = limited_app(upstream.address, true, "").await;
    test.hooks.set_during(Err(ProxyHookError::RejectedRequest {
        message: String::from("no"),
        model: String::from("blocked-model"),
    }));
    let lists = format!(
        r#"{{"model":"alpha,beta","stream":{stream},"messages":[[{{"role":"user","content":"hi"}}],[{{"role":"user","content":"yo"}}]]}}"#
    );
    let got = answered(app, &lists).await;
    assert_eq!(got.status, status, "{}", got.text);
    assert!(got.text.contains(REJECTED_TEXT), "{}", got.text);
    if stream {
        // the RejectedRequestError stream names the model the request asked for
        assert!(got.text.contains(r#""model":"alpha,beta""#), "{}", got.text);
        assert!(got.text.ends_with("data: [DONE]\n\n"), "{}", got.text);
    } else {
        assert_eq!(got.body["object"], "chat.completion", "{}", got.text);
    }
}

#[rstest]
#[case::list(false)]
#[case::grouped_lists(true)]
#[tokio::test]
async fn a_list_over_max_response_size_mb_answers_the_size_400(#[case] grouped: bool) {
    let answer = reply("200 OK", &JSON_HEADERS, ANSWER);
    let upstream = serve_each(vec![answer.clone(), answer]).unwrap();
    let general = "general_settings:\n  max_response_size_mb: 0.0001\n";
    let (app, _state, _test) = limited_app(upstream.address, true, general).await;
    let body = if grouped {
        r#"{"model":"alpha,nope","messages":[[{"role":"user","content":"hi"}],[{"role":"user","content":"yo"}]]}"#.to_owned()
    } else {
        chat("alpha,beta", "")
    };
    let got = answered(app, &body).await;
    assert_eq!(got.status, StatusCode::BAD_REQUEST, "{}", got.text);
    assert_eq!(got.body["error"]["param"], "content-length", "{}", got.text);
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

#[tokio::test]
async fn a_streamed_fastest_response_answers_the_winners_frames_with_the_header() {
    let stream = concat!(
        r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"oracle-model","choices":[{"index":0,"delta":{"role":"assistant","content":"good"},"finish_reason":"stop"}]}"#,
        "\n\ndata: [DONE]\n\n"
    );
    let sse = reply("200 OK", &[("content-type", "text/event-stream")], stream);
    let upstream = serve(sse, Duration::ZERO).unwrap();
    let (app, _state) = routed_app(upstream.address, true).await;
    let options = r#","fastest_response":true,"stream":true"#;
    let got = answered(app, &chat("nope,alpha", options)).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    assert_eq!(
        got.headers["x-litellm-fastest_response_batch_completion"],
        "True"
    );
    assert!(got.text.contains(r#""content":"good""#), "{}", got.text);
    assert!(got.text.ends_with("data: [DONE]\n\n"), "{}", got.text);
    upstream.finish().unwrap();
}

#[tokio::test]
async fn a_fastest_response_that_is_not_a_bool_answers_a_400_naming_it() {
    let upstream = SocketAddr::from(([127, 0, 0, 1], 9));
    let (app, _state) = routed_app(upstream, true).await;
    let got = answered(app, &chat("alpha,beta", r#","fastest_response":"yes""#)).await;
    assert_eq!(got.status, StatusCode::BAD_REQUEST, "{}", got.body);
    let message = got.body["error"]["message"].as_str().unwrap();
    assert!(message.contains("fastest_response"), "{message}");
}

#[tokio::test]
async fn without_a_router_a_comma_model_takes_the_rest_of_route_request() {
    let upstream = SocketAddr::from(([127, 0, 0, 1], 9));
    let (app, _state) = routed_app(upstream, false).await;
    let got = answered(app, &chat("alpha,beta", "")).await;
    // the unsplit model takes route_request's ordinary model-not-found answer
    assert_eq!(got.status, StatusCode::BAD_REQUEST, "{}", got.body);
    let error = &got.body["error"];
    assert_eq!(error["type"], "invalid_request_error", "{}", got.body);
    assert_eq!(error["param"], JsonValue::Null, "{}", got.body);
    assert_eq!(error["code"], "400", "{}", got.body);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("alpha,beta"), "{message}");
}

// each upstream stream answers one chunk, then ends once the gateway hangs up
async fn held_stream(mut connection: TcpStream) {
    connection.write_all(OPEN_STREAM.as_bytes()).await.unwrap();
    let mut buffer = [0_u8; 4096];
    loop {
        match connection.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

#[tokio::test]
async fn a_streamed_list_answers_the_500_and_closes_every_upstream_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, _state) = routed_app(listener.local_addr().unwrap(), true).await;
    let upstream = tokio::spawn(async move {
        let (first, _) = listener.accept().await.unwrap();
        let held = tokio::spawn(held_stream(first));
        let (second, _) = listener.accept().await.unwrap();
        held_stream(second).await;
        held.await.unwrap();
    });
    let got = answered(app, &chat("alpha,beta", r#","stream":true"#)).await;
    assert_eq!(
        got.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        got.body
    );
    let error = &got.body["error"];
    assert_eq!(error["type"], "None");
    assert_eq!(error["param"], "None");
    assert_eq!(error["code"], "500");
    timeout(Duration::from_secs(5), upstream)
        .await
        .expect("both upstream streams should close")
        .unwrap();
}
