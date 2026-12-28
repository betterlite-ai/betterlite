#![cfg(test)]

use betterlite_http::error::HttpError;
use betterlite_http::proxy::{base_builder, limits::TransportLimits, stream::BodyStream};
use betterlite_http_fixture::server::serve;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::chat::ChatRequest;
use betterlite_provider::bedrock_dispatch::frames::projection::{UsageMode, consolidate, frame};
use betterlite_provider::openai_dispatch::{QuotedCost, completion};
use betterlite_provider::stream_frames::{ProviderOrigin, WrapperSource};
use betterlite_streaming::provider_chunk_decode::chunk::{ProviderChunk, ProviderKind};
use futures_executor::block_on;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rstest::rstest;
use std::fs;
use std::iter::{once, repeat_n};
use std::path::Path;
use std::str;
use std::time::Duration;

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
                let text = serde_json::to_string(&streamed.unwrap().unwrap()).unwrap();
                check_frame(name, &data, &text);
            }
            b"invalid-truncated" | b"invalid-fields" => {
                buffered.unwrap_err();
            }
            b"numeric" | b"quoted" | b"zero" | b"breakdown" | b"blank" | b"unknown" | b"null" => {
                check_buffered(name, &serde_json::to_string(&buffered.unwrap()).unwrap());
            }
            b"stream-correction" | b"stream-combined" => check_summary(name, data),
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

fn check_frame(name: &[u8], data: &[u8], text: &str) {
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
        assert_zero_cost(text);
        assert!(text.contains(r#""cached_tokens":3"#), "{text}");
        assert!(text.contains(r#""reasoning_tokens":2"#), "{text}");
        assert!(
            frame(data, "client", false, UsageMode::Typed)
                .unwrap()
                .is_none()
        );
    }
}

fn check_summary(name: &[u8], data: Vec<u8>) {
    let source = stream::iter([Ok(data)]).boxed();
    let frames = block_on(consolidate(source).try_collect::<Vec<_>>()).unwrap();
    let (end, events) = frames.split_last().unwrap();
    assert_eq!(end, b"data: [DONE]\n\n");
    let rendered = project_events(events);
    let (summary, visible) = rendered.split_last().unwrap();
    assert!(visible.iter().all(|text| !text.contains(r#""usage""#)));
    assert!(visible.first().unwrap().contains("Hello."));
    assert!(
        visible
            .last()
            .unwrap()
            .contains(r#""finish_reason":"stop""#)
    );
    assert!(summary.contains(r#""total_tokens":7"#), "{summary}");
    assert!(summary.contains(r#""reasoning_tokens":1"#), "{summary}");
    if name == b"stream-correction" {
        assert_eq!(visible.len(), 2);
        assert_zero_cost(summary);
        assert!(summary.contains(r#""cached_tokens":4"#), "{summary}");
    } else {
        assert_eq!(visible.len(), 1);
        assert!(
            summary.contains(r#""cache_creation_token_details":{"ephemeral_5m_input_tokens":3}"#),
            "{summary}"
        );
        assert!(summary.contains(r#""cached_tokens":2"#), "{summary}");
        assert!(summary.contains(r#""cache_write_tokens":3"#), "{summary}");
        assert!(
            summary.contains(r#""cache_creation_tokens":3"#),
            "{summary}"
        );
        assert!(summary.contains(r#""text_tokens":1"#), "{summary}");
    }
}

fn assert_zero_cost(summary: &str) {
    let body: JsonObject = serde_json::from_str(summary).unwrap();
    let Some(Json::Object(usage)) = body.get("usage") else {
        panic!("missing usage");
    };
    assert!(matches!(usage.get("cost"), Some(Json::Number(cost)) if cost.as_u64() == Some(0)));
}

fn project_events(events: &[Vec<u8>]) -> Vec<String> {
    let origin = ProviderOrigin::new("openai");
    events
        .iter()
        .map(|bytes| {
            let event = bytes.strip_prefix(b"data: ").unwrap();
            let body = origin
                .project_frame(event, "client", true)
                .unwrap()
                .unwrap();
            serde_json::to_string(&body).unwrap()
        })
        .collect()
}

const FINISH: &[u8] = br#"data: {"id":"one","object":"chat.completion.chunk","created":1,"model":"up","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}

"#;

async fn http_body(reply: Vec<u8>) -> BodyStream {
    let server = serve(reply, Duration::ZERO).unwrap();
    let response = base_builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
        .get(format!("http://{}/", server.address))
        .send()
        .await
        .unwrap();
    let body = response
        .bytes_stream()
        .map_ok(|bytes| bytes.to_vec())
        .map_err(HttpError::Request);
    server.finish().unwrap();
    body.boxed()
}

#[rstest]
#[case::before_finish(b"data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n", false)]
#[case::after_finish(FINISH, true)]
#[tokio::test]
async fn replays_the_disconnect(#[case] event: &[u8], #[case] finished: bool) {
    let mut reply = b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n".to_vec();
    reply.extend_from_slice(event);
    let mut frames = consolidate(http_body(reply).await);
    let first = frames.try_next().await.unwrap().unwrap();
    assert!(!str::from_utf8(&first).unwrap().contains("usage"));
    if finished {
        let summary = frames.try_next().await.unwrap().unwrap();
        assert!(
            str::from_utf8(&summary)
                .unwrap()
                .contains(r#""total_tokens":7"#)
        );
        assert_eq!(
            frames.try_next().await.unwrap().unwrap(),
            b"data: [DONE]\n\n"
        );
    } else {
        frames.try_next().await.unwrap_err();
    }
    assert!(frames.next().await.is_none());
}

#[tokio::test]
async fn replays_the_bad_gzip_trailer_after_finish() {
    // One stored DEFLATE block with enough padding to deliver the finish before checking the CRC.
    let length = 32_768_u16;
    let mut reply =
        b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\n".to_vec();
    reply.extend_from_slice(b"\x1f\x8b\x08\0\0\0\0\0\0\xff\x01");
    reply.extend_from_slice(&length.to_le_bytes());
    reply.extend_from_slice(&(!length).to_le_bytes());
    let end = reply.len().checked_add(usize::from(length)).unwrap();
    reply.extend_from_slice(FINISH);
    reply.resize(end, b' ');
    reply.extend_from_slice(&0_u32.to_le_bytes());
    reply.extend_from_slice(&u32::from(length).to_le_bytes());
    let mut frames = consolidate(http_body(reply).await);
    let first = frames.try_next().await.unwrap().unwrap();
    assert!(
        str::from_utf8(&first)
            .unwrap()
            .contains(r#""finish_reason":"stop""#)
    );
    frames.try_next().await.unwrap_err();
    assert!(frames.next().await.is_none());
}

#[test]
fn replays_the_late_timeout() {
    let source = stream::iter([Ok(FINISH.to_vec()), Err(HttpError::Timeout)]).boxed();
    let mut frames = consolidate(source);
    block_on(frames.try_next()).unwrap().unwrap();
    block_on(frames.try_next()).unwrap_err();
    assert!(block_on(frames.next()).is_none());
}

#[test]
fn replays_the_reasoning_limit() {
    let reasoning = "r".repeat(262_144);
    let limit = TransportLimits::DEFAULT.body_bytes;
    let count = limit.checked_div(reasoning.len()).unwrap();
    let event = format!(
        r#"{{"id":"one","object":"chat.completion.chunk","created":1,"model":"up","choices":[{{"index":0,"delta":{{"reasoning_content":"{reasoning}"}}}}]}}"#
    );
    let origin = ProviderOrigin::new("openai");
    let accepted = repeat_n(event.as_bytes(), count)
        .all(|bytes| origin.project_frame(bytes, "up", true).unwrap().is_some());
    assert!(accepted);
    origin
        .project_frame(event.as_bytes(), "up", true)
        .unwrap_err();
}

#[test]
fn replays_the_response_limit() {
    let limit = TransportLimits::DEFAULT.body_bytes;
    let mut line = br#"data: {"token":{"text":"hi"}}"#.to_vec();
    line.resize(65_536, b' ');
    let count = limit.checked_div(line.len()).unwrap();
    let chunks = (0..=count).map(move |_| ProviderChunk::Bytes(line.clone()));
    let mut frames = wrapped("predibase", chunks);
    let accepted = block_on(frames.by_ref().take(count).try_collect::<Vec<_>>()).unwrap();
    assert_eq!(accepted.len(), count);
    assert_limit(&mut frames);
}

#[test]
fn replays_the_inherited_response_id_limit() {
    let id = "a".repeat(262_144);
    let first = format!(r#"{{"id":"{id}","choices":[{{"index":0,"delta":{{"content":"hi"}}}}]}}"#);
    let initial = ProviderChunk::Json(serde_json::from_str(&first).unwrap());
    let usage = ProviderChunk::Json(
        serde_json::from_str(r#"{"choices":[],"usage":{"prompt_tokens":1}}"#).unwrap(),
    );
    let mut frames = wrapped("oobabooga", once(initial).chain(repeat_n(usage, 4096)));
    let visible = block_on(frames.try_next()).unwrap().unwrap();
    assert!(str::from_utf8(&visible).unwrap().contains(&id));
    assert_limit(&mut frames);
}

fn wrapped<Chunks>(provider: &str, chunks: Chunks) -> BodyStream
where
    Chunks: Iterator<Item = ProviderChunk> + Send + Unpin + 'static,
{
    let request = ChatRequest::parse(br#"{"model":"up","messages":[],"stream":true}"#).unwrap();
    WrapperSource {
        provider,
        kind: ProviderKind::Builtin,
        request: &request,
        model: "up",
    }
    .frames(stream::iter(chunks.map(Ok::<_, HttpError>)))
}

fn assert_limit(frames: &mut BodyStream) {
    let error = block_on(frames.try_next()).unwrap_err();
    assert!(
        matches!(error, HttpError::TooLarge { limit } if limit == TransportLimits::DEFAULT.body_bytes)
    );
    assert!(block_on(frames.next()).is_none());
}
