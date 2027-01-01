use super::provider::text_stream::pricing::Registered as Prices;
use super::provider::text_stream::{chat::configure, pricing::Route};
use betterlite_streaming::stream_chunk_shaping::records::Usage as TextUsage;
use chrono::Utc;
use rust_decimal::Decimal as TextCost;

const INSTRUCT_COST: &str = "0.0000225";
const DAVINCI_COST: &str = "0.000024";
const DAVINCI_BASE: &str = r#","base_model":"davinci-002""#;
const INSTRUCT_BASE: &str = r#","base_model":"gpt-3.5-turbo-instruct""#;
const WIRE_INSTRUCT: &str = "gpt-3.5-turbo-instruct";
const TEXT_REASONING: &str = r#","completion_tokens_details":{"reasoning_tokens":4}"#;
const TEXT_INPUT_RATE: &str = r#","input_cost_per_token":0.1"#;
const TEXT_PAIR: &str = r#","input_cost_per_token":0.1,"output_cost_per_token":0.1"#;
const DROP_TEXT_EXTRAS: &str =
    r#","extra_body":{"extension":"discard"},"additional_drop_params":["extra_body"]"#;
const TEXT_FLAT: &str = r#","input_cost_per_token":0.001,"output_cost_per_token":0.002,"output_cost_per_reasoning_token":0.005"#;
const ZERO_RATES: &str = r#","input_cost_per_token":0,"output_cost_per_token":0"#;
const CACHE_RATE: &str = r#","cache_read_input_token_cost":0.1"#;
const OFF_PEAK: &str =
    r#","off_peak_pricing":{"hours_utc":"00:00-00:00","input_cost_per_token":0.001}"#;
const META_RATE: &str = r#","litellm_metadata":{"model_info":{"input_cost_per_token":0.1}}"#;
const META_BASE: &str =
    r#","litellm_metadata":{"model_info":{"base_model":"gpt-3.5-turbo-instruct"}}"#;
const TEXT_SPLIT: &str = r#","completion_tokens_details":{"text_tokens":1,"reasoning_tokens":4}"#;
const FT_MINI: &str = r#","base_model":"openai/ft:gpt-4o-mini-2024-07-18:org:foo:bar""#;
const JSON_OBJECT: &str = r#""response_format":{"type":"json_object"}"#;
const AUDIO: &str = r#""audio":{"voice":"alloy","format":"wav"},"modalities":["audio"]"#;
const TOOLS: &str =
    r#""tools":[{"type":"function","function":{"name":"lookup"}}],"tool_choice":"auto""#;
const TEXT_TIERS: &str = r#","tiered_pricing":[{"range":[3,10],"input_cost_per_token":0.01,"output_cost_per_token":0.02},{"range":[0,3],"input_cost_per_token":0.001,"output_cost_per_token":0.002,"output_cost_per_reasoning_token":0.005}]"#;

async fn text_cost(
    params: &str,
    info: &str,
    caller: &str,
    wire_model: &str,
    details: &str,
) -> Option<TextCost> {
    Python::initialize();
    let usage = TEXT_USAGE.replace(
        r#""total_tokens":12"#,
        &format!(r#""total_tokens":12{details}"#),
    );
    let body = text_stream_body(&usage, true).replace(WIRE_INSTRUCT, wire_model);
    let server = complete_sse(&body);
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{TEXT_MODEL}","api_base":"http://{}/v1","api_key":"sk-test","tpm":100{params}}},"model_info":{{"id":"first"{info}}}}}]}}"#,
        server.address
    );
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{SHOW_USAGE}{caller}}}"#);
    let (_, answer) = run_async_text(assemble_endpoints(&settings), &args).await;
    let fields = answer.unwrap();
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/completions "));
    assert_text_options(&arguments(&sent.body));
    assert_text_reply(&fields, TextReply::Chunks(Some(12)), 12);
    let chunks = text_chunks(&fields);
    let report = chunks.last().unwrap().usage.as_ref().unwrap();
    report.cost.as_ref().map(|value| {
        let StreamValue::Number(number) = value else {
            panic!("expected numeric cost")
        };
        number.to_string().parse().unwrap()
    })
}

const PRICING_KEYS: &str = "input_cost_per_token output_cost_per_token output_cost_per_reasoning_token tiered_pricing base_model extension extra_body _router_text_pricing";

fn assert_text_options(request: &RequestMap) {
    for key in PRICING_KEYS.split_whitespace() {
        assert!(!request.contains_key(key), "{key}");
    }
}

#[tokio::test]
async fn endpoint_text_stream_drop_body() {
    let cost = text_cost(TEXT_PAIR, "", DROP_TEXT_EXTRAS, WIRE_INSTRUCT, "").await;
    assert_eq!(cost, Some("1.2".parse().unwrap()));
}

#[rstest]
#[case::missing(TEXT_INPUT_RATE)]
#[case::override_default(TEXT_PAIR)]
#[tokio::test]
async fn endpoint_text_stream_rates(#[case] params: &str) {
    let caller = r#","output_cost_per_token":0.2"#;
    let cost = text_cost(params, "", caller, WIRE_INSTRUCT, "").await;
    assert_eq!(cost, Some("2.1".parse().unwrap()));
}

#[rstest]
#[case::custom(TEXT_INPUT_RATE, INSTRUCT_COST)]
#[case::metadata(META_RATE, INSTRUCT_COST)]
#[case::ordinary("", DAVINCI_COST)]
#[tokio::test]
async fn endpoint_text_stream_single(#[case] caller: &str, #[case] expected: &str) {
    let cost = text_cost("", DAVINCI_BASE, caller, WIRE_INSTRUCT, "").await;
    assert_eq!(cost, Some(expected.parse().unwrap()));
}

#[rstest]
#[case::inherited("", DAVINCI_COST)]
#[case::overridden(META_BASE, INSTRUCT_COST)]
#[tokio::test]
async fn endpoint_text_stream_defaults(#[case] caller: &str, #[case] expected: &str) {
    let defaults = r#","litellm_metadata":{"model_info":{"base_model":"davinci-002"}}"#;
    let cost = text_cost(defaults, "", caller, WIRE_INSTRUCT, "").await;
    assert_eq!(cost, Some(expected.parse().unwrap()));
}

#[rstest]
#[case::nested("", "", DAVINCI_COST)]
#[case::deployment(INSTRUCT_BASE, "", INSTRUCT_COST)]
#[case::top_level(INSTRUCT_BASE, DAVINCI_BASE, DAVINCI_COST)]
#[tokio::test]
async fn endpoint_text_stream_metadata(
    #[case] info: &str,
    #[case] base: &str,
    #[case] expected: &str,
) {
    let caller =
        format!(r#","litellm_metadata":{{"model_info":{{"base_model":"davinci-002"}}}}{base}"#);
    let cost = text_cost("", info, &caller, WIRE_INSTRUCT, "").await;
    assert_eq!(cost, Some(expected.parse().unwrap()));
}

#[tokio::test]
async fn endpoint_text_stream_provider() {
    let cost = text_cost("", "", "", "davinci-002", "").await;
    assert_eq!(cost, Some(DAVINCI_COST.parse().unwrap()));
}

#[rstest]
#[case::unmapped(r#","base_model":"unpriced""#, INSTRUCT_COST)]
#[case::prefer_base(INSTRUCT_BASE, INSTRUCT_COST)]
#[case::chat_base(r#","base_model":"gpt-4o""#, INSTRUCT_COST)]
#[tokio::test]
async fn endpoint_text_stream_base_price(#[case] base: &str, #[case] expected: &str) {
    let cost = text_cost("", "", base, "davinci-002", "").await;
    assert_eq!(cost, Some(expected.parse().unwrap()));
}

#[rstest]
#[case::tiers(TEXT_TIERS, "0.033")]
#[case::flat(TEXT_FLAT, "0.033")]
#[case::above_first(r#","tiered_pricing":[{"range":[0,2],"input_cost_per_token":0.1,"output_cost_per_token":0.2},{"range":[2,10],"input_cost_per_token":0.001,"output_cost_per_token":0.002}]"#, "0.021")]
#[case::in_gap(r#","tiered_pricing":[{"range":[6,10],"input_cost_per_token":0.001,"output_cost_per_token":0.002},{"range":[0,2],"input_cost_per_token":0.1,"output_cost_per_token":0.2}]"#, "0.021")]
#[case::no_reasoning(r#","tiered_pricing":[{"range":[0,3],"input_cost_per_token":0.001,"output_cost_per_token":0.002}]"#, "0.021")]
#[case::zero_reasoning(r#","tiered_pricing":[{"range":[0,3],"input_cost_per_token":0.001,"output_cost_per_token":0.002,"output_cost_per_reasoning_token":0}]"#, "0.013")]
#[tokio::test]
async fn endpoint_text_stream_pricing(#[case] params: &str, #[case] expected: &str) {
    let cost = text_cost(params, DAVINCI_BASE, "", "davinci-002", TEXT_REASONING).await;
    assert_eq!(cost, Some(expected.parse().unwrap()));
}

#[tokio::test]
async fn endpoint_text_stream_fireworks() {
    let deployment = r#","model":"fireworks_ai/accounts/fireworks/models/llama-v3p1-8b-instruct""#;
    let wire = "accounts/fireworks/models/llama-v3p1-8b-instruct";
    let cost = text_cost(deployment, "", "", wire, "").await;
    assert_eq!(cost, Some("0.0000012".parse().unwrap()));
}

#[rstest]
#[case::explicit_text("", TEXT_FLAT, TEXT_SPLIT, WIRE_INSTRUCT, Some("0.025"))]
#[case::cache(
    r#","cache_read_input_token_cost":0.01"#,
    TEXT_PAIR,
    r#","prompt_tokens_details":{"cached_tokens":2}"#,
    WIRE_INSTRUCT,
    Some("1.02")
)]
#[case::override_info(TEXT_FLAT, TEXT_PAIR, "", WIRE_INSTRUCT, Some("0.021"))]
#[case::reported_zero(TEXT_PAIR, "", r#","cost":0"#, WIRE_INSTRUCT, Some("0"))]
#[case::computed_zero(ZERO_RATES, "", "", WIRE_INSTRUCT, None)]
#[case::cache_only(CACHE_RATE, "", "", "davinci-002", Some(INSTRUCT_COST))]
#[case::reported_model("", "", "", "davinci-002", Some(DAVINCI_COST))]
#[case::schedule_only("", OFF_PEAK, "", WIRE_INSTRUCT, Some(INSTRUCT_COST))]
#[tokio::test]
async fn endpoint_text_stream_custom(
    #[case] params: &str,
    #[case] info: &str,
    #[case] details: &str,
    #[case] wire: &str,
    #[case] expected: Option<&str>,
) {
    let cost = text_cost(params, info, "", wire, details).await;
    assert_eq!(cost, expected.map(|value| value.parse().unwrap()));
}

#[rstest]
#[case::hidden("")]
#[case::public(SHOW_USAGE)]
#[case::disabled(HIDE_USAGE)]
#[tokio::test]
async fn endpoint_text_stream_final(#[case] options: &str) {
    Python::initialize();
    let details = format!(r#""total_tokens":12,"cost":0.25{TEXT_REASONING}"#);
    let usage = TEXT_USAGE.replace(r#""total_tokens":12"#, &details);
    let server = complete_sse(&text_stream_body(&usage, true));
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", server.address));
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{options}}}"#);
    let (router, answer) = run_async_text(assembly, &args).await;
    let fields = answer.unwrap();
    server.finish().unwrap();
    let public = options == SHOW_USAGE;
    assert_text_reply(&fields, TextReply::Chunks(public.then_some(12)), 12);
    assert_eq!(
        object_field(fields.get("_hidden_params").unwrap(), "usage"),
        None
    );
    let chunks = text_chunks(&fields);
    let finish = text_finish(&chunks);
    let hidden = finish.hidden_params.get("usage");
    assert_eq!(hidden.is_some(), options.is_empty());
    let last = chunks.last().unwrap();
    assert_ne!(last == finish, public);
    let update = fields.get("finish_usage").and_then(as_text);
    if options.is_empty() {
        assert_final_usage(&serde_json::from_str(update.unwrap()).unwrap());
    } else {
        assert_eq!(update, None);
        if public {
            assert_final_usage(last.usage.as_ref().unwrap());
        }
    }
    assert_endpoint_attempt(&router, TEXT_MODEL, false, AttemptLeg::Async).await;
    assert_eq!(
        router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm),
        Some(12)
    );
}

fn collect_text_frame(text: String, chunks: &mut Vec<Json>, finish: &mut Option<String>) {
    assert!(finish.is_none(), "late usage must be the last frame");
    if let Some(usage) = arguments(&text).get("_router_text_finish_usage") {
        *finish = Some(serde_json::to_string(usage).unwrap());
    } else {
        chunks.push(Json::Text(text));
    }
}

fn text_finish(chunks: &[StreamChunk]) -> &StreamChunk {
    let mut finishes = chunks.iter().filter(|chunk| {
        chunk
            .choices
            .iter()
            .any(|choice| choice.finish_reason.is_some())
    });
    let finish = finishes.next().unwrap();
    assert_eq!(finishes.next(), None);
    finish
}

fn assert_final_usage(usage: &TextUsage) {
    let tokens = (
        usage.prompt_tokens,
        usage.completion_tokens,
        usage.total_tokens,
    );
    assert_eq!(tokens, (3, 9, 12));
    let details = usage.completion_tokens_details.as_ref().unwrap();
    assert_eq!(
        details
            .extra
            .get("reasoning_tokens")
            .and_then(StreamValue::as_i64),
        Some(4)
    );
    assert_eq!(usage.cost, Some(serde_json::from_str("0.25").unwrap()));
}

async fn begin_text_reply(listener: &AsyncListener, prefix: &str, size: usize) -> AsyncSocket {
    let (mut socket, _) = listener.accept().await.unwrap();
    assert_ne!(socket.read(&mut [0_u8; 4096]).await.unwrap(), 0);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {size}\r\n\r\n{prefix}",
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket
}

#[test]
fn endpoint_text_stream_late_finish() {
    use futures_util::future::join;
    Python::initialize();
    let operation = async {
        let listener = AsyncListener::bind("127.0.0.1:0").await.unwrap();
        let (router, native) = routed_text_native(listener.local_addr().unwrap());
        let stream = open_routed_text(&native).await?;
        let body = text_stream_body(TEXT_USAGE, true);
        let (prefix, tail) = body.split_at(body.find(TEXT_USAGE).unwrap());
        let start = begin_text_reply(&listener, prefix, body.len());
        let open = join(start, read_text_chunk(&stream));
        let (mut socket, delta) = timeout(Duration::from_secs(10), open).await.unwrap();
        drop(delta?);
        drop(read_text_chunk(&stream).await?);
        let stop = read_text_chunk(&stream).await?;
        let raw = Python::attach(|py| stop.extract::<String>(py))?;
        let chunk: StreamChunk = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            chunk.choices.first().unwrap().finish_reason.as_deref(),
            Some("stop")
        );
        assert!(chunk.hidden_params.contains_key("usage"));
        assert_eq!(router.caches.counters.successes_for_minute("first"), 0);
        socket.write_all(tail.as_bytes()).await.unwrap();
        let update = read_text_chunk(&stream).await?;
        let json = Python::attach(|py| update.extract::<String>(py))?;
        let mut finish = None;
        collect_text_frame(json, &mut Vec::new(), &mut finish);
        let usage: TextUsage = serde_json::from_str(&finish.unwrap()).unwrap();
        assert_eq!(usage.total_tokens, 12);
        let end = read_text_chunk(&stream).await?;
        assert!(Python::attach(|py| end.is_none(py)));
        assert_eq!(router.caches.counters.successes_for_minute("first"), 1);
        Ok(())
    };
    Python::attach(|py| run(py, operation)).unwrap();
}

#[rstest]
#[case::inherited("", TextReply::Chunks(Some(12)))]
#[case::disabled(HIDE_USAGE, TextReply::Chunks(None))]
#[case::complete(r#","complete_response":true"#, TextReply::Complete)]
#[case::filtered(
    r#","additional_drop_params":["stream_options"]"#,
    TextReply::Chunks(Some(12))
)]
#[case::filtered_off(
    r#","additional_drop_params":["stream_options"],"stream_options":{"include_usage":false}"#,
    TextReply::Chunks(None)
)]
#[tokio::test]
async fn endpoint_text_stream_chat(#[case] options: &str, #[case] output: TextReply) {
    Python::initialize();
    let server = complete_sse(&RELAY_STREAM.replace("stop", "length"));
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{CHAT_MODEL}","api_base":"http://{}/v1","api_key":"sk-test","tpm":100,"stream":true,"temperature":1,"max_tokens":24{SHOW_USAGE}}},"model_info":{{"id":"first"}}}}]}}"#,
        server.address
    );
    let args = format!(r#"{{"model":"g","prompt":"cat","temperature":0{options}}}"#);
    let (router, answer) = run_async_text(assemble_endpoints(&settings), &args).await;
    let fields = answer.unwrap();
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/chat/completions "));
    let expected = assert_chat_fields(&sent.body, options);
    assert_text_reply(&fields, output, 12);
    if options.contains("additional_drop_params") {
        assert_eq!(fields.get("finish_usage"), Some(&Json::Null));
    }
    if matches!(output, TextReply::Chunks(_)) {
        let hidden = fields.get("_hidden_params").unwrap();
        assert_eq!(
            object_field(hidden, "_router_text_stream_options"),
            Some(&expected)
        );
    } else {
        let Some(Json::List(choices)) = fields.get("choices") else {
            panic!("expected assembled choices")
        };
        let reason = object_field(choices.first().unwrap(), "finish_reason");
        assert_eq!(reason.and_then(as_text), Some("length"));
    }
    assert_eq!(
        router.caches.counters.read(&endpoint_keys(CHAT_MODEL).tpm),
        Some(12)
    );
}

fn assert_chat_fields(body: &str, options: &str) -> Json {
    let request = arguments(body);
    let mut want = arguments(
        r#"{"model":"gpt-4o","messages":[{"role":"user","content":"cat"}],"stream":true,"temperature":0,"max_tokens":24}"#,
    );
    let include_usage = !options.contains("false");
    let expected = Json::Object(RequestMap::from([(
        "include_usage".to_owned(),
        Json::Bool(include_usage),
    )]));
    if !options.contains("additional_drop_params") {
        want.insert("stream_options".to_owned(), expected.clone());
    }
    assert_eq!(request, want);
    expected
}

#[rstest]
#[case::wall_clock(r#","cost_per_second":1000000"#)]
#[case::output_time(r#","output_cost_per_second":1000000"#)]
#[tokio::test]
async fn endpoint_text_stream_time(#[case] caller: &str) {
    let cost = text_cost("", DAVINCI_BASE, caller, WIRE_INSTRUCT, "")
        .await
        .unwrap();
    assert!(cost >= TextCost::ONE);
}

#[tokio::test]
async fn endpoint_text_stream_extra_body() {
    Python::initialize();
    let upstream = complete_sse(&text_stream_body(TEXT_USAGE, false));
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", upstream.address));
    let args = r#"{"model":"g","prompt":"cat","stream":true,"extra_body":{"extension":"kept"}}"#;
    let (_, answer) = run_async_text(assembly, args).await;
    assert_text_reply(&answer.unwrap(), TextReply::Chunks(None), 12);
    let sent = arguments(&upstream.finish().unwrap().body);
    assert_eq!(sent.get("extension").and_then(as_text), Some("kept"));
    assert!(!sent.contains_key("_router_text_pricing"));
}

#[rstest]
#[case::drop_body(TEXT_PAIR, DROP_TEXT_EXTRAS, "", "", "1.2")]
#[case::tier(TEXT_TIERS, "", "", TEXT_REASONING, "0.033")]
#[case::priority("", "", PRIORITY, "", "0.00016575")]
#[case::standard("", PRIORITY, r#","service_tier":"standard""#, "", "0.0000975")]
#[case::dropped_priority(PRIORITY, DROP_TIER, "", "", "0.0000975")]
#[case::requested_priority("", PRIORITY, "", "", "0.00016575")]
#[case::text_base("", DAVINCI_BASE, "", "", "0.0000975")]
#[case::azure_base("", r#","base_model":"azure/gpt-4o-mini""#, "", "", "0.0000975")]
#[case::qualified_base("", CUSTOM_MINI, "", "", "0.00000585")]
#[case::mixed("", r#","base_model":"openai/GPT-4O-MINI""#, "", "", "0.00000585")]
#[case::fine_tune("", FT_MINI, "", "", "0.0000117")]
#[tokio::test]
async fn endpoint_text_stream_chat_cost(
    #[case] params: &str,
    #[case] caller: &str,
    #[case] tier: &str,
    #[case] details: &str,
    #[case] expected: &str,
) {
    Python::initialize();
    let body = RELAY_STREAM
        .replacen(r#""created":7"#, &format!(r#""created":7{tier}"#), 1)
        .replace(
            r#""choices":[]"#,
            r#""choices":[],"service_tier":"default""#,
        )
        .replace(
            r#""total_tokens":12"#,
            &format!(r#""total_tokens":12{details}"#),
        );
    let server = complete_sse(&body);
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{CHAT_MODEL}","api_base":"http://{}/v1","api_key":"sk-test"{params}}},"model_info":{{"id":"first"}}}}]}}"#,
        server.address
    );
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{SHOW_USAGE}{caller}}}"#);
    let (_, answer) = run_async_text(assemble_endpoints(&settings), &args).await;
    let fields = answer.unwrap();
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/chat/completions "));
    let request = arguments(&sent.body);
    assert_eq!(
        request.get("service_tier"),
        arguments(&args).get("service_tier")
    );
    assert!(!request.contains_key("extension"));
    assert!(!request.contains_key("extra_body"));
    assert!(!request.contains_key("_router_text_pricing"));
    let chunks = text_chunks(&fields);
    assert_stream_charge(chunks.last().unwrap(), tier, expected);
}

fn assert_stream_charge(report: &StreamChunk, tier: &str, expected: &str) {
    if !tier.is_empty() {
        let expected_tier = arguments(&format!(r#"{{"model":"gpt-4o"{tier}}}"#));
        let received = report
            .extra
            .get("service_tier")
            .and_then(StreamValue::as_str);
        assert_eq!(
            received,
            expected_tier.get("service_tier").and_then(as_text)
        );
    }
    let usage = report.usage.as_ref().unwrap();
    let Some(StreamValue::Number(number)) = &usage.cost else {
        panic!("missing price")
    };
    let charged: TextCost = number.to_string().parse().unwrap();
    assert_eq!(charged, expected.parse().unwrap());
}

const PRIORITY: &str = r#","service_tier":"priority""#;
const DROP_TIER: &str = r#","additional_drop_params":["service_tier"]"#;
const CUSTOM_MINI: &str = r#","base_model":"custom_openai/gpt-4o-mini""#;
const QUALIFIED_RATES: &str = r#","input_cost_per_token":0.1,"output_cost_per_token":0.2"#;
const EAST: &str = r#""id":"openai/east""#;
const AZURE: &str = r#""id":"azure/gpt-4o-mini""#;
const WEST: &str = r#",{"model_name":"e","litellm_params":{"model":"openai/gpt-4o","api_key":"sk-test","input_cost_per_token":0.1,"output_cost_per_token":0.2},"model_info":{"id":"west"}}"#;
const WEST_PEAK: &str = r#",{"model_name":"e","litellm_params":{"model":"openai/gpt-4o","api_key":"sk-test","input_cost_per_token":0.1,"output_cost_per_token":0.2},"model_info":{"id":"west","off_peak_pricing":{"hours_utc":"00:00-00:00","input_cost_per_token":0.001}}}"#;
const DISCOUNT: &str = r#","cost_discount_config":{"openai":0.1}"#;
const ADJUSTED: &str = r#","cost_discount_config":{"openai":0.1},"cost_margin_config":{"openai":{"fixed_amount":0.05}}"#;
const TIER_ZERO: &str = r#","tiered_pricing":[{"range":[0,3],"input_cost_per_token":0.001,"output_cost_per_token":0.002}]"#;
const TIER_INPUT: &str = r#","tiered_pricing":[{"range":[0,3],"input_cost_per_token":0.001}]"#;
const RELAY_TOKENS: &str = r#""prompt_tokens":3,"completion_tokens":9,"total_tokens":12"#;

#[rstest]
#[case::explicit((QUALIFIED_RATES, EAST, ""), "", "gpt-4o", "", Some("2.1"))]
#[case::discount((QUALIFIED_RATES, EAST, ""), "", "gpt-4o", DISCOUNT, Some("1.89"))]
#[case::margin((QUALIFIED_RATES, EAST, ""), "", "gpt-4o", ADJUSTED, Some("1.94"))]
#[case::info_rates(("", r#""id":"openai/east","input_cost_per_token":0.1,"output_cost_per_token":0.2"#, ""), "", "gpt-4o", "", Some("2.1"))]
#[case::azure_params((QUALIFIED_RATES, AZURE, ""), "", "gpt-4o", "", Some("2.1"))]
#[case::azure_info(("", r#""id":"azure/gpt-4o-mini","input_cost_per_token":0.1,"output_cost_per_token":0.2"#, ""), "", "gpt-4o", "", Some("0.0000975"))]
#[case::azure_input((TEXT_INPUT_RATE, r#""id":"azure/gpt-4o-mini","output_cost_per_token":0.2"#, ""), "", "gpt-4o", "", Some("0.0000975"))]
#[case::registered_base((r#","base_model":"west""#, EAST, ""), WEST, "gpt-4o", "", Some("2.1"))]
#[case::base_schedule((r#","base_model":"west""#, EAST, ""), WEST_PEAK, "gpt-4o", "", Some("1.803"))]
#[case::reported_id(("", EAST, ""), WEST, "west", "", Some("2.1"))]
#[case::openai_mini((QUALIFIED_RATES, r#""id":"openai/gpt-4o-mini""#, ""), "", "gpt-4o", "", Some("0.0000975"))]
#[case::azure_info_key(("", r#""id":"azure/gpt-4o-mini","input_cost_per_token":0.1,"output_cost_per_token":0.2"#, r#","api_key":"sk-caller""#), "", "gpt-4o", "", Some("2.1"))]
#[case::azure_params_key((QUALIFIED_RATES, AZURE, r#","api_key":"sk-caller""#), "", "gpt-4o", "", Some("2.1"))]
#[case::input_only_key(("", r#""id":"east","input_cost_per_token":0.1,"output_cost_per_token":0.2"#, r#","api_key":"sk-caller","input_cost_per_token":0.3"#), "", "gpt-4o", "", Some("2.1"))]
#[case::azure_constraint_key(("", r#""id":"east","litellm_provider":"azure","input_cost_per_token":0.1,"output_cost_per_token":0.2"#, r#","api_key":"sk-caller""#), "", "gpt-4o", "", None)]
#[case::lone_rate_key((TEXT_INPUT_RATE, r#""id":"east","output_cost_per_token":0.2"#, r#","api_key":"sk-caller""#), "", "gpt-4o", "", Some("2.1"))]
#[case::caller_rates_key(("", r#""id":"east","input_cost_per_token":0.1,"output_cost_per_token":0.2"#, r#","api_key":"sk-caller","input_cost_per_token":0.3,"output_cost_per_token":0.4"#), "", "gpt-4o", "", Some("4.5"))]
#[case::caller_seconds_key(("", r#""id":"east","input_cost_per_token":0.1,"output_cost_per_token":0.2"#, r#","api_key":"sk-caller","input_cost_per_token":0.3,"cost_per_second":0.5"#), "", "gpt-4o", "", Some("2.7"))]
#[tokio::test]
async fn endpoint_text_stream_qualified(
    #[case] deployment: (&str, &str, &str),
    #[case] extra: &str,
    #[case] reported: &str,
    #[case] costs: &str,
    #[case] expected: Option<&str>,
) {
    qualified_stream(deployment, extra, (3, reported), costs, expected).await;
}

// An unresolved backend and a per-second price both keep catalog token rates out.
#[rstest]
#[case::instruct("east", false)]
#[case::per_second("south", false)]
#[case::schedule_only("north", true)]
fn endpoint_text_stream_registered_schedules(#[case] id: &str, #[case] inherited: bool) {
    let settings = format!(
        r#"{{"model_list":[
        {{"model_name":"a","litellm_params":{{"model":"{TEXT_MODEL}","api_key":"sk-test"}},"model_info":{{"id":"east"{OFF_PEAK}}}}},
        {{"model_name":"b","litellm_params":{{"model":"{CHAT_MODEL}","api_key":"sk-test","cost_per_second":0.2}},"model_info":{{"id":"south"{OFF_PEAK}}}}},
        {{"model_name":"c","litellm_params":{{"model":"{CHAT_MODEL}","api_key":"sk-test"}},"model_info":{{"id":"north"{OFF_PEAK}}}}}]}}"#
    );
    let (assembled, _caches) = assemble_endpoints(&settings);
    let registry = assembled.router.registry.lock().unwrap();
    let entry = registry.model_cost.get(id).unwrap();
    assert!(object_field(entry, "off_peak_pricing").is_some());
    let rates = ["input_cost_per_token", "output_cost_per_token"];
    let priced = rates.map(|key| matches!(object_field(entry, key), Some(Json::Number(_))));
    assert_eq!(priced, [inherited; 2]);
}

#[rstest]
#[case::zero_prompt(TIER_ZERO, 0, None)]
#[case::catalog_output(TIER_INPUT, 3, Some("0.00309"))]
#[tokio::test]
async fn endpoint_text_stream_tier_zero(
    #[case] rates: &str,
    #[case] prompt: i64,
    #[case] expected: Option<&str>,
) {
    qualified_stream((rates, EAST, ""), "", (prompt, "gpt-4o"), "", expected).await;
}

async fn qualified_stream(
    (rates, info, caller): (&str, &str, &str),
    extra: &str,
    (prompt, reported): (i64, &str),
    costs: &str,
    expected: Option<&str>,
) {
    Python::initialize();
    let total = prompt.checked_add(9).unwrap();
    let wire = format!(r#""prompt_tokens":{prompt},"completion_tokens":9,"total_tokens":{total}"#);
    let body = RELAY_STREAM
        .replace(r#""model":"gpt-4o""#, &format!(r#""model":"{reported}""#))
        .replace(RELAY_TOKENS, &wire);
    let server = complete_sse(&body);
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{CHAT_MODEL}","api_base":"http://{}/v1","api_key":"sk-test"{rates}}},"model_info":{{{info}}}}}{extra}]{costs}}}"#,
        server.address
    );
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{SHOW_USAGE}{caller}}}"#);
    let (_, answer) = run_async_text(assemble_endpoints(&settings), &args).await;
    let report = text_chunks(&answer.unwrap()).pop().unwrap();
    let usage = report.usage.as_ref().unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (prompt, 9));
    match expected {
        Some(amount) => assert_stream_charge(&report, "", amount),
        None => assert_eq!(usage.cost, None),
    }
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/chat/completions "));
    assert_text_options(&arguments(&sent.body));
}

#[rstest]
#[case::strict(
    false,
    true,
    r#"[{"role":"system","content":"be nice"},{"role":"user","content":"cat"}]"#
)]
#[case::drop(true, false, r#"[{"role":"user","content":"be nice cat"}]"#)]
#[tokio::test]
async fn endpoint_text_stream_chat_params(
    #[case] drop_params: bool,
    #[case] supports: bool,
    #[case] messages: &str,
) {
    Python::initialize();
    let server = complete_sse(RELAY_STREAM);
    let assembly = endpoint_assembly(CHAT_MODEL, &format!("http://{}/v1", server.address));
    let args = format!(
        r#"{{"model":"g","prompt":"cat","stream":true,"max_completion_tokens":22,"service_tier":"priority","drop_params":{drop_params},"extra_body":{{"extension":"test"}},"litellm_system_prompt":"be nice","supports_system_message":{supports},"prompt_cache_retention":"24h","stream_options":{{"include_usage":true,"include_obfuscation":false}}}}"#
    );
    let (_, answer) = run_async_text(assembly, &args).await;
    answer.unwrap();
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/chat/completions "));
    let request = arguments(&sent.body);
    let expected = arguments(&format!(
        r#"{{"model":"gpt-4o","stream":true,"messages":{messages},"max_completion_tokens":22,"service_tier":"priority","extension":"test","prompt_cache_retention":"24h","stream_options":{{"include_usage":true,"include_obfuscation":false}}}}"#
    ));
    assert_eq!(request, expected);
}

#[rstest]
#[case::server(
    r#"{"error":{"message":"provider failed","type":"api_error","code":"server_error"}}"#,
    "provider failed"
)]
#[case::numeric(
    r#"{"error":{"message":"provider failed","code":400}}"#,
    "provider failed"
)]
#[case::finish(r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":7,"model":"gpt-4o","choices":[{"index":0,"delta":{},"finish_reason":"error"}]}"#, "finish_reason: error")]
#[case::rate(
    r#"{"error":{"message":"Rate limit reached","param":"max_tokens","code":"over_quota"}}"#,
    "Rate limit reached"
)]
#[tokio::test]
async fn endpoint_text_stream_chat_error(#[case] frame: &str, #[case] message: &str) {
    Python::initialize();
    let (head, _) = RELAY_STREAM.split_once("\n\n").unwrap();
    let delta = head.replace(r#""stop""#, "null");
    let server = complete_sse(&format!("{delta}\n\ndata: {frame}\n\ndata: [DONE]\n\n"));
    let assembly = endpoint_assembly(CHAT_MODEL, &format!("http://{}/v1", server.address));
    let args = r#"{"model":"g","prompt":"cat","stream":true,"max_retries":0}"#;
    let (router, answer) = run_async_text(assembly, args).await;
    let payload = text_error_payload(&answer.unwrap_err(), message);
    let status = if message == "Rate limit reached" {
        429
    } else {
        500
    };
    assert_text_error(&payload, "MidStreamFallbackError", status, "");
    server.finish().unwrap();
    assert_eq!(router.caches.counters.failures_for_minute("first"), 1);
    assert_eq!(router.caches.counters.successes_for_minute("first"), 0);
    assert_eq!(
        router.caches.counters.read(&endpoint_keys(CHAT_MODEL).tpm),
        None
    );
}

#[rstest]
#[case::dropped(r#","stream":true,"additional_drop_params":["stream"]"#)]
#[case::disabled(r#","stream":false"#)]
#[tokio::test]
async fn endpoint_text_stream_dropped(#[case] options: &str) {
    Python::initialize();
    let upstream = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", upstream.address));
    let args = format!(r#"{{"model":"g","prompt":"cat"{options}}}"#);
    let (_, answer) = run_async_text(assembly, &args).await;
    assert!(answer.unwrap().contains_key("choices"));
    let sent = arguments(&upstream.finish().unwrap().body);
    assert!(!sent.contains_key("_router_text_pricing"));
    assert_ne!(sent.get("stream"), Some(&Json::Bool(true)));
}

#[rstest]
#[case::ordinary(r#"{"stream":true}"#, None)]
#[case::disabled(r#"{"_routed_async_text":true,"stream":false}"#, None)]
#[case::dropped(
    r#"{"_routed_async_text":true,"stream":true,"additional_drop_params":["stream"]}"#,
    None
)]
#[case::other_provider(
    r#"{"_routed_async_text":true,"stream":true,"custom_llm_provider":"azure"}"#,
    Some(false)
)]
#[case::openai(
    r#"{"_routed_async_text":true,"stream":true,"custom_llm_provider":"openai"}"#,
    Some(true)
)]
#[test]
fn endpoint_text_stream_plan(#[case] args: &str, #[case] expected: Option<bool>) {
    let (session, mut request) = text_plan(args);
    let plan = Route::take(&mut request, &session, &Prices::default(), Utc::now).unwrap();
    assert!(!request.contains_key("_router_text_pricing"));
    assert_eq!(plan.map(|pricing| pricing.chat.is_some()), expected);
}

#[rstest]
#[case::base(r#""base_model":42"#, "base_model")]
#[case::metadata(r#""litellm_metadata":"wrong""#, "litellm_metadata")]
#[test]
fn endpoint_text_stream_bad_price(#[case] value: &str, #[case] field: &str) {
    use betterlite_error::error::class_message;
    let args = format!(r#"{{"_routed_async_text":true,"stream":true,{value}}}"#);
    let (session, mut request) = text_plan(&args);
    let Err(error) = Route::take(&mut request, &session, &Prices::default(), Utc::now) else {
        panic!("invalid pricing field was accepted")
    };
    let problem = error.class();
    assert_eq!(problem.metadata().status_code, 400);
    assert!(class_message(&problem).contains(field));
}

fn text_plan(args: &str) -> (TextSession, RequestMap) {
    use betterlite_sdk::router_completion::types::Deployment;
    let (assembled, _) = endpoint_assembly(CHAT_MODEL, "http://localhost/v1");
    let deployment = Deployment {
        model_name: "g".to_owned(),
        litellm_params: arguments(r#"{"model":"openai/gpt-4o"}"#),
        model_info: arguments(r#"{"id":"first"}"#),
    };
    let mut request = arguments(args);
    let clients = &assembled.completion.parts.clients;
    clients.update(&deployment, &mut request).unwrap();
    assert!(!request.contains_key("_routed_async_text"));
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let mut args_map = deployment.litellm_params;
    args_map.extend(request);
    (session, args_map)
}

const SECRET_ERROR: &str = r#"{"type":"invalid_request_error","code":400,"session":{"session_token":"opaque-77","api_key":"zq47"}}"#;
const SERVER_ERROR: &str =
    r#"{"message":"The server had an error processing your request.","code":"server_error"}"#;
#[rstest]
#[case::before("", SECRET_ERROR)]
#[case::after("hi", SERVER_ERROR)]
#[test]
fn endpoint_text_stream_first_error(#[case] partial: &str, #[case] error: &str) {
    use betterlite_error::error::ErrorClass;
    let (delta, _) = RELAY_STREAM.split_once("\n\n").unwrap();
    let prefix = format!("{}\n\n", delta.replace(r#""stop""#, "null"));
    let body = if partial.is_empty() { "" } else { &prefix };
    let server = complete_sse(&format!("{body}data: {{\"error\":{error}}}\n\n"));
    let args = arguments(&format!(
        r#"{{"model":"gpt-4o","prompt":"cat","api_key":"sk-test","api_base":"http://{}/v1","stream":true,"_router_text_pricing":{{}}}}"#,
        server.address
    ));
    let GenericOutcome::Stream(mut stream) = dispatch("atext_completion", args).unwrap() else {
        panic!("expected a live chat stream")
    };
    let runtime = get_runtime();
    if !partial.is_empty() {
        let delivered = runtime.block_on(stream.next_chunk()).unwrap();
        assert!(!delivered.unwrap().is_empty());
    }
    let frame = runtime.block_on(stream.next_chunk()).unwrap().unwrap();
    assert!(frame.starts_with(br#"{"_router_text_failure":{"cause":{"family""#));
    let sent = str::from_utf8(&frame).unwrap();
    let connection = sent.contains(r#""family":"api_connection""#);
    assert_eq!(connection, partial.is_empty(), "{sent}");
    let failure = runtime.block_on(stream.next_chunk()).unwrap_err();
    let shown = format!("{failure:?}{sent}");
    assert!(!shown.contains("opaque-77"), "{shown}");
    assert!(!shown.contains("zq47"), "{shown}");
    assert_eq!(failure.class().metadata().status_code, 500);
    let ErrorClass::MidStreamFallback(details) = failure.class() else {
        panic!("expected a stream failure")
    };
    assert_eq!(details.is_pre_first_chunk, partial.is_empty());
    assert_eq!(details.generated_content, partial);
    server.finish().unwrap();
}

#[rstest]
#[case::default_count("gpt-5-search-api", r#""n":1"#, "")]
#[case::drop_count("gpt-5-search-api", r#""n":2,"drop_params":true"#, "")]
#[case::standard_count("gpt-4o", r#""n":1"#, r#""n":1"#)]
#[case::hint(
    "gpt-4",
    r#""base_model":"gpt-4o","response_format":{"type":"json_object"}"#,
    ""
)]
#[case::hint_override(
    "gpt-4",
    r#""base_model":"gpt-4o","response_format":{"type":"json_object"},"allowed_openai_params":["response_format"]"#,
    r#""response_format":{"type":"json_object"}"#
)]
#[case::drop_temperature("o3-mini", r#""temperature":0,"drop_params":true"#, "")]
#[case::unit_temperature("o3-mini", r#""temperature":1"#, r#""temperature":1"#)]
#[case::drop_effort("gpt-5", r#""reasoning_effort":"xhigh","drop_params":true"#, "")]
#[case::global_effort(
    "gpt-5",
    r#""reasoning_effort":"xhigh","_litellm_drop_params":true"#,
    ""
)]
#[case::normalized(
    "gpt-5.2",
    r#""reasoning_effort":{"effort":"xhigh"}"#,
    r#""reasoning_effort":"xhigh""#
)]
#[case::inactive("gpt-5.2", r#""temperature":0"#, r#""temperature":0"#)]
#[case::schema("o3-mini", JSON_OBJECT, JSON_OBJECT)]
#[case::reasoning(
    "o3-mini",
    r#""max_tokens":22,"reasoning_effort":"high""#,
    r#""max_completion_tokens":22,"reasoning_effort":"high""#
)]
#[case::gpt_reasoning(
    "gpt-5",
    r#""max_tokens":22,"reasoning_effort":"low""#,
    r#""max_completion_tokens":22,"reasoning_effort":"low""#
)]
#[case::both(
    "o3-mini",
    r#""max_tokens":22,"max_completion_tokens":33"#,
    r#""max_completion_tokens":33"#
)]
#[case::audio("gpt-audio", AUDIO, AUDIO)]
#[case::drop(
    "gpt-4",
    r#""response_format":{"type":"json_object"},"drop_params":true"#,
    ""
)]
#[case::global(
    "gpt-4",
    r#""response_format":{"type":"json_object"},"_litellm_drop_params":true"#,
    ""
)]
#[case::allow("gpt-4", r#""response_format":{"type":"json_object"},"allowed_openai_params":["response_format","tools"]"#, r#""response_format":{"type":"json_object"}"#)]
#[case::override_drop("gpt-4", r#""response_format":{"type":"json_object"},"allowed_openai_params":["response_format"],"drop_params":true"#, r#""response_format":{"type":"json_object"}"#)]
#[case::merged_prompt(
    "gpt-4o",
    r#""litellm_system_prompt":"be nice","supports_system_message":false,"drop_params":false"#,
    r#""messages":[{"role":"user","content":"be nice cat"}]"#
)]
#[case::default_system(
    "gpt-4o",
    r#""litellm_system_prompt":"be nice""#,
    r#""messages":[{"role":"system","content":"be nice"},{"role":"user","content":"cat"}]"#
)]
#[case::null_system(
    "gpt-4o",
    r#""litellm_system_prompt":"be nice","supports_system_message":null,"drop_params":true"#,
    r#""messages":[{"role":"system","content":"be nice"},{"role":"user","content":"cat"}]"#
)]
#[case::empty_instruction(
    "gpt-4o",
    r#""litellm_system_prompt":"","supports_system_message":false"#,
    ""
)]
#[case::o_series_system(
    "o3-mini",
    r#""litellm_system_prompt":"be nice""#,
    r#""messages":[{"role":"user","content":"be nice"},{"role":"user","content":"cat"}]"#
)]
#[case::no_tools("gpt-4o", r#""tool_choice":"auto""#, "")]
#[case::with_tools("gpt-4o", TOOLS, TOOLS)]
#[tokio::test]
async fn endpoint_text_stream_policy(
    #[case] model: &str,
    #[case] options: &str,
    #[case] want: &str,
) {
    Python::initialize();
    let server = complete_sse(RELAY_STREAM);
    let target = format!("openai/{model}");
    let assembly = endpoint_assembly(&target, &format!("http://{}/v1", server.address));
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true,{options}}}"#);
    let (_, answer) = run_async_text(assembly, &args).await;
    answer.unwrap();
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/chat/completions "));
    let mut expected = arguments(&format!(
        r#"{{"model":"{model}","messages":[{{"role":"user","content":"cat"}}],"stream":true}}"#
    ));
    expected.extend(arguments(&format!("{{{want}}}")));
    assert_eq!(arguments(&sent.body), expected);
}

#[rstest]
#[case::unsupported("gpt-4", JSON_OBJECT, "response_format")]
#[case::temperature("o3-mini", r#""temperature":0"#, "temperature=0")]
#[case::effort("gpt-5", r#""reasoning_effort":"xhigh""#, "reasoning_effort=xhigh")]
#[case::disabled(
    "gpt-5.2",
    r#""reasoning_effort":"minimal""#,
    "reasoning_effort=minimal"
)]
#[case::count("gpt-5-search-api", r#""n":2"#, "parameter n")]
#[tokio::test]
async fn endpoint_text_stream_unsupported(
    #[case] model: &str,
    #[case] options: &str,
    #[case] message: &str,
) {
    Python::initialize();
    let server = complete_sse(RELAY_STREAM);
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"openai/{model}","api_base":"http://{}/v1","api_key":"sk-test"}},"model_info":{{"id":"first"}}}}]}}"#,
        server.address
    );
    let assembly = assemble_endpoints(&settings);
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true,{options},"max_retries":0}}"#);
    let (_, answer) = run_async_text(assembly, &args).await;
    let error = text_error_payload(&answer.unwrap_err(), message);
    assert_text_error(&error, "UnsupportedParamsError", 400, "");
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::deployment("", true)]
#[case::caller(r#","base_model":"gpt-4""#, false)]
#[tokio::test]
async fn endpoint_text_stream_hint(#[case] caller: &str, #[case] accepts: bool) {
    Python::initialize();
    let server = complete_sse(RELAY_STREAM);
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"openai/gpt-4","api_base":"http://{}/v1","api_key":"sk-test"}},"model_info":{{"id":"first","base_model":"gpt-4o"}}}}]}}"#,
        server.address
    );
    let args = format!(
        r#"{{"model":"g","prompt":"cat","stream":true,"response_format":{{"type":"json_object"}},"max_retries":0{caller}}}"#
    );
    let (_, answer) = run_async_text(assemble_endpoints(&settings), &args).await;
    if accepts {
        answer.unwrap();
        let body = arguments(&server.finish().unwrap().body);
        assert_eq!(body.get("model"), Some(&Json::Text("gpt-4".to_owned())));
        assert!(!body.contains_key("response_format"));
    } else {
        let error = text_error_payload(&answer.unwrap_err(), "response_format");
        assert_text_error(&error, "UnsupportedParamsError", 400, "");
        assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
    }
}

#[rstest]
#[case::deployment("", "org-test")]
#[case::caller(r#","organization":"org-call""#, "org-call")]
#[tokio::test]
async fn endpoint_text_stream_org(#[case] caller: &str, #[case] expected: &str) {
    Python::initialize();
    let server = complete_sse(RELAY_STREAM);
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"g","litellm_params":{{"model":"{CHAT_MODEL}","api_base":"http://{}/v1","api_key":"sk-test","organization":"org-test"}},"model_info":{{"id":"first"}}}}]}}"#,
        server.address
    );
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{caller}}}"#);
    let (_, answer) = run_async_text(assemble_endpoints(&settings), &args).await;
    answer.unwrap();
    let sent = server.finish().unwrap();
    assert!(
        sent.head
            .contains(&format!("openai-organization: {expected}"))
    );
    assert!(!arguments(&sent.body).contains_key("organization"));
}

#[rstest]
#[case::default("", true)]
#[case::disabled(HIDE_USAGE, false)]
#[tokio::test]
async fn endpoint_text_stream_backed(#[case] options: &str, #[case] expected: bool) {
    use crate::moderation::text;
    use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let mut args = arguments(&format!(
        r#"{{"model":"gpt-4o","prompt":"cat","stream":true,"_router_text_pricing":{{}},"api_base":"https://api.openai.com/v1","api_key":"sk-test"{options}}}"#
    ));
    let plan = Route::take(&mut args, &session, &Prices::default(), Utc::now)
        .unwrap()
        .unwrap();
    let mut wire = text_options::prepare(args, &session).await.unwrap();
    wire.arguments.custom_llm_provider = Some("text-completion-openai".to_owned());
    let globals = GlobalCredentials::default();
    let answer = text::prepare(&session, wire.arguments, &globals, None, true)
        .await
        .unwrap();
    let TextAnswer::Pending(pending) = answer else {
        panic!("missing pending chat request")
    };
    let (deployment, mut prepared) = *pending;
    let request = &mut prepared.request;
    let (_, handler) = configure(&session, plan.chat.unwrap(), request, &deployment)
        .await
        .unwrap();
    assert_eq!(handler.unwrap().include_usage, expected);
    let params = &request.optional_params;
    let effective = params.get("stream_options").unwrap();
    assert_eq!(
        effective.get("include_usage").unwrap().as_bool(),
        Some(expected)
    );
}
