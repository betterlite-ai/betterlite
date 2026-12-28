#![cfg(test)]

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http_fixture::server::serve;
use betterlite_models::catalog::BundledCatalog;
use betterlite_openai::chat::ChatRequest;
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::media::limits::MAX_REMOTE_URLS;
use betterlite_prompts::media_fetch::error::ImageFetchError;
use betterlite_provider::anthropic_dispatch::gateway::runtime::{AnthropicRuntime, beta_config};
use betterlite_provider::bedrock_dispatch::frames::projection::{UsageMode, consolidate, frame};
use betterlite_provider::openai_dispatch::{Options, QuotedCost, completion};
use betterlite_provider::stream_frames::WrapperSource;
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use betterlite_streaming::provider_chunk_decode::chunk::{ProviderChunk, ProviderKind};
use futures_executor::block_on;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rstest::rstest;
use std::collections::BTreeMap;
use std::fs;
use std::future::{Future, ready};
use std::path::Path;
use std::str;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;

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
        let fragments = data
            .chunks(7)
            .map(|part| Ok(part.to_vec()))
            .collect::<Vec<_>>();
        let request = br#"{"messages":[{"role":"user","content":"Hi"}],"stream_options":{"include_usage":true}}"#;
        let output = consolidate(stream::iter(fragments).boxed(), request, None);
        let frames = block_on(output.try_collect::<Vec<_>>());
        match name {
            b"invalid-truncated" | b"invalid-fields" => {
                buffered.unwrap_err();
            }
            b"numeric" | b"quoted" | b"zero" | b"null" | b"breakdown" | b"blank" | b"unknown" => {
                let body = serde_json::to_string(&buffered.unwrap()).unwrap();
                check_buffered(name, &body);
            }
            b"stream-metadata" => check_metadata(&frames.unwrap()),
            b"stream-priced"
            | b"stream-priority"
            | b"stream-version"
            | b"stream-long-context"
            | b"stream-audio" => {
                frames.unwrap();
            }
            b"stream-correction" | b"stream-empty" | b"stream-content" | b"stream-eof"
            | b"stream-no-report" | b"stream-revised" | b"stream-length" | b"stream-combined" => {
                check_stream(name, &frames.unwrap())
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

fn check_stream(name: &[u8], frames: &[Vec<u8>]) {
    let (done, events) = frames.split_last().unwrap();
    assert_eq!(done.as_slice(), b"data: [DONE]\n\n");
    let (last, visible) = events.split_last().unwrap();
    check_visible(name, visible);
    let bytes = last.strip_prefix(b"data: ").unwrap();
    let projected = frame(bytes, "client", true, UsageMode::Typed)
        .unwrap()
        .unwrap();
    let summary = serde_json::to_string(&projected).unwrap();
    assert!(
        frame(bytes, "client", false, UsageMode::Typed)
            .unwrap()
            .is_none()
    );
    if name == b"stream-no-report" {
        assert!(summary.contains(r#""prompt_tokens":8"#), "{summary}");
        assert!(summary.contains(r#""completion_tokens":2"#), "{summary}");
        assert!(summary.contains(r#""total_tokens":10"#), "{summary}");
        assert!(!summary.contains(r#""cost""#), "{summary}");
        return;
    }
    check_report(name, &summary);
}

fn check_visible(name: &[u8], visible: &[Vec<u8>]) {
    let [first, finish] = visible else {
        panic!("expected content and a separate finish frame")
    };
    let initial = str::from_utf8(first).unwrap();
    assert!(initial.contains(r#""search_results":[]"#), "{initial}");
    assert!(initial.contains(r#""role":"assistant""#), "{initial}");
    assert!(!initial.contains(r#""finish_reason":""#), "{initial}");
    assert!(!initial.contains("usage"), "{initial}");
    let ending = str::from_utf8(finish).unwrap();
    let reason = if name == b"stream-length" {
        "length"
    } else {
        "stop"
    };
    assert!(
        ending.contains(&format!(r#""finish_reason":"{reason}""#)),
        "{ending}"
    );
    assert!(!ending.contains("usage"), "{ending}");
    assert!(!ending.contains("Hello."), "{ending}");
}

fn check_report(name: &[u8], summary: &str) {
    assert!(summary.contains(r#""prompt_tokens":5"#), "{summary}");
    if name == b"stream-revised" {
        assert!(summary.contains(r#""total_tokens":8"#), "{summary}");
        assert!(summary.contains(r#""cost":0.1"#), "{summary}");
        return;
    }

    assert!(summary.contains(r#""total_tokens":7"#), "{summary}");
    if name == b"stream-combined" {
        check_cache(summary);
        return;
    }
    let price = match name {
        b"stream-length" => return,
        b"stream-correction" => {
            assert!(summary.contains(r#""cached_tokens":4"#), "{summary}");
            assert!(summary.contains(r#""reasoning_tokens":1"#), "{summary}");
            "0"
        }
        b"stream-empty" => r#"" 0.00019 ""#,
        b"stream-eof" => r#""  ""#,
        _ => r#""unpriced""#,
    };
    assert!(summary.contains(&format!(r#""cost":{price}"#)), "{summary}");
}

fn check_cache(summary: &str) {
    assert!(
        summary.contains(r#""cache_creation_input_tokens":3"#),
        "{summary}"
    );
    assert!(
        summary.contains(r#""cache_read_input_tokens":2"#),
        "{summary}"
    );
    assert!(summary.contains(r#""cached_tokens":2"#), "{summary}");
    assert!(summary.contains(r#""cache_write_tokens":3"#), "{summary}");
    assert!(
        summary.contains(r#""cache_creation_tokens":3"#),
        "{summary}"
    );
    assert!(
        summary.contains(r#""cache_creation_token_details":{"ephemeral_5m_input_tokens":3}"#),
        "{summary}"
    );
    assert!(summary.contains(r#""reasoning_tokens":1"#), "{summary}");
    assert!(summary.contains(r#""text_tokens":1"#), "{summary}");
}

#[test]
fn stream_without_usage_request_ends_after_finish() {
    let source = include_bytes!("../../corpus/openai_chat_reply/stream-combined");
    let input = stream::iter([Ok(source.to_vec())]).boxed();
    let output = consolidate(
        input,
        br#"{"stream_options":{"include_usage":false}}"#,
        None,
    );
    let frames = block_on(output.try_collect::<Vec<_>>()).unwrap();
    let [content, finish, done] = frames.as_slice() else {
        panic!("unexpected frame count")
    };
    assert!(str::from_utf8(content).unwrap().contains("Hello."));
    assert!(
        str::from_utf8(finish)
            .unwrap()
            .contains(r#""finish_reason":"stop""#)
    );
    assert_eq!(done.as_slice(), b"data: [DONE]\n\n");
}

fn check_metadata(frames: &[Vec<u8>]) {
    let [thought, content, finish, usage, done] = frames else {
        panic!("expected reasoning, content, first finish, totals and end")
    };
    let initial = str::from_utf8(thought).unwrap();
    assert!(
        initial.contains(r#""reasoning_content":"hello""#),
        "{initial}"
    );
    assert!(!initial.contains(r#""reasoning":"#));
    let canonical = str::from_utf8(content).unwrap();
    assert!(canonical.contains(r#""content":"Hi""#));
    assert!(
        canonical.contains(r#""reasoning_content":"canonical""#),
        "{canonical}"
    );
    let end = str::from_utf8(finish).unwrap();
    assert!(end.contains(r#""system_fingerprint":"fp_first""#), "{end}");
    assert!(end.contains(r#""finish_reason":"stop""#));
    let summary = project_usage(usage);
    assert!(
        summary.contains(r#""service_tier":"priority""#),
        "{summary}"
    );
    assert!(
        summary.contains(r#""server_tool_use":{"web_search_requests":1}"#),
        "{summary}"
    );
    assert!(summary.contains(r#""inference_geo":"us""#), "{summary}");
    assert!(summary.contains(r#""speed":"fast""#), "{summary}");
    assert!(summary.contains(r#""reasoning_tokens":2"#), "{summary}");
    assert_eq!(done.as_slice(), b"data: [DONE]\n\n");
}

fn usage_runtime(settings: &str) -> Arc<AnthropicRuntime> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(settings)
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(Mutex::new(BTreeMap::new())),
    };
    let beta = Arc::new(beta_config(&config, &client));
    let catalog = BundledCatalog::default().get();
    Arc::new(AnthropicRuntime::new(&config, &client, catalog, beta, secrets).unwrap())
}

const UPLOAD: &[u8] = br#"{"model":"gpt-4o","messages":[{"role":"user","content":[
        {"type":"text","text":"Hi"},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}}
    ]}],"stream_options":{"include_usage":true}}"#;

#[tokio::test]
async fn estimates_usage_with_the_configured_tokenizer() {
    let runtime = usage_runtime("litellm_settings: {}");
    let source = include_bytes!("../../corpus/openai_chat_reply/stream-priced");
    let summary = stream_usage(&runtime, UPLOAD, source).await;
    assert!(summary.contains(r#""prompt_tokens":93"#), "{summary}");
    assert!(summary.contains(r#""completion_tokens":3"#), "{summary}");
    assert!(summary.contains(r#""total_tokens":96"#), "{summary}");
    assert!(!summary.contains(r#""cost""#), "{summary}");
}

async fn stream_usage(runtime: &Arc<AnthropicRuntime>, request: &[u8], source: &[u8]) -> String {
    let input = stream::iter([Ok(source.to_vec())]).boxed();
    let frames = consolidate(input, request, Some(Arc::clone(runtime)))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let [_, _, .., usage, _] = frames.as_slice() else {
        panic!("expected at least one content frame, finish, totals and end")
    };
    project_usage(usage)
}

fn project_usage(usage: &[u8]) -> String {
    let projected = frame(
        usage.strip_prefix(b"data: ").unwrap(),
        "client",
        true,
        UsageMode::Typed,
    )
    .unwrap()
    .unwrap();
    serde_json::to_string(&projected).unwrap()
}

#[tokio::test]
async fn replays_the_high_detail_upload() {
    let source = include_bytes!("../../corpus/openai_chat_reply/stream-priced");
    let request = str::from_utf8(UPLOAD)
        .unwrap()
        .replace(r#""url":"#, r#""detail":"high","url":"#);
    let enabled = usage_runtime("litellm_settings: {}");
    let summary = stream_usage(&enabled, request.as_bytes(), source).await;
    assert!(summary.contains(r#""prompt_tokens":263"#), "{summary}");
    assert!(summary.contains(r#""total_tokens":266"#), "{summary}");
    let disabled = usage_runtime("litellm_settings: {disable_token_counter: true}");
    let uncounted = stream_usage(&disabled, request.as_bytes(), source).await;
    assert!(uncounted.contains(r#""total_tokens":0"#), "{uncounted}");
    assert!(!uncounted.contains(r#""cost""#), "{uncounted}");
}

const REMOTE: &str = "https://images.example.com/one.png";
#[derive(Default)]
struct Pixel {
    calls: AtomicUsize,
    timeout: bool,
}
impl RemoteMediaFetcher for Pixel {
    fn convert_url(&self, url: &str) -> impl Future<Output = Result<String, ImageFetchError>> {
        assert_eq!(url, REMOTE);
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.timeout {
            return ready(Err(ImageFetchError::Attempts {
                url: url.to_owned(),
            }));
        }
        let pixel = str::from_utf8(UPLOAD)
            .unwrap()
            .split_once(r#""url":""#)
            .unwrap()
            .1;
        ready(Ok(pixel.split_once('"').unwrap().0.to_owned()))
    }

    fn convert_urls(
        &self,
        urls: &[String],
    ) -> impl Future<Output = Result<Vec<String>, ImageFetchError>> {
        assert!(urls.is_empty());
        ready(Ok(Vec::new()))
    }
}

#[tokio::test]
async fn replays_the_remote_image() {
    let request = br#"{"model":"gpt-4o","messages":[{"role":"user","content":[
        {"type":"text","text":"Hi"},
        {"type":"image_url","image_url":{"url":"https://images.example.com/one.png","detail":"high"}}
    ]}]}"#;
    let pixel = Pixel::default();
    let disabled = usage_runtime("litellm_settings: {disable_token_counter: true}");
    let mut skipped: Options = serde_json::from_slice(request).unwrap();
    assert_eq!(
        skipped.prompt(&disabled.counter, Some(&pixel), &[]).await,
        0
    );
    assert_eq!(pixel.calls.load(Ordering::SeqCst), 0);
    let runtime = usage_runtime("litellm_settings: {}");
    let mut enabled: Options = serde_json::from_slice(request).unwrap();
    assert_eq!(
        enabled.prompt(&runtime.counter, Some(&pixel), &[]).await,
        263
    );
    assert_eq!(pixel.calls.load(Ordering::SeqCst), 1);
    let timeout = Pixel {
        calls: AtomicUsize::new(0),
        timeout: true,
    };
    let mut failed: Options = serde_json::from_slice(request).unwrap();
    assert_eq!(
        failed.prompt(&runtime.counter, Some(&timeout), &[]).await,
        0
    );
    assert_eq!(timeout.calls.load(Ordering::SeqCst), 1);
    let reported = serde_json::from_str(r#"{"usage":{"prompt_tokens":0}}"#).unwrap();
    let mut zero: Options = serde_json::from_slice(request).unwrap();
    assert_eq!(
        zero.prompt(&runtime.counter, Some(&pixel), &[reported])
            .await,
        0
    );
    assert_eq!(pixel.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn replays_the_image_limit() {
    let source = r#"{"type":"image_url","image_url":{"url":"https://images.example.com/one.png","detail":"high"}}"#;
    let images = vec![source; MAX_REMOTE_URLS.saturating_add(1)].join(",");
    let body =
        format!(r#"{{"model":"gpt-4o","messages":[{{"role":"user","content":[{images}]}}]}}"#);
    let mut request: Options = serde_json::from_str(&body).unwrap();
    let pixel = Pixel::default();
    let runtime = usage_runtime("litellm_settings: {}");
    let tokens = request.prompt(&runtime.counter, Some(&pixel), &[]).await;
    assert_eq!(tokens, 65_372);
    assert_eq!(pixel.calls.load(Ordering::SeqCst), MAX_REMOTE_URLS);
}

#[tokio::test]
async fn preserves_reported_cost_breakdown() {
    let runtime = usage_runtime("litellm_settings: {}");
    let source = include_bytes!("../../corpus/openai_chat_reply/stream-version");
    let summary = stream_usage(&runtime, UPLOAD, source).await;
    assert!(
        summary.contains(r#""cost":{"total_cost":0.001}"#),
        "{summary}"
    );
}

#[tokio::test]
async fn preserves_reported_audio_token_details() {
    let runtime = usage_runtime("litellm_settings: {}");
    let source = include_bytes!("../../corpus/openai_chat_reply/stream-audio");
    let summary = stream_usage(&runtime, UPLOAD, source).await;
    assert!(summary.contains(r#""audio_tokens":2"#), "{summary}");
    assert!(summary.contains(r#""audio_tokens":1"#), "{summary}");
    assert!(summary.contains(r#""total_tokens":7"#), "{summary}");
}

#[tokio::test]
async fn preserves_reported_long_context_totals() {
    let runtime = usage_runtime("litellm_settings: {}");
    let source = include_bytes!("../../corpus/openai_chat_reply/stream-long-context");
    let summary = stream_usage(&runtime, UPLOAD, source).await;
    assert!(summary.contains(r#""prompt_tokens":300000"#), "{summary}");
    assert!(summary.contains(r#""total_tokens":300002"#), "{summary}");
}

#[tokio::test]
async fn replays_the_priority_finish() {
    let priority = include_bytes!("../../corpus/openai_chat_reply/stream-priority");
    let input = stream::iter([Ok(priority.to_vec())]).boxed();
    let frames = consolidate(input, UPLOAD, None)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let [content, finish, usage, _] = frames.as_slice() else {
        panic!("expected a separate finish before usage")
    };
    let tier = r#""service_tier":"priority""#;
    assert!(str::from_utf8(content).unwrap().contains(tier));
    let stop = str::from_utf8(finish).unwrap();
    assert!(stop.contains(r#""finish_reason":"stop""#), "{stop}");
    assert!(!stop.contains("service_tier"), "{stop}");
    assert!(str::from_utf8(usage).unwrap().contains(tier));
}

const FIRST_EVENT: &[u8] =
    br#"data: {"model":"up","choices":[{"index":0,"delta":{"content":"Hello."}}]}

"#;

#[test]
fn replays_the_read_error_without_a_finish() {
    let input = stream::iter([Ok(FIRST_EVENT.to_vec()), Err(HttpError::Timeout)]).boxed();
    let mut output = consolidate(input, UPLOAD, None);
    let content = block_on(output.try_next()).unwrap().unwrap();
    assert!(str::from_utf8(&content).unwrap().contains("Hello."));
    block_on(output.try_next()).unwrap_err();
    assert!(block_on(output.try_next()).unwrap().is_none());
}

#[test]
fn replays_the_late_timeout() {
    let input = stream::iter([Ok(length_event().to_vec()), Err(HttpError::Timeout)]).boxed();
    let mut output = consolidate(input, UPLOAD, None);
    block_on(output.try_next()).unwrap().unwrap();
    block_on(output.try_next()).unwrap_err();
    assert!(block_on(output.try_next()).unwrap().is_none());
}

fn length_event() -> &'static [u8] {
    let source = include_str!("../../corpus/openai_chat_reply/stream-length");
    let (event, _) = source.split_once("data: [DONE]").unwrap();
    event.as_bytes()
}

#[rstest]
#[case::before_finish(FIRST_EVENT, false)]
#[case::after_finish(length_event(), true)]
#[tokio::test]
async fn replays_the_disconnect(#[case] event: &[u8], #[case] finished: bool) {
    let mut reply = b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n".to_vec();
    reply.extend_from_slice(event);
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
    let frames = consolidate(body.boxed(), UPLOAD, None)
        .try_collect::<Vec<_>>()
        .await;
    server.finish().unwrap();
    if finished {
        check_stream(b"stream-length", &frames.unwrap());
    } else {
        frames.unwrap_err();
    }
}

#[test]
fn replays_the_response_limit() {
    let request = ChatRequest::parse(br#"{"model":"up","messages":[],"stream":true}"#).unwrap();
    let source = WrapperSource {
        provider: "predibase",
        kind: ProviderKind::Builtin,
        request: &request,
        model: "up",
    };
    let limit = TransportLimits::DEFAULT.body_bytes;
    let mut line = br#"data: {"token":{"text":"hi"}}"#.to_vec();
    line.resize(65_536, b' ');
    let count = limit.checked_div(line.len()).unwrap();
    let chunks = stream::iter(
        (0..=count).map(move |_| Ok::<_, HttpError>(ProviderChunk::Bytes(line.clone()))),
    );
    let mut frames = source.frames(chunks);
    let accepted = block_on(frames.by_ref().take(count).try_collect::<Vec<_>>()).unwrap();
    assert_eq!(accepted.len(), count);
    let error = block_on(frames.try_next()).unwrap_err();
    assert!(matches!(error, HttpError::TooLarge { limit: cap } if cap == limit));
    assert!(block_on(frames.try_next()).unwrap().is_none());
}

#[test]
fn replays_the_repeated_stream() {
    let event =
        "data: {\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"foo\"}}]}\n\n";
    let input = stream::iter([Ok(event.repeat(101).into_bytes())]).boxed();
    let mut output = consolidate(input, br#"{"stream_options":{"include_usage":true}}"#, None);
    let first = block_on(output.by_ref().take(100).try_collect::<Vec<_>>()).unwrap();
    assert_eq!(first.len(), 100);
    let failure = block_on(output.try_next()).unwrap().unwrap();
    let error = str::from_utf8(&failure).unwrap();
    assert!(error.starts_with(r#"data: {"error":{"#), "{error}");
    assert!(
        error.contains(r#""type":"internal_server_error""#),
        "{error}"
    );
    assert!(error.contains(r#""code":"500""#), "{error}");
    assert!(!error.contains("foo"), "{error}");
    assert!(block_on(output.try_next()).unwrap().is_none());
}
