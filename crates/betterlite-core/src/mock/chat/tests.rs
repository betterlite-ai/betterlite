#![cfg(test)]

use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::MockPlan;
use betterlite_config::sections::mock_response::{
    MockChatChoice, MockChatMessage, MockChatObject, MockFunctionCall, MockResponse, MockToolCall,
    MockUsage, UsageDefaults,
};
use betterlite_logging::fields::usage::parse::usage_from_mapping;
use betterlite_models::billed_tokens::BilledTokenError;
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::price_lookup::PriceRecord;
use betterlite_models::source::CatalogStore;
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::token_cost::error::TokenCostError;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use betterlite_openai::chat::response::ChatUsage;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::wrapper::{StreamSetup, StreamWrapper};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::{JsonObject, StreamChunk};
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_tokenizer::count::request::Message;
use rstest::rstest;
use rust_decimal::Decimal;
use uuid::Uuid;

use super::{DEFAULT_CONTENT, MAX_MOCK_CHOICES, Rates, assembled_usage, response, stream_cost};
use crate::cost::call_price::usage::UsageView;
use crate::cost::completion::usage::pricing::pricing_usage;

fn reported_usage(usage: &Usage) -> UsageView {
    let fields = serde_json::from_value(serde_json::to_value(usage).unwrap()).unwrap();
    let logged = usage_from_mapping(&fields).unwrap();
    UsageView {
        cost: CostUsage::from(&pricing_usage(&logged).unwrap()),
        extras: PromptExtras::default(),
    }
}

fn catalog_cost(
    first: &StreamChunk,
    usage: &Usage,
    catalog: &CatalogStore,
    tier: Option<&str>,
) -> Result<Decimal, BilledTokenError> {
    stream_cost(
        first,
        &reported_usage(usage),
        catalog,
        Rates {
            service_tier: tier,
            base_model: None,
            request: PriceRecord::new(),
            registered: PriceRecord::new(),
            tiers: None,
            info_priced: false,
        },
    )
    .map(|(amount, _)| amount)
}

#[rstest]
#[case::estimated("null", 2, 7, 15)]
#[case::reported(
    r#"{"prompt_tokens":8,"completion_tokens":9,"total_tokens":17}"#,
    4,
    9,
    17
)]
fn supplied_reasoning_uses_default_encoding(
    #[case] reported: &str,
    #[case] text: i64,
    #[case] completion: i64,
    #[case] total: i64,
) {
    let chunks: Vec<StreamChunk> = serde_json::from_str(&format!(
        r#"[{{"model":"gpt-4o","choices":[{{"delta":{{
            "reasoning_content":"\u4f60\u597d\u4e16\u754c","content":"\u4f60\u597d\u4e16\u754c"
        }}}}],"usage":{reported}}}]"#,
    ))
    .unwrap();
    let catalog = CatalogStore::bundled();
    let usage = assembled_usage(&chunks, (&[], Some(8)), &catalog.load()).unwrap();
    let details = usage.completion_tokens_details.unwrap();
    assert_eq!(details.reasoning_tokens, Some(5));
    assert_eq!(details.text_tokens, Some(text));
    assert_eq!(usage.completion_tokens, completion);
    assert_eq!(usage.total_tokens, total);
}

#[test]
fn supplied_usage_counts_the_delta_with_reserved_input() {
    let chunks: Vec<StreamChunk> = serde_json::from_str(
        r#"[{"id":"sample","model":"gpt-4o","choices":[{"index":0,
             "delta":{"role":"assistant","content":"litellm.RateLimitError"}}]}]"#,
    )
    .unwrap();
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    let catalog = CatalogStore::bundled();
    let usage = assembled_usage(&chunks, (&messages, Some(42)), &catalog.load()).unwrap();
    assert_eq!(usage.prompt_tokens, 42);
    assert_eq!(usage.completion_tokens, 7);
    assert_eq!(usage.total_tokens, 49);
    assert_eq!(
        catalog_cost(&chunks[0], &usage, &catalog, None).unwrap(),
        Decimal::new(175, 6)
    );
}

#[rstest]
#[case::threshold("gpt-5.4", "default", 272_000, 0, Decimal::new(680_015, 6))]
#[case::crossed("gpt-5.4", "default", 272_001, 0, Decimal::new(13_600_275, 7))]
#[case::above("gpt-5.4", "default", 300_000, 0, Decimal::new(15_000_225, 7))]
#[case::cached("gpt-5.4", "default", 300_000, 100_000, Decimal::new(10_500_225, 7))]
#[case::flex("gpt-5", "flex", 8, 0, Decimal::new(1, 5))]
#[case::priority("gpt-4o", "priority", 100, 80, Decimal::new(272, 6))]
#[case::standard("gpt-4o", "default", 100, 80, Decimal::new(16, 5))]
fn supplied_mock_uses_catalog_pricing(
    #[case] model: &str,
    #[case] service: &str,
    #[case] prompt: i64,
    #[case] cached: i64,
    #[case] expected: Decimal,
) {
    let catalog = CatalogStore::bundled();
    let first: StreamChunk = serde_json::from_str(&format!(
        r#"{{"model":"{model}","service_tier":"{service}"}}"#
    ))
    .unwrap();
    let usage = serde_json::from_str(&format!(
        r#"{{
        "prompt_tokens":{prompt},"completion_tokens":1,
        "prompt_tokens_details":{{"cached_tokens":{cached}}}
    }}"#
    ))
    .unwrap();
    assert_eq!(
        catalog_cost(&first, &usage, &catalog, None).unwrap(),
        expected
    );
}

#[rstest]
#[case::qualified(
    r#"{"model":"mistral-small-latest","hidden_params":{"custom_llm_provider":"mistral"}}"#,
    None,
    Decimal::new(156, 7)
)]
#[case::tiered(
    r#"{"model":"qwen-flash","hidden_params":{"custom_llm_provider":"dashscope"}}"#,
    None,
    Decimal::new(54, 7)
)]
#[case::requested(
    r#"{"model":"gpt-4o","hidden_params":{"custom_llm_provider":"openai"}}"#,
    Some("priority"),
    Decimal::new(442, 6)
)]
#[case::cheaper(
    r#"{"model":"gpt-4o","hidden_params":{
        "custom_llm_provider":"openai","provider_response_model":"gpt-4o-mini"
    }}"#,
    None,
    Decimal::new(156, 7)
)]
#[case::unknown(
    r#"{"model":"gpt-4o","hidden_params":{
        "custom_llm_provider":"openai","provider_response_model":"custom"
    }}"#,
    None,
    Decimal::new(26, 5)
)]
#[case::off_peak(
    r#"{"model":"deepseek/deepseek-flash","created":3599}"#,
    None,
    Decimal::new(156, 7)
)]
#[case::peak(
    r#"{"model":"deepseek/deepseek-flash","created":3600}"#,
    None,
    Decimal::new(312, 7)
)]
#[case::regional(
    r#"{"model":"us-east-1/openai.gpt-oss-120b","hidden_params":{"custom_llm_provider":"bedrock_mantle"}}"#,
    None,
    Decimal::new(156, 7)
)]
fn requested_provider_and_tier(
    #[case] chunk: &str,
    #[case] tier: Option<&str>,
    #[case] expected: Decimal,
) {
    let catalog = CatalogStore::bundled();
    let first = serde_json::from_str(chunk).unwrap();
    let usage = serde_json::from_str(r#"{"prompt_tokens":100,"completion_tokens":1}"#).unwrap();
    assert_eq!(
        catalog_cost(&first, &usage, &catalog, tier).unwrap(),
        expected
    );
}

const QWEN_PLUS: &str = "dashscope/qwen-plus-2025-07-14";

#[rstest]
#[case::reported(QWEN_PLUS, 2, r#""reasoning_tokens":8"#, Decimal::new(744, 7))]
#[case::inferred(QWEN_PLUS, 0, r#""reasoning_tokens":8"#, Decimal::new(744, 7))]
#[case::nested(QWEN_PLUS, 10, r#""reasoning_tokens":8"#, Decimal::new(744, 7))]
#[case::partial(QWEN_PLUS, 1, r#""reasoning_tokens":8"#, Decimal::new(732, 7))]
#[case::audio("gpt-4o", 2, r#""audio_tokens":8"#, Decimal::new(35, 5))]
#[case::audio_rate("gpt-audio", 2, r#""audio_tokens":8"#, Decimal::new(782, 6))]
#[case::visual(
    "gpt-4o",
    2,
    r#""image_tokens":3,"video_tokens":5"#,
    Decimal::new(35, 5)
)]
fn supplied_mixed_output_costs(
    #[case] model: &str,
    #[case] text: i64,
    #[case] details: &str,
    #[case] expected: Decimal,
) {
    let first = serde_json::from_str(&format!(r#"{{"model":"{model}"}}"#)).unwrap();
    let usage = serde_json::from_str(&format!(
        r#"{{"prompt_tokens":100,"completion_tokens":10,"total_tokens":110,
            "completion_tokens_details":{{"text_tokens":{text},{details}}}}}"#,
    ))
    .unwrap();
    let catalog = CatalogStore::bundled();
    let price = catalog_cost(&first, &usage, &catalog, None).unwrap();
    assert_eq!(price, expected);
}

#[test]
fn zero_token_subtotal_survives_for_tool_billing() {
    let chunks: Vec<StreamChunk> = serde_json::from_str(
        r#"[{"id":"sample","model":"codestral/codestral-latest",
            "choices":[{"index":0,"delta":{"content":"hi"}}]}]"#,
    )
    .unwrap();
    let catalog = CatalogStore::bundled();
    let usage = assembled_usage(&chunks, (&[], Some(8)), &catalog.load()).unwrap();
    assert_eq!(usage.prompt_tokens, 8);
    assert_eq!(
        catalog_cost(&chunks[0], &usage, &catalog, None).unwrap(),
        Decimal::ZERO
    );
}

#[rstest]
#[case::input("input_cost_per_second")]
#[case::output("output_cost_per_second")]
#[case::both("cost_per_second")]
fn timed_registration_applies_custom_token_costs(#[case] time_key: &str) {
    let first = serde_json::from_str(r#"{"model":"gpt-4o"}"#).unwrap();
    let usage = serde_json::from_str(r#"{"prompt_tokens":8,"completion_tokens":1}"#).unwrap();
    let rates = serde_json::from_str(&format!(
        r#"{{"input_cost_per_token":0.1,"{time_key}":0.5}}"#,
    ))
    .unwrap();
    let (price, _) = stream_cost(
        &first,
        &reported_usage(&usage),
        &CatalogStore::bundled(),
        Rates {
            service_tier: None,
            base_model: None,
            request: rates,
            registered: PriceRecord::new(),
            tiers: None,
            info_priced: false,
        },
    )
    .unwrap();
    assert_eq!(price, Decimal::new(80_001, 5));
}

#[test]
fn supplied_model_selects_the_provider_price_entry() {
    let first = serde_json::from_str(
        r#"{"model":"claude-sonnet-4-5","hidden_params":{
            "custom_llm_provider":"anthropic","provider_response_model":"claude-sonnet-4-6"
        }}"#,
    )
    .unwrap();
    let usage = serde_json::from_str(r#"{"prompt_tokens":100,"completion_tokens":1}"#).unwrap();
    let (subtotal, prices) = stream_cost(
        &first,
        &reported_usage(&usage),
        &CatalogStore::bundled(),
        Rates {
            service_tier: None,
            base_model: None,
            request: PriceRecord::new(),
            registered: PriceRecord::new(),
            tiers: None,
            info_priced: false,
        },
    )
    .unwrap();
    assert_eq!(subtotal, Decimal::new(315, 6));
    assert!(matches!(prices.get("key"), Some(Scalar::Text(key)) if key == "claude-sonnet-4-6"));
}

#[test]
fn registered_tiers_skip_the_reported_model() {
    let first = serde_json::from_str(
        r#"{"model":"gpt-4o","hidden_params":{"custom_llm_provider":"openai","provider_response_model":"gpt-4o-mini"}}"#,
    )
    .unwrap();
    let usage = serde_json::from_str(r#"{"prompt_tokens":8,"completion_tokens":1}"#).unwrap();
    let tiers = r#"[{"range":[0,100],"input_cost_per_token":0.5,"output_cost_per_token":0.7}]"#;
    let rates = Rates {
        service_tier: None,
        base_model: None,
        request: PriceRecord::new(),
        registered: PriceRecord::new(),
        tiers: Some(serde_json::from_str(tiers).unwrap()),
        info_priced: false,
    };
    let catalog = CatalogStore::bundled();
    let (price, _) = stream_cost(&first, &reported_usage(&usage), &catalog, rates).unwrap();
    assert_eq!(price, Decimal::new(18, 7));
}

const PAIR: &str = r#"{"input_cost_per_token":0.1,"output_cost_per_token":0.2}"#;
#[rstest]
#[case::no_rates("{}", "{}", (None, false), Decimal::new(18, 7), "gpt-4o-mini")]
#[case::partial(
    r#"{"input_cost_per_token":0.1}"#,
    "{}",
    (None, false),
    Decimal::new(3, 5),
    "gpt-4o"
)]
#[case::complete(PAIR, "{}", (None, false), Decimal::ONE, "gpt-4o")]
#[case::base_model("{}", "{}", (Some("gpt-4.1"), false), Decimal::new(24, 6), "gpt-4.1")]
#[case::custom_skips_base_model(PAIR, "{}", (Some("gpt-4.1"), false), Decimal::ONE, "gpt-4o")]
#[case::registered(
    r#"{"input_cost_per_token":0.3}"#,
    r#"{"input_cost_per_token":0.1}"#,
    (None, false),
    Decimal::new(80_001, 5),
    "gpt-4o"
)]
#[case::registered_skips_reported(
    "{}",
    r#"{"input_cost_per_token":0.1}"#,
    (None, false),
    Decimal::new(18, 7),
    "gpt-4o-mini"
)]
#[case::provider_only(
    r#"{"litellm_provider":"openai"}"#,
    "{}",
    (None, false),
    Decimal::new(18, 7),
    "gpt-4o-mini"
)]
#[case::info_skips_base_model("{}", "{}", (Some("gpt-4.1"), true), Decimal::new(3, 5), "gpt-4o")]
#[case::info_skips_reported("{}", "{}", (None, true), Decimal::new(3, 5), "gpt-4o")]
fn request_rates_select_the_requested_model(
    #[case] rates: &str,
    #[case] registered: &str,
    #[case] named: (Option<&str>, bool),
    #[case] expected: Decimal,
    #[case] selected: &str,
) {
    let first = serde_json::from_str(
        r#"{"model":"gpt-4o","hidden_params":{"custom_llm_provider":"openai","provider_response_model":"gpt-4o-mini"}}"#,
    )
    .unwrap();
    let usage = serde_json::from_str(r#"{"prompt_tokens":8,"completion_tokens":1}"#).unwrap();
    let (price, record) = stream_cost(
        &first,
        &reported_usage(&usage),
        &CatalogStore::bundled(),
        Rates {
            service_tier: None,
            base_model: named.0,
            request: serde_json::from_str(rates).unwrap(),
            registered: serde_json::from_str(registered).unwrap(),
            tiers: None,
            info_priced: named.1,
        },
    )
    .unwrap();
    assert_eq!(price, expected);
    assert!(matches!(record.get("key"), Some(Scalar::Text(key)) if key == selected));
}

#[test]
fn supplied_cost_retains_token_overflow() {
    let catalog = CatalogStore::bundled();
    let first = serde_json::from_str(r#"{"model":"gpt-4o"}"#).unwrap();
    let usage = serde_json::from_str(
        r#"{
        "prompt_tokens":9223372036854775807,"prompt_tokens_details":{"cached_tokens":-1}
    }"#,
    )
    .unwrap();
    assert!(matches!(
        catalog_cost(&first, &usage, &catalog, None),
        Err(BilledTokenError::TokenCost(TokenCostError::Overflow))
    ));
}

#[test]
fn supplied_delta_bypasses_text_errors() {
    let input = serde_json::from_str(r#"{
        "id":"given","model":"custom","object":"chat.completion.chunk",
        "system_fingerprint":"fp","created":2,"usage":{"prompt_tokens":2},
        "choices":[{"index":3,"delta":{"content":"litellm.RateLimitError"},"finish_reason":"length"}]
    }"#).unwrap();
    let mut wrapper = StreamWrapper::new(
        "openai",
        StreamSetup {
            model: String::from("gpt-4o"),
            stream_options: None,
            merge_reasoning_in_choices: false,
            is_function_call: false,
            base_hidden_params: JsonObject::new(),
            repeated_chunk_limit: 1,
            now: system_instant,
            next_id: Uuid::new_v4,
        },
    );
    wrapper.shaper.created = Some(21);
    let supplied = ProviderChunk::Json(Box::new(input));
    let chunk = wrapper.push(&supplied).unwrap().unwrap();
    assert_eq!(chunk.id, "given");
    assert_eq!(chunk.model, "gpt-4o");
    let usage = wrapper.shaper.chunks[0].usage.as_ref().unwrap();
    assert_eq!(usage.prompt_tokens, 2);
    assert_eq!(chunk.created, 21);
    assert_eq!(chunk.choices.len(), 1);
    let choice = &chunk.choices[0];
    assert_eq!(choice.index, 3);
    assert_eq!(choice.delta.role.as_deref(), Some("assistant"));
    assert_eq!(
        choice.delta.content.as_deref(),
        Some("litellm.RateLimitError")
    );
    assert_eq!(choice.finish_reason, None);
    let finish = wrapper.finish().unwrap().unwrap();
    assert_eq!(finish.system_fingerprint.as_deref(), Some("fp"));
    assert_eq!(finish.choices[0].finish_reason.as_deref(), Some("length"));
}

fn defaults() -> UsageDefaults {
    UsageDefaults {
        prompt_tokens: 10,
        completion_tokens: 20,
    }
}

fn calls() -> Vec<MockToolCall> {
    vec![MockToolCall {
        id: Some(String::from("call-1")),
        kind: Some(String::from("function")),
        function: MockFunctionCall {
            name: String::from("lookup"),
            arguments: Some(String::from("{}")),
        },
    }]
}

struct ChatCase {
    text: Option<&'static str>,
    choice_count: Option<u32>,
    prompt_tokens: Option<u64>,
    tools: bool,
    expected_error: Option<MockError>,
    choices: usize,
    content: Option<&'static str>,
    prompt: u64,
    completion: u64,
}

#[rstest]
#[case::default_request(ChatCase {
    text: None,
    choice_count: None,
    prompt_tokens: None,
    tools: false,
    expected_error: None,
    choices: 1,
    content: Some(DEFAULT_CONTENT),
    prompt: 10,
    completion: 20,
})]
#[case::string_content(ChatCase {
    text: Some("hello"),
    choice_count: None,
    prompt_tokens: None,
    tools: false,
    expected_error: None,
    choices: 1,
    content: Some("hello"),
    prompt: 10,
    completion: 20,
})]
#[case::n_choices(ChatCase {
    text: Some("abc"),
    choice_count: Some(2),
    prompt_tokens: None,
    tools: false,
    expected_error: None,
    choices: 2,
    content: Some("abc"),
    prompt: 10,
    completion: 20,
})]
#[case::n_zero(ChatCase {
    text: Some("abc"),
    choice_count: Some(0),
    prompt_tokens: None,
    tools: false,
    expected_error: None,
    choices: 0,
    content: None,
    prompt: 10,
    completion: 20,
})]
#[case::prompt_tokens(ChatCase {
    text: Some("abc"),
    choice_count: None,
    prompt_tokens: Some(7),
    tools: false,
    expected_error: None,
    choices: 1,
    content: Some("abc"),
    prompt: 7,
    completion: 20,
})]
#[case::tool_calls(ChatCase {
    text: Some("abc"),
    choice_count: None,
    prompt_tokens: None,
    tools: true,
    expected_error: None,
    choices: 1,
    content: Some("abc"),
    prompt: 10,
    completion: 20,
})]
#[case::rate_limit(ChatCase {
    text: Some("litellm.RateLimitError"),
    choice_count: None,
    prompt_tokens: None,
    tools: false,
    expected_error: Some(MockError::RateLimit),
    choices: 0,
    content: None,
    prompt: 0,
    completion: 0,
})]
#[case::context_window(ChatCase {
    text: Some("litellm.ContextWindowExceededError"),
    choice_count: None,
    prompt_tokens: None,
    tools: false,
    expected_error: Some(MockError::ContextWindowExceeded),
    choices: 0,
    content: None,
    prompt: 0,
    completion: 0,
})]
#[case::internal_server(ChatCase {
    text: Some("litellm.InternalServerError"),
    choice_count: None,
    prompt_tokens: None,
    tools: false,
    expected_error: Some(MockError::InternalServerError),
    choices: 0,
    content: None,
    prompt: 0,
    completion: 0,
})]
#[case::content_filter(ChatCase {
    text: Some("Exception: content_filter_policy: blocked"),
    choice_count: None,
    prompt_tokens: None,
    tools: false,
    expected_error: Some(MockError::ContentFilter),
    choices: 0,
    content: None,
    prompt: 0,
    completion: 0,
})]
#[case::streaming_error(ChatCase {
    text: Some("Exception: mock_streaming_error"),
    choice_count: None,
    prompt_tokens: None,
    tools: false,
    expected_error: Some(MockError::Streaming),
    choices: 0,
    content: None,
    prompt: 0,
    completion: 0,
})]
fn mock_calls_behavior_tests_behavior(#[case] case: ChatCase) {
    let ChatCase {
        text,
        choice_count,
        prompt_tokens,
        tools,
        expected_error,
        choices,
        content,
        prompt,
        completion,
    } = case;
    let response_value = text.map(|value| MockResponse::Text(value.to_owned()));
    let calls = calls();
    let plan = MockPlan {
        response: response_value.as_ref(),
        tool_calls: tools.then_some(calls.as_slice()),
        choice_count,
        prompt_tokens,
    };
    let result = response(&plan, defaults(), "gpt-4o", "chatcmpl-test", 1_700_000_000);
    if let Some(error) = expected_error {
        assert_eq!(result.err(), Some(error));
        return;
    }
    let answer = result.expect("mock response");
    assert_eq!(answer.id, "chatcmpl-test");
    assert_eq!(answer.created, 1_700_000_000);
    assert_eq!(answer.model, "gpt-4o");
    assert_eq!(answer.object, "chat.completion");
    assert_eq!(answer.choices.len(), choices);
    if let Some(expected_content) = content {
        assert_eq!(
            answer.choices[0].message.content.as_deref(),
            Some(expected_content)
        );
    }
    assert_eq!(answer.usage.prompt_tokens, prompt);
    assert_eq!(answer.usage.completion_tokens, completion);
    assert_eq!(answer.usage.total_tokens, prompt.saturating_add(completion));
    if tools {
        let attached = answer.choices[0]
            .message
            .tool_calls
            .as_ref()
            .expect("tool calls");
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].id, "call-1");
    }
}

#[test]
fn a_numeric_mock_response_is_wrong_for_chat() {
    let value = MockResponse::Numbers(vec![
        serde_json::Number::from_f64(0.1).expect("number"),
        serde_json::Number::from_f64(0.2).expect("number"),
    ]);
    let plan = MockPlan {
        response: Some(&value),
        tool_calls: None,
        choice_count: None,
        prompt_tokens: None,
    };
    assert_eq!(
        response(&plan, defaults(), "gpt-4o", "id", 1).err(),
        Some(MockError::WrongType {
            field: "mock_response"
        })
    );
}

#[test]
fn tool_calls_need_a_choice_to_attach_to() {
    let value = MockResponse::Text(String::from("abc"));
    let calls = calls();
    let plan = MockPlan {
        response: Some(&value),
        tool_calls: Some(calls.as_slice()),
        choice_count: Some(0),
        prompt_tokens: None,
    };
    assert_eq!(
        response(&plan, defaults(), "gpt-4o", "id", 1).err(),
        Some(MockError::ToolCallsWithoutChoice)
    );
}

fn filled_object() -> MockChatObject {
    MockChatObject {
        id: Some(String::from("given-id")),
        created: Some(5),
        model: Some(String::from("given-model")),
        object: Some(String::from("ignored")),
        system_fingerprint: Some(String::from("fp")),
        service_tier: Some(String::from("default")),
        choices: Some(vec![MockChatChoice {
            index: 2,
            message: MockChatMessage {
                role: String::from("assistant"),
                content: Some(String::from("dict-content")),
                tool_calls: None,
            },
            finish_reason: Some(String::from("length")),
        }]),
        usage: Some(MockUsage {
            prompt_tokens: 1,
            completion_tokens: 2,
            total_tokens: 3,
        }),
    }
}

#[test]
fn an_object_mock_keeps_given_values() {
    let value = MockResponse::Object(filled_object());
    let plan = MockPlan {
        response: Some(&value),
        tool_calls: None,
        choice_count: None,
        prompt_tokens: None,
    };
    let answer = response(&plan, defaults(), "gpt-4o", "id", 1).expect("mock response");
    assert_eq!(answer.id, "given-id");
    assert_eq!(answer.created, 5);
    assert_eq!(answer.model, "given-model");
    assert_eq!(answer.object, "chat.completion");
    assert_eq!(answer.choices[0].index, 2);
    assert_eq!(
        answer.choices[0].message.content.as_deref(),
        Some("dict-content")
    );
    assert_eq!(answer.choices[0].finish_reason.as_deref(), Some("length"));
    assert_eq!(answer.usage.prompt_tokens, 1);
    assert_eq!(answer.usage.completion_tokens, 2);
    assert_eq!(answer.usage.total_tokens, 3);
}

#[test]
fn a_choice_count_above_the_cap_is_a_typed_failure() {
    let value = MockResponse::Text(String::from("abc"));
    let count = MAX_MOCK_CHOICES.saturating_add(1);
    let plan = MockPlan {
        response: Some(&value),
        tool_calls: None,
        choice_count: Some(count),
        prompt_tokens: None,
    };
    assert_eq!(
        response(&plan, defaults(), "gpt-4o", "id", 1).err(),
        Some(MockError::TooManyChoices {
            count,
            limit: MAX_MOCK_CHOICES
        })
    );
}

#[test]
fn a_choice_count_at_the_cap_is_answered() {
    let value = MockResponse::Text(String::from("abc"));
    let plan = MockPlan {
        response: Some(&value),
        tool_calls: None,
        choice_count: Some(MAX_MOCK_CHOICES),
        prompt_tokens: None,
    };
    let built = response(&plan, defaults(), "gpt-4o", "id", 1).unwrap();
    assert_eq!(
        u32::try_from(built.choices.len()).unwrap(),
        MAX_MOCK_CHOICES
    );
}

#[test]
fn tool_calls_fill_litellm_defaults() {
    let value = MockResponse::Text(String::from("abc"));
    let calls = vec![MockToolCall {
        id: None,
        kind: None,
        function: MockFunctionCall {
            name: String::from("lookup"),
            arguments: Some(String::from(r#"{"a":1}"#)),
        },
    }];
    let plan = MockPlan {
        response: Some(&value),
        tool_calls: Some(&calls),
        choice_count: None,
        prompt_tokens: None,
    };
    let answer = response(&plan, defaults(), "gpt-4o", "id", 1).expect("mock response");
    let attached = answer.choices[0]
        .message
        .tool_calls
        .as_ref()
        .expect("tool calls");
    assert_eq!(attached[0].kind, "function");
    assert_eq!(attached[0].function.name.as_deref(), Some("lookup"));
    assert_eq!(attached[0].function.arguments, r#"{"a":1}"#);
    Uuid::parse_str(&attached[0].id).expect("generated id");
}

#[rstest]
#[case::missing(None, "stop", None)]
#[case::given(Some("length"), "length", None)]
#[case::mapped(Some("max_tokens"), "length", Some("max_tokens"))]
fn an_object_finish_reason_is_mapped(
    #[case] given: Option<&str>,
    #[case] mapped: &str,
    #[case] native: Option<&str>,
) {
    let object = MockChatObject {
        id: None,
        created: None,
        model: None,
        object: None,
        system_fingerprint: None,
        service_tier: None,
        choices: Some(vec![MockChatChoice {
            index: 0,
            message: MockChatMessage {
                role: String::from("assistant"),
                content: Some(String::from("abc")),
                tool_calls: None,
            },
            finish_reason: given.map(str::to_owned),
        }]),
        usage: None,
    };
    let value = MockResponse::Object(object);
    let plan = MockPlan {
        response: Some(&value),
        tool_calls: None,
        choice_count: None,
        prompt_tokens: None,
    };
    let answer = response(&plan, defaults(), "gpt-4o", "id", 1).expect("mock response");
    assert_eq!(answer.choices[0].finish_reason.as_deref(), Some(mapped));
    let native_value = answer.choices[0]
        .provider_specific_fields
        .get("native_finish_reason")
        .map(ToString::to_string);
    let expected = native.map(|raw| format!("\"{raw}\""));
    assert_eq!(native_value, expected);
}

#[test]
fn an_empty_object_mock_fills_litellm_defaults() {
    let empty = MockChatObject {
        id: None,
        created: None,
        model: None,
        object: None,
        system_fingerprint: None,
        service_tier: None,
        choices: None,
        usage: None,
    };
    let value = MockResponse::Object(empty);
    let plan = MockPlan {
        response: Some(&value),
        tool_calls: None,
        choice_count: None,
        prompt_tokens: None,
    };
    let answer = response(&plan, defaults(), "gpt-4o", "given-id", 9).expect("mock response");
    assert_eq!(answer.id, "given-id");
    assert_eq!(answer.created, 9);
    assert_eq!(answer.model, "gpt-4o");
    assert_eq!(answer.choices.len(), 1);
    assert_eq!(answer.choices[0].index, 0);
    assert_eq!(answer.choices[0].message.role, "assistant");
    assert_eq!(answer.choices[0].message.content, None);
    assert_eq!(answer.choices[0].finish_reason.as_deref(), Some("stop"));
    assert_eq!(answer.usage, ChatUsage::default());
}
