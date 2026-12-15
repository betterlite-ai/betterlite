#![cfg(test)]

mod inherited;

use super::reply::{Reply, ReplyError, transform_response};
use super::{Catalog, Config, PROVIDER, extract_reasoning, model_id, transform_request};
use crate::aws_settings::AUTHENTICATION_PARAMS;
use crate::bedrock_settings::ErrorHeaders;
use betterlite_logging::logging_pre_post::args::RawBody;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json as LogValue;
use betterlite_openai::chat_choices::reply::{ResponseReply, TransformResponseError};
use betterlite_openai::chat_content::{ChatContent, Mode, RefuseDownloads};
use betterlite_openai::compatible_wire::LogInput;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, OpenAiSettings,
};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use rstest::rstest;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use uuid::Uuid;

#[rstest]
#[case::moonshot_model_id(normalization)]
#[case::moonshot_request_body(request)]
#[case::reasoning_tag_extraction(reasoning)]
#[case::moonshot_usage_finish(usage)]
#[case::moonshot_supported_options(supported)]
#[case::moonshot_parameter_mapping(mapping)]
fn moonshot_cases(#[case] exercise: fn()) {
    exercise();
}

fn normalization() {
    assert_eq!(PROVIDER, "bedrock");
    assert_eq!(model_id("bedrock/invoke/any/kimi/extra"), "kimi/extra");
    assert_eq!(
        model_id("bedrock/bedrock/invoke/moonshot/k"),
        "invoke/moonshot/k"
    );
    assert_eq!(model_id("invoke/invoke/moonshot/k"), "moonshot/k");
    assert_eq!(
        model_id("bedrock/invoke/arn:aws:x/name/more"),
        "arn:aws:x/name/more"
    );
    assert_eq!(model_id("moonshot.foo"), "moonshot.foo");
    assert_eq!(model_id("moonshot/"), "");
    assert_eq!(model_id(""), "");
    let config = Config::default();
    assert!(config.invoke.is_empty());
    assert_eq!(config.gpt.family, ConfigFamily::Other);
    let settings = serde_json::from_str::<OpenAiSettings>(r#"{"max_tokens":3}"#).unwrap();
    let configured = Config::try_from(settings).unwrap();
    assert_eq!(configured.invoke["max_tokens"].get(), "3");
    assert_eq!(
        configured.gpt.settings.max_tokens.unwrap().as_u64(),
        Some(3)
    );
}

fn body(model: &str, messages: &str, options: &Object, models: &ModelCatalog) -> Object {
    let input = ChatContent {
        provider: Some(PROVIDER),
        api_base: None,
        global_api_base: None,
        openai_system_messages_first: false,
        model,
        messages: &serde_json::from_str::<Vec<_>>(messages).unwrap(),
        optional_params: options,
        environment: &BTreeMap::<String, String>::new(),
        downloads: &RefuseDownloads,
    };
    transform_request(
        &Catalog {
            models,
            openai: &catalog(),
        },
        &input,
        Mode::Sync,
    )
    .unwrap()
}

fn request() {
    let mut options: Object =
        serde_json::from_str(r#"{"tool_choice":"required","max_tokens":8,"aws_other":"keep"}"#)
            .unwrap();
    for key in AUTHENTICATION_PARAMS {
        options.insert(key.to_owned(), Json::Text("private".to_owned()));
    }
    let before = options.clone();
    let sent = body(
        "bedrock/invoke/foo/kimi",
        r#"[{"role":"user","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}]"#,
        &options,
        &ModelCatalog::default(),
    );
    assert_eq!(options, before);
    assert_eq!(sent,serde_json::from_str::<Object>(r#"{
        "model":"kimi","max_tokens":8,"aws_other":"keep",
        "messages":[{"role":"user","content":"ab"},{"role":"user","content":"Please select a tool to handle the current issue."}]
    }"#).unwrap());
    let mixed = r#"[{"role":"user","content":[{"type":"text","text":"a"}]},{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,QQ=="}}]}]"#;
    let multimodal = body("kimi", mixed, &Object::new(), &ModelCatalog::default());
    assert_eq!(
        multimodal["messages"],
        serde_json::from_str::<Json>(mixed).unwrap()
    );
    let tool = r#"[{"role":"assistant","content":"call","tool_calls":[{"id":"id","type":"function","function":{"name":"f","arguments":"{}"}}]}]"#;
    let filled = body(
        "bedrock/invoke/moonshot/kimi-k2.5",
        tool,
        &Object::new(),
        &BundledCatalog::default().get(),
    );
    let Json::List(messages) = &filled["messages"] else {
        panic!("missing messages")
    };
    assert_eq!(
        messages[0].as_object().unwrap()["reasoning_content"].as_str(),
        Some(" ")
    );
}

fn decode(bytes: &[u8]) -> Result<Reply, ReplyError> {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let mut state = LoggingState::new(
        serde_json::from_str(r#"{"model":"kimi","call_type":"completion","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call","function_id":"fn","litellm_trace_id":"trace"}"#).unwrap(),
        CorrelationSetup{context:&mut CorrelationContext::default(),settings:CorrelationSettings::default()},
        &redactor,|| String::from("trace"),Duration::default,
    ).unwrap();
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: state.start_time,
    };
    let raw = ResponseReply {
        status: 429,
        headers: &Headers::new(),
        body: bytes,
    };
    let input = LogInput {
        messages: LogValue::List(Vec::new()),
        data: RawBody::Object(IndexMap::new()),
    };
    transform_response(
        &raw,
        LogContext {
            state: &mut state,
            env: &env,
        },
        input,
        Uuid::nil,
    )
}

fn reasoning() {
    assert_eq!(extract_reasoning(""), (None, ""));
    assert_eq!(
        extract_reasoning("<reasoning> \n</reasoning> a "),
        (Some(""), "a")
    );
    assert_eq!(
        extract_reasoning("<reasoning>oops"),
        (None, "<reasoning>oops")
    );
    assert_eq!(
        extract_reasoning("<reasoning>\u{1c}a\nb\u{1f}</reasoning> c\nd</reasoning> "),
        (Some("a\nb"), "c\nd</reasoning>")
    );
    let reply = decode(br#"{"choices":[
        {"message":{"role":"assistant","content":" <reasoning>a</reasoning> b"}},
        {"message":{"role":"assistant","content":"<reasoning> </reasoning>x","reasoning_content":"kept"}},
        {"message":{"role":"assistant","content":"<reasoning> new </reasoning>  answer ","reasoning_content":"old"}},
        {"message":{"role":"assistant","content":"<reasoning>second</reasoning>"}},
        {"message":{"role":"assistant","content":null}},{"delta":{"content":"<reasoning>a</reasoning>b"}}
    ]}"#).unwrap();
    let choice = &reply.choices;
    assert_eq!(
        choice[0].message.as_ref().unwrap().content.as_deref(),
        Some(" <reasoning>a</reasoning> b")
    );
    let empty = choice[1].message.as_ref().unwrap();
    assert_eq!(empty.content.as_deref(), Some("<reasoning> </reasoning>x"));
    assert_eq!(empty.reasoning_content.as_deref(), Some("kept"));
    let updated = choice[2].message.as_ref().unwrap();
    assert_eq!(updated.reasoning_content.as_deref(), Some("new"));
    assert_eq!(updated.content.as_deref(), Some("answer"));
    assert_eq!(
        choice[3].message.as_ref().unwrap().content.as_deref(),
        Some("")
    );
    assert_eq!(choice[4].message.as_ref().unwrap().content, None);
    assert!(choice[5].message.is_none());
}

fn usage() {
    let result = decode(br#"{"id":"r","created":23,"model":"k","system_fingerprint":"fp",
        "choices":[{"index":0,"finish_reason":"length","message":{"role":"assistant","content":"<reasoning>analysis</reasoning>OK","annotations":[]}}],
        "usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#).unwrap();
    let fields: Object = serde_json::from_value(serde_json::to_value(result).unwrap()).unwrap();
    assert_eq!(fields,serde_json::from_str::<Object>(r#"{"id":"r","created":23,"model":"k","system_fingerprint":"fp","object":"chat.completion",
        "choices":[{"index":0,"finish_reason":"length","message":{"role":"assistant","content":"OK","reasoning_content":"analysis","annotations":[]}}],
        "usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#).unwrap());
    let headers = ErrorHeaders::Http(vec![("retry-after".to_owned(), "5".to_owned())]);
    let failure = Config::ERROR_CLASS("slow".to_owned(), 429, headers.clone()).unwrap();
    assert_eq!(failure.error.status_code, 429);
    assert_eq!(failure.error.message, "slow");
    assert_eq!(failure.headers, Some(headers));
    assert!(!failure.error.status_code_is_synthesized);
    assert!(
        matches!(decode(b"!"),Err(ReplyError::Parent(TransformResponseError::Json(error))) if error.status_code==429)
    );
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::from(["gpt-4".to_owned()]),
        text_models: BTreeSet::new(),
    }
}

fn supported() {
    let config = Config::default();
    let names = config.supported_params("kimi-thinking-preview", &catalog());
    assert_eq!(
        names.join(" "),
        "frequency_penalty logit_bias logprobs top_logprobs max_tokens max_completion_tokens modalities prediction n presence_penalty seed stream stream_options temperature top_p tools tool_choice function_call max_retries extra_headers parallel_tool_calls audio web_search_options service_tier safety_identifier prompt_cache_key prompt_cache_retention store response_format"
    );
    let gpt = config.supported_params("gpt-4", &catalog());
    assert_eq!(gpt.last(), Some(&"user"));
    assert!(!gpt.contains(&"response_format"));
    assert_eq!(config.supported_params("kimi-k2.5", &catalog()), names);
}

fn mapping() {
    let models = BundledCatalog::default().get();
    let config = Config::default();
    let sources = Catalog {
        openai: &catalog(),
        models: &models,
    };
    let mut existing = serde_json::from_str::<Object>(r#"{"other":2,"stop":"existing"}"#).unwrap();
    let requested = serde_json::from_str::<Object>(r#"{"max_tokens":3,"max_completion_tokens":4,"tools":[],"tool_choice":"required","functions":[],"stop":"ignored","temperature":0.2,"n":2,"reasoning_effort":"low","bogus":true}"#).unwrap();
    config.map_params("kimi-thinking-preview", &requested, &mut existing, &sources);
    assert_eq!(existing,serde_json::from_str::<Object>(r#"{"other":2,"stop":"existing","max_tokens":4,"tools":[],"tool_choice":"required","temperature":0.3,"n":2}"#).unwrap());
    let reasoning =
        serde_json::from_str::<Object>(r#"{"reasoning_effort":{"effort":"high"},"temperature":1}"#)
            .unwrap();
    config.map_params("kimi-k2.5", &reasoning, &mut existing, &sources);
    assert!(!existing.contains_key("reasoning_effort"));
    assert!(!existing.contains_key("temperature"));
}

#[rstest]
#[case::cap("1.01", 2, "1")]
#[case::at_cap("1", 2, "1")]
#[case::floor("0.29", 2, "0.3")]
#[case::at_floor("0.3", 2, "0.3")]
#[case::single("0", 1, "0")]
fn temperature(#[case] value: &str, #[case] count: u32, #[case] expected: &str) {
    let config = Config::default();
    let requested =
        serde_json::from_str(&format!(r#"{{"temperature":{value},"n":{count}}}"#)).unwrap();
    let mut result = Object::new();
    config.map_params(
        "k",
        &requested,
        &mut result,
        &Catalog {
            openai: &catalog(),
            models: &ModelCatalog::default(),
        },
    );
    assert_eq!(
        result["temperature"],
        serde_json::from_str::<Json>(expected).unwrap()
    );
}
