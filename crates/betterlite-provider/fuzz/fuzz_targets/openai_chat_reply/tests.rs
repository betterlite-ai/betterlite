#![cfg(test)]

use betterlite_config::{proxy::ProxyPolicy, types::ProxyTrust};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::{ProxiedClient, StreamResponse};
use betterlite_http_fixture::{reply::reply, server::serve};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::stream::SseParser;
use betterlite_provider::bedrock_dispatch::frames::projection::{UsageMode, frame};
use betterlite_provider::openai_dispatch::{OpenAi, QuotedCost, completion};
use betterlite_provider::operation::OperationResult;
use betterlite_provider::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use betterlite_provider::provider::Adapter as _;
use betterlite_provider::stream_frames::ProviderOrigin;
use betterlite_provider::transform_retry::TransformRetry;
use futures_util::TryStreamExt as _;
use http::{HeaderMap, Method};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

#[test]
fn replays_the_openai_chat_corpus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/openai_chat_reply");
    assert!(replay(&root) > 0);
    let padded = QuotedCost::from(String::from(" 0.00019 "));
    assert_eq!(padded.amount.unwrap().to_string(), "0.00019");
    assert!(QuotedCost::from(String::from("  ")).amount.is_none());
    assert!(QuotedCost::from(String::from("unpriced")).amount.is_none());
}

fn replay(root: &Path) -> usize {
    let mut count = 0_usize;
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let data = fs::read(&path).unwrap();
        let name = path.file_name().unwrap().as_encoded_bytes();
        let buffered = completion(&data, Some("client"));
        let streamed = frame(&data, "client", true, UsageMode::Typed);
        match name {
            b"frame-search" | b"frame-final-usage" => {
                check_frame(name, &data, &streamed.unwrap().unwrap());
            }
            b"frame-cost-only" => {
                let projected = streamed.unwrap().unwrap();
                let cost: Json = serde_json::from_str("0.0007").unwrap();
                assert_eq!(frame_usage(&projected).get("cost"), Some(&cost));
            }
            b"invalid-truncated" | b"invalid-fields" => {
                buffered.unwrap_err();
            }
            b"numeric" | b"quoted" | b"zero" | b"breakdown" | b"blank" | b"unknown" | b"null" => {
                check_buffered(name, &serde_json::to_string(&buffered.unwrap()).unwrap());
            }
            _ => {}
        }
        count = count.saturating_add(1);
    }
    count
}

fn check_buffered(name: &[u8], body: &str) {
    assert!(body.contains(r#""model":"client""#), "{body}");
    assert!(body.contains(r#""file_id":"fig""#), "{body}");
    assert!(body.contains(r#""refusal":null"#), "{body}");
    assert!(body.contains(r#""service_tier":"default""#), "{body}");
    assert!(body.contains(r#""total_tokens":7"#), "{body}");
    let expected = match name {
        b"numeric" => "0.00250000000000000001",
        b"quoted" => r#"" 0.00019 ""#,
        b"zero" => "0",
        b"breakdown" => r#"{"total_cost":0.125}"#,
        b"blank" => r#""  ""#,
        b"unknown" => r#""unpriced""#,
        _ => {
            assert!(!body.contains(r#""cost""#), "{body}");
            return;
        }
    };
    assert!(body.contains(&format!(r#""cost":{expected}"#)), "{body}");
}

fn check_frame(name: &[u8], data: &[u8], projected: &Json) {
    let text = serde_json::to_string(projected).unwrap();
    if name == b"frame-search" {
        assert!(
            text.contains(r#""provider_specific_fields":{"search_results":[{"file_id":"fig"}]}"#),
            "{text}"
        );
        assert!(
            text.contains(r#""reasoning_content":"Thinking it over.""#),
            "{text}"
        );
        assert!(text.contains(r#""content":"A fig.""#), "{text}");
    } else {
        let usage = frame_usage(projected);
        assert!(matches!(usage.get("cost"), Some(Json::Number(cost)) if cost.as_u64() == Some(0)));
        assert!(text.contains(r#""cached_tokens":3"#), "{text}");
        assert!(text.contains(r#""reasoning_tokens":2"#), "{text}");
        assert!(
            frame(data, "client", false, UsageMode::Typed)
                .unwrap()
                .is_none()
        );
    }
}

fn frame_usage(projected: &Json) -> &JsonObject {
    let Json::Object(body) = projected else {
        panic!("expected a usage frame");
    };
    let Some(Json::Object(usage)) = body.get("usage") else {
        panic!("missing usage");
    };
    usage
}

fn assert_delta(projected: &Json, text: &str) {
    let frame = serde_json::to_string(projected).unwrap();
    assert!(frame.contains(&format!(r#""content":"{text}""#)), "{frame}");
    assert!(!frame.contains(r#""usage""#), "{frame}");
}

#[test]
fn replays_the_reported_cost_correction() {
    let origin = ProviderOrigin::new("openai");
    let initial = br#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"up","choices":[{"index":0,"delta":{"content":"Plu"}}],"usage":{"cost":0.001}}"#;
    let interim = br#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"up","choices":[{"index":0,"delta":{"content":"to"}}],"usage":{"cost":null}}"#;
    let counts = br#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"up","choices":[{"index":0,"delta":{"content":" "}}],"usage":{"completion_tokens":2}}"#;
    let correction = br#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"up","choices":[{"index":0,"delta":{"content":"."}}],"usage":{"cost":0}}"#;
    let totals = br#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"up","choices":[],"usage":{"prompt_tokens":8,"completion_tokens":3,"total_tokens":11,"cost":null}}"#;
    let [first, middle, counts_frame, second, final_frame] = [
        initial.as_slice(),
        interim.as_slice(),
        counts.as_slice(),
        correction.as_slice(),
        totals.as_slice(),
    ]
    .map(|event| {
        origin
            .project_frame(event, "client", true)
            .unwrap()
            .unwrap()
    });
    assert_delta(&first, "Plu");
    assert_delta(&middle, "to");
    assert_delta(&counts_frame, " ");
    assert_delta(&second, ".");
    let usage = frame_usage(&final_frame);
    assert!(matches!(usage.get("cost"), Some(Json::Number(cost)) if cost.as_u64() == Some(0)));
    assert!(
        matches!(usage.get("total_tokens"), Some(Json::Number(count)) if count.as_u64() == Some(11))
    );
}

#[test]
fn replays_the_empty_interim_usage_before_cost() {
    let origin = ProviderOrigin::new("openai");
    let delta = br#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"up","choices":[{"index":0,"delta":{"content":"Pear."}}],"usage":{}}"#;
    let first = origin
        .project_frame(delta, "client", true)
        .unwrap()
        .unwrap();
    assert_delta(&first, "Pear.");
    let report = include_bytes!("../../corpus/openai_chat_reply/frame-cost-only");
    let final_frame = origin
        .project_frame(report, "client", true)
        .unwrap()
        .unwrap();
    let cost: Json = serde_json::from_str("0.0007").unwrap();
    assert_eq!(frame_usage(&final_frame).get("cost"), Some(&cost));
}

async fn decode_openai_stream(body: &str) -> StreamResponse {
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], body);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let http = PreparedHttp {
        method: Method::POST,
        url: Url::parse(&format!("http://{}/chat/completions", upstream.address)).unwrap(),
        headers: HeaderMap::new(),
        body: br#"{"stream":true,"stream_options":{"include_usage":true}}"#.to_vec(),
        deadline: Duration::from_secs(5),
        body_limit: None,
    };
    let provider_response = client
        .send(OutboundRequest {
            method: http.method.clone(),
            url: http.url.clone(),
            headers: http.headers.clone(),
            body: RequestBody::Json(http.body.clone()),
            deadline: http.deadline,
            query: Vec::new(),
        })
        .await
        .unwrap();
    let prepared = PreparedRequest::Stream(Box::new(PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: None,
    }));
    let result = OpenAi
        .decode(&prepared, Upstream::Streaming(provider_response))
        .unwrap();
    upstream.finish().unwrap();
    let OperationResult::Stream(response) = result else {
        panic!("expected an OpenAI stream");
    };
    *response
}

#[tokio::test]
async fn replays_the_reported_cost_before_bare_stop() {
    let body = concat!(
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Pea\"}}],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":2,\"total_tokens\":10,\"cost\":0.001}}\n\n",
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ch.\"}}],\"usage\":{\"cost\":null}}\n\n",
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let response = decode_openai_stream(body).await;
    let bytes = response.body_stream().try_concat().await.unwrap();
    let events = SseParser::default().push(&bytes).unwrap();
    let [delta, continuation, stop, closing, done] = events.as_slice() else {
        panic!("expected two deltas, stop, closing usage and DONE");
    };
    let origin = ProviderOrigin::new("openai");
    let message = origin
        .project_frame(delta, "client", true)
        .unwrap()
        .unwrap();
    let terminal = origin.project_frame(stop, "client", true).unwrap().unwrap();
    let usage = origin
        .project_frame(closing, "client", true)
        .unwrap()
        .unwrap();
    assert_delta(&message, "Pea");
    let later = origin
        .project_frame(continuation, "client", true)
        .unwrap()
        .unwrap();
    assert_delta(&later, "ch.");
    assert!(
        serde_json::to_string(&terminal)
            .unwrap()
            .contains(r#""finish_reason":"stop""#)
    );
    let price: Json = serde_json::from_str("0.001").unwrap();
    let fields = frame_usage(&usage);
    assert_eq!(fields.get("cost"), Some(&price));
    assert!(
        matches!(fields.get("total_tokens"), Some(Json::Number(count)) if count.as_u64() == Some(10))
    );
    assert_eq!(done.as_slice(), b"[DONE]");
}
