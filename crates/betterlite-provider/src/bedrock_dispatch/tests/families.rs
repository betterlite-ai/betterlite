#![cfg(test)]

use super::super::mapping::{family_names, map_family};
use super::super::selection::Probe;
use super::super::{BedrockChatPrepared, gateway::Carried, reply, transform::Inputs};
use super::execution::{deployment, prepare};
use super::{Globals, Tag, call, catalog, compose};
use crate::prepared::PreparedRequest;
use betterlite_anthropic::anthropic_capability_catalog::DropParams;
use betterlite_bedrock::model_routes::{ParamMap, ParamValue};
use betterlite_context::chat_config_selection::facts::ModelFamilyProbe as _;
use betterlite_http::proxy::UpstreamResponse;
use http::HeaderMap;
use rstest::rstest;

#[rstest]
#[case::titan("amazon.titan", Tag::Titan)]
#[case::meta("meta.foo", Tag::Llama)]
#[case::llama("llama.foo", Tag::Llama)]
#[case::ai21("ai21.foo", Tag::Ai21)]
#[case::cohere("cohere.foo", Tag::Cohere)]
#[case::mistral("mistral.foo", Tag::Mistral)]
#[case::deepseek("deepseek_r1.foo", Tag::DeepSeekR1)]
#[case::moonshot("moonshot.foo", Tag::Moonshot)]
#[case::nova("amazon.nova", Tag::Nova)]
#[case::qwen3("qwen3.foo", Tag::Qwen3)]
#[case::qwen2("qwen2.foo", Tag::Qwen2)]
#[case::twelvelabs("twelvelabs.foo", Tag::TwelveLabs)]
#[case::mantle("mantle/foo", Tag::Mantle)]
#[case::converse_like("converse_like/foo", Tag::Converse)]
fn family_tag(#[case] model: &str, #[case] expected: Tag) {
    let answer = compose(call(model), &Globals::default(), &catalog()).unwrap();
    assert_eq!(answer.tag, expected);
}

#[rstest]
#[case::generic(Tag::Invoke, "max_completion_tokens", "max_tokens", false)]
#[case::pegasus(Tag::TwelveLabs, "max_completion_tokens", "maxOutputTokens", true)]
#[case::deepseek(Tag::DeepSeekR1, "max_tokens", "max_gen_len", true)]
#[case::llama(Tag::Llama, "max_tokens", "max_gen_len", true)]
#[case::titan(Tag::Titan, "max_tokens", "maxTokenCount", true)]
fn token_limit(
    #[case] tag: Tag,
    #[case] source: &str,
    #[case] destination: &str,
    #[case] temperature: bool,
) {
    let names = family_names(tag);
    assert!(names.contains(&source));
    assert_eq!(names.contains(&"temperature"), temperature);
    let value = ParamValue::Number(serde_json::Number::from(7_u32));
    let requested = ParamMap::from([(source.to_owned(), value.clone())]);
    let drop_flags = DropParams {
        global: false,
        call: false,
    };
    let mapped = map_family(tag, "test", requested, ParamMap::new(), drop_flags).unwrap();
    assert_eq!(mapped, ParamMap::from([(destination.to_owned(), value)]));
}

#[test]
fn family_probe() {
    assert!(family_names(Tag::AgentCore).is_empty());
    let mut models = catalog();
    models.chat_models.insert("o3".to_owned());
    let probe = Probe { catalog: &models };
    assert!(probe.openai_o_series("o3"));
    assert!(!probe.openai_o_series("o4"));
    assert!(probe.openai_catalog_model("o3"));
    assert!(!probe.openai_catalog_model("unknown"));
    assert!(probe.openai_gpt_5("gpt-5"));
    assert!(!probe.openai_gpt_5("gpt-5-chat"));
    assert!(probe.azure_gpt_5("gpt5_series"));
    assert!(!probe.azure_gpt_5("gpt-5-chat"));
}

#[tokio::test]
async fn deepseek_invoke_reply() {
    let mut target = deployment();
    target.model = "invoke/deepseek_r1/deepseek.r1-v1:0".to_owned();
    let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepare(&target, false) else {
        panic!("missing Bedrock request")
    };
    let (shared, runtime, index) = target.bedrock().unwrap();
    let inputs = Inputs {
        runtime,
        index,
        chat: &inner.chat,
        call: &inner.completion,
        deployment: &target,
    };
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"generation":"why</think>answer","stop_reason":"stop","prompt_token_count":1,"generation_token_count":2}"#.to_vec(),
    };
    let data = serde_json::from_str(r#"{"prompt":"hello<think>"}"#).unwrap();
    let decoded = reply::decode(&inputs, shared, &raw, data, &Carried::default())
        .await
        .unwrap();
    let text = String::from_utf8(decoded).unwrap();
    assert!(text.contains(r#""reasoning_content":"why""#), "{text}");
    assert!(text.contains(r#""content":"answer""#), "{text}");
}
