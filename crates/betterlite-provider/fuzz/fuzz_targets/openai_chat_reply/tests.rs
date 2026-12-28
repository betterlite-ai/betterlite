#![cfg(test)]

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::price_lookup::PriceLookup as _;
use betterlite_models::tiered_pricing::coerce_cost_per_token;
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::media::limits::MAX_REMOTE_URLS;
use betterlite_prompts::media_fetch::error::ImageFetchError;
use betterlite_provider::anthropic_dispatch::gateway::runtime::{AnthropicRuntime, beta_config};
use betterlite_provider::bedrock_dispatch::frames::projection::{UsageMode, consolidate, frame};
use betterlite_provider::openai_dispatch::{Options, QuotedCost, completion};
use betterlite_provider::prepared::deployment::{Deployment, StreamContext};
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use futures_executor::block_on;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rstest::rstest;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::fs;
use std::future::{Future, ready};
use std::path::Path;
use std::str;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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

fn pricing_runtime(settings: &str) -> Arc<AnthropicRuntime> {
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
    let mut catalog = BundledCatalog::default().get();
    let entries = &mut Arc::get_mut(&mut catalog).unwrap().entries;
    let mut free = entries.get("gpt-4o").unwrap().clone();
    free.prices.values.input.input_token = Some(Decimal::ZERO);
    free.prices.values.output.output_token = Some(Decimal::ZERO);
    entries.insert(String::from("free"), free);
    Arc::new(AnthropicRuntime::new(&config, &client, catalog, beta, secrets).unwrap())
}

const UPLOAD: &[u8] = br#"{"model":"gpt-4o","messages":[{"role":"user","content":[
        {"type":"text","text":"Hi"},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}}
    ]}],"stream_options":{"include_usage":true}}"#;

#[tokio::test]
async fn replays_the_priced_stream() {
    let runtime = pricing_runtime("litellm_settings: {}");
    let source = include_bytes!("../../corpus/openai_chat_reply/stream-priced");
    let request = UPLOAD;
    let summary = priced_usage(&runtime, request, source).await;
    assert!(summary.contains(r#""prompt_tokens":93"#), "{summary}");
    assert!(summary.contains(r#""completion_tokens":3"#), "{summary}");
    assert!(summary.contains(r#""total_tokens":96"#), "{summary}");
    assert!(summary.contains(r#""cost":0.0002625"#), "{summary}");

    let no_charge = br#"{"model":"free","messages":[{"role":"user","content":"Hi"}],"stream_options":{"include_usage":true}}"#;
    let zero = priced_usage(&runtime, no_charge, source).await;
    assert!(!zero.contains(r#""cost""#), "{zero}");
    let correction = include_bytes!("../../corpus/openai_chat_reply/stream-correction");
    let explicit = priced_usage(&runtime, request, correction).await;
    assert!(
        explicit.contains(r#""cost":0,"#) || explicit.contains(r#""cost":0}"#),
        "{explicit}"
    );
    assert!(explicit.contains(r#""prompt_tokens":5"#), "{explicit}");
    let invalid = include_bytes!("../../corpus/openai_chat_reply/stream-content");
    let replaced = priced_usage(&runtime, request, invalid).await;
    assert!(replaced.contains(r#""cost":0.0000325"#), "{replaced}");
}

async fn priced_usage(runtime: &Arc<AnthropicRuntime>, request: &[u8], source: &[u8]) -> String {
    let context = StreamContext {
        runtime: Arc::clone(runtime),
        pricing: None,
        residency: None,
    };
    stream_usage(context, request, source).await
}

async fn stream_usage(context: StreamContext, request: &[u8], source: &[u8]) -> String {
    let input = stream::iter([Ok(source.to_vec())]).boxed();
    let frames = consolidate(input, request, Some(context))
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

const DEPLOYMENTS: &str = "model_list:
  - model_name: plain
    litellm_params: {model: openai/gpt-4o}
  - model_name: dated
    litellm_params: {model: openai/gpt-4o}
    model_info: {base_model: gpt-4o-2024-05-13}
  - model_name: custom
    litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001, output_cost_per_token: 0.00002}
    model_info: {base_model: gpt-4o-2024-05-13}
  - model_name: pinned
    litellm_params: {model: openai/gpt-4o, base_model: openai/gpt-4o-2024-05-13, input_cost_per_token: 0.00001}
    model_info: {base_model: gpt-4o}
  - model_name: tiered
    litellm_params:
      model: openai/gpt-4o
      input_cost_per_token: 0.00001
      output_cost_per_token: 0.00002
      tiered_pricing: [{range: [1, 100], input_cost_per_token: 0.00002, output_cost_per_token: 0.00003}]";

#[tokio::test]
async fn replays_the_deployment_prices() {
    let ids = ["one", "two", "three", "four", "five"].map(String::from);
    let runtime = pricing_runtime(DEPLOYMENTS);
    let prices = &runtime.stream_prices;
    let context = |name| StreamContext {
        runtime: Arc::clone(&runtime),
        pricing: prices.select(&ids, Some(name)),
        residency: None,
    };
    let priority = include_str!("../../corpus/openai_chat_reply/stream-priority");
    let plain = priority.replace("priority", "default");
    let catalog = stream_usage(context("one"), UPLOAD, plain.as_bytes()).await;
    assert!(catalog.contains(r#""cost":0.0000325"#), "{catalog}");
    let dated = stream_usage(context("two"), UPLOAD, plain.as_bytes()).await;
    assert!(dated.contains(r#""cost":0.000055"#), "{dated}");
    let custom = stream_usage(context("three"), UPLOAD, plain.as_bytes()).await;
    assert!(custom.contains(r#""cost":0.00009"#), "{custom}");
    let pinned = stream_usage(context("four"), UPLOAD, plain.as_bytes()).await;
    assert_cost(&pinned, "0.00005");
    let tiered = stream_usage(context("five"), UPLOAD, plain.as_bytes()).await;
    assert!(tiered.contains(r#""cost":0.00016"#), "{tiered}");
    let ambiguous = ["one", "two", "two", "four", "five"].map(String::from);
    assert!(prices.select(&ambiguous, Some("two")).is_none());
    let incomplete = ["one", "three"].map(String::from);
    assert!(prices.select(&incomplete, Some("three")).is_none());
    assert!(prices.select(&ids, Some("missing")).is_none());
    assert!(prices.select(&ids, None).is_none());
}

#[tokio::test]
async fn replays_the_high_detail_upload() {
    let source = include_bytes!("../../corpus/openai_chat_reply/stream-priced");
    let request = str::from_utf8(UPLOAD)
        .unwrap()
        .replace(r#""url":"#, r#""detail":"high","url":"#);
    let enabled = pricing_runtime("litellm_settings: {}");
    let summary = priced_usage(&enabled, request.as_bytes(), source).await;
    assert!(summary.contains(r#""prompt_tokens":263"#), "{summary}");
    assert!(summary.contains(r#""total_tokens":266"#), "{summary}");
    let disabled = pricing_runtime("litellm_settings: {disable_token_counter: true}");
    let uncounted = priced_usage(&disabled, request.as_bytes(), source).await;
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
    let disabled = pricing_runtime("litellm_settings: {disable_token_counter: true}");
    let mut skipped: Options = serde_json::from_slice(request).unwrap();
    assert_eq!(
        skipped.prompt(&disabled.counter, Some(&pixel), &[]).await,
        0
    );
    assert_eq!(pixel.calls.load(Ordering::SeqCst), 0);
    let runtime = pricing_runtime("litellm_settings: {}");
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
    let runtime = pricing_runtime("litellm_settings: {}");
    let tokens = request.prompt(&runtime.counter, Some(&pixel), &[]).await;
    assert_eq!(tokens, 65_372);
    assert_eq!(pixel.calls.load(Ordering::SeqCst), MAX_REMOTE_URLS);
}

#[tokio::test]
async fn replays_the_served_rates() {
    let runtime = pricing_runtime("litellm_settings: {}");
    let priority = include_bytes!("../../corpus/openai_chat_reply/stream-priority");
    let served = priced_usage(&runtime, UPLOAD, priority).await;
    assert!(served.contains(r#""cost":0.00005525"#), "{served}");
    let version = include_bytes!("../../corpus/openai_chat_reply/stream-version");
    let dated = priced_usage(&runtime, UPLOAD, version).await;
    assert!(dated.contains(r#""cost":0.000055"#), "{dated}");
    let opening = r#"data: {"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"Hi."}}]}"#;
    let changed = format!("{opening}\n\n{}", str::from_utf8(version).unwrap());
    let later = priced_usage(&runtime, UPLOAD, changed.as_bytes()).await;
    assert!(later.contains(r#""cost":0.000055"#), "{later}");
    let alias = changed.replacen("gpt-4o", "upstream-alias", 1);
    let resolved = priced_usage(&runtime, UPLOAD, alias.as_bytes()).await;
    assert!(resolved.contains(r#""cost":0.0000325"#), "{resolved}");
    let prefixed = str::from_utf8(version)
        .unwrap()
        .replace("gpt-4o", "openai/gpt-4o");
    let qualified = priced_usage(&runtime, UPLOAD, prefixed.as_bytes()).await;
    assert!(qualified.contains(r#""cost":0.000055"#), "{qualified}");
}

#[tokio::test]
async fn replays_the_context_rates() {
    let runtime = pricing_runtime("litellm_settings: {}");
    let source = include_bytes!("../../corpus/openai_chat_reply/stream-long-context");
    let request = br#"{"model":"gpt-5.4","stream_options":{"include_usage":true}}"#;
    let summary = priced_usage(&runtime, request, source).await;
    assert!(summary.contains(r#""cost":1.500045"#), "{summary}");
    let limit = str::from_utf8(source)
        .unwrap()
        .replace("300000", "272000")
        .replace("300002", "272002");
    let regular = priced_usage(&runtime, request, limit.as_bytes()).await;
    assert!(regular.contains(r#""cost":0.68003"#), "{regular}");
}

#[tokio::test]
async fn replays_the_audio_rates() {
    let runtime = pricing_runtime("litellm_settings: {}");
    let source = include_bytes!("../../corpus/openai_chat_reply/stream-audio");
    let summary = priced_usage(&runtime, UPLOAD, source).await;
    assert!(summary.contains(r#""cost":0.0001775"#), "{summary}");
}

#[tokio::test]
async fn replays_the_requested_tier() {
    let runtime = pricing_runtime("litellm_settings: {}");
    let request =
        br#"{"model":"gpt-4o","service_tier":"priority","stream_options":{"include_usage":true}}"#;
    let source = include_str!("../../corpus/openai_chat_reply/stream-priority");
    let omitted = source.replace(r#""service_tier":"priority","#, "");
    let requested = priced_usage(&runtime, request, omitted.as_bytes()).await;
    assert!(requested.contains(r#""cost":0.00005525"#), "{requested}");
    let auto = source.replace("priority", "auto");
    let automatic = priced_usage(&runtime, request, auto.as_bytes()).await;
    assert!(automatic.contains(r#""cost":0.00005525"#), "{automatic}");
    let ordinary = source.replace(
        r#""service_tier":"priority""#,
        r#""service_tier":"default""#,
    );
    let served = priced_usage(&runtime, request, ordinary.as_bytes()).await;
    assert!(served.contains(r#""cost":0.0000325"#), "{served}");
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

#[rstest]
#[case::all_day(
    "litellm_params: {model: openai/gpt-4o}\n    model_info: {off_peak_pricing: {hours_utc: '00:00-00:00', input_cost_per_token: 0.000001, output_cost_per_token: 0.000002}}",
    "",
    "0.000009"
)]
#[case::scheduled_input_only(
    "litellm_params: {model: openai/gpt-4o}\n    model_info: {off_peak_pricing: {hours_utc: '00:00-00:00', input_cost_per_token: 0.000001}}",
    "",
    "0.000025"
)]
#[case::cache_only(
    "litellm_params: {model: openai/gpt-4o, cache_read_input_token_cost: 0.000002}",
    r#","prompt_tokens_details":{"cached_tokens":3}"#,
    "0.00002875"
)]
#[case::unknown_base(
    "litellm_params: {model: openai/gpt-4o}\n    model_info: {base_model: my-custom-model}",
    "",
    "0.0000325"
)]
#[case::info_read(
    "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001, output_cost_per_token: 0.00002}\n    model_info: {cache_read_input_token_cost: 0.000002}",
    r#","prompt_tokens_details":{"cached_tokens":3}"#,
    "0.000066"
)]
#[case::info_write(
    "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001, output_cost_per_token: 0.00002}\n    model_info: {cache_creation_input_token_cost: 0.00003}",
    r#","prompt_tokens_details":{"cache_write_tokens":2}"#,
    "0.00013"
)]
#[case::labeled_tier(
    "litellm_params: {model: openai/gpt-4o}\n    model_info: {tiered_pricing: [{tier: 1, label: first, range: [1, 100], input_cost_per_token: 0.00002}]}",
    "",
    "0.00012"
)]
#[case::per_image(
    "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001, output_cost_per_token: 0.00002, input_cost_per_image: 0.005}",
    r#","prompt_tokens_details":{"text_tokens":5,"image_count":1}"#,
    "0.00509"
)]
#[case::per_unit(
    "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001, output_cost_per_token: 0.00002, input_cost_per_query: 0.002, input_cost_per_audio_per_second: 0.004, input_cost_per_video_per_second: 0.008}\n    model_info: {input_cost_per_character: 0.001, output_cost_per_character: 0.001}",
    r#","prompt_tokens_details":{"text_tokens":5,"character_count":3,"query_count":2,"audio_length_seconds":1.5,"video_length_seconds":2.5}"#,
    "0.03309"
)]
#[case::search_pin(
    "litellm_params: {model: openai/gpt-4o}\n    model_info: {base_model: gpt-4o-search-preview}",
    r#","server_tool_use":{"web_search_requests":1}"#,
    "0.0250325"
)]
#[case::info(
    "litellm_params: {model: openai/gpt-4o}\n    model_info: {input_cost_per_token: 0.00001}",
    "",
    "0.00005"
)]
#[case::info_output(
    "litellm_params: {model: openai/gpt-4o}\n    model_info: {output_cost_per_token: 0.00002}",
    "",
    "0.00004"
)]
#[case::info_tier(
    "litellm_params: {model: openai/gpt-4o}\n    model_info: {tiered_pricing: [{range: [1, 100], input_cost_per_token: 0.00002}]}",
    "",
    "0.00012"
)]
#[case::params_win(
    "litellm_params: {model: openai/gpt-4o, output_cost_per_token: 0.00002, tiered_pricing: [{range: [1, 100], input_cost_per_token: 0.00003}]}\n    model_info: {output_cost_per_token: 0.00004, tiered_pricing: [{range: [1, 100], input_cost_per_token: 0.00005}]}",
    "",
    "0.00019"
)]
#[case::mixed(
    "litellm_params: {model: openai/gpt-4o, output_cost_per_token: 0.00002}\n    model_info: {input_cost_per_token: 0.00001}",
    "",
    "0.00009"
)]
#[case::override_info(
    "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00002}\n    model_info: {input_cost_per_token: 0.00001}",
    "",
    "0.0001"
)]
#[case::partial(
    "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001}",
    "",
    "0.00005"
)]
#[case::tier_only(
    "litellm_params: {model: openai/gpt-4o, tiered_pricing: [{range: [1, 100], input_cost_per_token: 0.00002}]}",
    "",
    "0.00012"
)]
#[case::read(
    "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001, output_cost_per_token: 0.00002}",
    r#","prompt_tokens_details":{"cached_tokens":3}"#,
    "0.00006375"
)]
#[case::cached_audio(
    "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001, output_cost_per_token: 0.00002, input_cost_per_audio_token: 0.00004, cache_read_input_audio_token_cost: 0.000003}",
    r#","prompt_tokens_details":{"text_tokens":3,"audio_tokens":2,"cached_tokens":1,"cached_tokens_details":{"audio_tokens":1}}"#,
    "0.000113"
)]
#[case::hour(
    "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001, output_cost_per_token: 0.00002, cache_creation_input_token_cost: 0.00003, cache_creation_input_token_cost_above_1hr: 0.00006}",
    r#","cache_creation_input_tokens":2,"prompt_tokens_details":{"cache_creation_token_details":{"ephemeral_1h_input_tokens":2}}"#,
    "0.00019"
)]
#[tokio::test]
async fn bills_deployment_usage(#[case] row: &str, #[case] details: &str, #[case] expected: &str) {
    let context = deployment_context(row);
    let source = usage_stream("gpt-4o", details);
    let summary = stream_usage(context, UPLOAD, source.as_bytes()).await;
    assert_cost(&summary, expected);
}

fn deployment_context(row: &str) -> StreamContext {
    let settings = format!("model_list:\n  - model_name: demo\n    {row}");
    let runtime = pricing_runtime(&settings);
    StreamContext {
        pricing: runtime
            .stream_prices
            .select(&[String::from("demo")], Some("demo")),
        runtime,
        residency: None,
    }
}

#[test]
fn registers_model_info_output_character_rate() {
    let context = deployment_context(
        "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001}\n    model_info: {output_cost_per_character: 0.001}",
    );
    let (source, key) = context.pricing.unwrap();
    let prices = source.raw_cost_map_entry(&key).unwrap();
    let output = coerce_cost_per_token(prices.get("output_cost_per_character")).unwrap();
    assert_eq!(output, "0.001".parse::<Decimal>().unwrap());
}

#[rstest]
#[case::info_pin(
    "input_cost_per_token: 0.00001, output_cost_per_token: 0.00002, base_model: gpt-4o",
    "gpt-4o-2024-05-13",
    "0.00009625"
)]
#[case::params_pin(
    "input_cost_per_token: 0.00001, output_cost_per_token: 0.00002, base_model: gpt-4o-2024-05-13",
    "null",
    "0.00009625"
)]
#[case::priority_only("input_cost_per_token_priority: 0.00001", "null", "0.00005")]
#[case::flat_input_only("input_cost_per_token: 0.00001", "null", "0.00005525")]
#[tokio::test]
async fn bills_priority_rates(#[case] fields: &str, #[case] base: &str, #[case] expected: &str) {
    let row = format!(
        "litellm_params: {{model: openai/gpt-4o, {fields}}}\n    model_info: {{base_model: {base}}}"
    );
    let priority = include_bytes!("../../corpus/openai_chat_reply/stream-priority");
    let summary = stream_usage(deployment_context(&row), UPLOAD, priority).await;
    assert_cost(&summary, expected);
}

#[rstest]
#[case::default_size("", "0.01009")]
#[case::tool(
    r#","tools":[{"type":"function"},{"type":"web_search_preview","search_context_size":"low"}]"#,
    "0.00509"
)]
#[case::explicit(r#","web_search_options":{"search_context_size":"high"},"tools":[{"type":"web_search","search_context_size":"low"}]"#, "0.02009")]
#[tokio::test]
async fn bills_search_rates(#[case] options: &str, #[case] expected: &str) {
    let context = deployment_context(
        "litellm_params: {model: openai/gpt-4o, input_cost_per_token: 0.00001, output_cost_per_token: 0.00002, search_context_cost_per_query: {search_context_size_low: 0.005, search_context_size_medium: 0.01, search_context_size_high: 0.02}}",
    );
    let request =
        format!(r#"{{"model":"gpt-4o","stream_options":{{"include_usage":true}}{options}}}"#);
    let source = usage_stream("gpt-4o", r#","server_tool_use":{"web_search_requests":1}"#);
    let summary = stream_usage(context, request.as_bytes(), source.as_bytes()).await;
    assert_cost(&summary, expected);
}

#[test]
fn names_invalid_info_output_rate() {
    let settings = "model_list:
  - model_name: invalid
    litellm_params: {model: openai/gpt-4o}
    model_info: {output_cost_per_token: [0.00002]}";
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(settings)
    .unwrap_err();
    let ConfigError::InvalidScalar { path, .. } = error else {
        panic!("expected a field-specific price error, got {error}");
    };
    assert_eq!(path, "model_list.0.model_info.output_cost_per_token");
}

fn usage_stream(model: &str, details: &str) -> String {
    include_str!("../../corpus/openai_chat_reply/stream-priority")
        .replace("priority", "default")
        .replace("gpt-4o", model)
        .replace(r#","cost":"0.001""#, details)
}

fn assert_cost(summary: &str, expected: &str) {
    let amount = summary.split_once(r#""cost":"#).unwrap().1;
    let value = amount.split([',', '}']).next().unwrap();
    assert_eq!(
        value.parse::<Decimal>().unwrap(),
        expected.parse::<Decimal>().unwrap(),
        "{summary}"
    );
}

#[tokio::test]
async fn bills_regional_processing() {
    let params =
        serde_json::from_str(r#"{"model":"gpt-5.4","api_base":"https://eu.api.openai.com/v1"}"#)
            .unwrap();
    let mut deployment = Deployment::from_params(params).unwrap();
    deployment.anthropic = Some(pricing_runtime("litellm_settings: {}"));
    let context = deployment.stream_context().unwrap();
    let request = br#"{"model":"gpt-5.4","stream_options":{"include_usage":true}}"#;
    let source = usage_stream("gpt-5.4", "");
    let summary = stream_usage(context, request, source.as_bytes()).await;
    assert_cost(&summary, "0.00004675");
}

#[rstest]
#[case::known("gpt-4o-search-preview")]
#[case::unmapped("upstream-alias")]
#[tokio::test]
async fn bills_web_search(#[case] served: &str) {
    let runtime = pricing_runtime("litellm_settings: {}");
    let request = br#"{"model":"gpt-4o-search-preview","stream_options":{"include_usage":true}}"#;
    let source = usage_stream(served, r#","server_tool_use":{"web_search_requests":1}"#);
    let summary = priced_usage(&runtime, request, source.as_bytes()).await;
    assert_cost(&summary, "0.0250325");
}

#[rstest]
#[case::margin("cost_margin_config: {global: 0.1}", "0.00003575")]
#[case::both(
    "cost_discount_config: {openai: 0.2}, cost_margin_config: {global: 0.1}",
    "0.0000286"
)]
#[tokio::test]
async fn adjusts_only_calculated_costs(#[case] settings: &str, #[case] expected: &str) {
    let runtime = pricing_runtime(&format!("litellm_settings: {{{settings}}}"));
    let source = usage_stream("gpt-4o", "");
    let summary = priced_usage(&runtime, UPLOAD, source.as_bytes()).await;
    assert_cost(&summary, expected);
    let reported = usage_stream("gpt-4o", r#","cost":0.01"#);
    let exact = priced_usage(&runtime, UPLOAD, reported.as_bytes()).await;
    assert_cost(&exact, "0.01");
}
