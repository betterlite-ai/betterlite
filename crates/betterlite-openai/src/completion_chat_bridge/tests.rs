#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::Arc;

use super::reasoning::{Capabilities, KeyCache, Reasoning};
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use secrecy::SecretString;
use serde_json::{Number, Value};

use super::answer::{
    chat_completion_body, text_answer_body, text_completion_body, text_completion_response,
};
use super::openai::prepare;
use super::overrides::{apply_openai, take_openai};
use super::{ChatEndpoint, chat_endpoint, chat_request, text_endpoint_model, text_request};
use crate::chat::deployment::{ChatDeployment, OpenAiDefaults, Provider};
use crate::chat::response::ChatResponse;
use crate::chat::{ChatRequest, Role};
use crate::text_completion_request::CompletionRequest;
use crate::text_completion_response::CompletionResponse;

mod reasoning;

fn deployment(model: &str) -> ChatDeployment {
    let listed = ModelDeployment {
        model_name: String::from("g"),
        litellm_params: LiteLlmParams {
            ssl_verify: None,
            model: Some(model.to_owned()),
            api_base: Some(String::from("http://127.0.0.1:9/v1")),
            api_key: Some(SecretString::from("configured-key")),
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo::default(),
    };
    ChatDeployment::resolve(&listed, &OpenAiDefaults::default()).expect("deployment")
}

// a provider whose identity resolution refused it, the way a text-completion prefix resolves today
fn unsupported(model: &str) -> ChatDeployment {
    let mut deployment = deployment("openai/gpt-4o");
    model.clone_into(&mut deployment.litellm_model);
    deployment.provider = Provider::Unsupported {
        model: model.to_owned(),
    };
    deployment
}

fn chat(body: &str) -> ChatRequest {
    ChatRequest::parse(body.as_bytes()).expect("chat request")
}

fn completion(body: &str) -> CompletionRequest {
    CompletionRequest::parse(body.as_bytes()).expect("completion request")
}

fn response(body: &str) -> CompletionResponse {
    serde_json::from_str(body).expect("completion response")
}

fn fixture(text: &str) -> Value {
    serde_json::from_str(text).expect("json fixture")
}

fn bundled_text_models() -> BTreeSet<String> {
    let store = CatalogStore::bundled();
    store
        .model_sets(&store.load())
        .openai_text_completion
        .clone()
}

const TEXT_MAP: &str =
    r#"{"my-instruct": {"litellm_provider": "text-completion-openai", "mode": "completion"}}"#;

#[test]
fn completion_chat_bridge_follows_a_swapped_cost_map() {
    let store = CatalogStore::default();
    let instruct = unsupported("my-instruct");
    let before = store.model_sets(&store.load());
    assert_eq!(
        chat_endpoint(&instruct, &before.openai_text_completion),
        ChatEndpoint::Chat
    );
    let parsed = ModelCatalog::parse(TEXT_MAP.as_bytes(), UnknownFields::Reject).expect("text map");
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(parsed))));
    let listed = store.model_sets(&store.load());
    assert_eq!(
        chat_endpoint(&instruct, &listed.openai_text_completion),
        ChatEndpoint::Text { convert: true }
    );
    assert_eq!(
        text_endpoint_model(&instruct, &listed.openai_text_completion),
        Some(String::from("my-instruct"))
    );
    // add_known_models only adds, so a map that drops the model keeps it on the text endpoint
    store.store(Arc::default());
    let dropped = store.model_sets(&store.load());
    assert_eq!(
        chat_endpoint(&instruct, &dropped.openai_text_completion),
        ChatEndpoint::Text { convert: true }
    );
}

#[test]
fn an_ordinary_chat_model_stays_on_the_chat_endpoint() {
    let texts = bundled_text_models();
    assert_eq!(
        chat_endpoint(&deployment("openai/gpt-4o"), &texts),
        ChatEndpoint::Chat
    );
    assert_eq!(
        text_endpoint_model(&deployment("openai/gpt-4o"), &texts),
        None
    );
}

#[test]
fn a_text_completion_prefix_selects_the_converting_text_endpoint() {
    let texts = bundled_text_models();
    let prefixed = unsupported("text-completion-openai/oracle-text");
    assert_eq!(
        chat_endpoint(&prefixed, &texts),
        ChatEndpoint::Text { convert: true }
    );
    assert_eq!(
        text_endpoint_model(&prefixed, &texts),
        Some(String::from("oracle-text"))
    );
    let codestral = unsupported("text-completion-codestral/oracle-text");
    assert_eq!(
        chat_endpoint(&codestral, &texts),
        ChatEndpoint::Text { convert: true }
    );
    assert_eq!(
        text_endpoint_model(&codestral, &texts),
        Some(String::from("oracle-text"))
    );
    let inception = unsupported("text-completion-inception/oracle-text");
    assert_eq!(
        chat_endpoint(&inception, &texts),
        ChatEndpoint::Text { convert: true }
    );
    assert_eq!(
        text_endpoint_model(&inception, &texts),
        Some(String::from("oracle-text"))
    );
}

#[test]
fn a_bare_text_completion_model_selects_the_converting_text_endpoint() {
    let texts = bundled_text_models();
    let instruct = unsupported("gpt-3.5-turbo-instruct");
    assert_eq!(
        chat_endpoint(&instruct, &texts),
        ChatEndpoint::Text { convert: true }
    );
    assert_eq!(
        text_endpoint_model(&instruct, &texts),
        Some(String::from("gpt-3.5-turbo-instruct"))
    );
    // babbage-002 is in the set, so an untagged deployment converts like text-completion-openai does
    let babbage = unsupported("babbage-002");
    assert_eq!(
        chat_endpoint(&babbage, &texts),
        ChatEndpoint::Text { convert: true }
    );
    // an untagged fine-tuned model is in the set too, so completion()'s own provider converts its answer
    let bare_ft = unsupported("ft:babbage-002");
    assert_eq!(
        chat_endpoint(&bare_ft, &texts),
        ChatEndpoint::Text { convert: true }
    );
    // a model outside the set stays on the chat endpoint
    assert_eq!(
        chat_endpoint(&unsupported("some-unknown-model"), &texts),
        ChatEndpoint::Chat
    );
}

#[test]
fn the_fine_tuned_models_select_the_raw_text_endpoint() {
    let texts = bundled_text_models();
    let babbage = deployment("openai/ft:babbage-002");
    assert_eq!(
        chat_endpoint(&babbage, &texts),
        ChatEndpoint::Text { convert: false }
    );
    assert_eq!(
        text_endpoint_model(&babbage, &texts),
        Some(String::from("ft:babbage-002"))
    );
    let davinci = deployment("openai/ft:davinci-002");
    assert_eq!(
        chat_endpoint(&davinci, &texts),
        ChatEndpoint::Text { convert: false }
    );
    assert_eq!(
        text_endpoint_model(&davinci, &texts),
        Some(String::from("ft:davinci-002"))
    );
    let unresolved = unsupported("openai/ft:babbage-002");
    assert_eq!(
        text_endpoint_model(&unresolved, &texts),
        Some(String::from("ft:babbage-002"))
    );
}

#[test]
fn a_stream_carries_the_usage_option_the_proxy_injects() {
    let request =
        chat(r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"stream":true}"#);
    let built = text_request(&deployment("openai/gpt-4o"), &request, "gpt-4o").expect("request");
    assert_eq!(built.model.as_deref(), Some("gpt-4o"));
    assert_eq!(
        built.messages,
        Some(vec![fixture(r#"{"role": "user", "content": "hi"}"#)])
    );
    assert_eq!(
        built.optional_params.get("stream"),
        Some(&Value::Bool(true))
    );
    assert_eq!(
        built.optional_params.get("stream_options"),
        Some(&fixture(r#"{"include_usage": true}"#))
    );
    assert!(!built.optional_params.contains_key("messages"));
    assert!(!built.optional_params.contains_key("model"));
}

#[test]
fn a_client_usage_choice_is_kept_and_a_non_stream_sends_an_explicit_false() {
    let kept = chat(
        r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    );
    let streaming_built =
        text_request(&deployment("openai/gpt-4o"), &kept, "gpt-4o").expect("request");
    assert_eq!(
        streaming_built.optional_params.get("stream_options"),
        Some(&fixture(r#"{"include_usage": false}"#))
    );
    let buffered = chat(r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#);
    let buffered_built =
        text_request(&deployment("openai/gpt-4o"), &buffered, "gpt-4o").expect("request");
    assert_eq!(
        buffered_built.optional_params.get("stream"),
        Some(&Value::Bool(false))
    );
    assert!(
        !buffered_built
            .optional_params
            .contains_key("stream_options")
    );
    assert_eq!(buffered_built.optional_params.get("model"), None);
    // a non-stream request keeps a caller's stream_options the way LiteLLM's text handler forwards it
    let buffered_options = chat(
        r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"stream_options":{"include_usage":false}}"#,
    );
    let options_built =
        text_request(&deployment("openai/gpt-4o"), &buffered_options, "gpt-4o").expect("request");
    assert_eq!(
        options_built.optional_params.get("stream_options"),
        Some(&fixture(r#"{"include_usage": false}"#))
    );
}

// With general_settings.always_include_stream_usage off the proxy leaves an empty options object alone, so the text endpoint gets no usage request.
#[test]
fn an_empty_options_object_asks_for_no_usage() {
    let empty = chat(
        r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{}}"#,
    );
    let built = text_request(
        &unsupported("text-completion-openai/oracle-text"),
        &empty,
        "oracle-text",
    )
    .expect("request");
    assert_eq!(
        built.optional_params.get("stream_options"),
        Some(&fixture(r#"{"include_usage": false}"#))
    );
}

#[test]
fn control_kwargs_and_internal_keys_stay_off_the_provider_body() {
    let request = chat(
        r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"stream_chunk_size":5,"_hidden":true,"temperature":0.5}"#,
    );
    let built = text_request(&deployment("openai/gpt-4o"), &request, "gpt-4o").expect("request");
    assert!(
        !built.optional_params.contains_key("stream_chunk_size"),
        "stream_chunk_size leaked"
    );
    assert!(
        !built.optional_params.contains_key("_hidden"),
        "_hidden leaked"
    );
    assert_eq!(
        built.optional_params.get("temperature"),
        Some(&Value::from(0.5_f64))
    );
}

#[test]
fn one_user_message_per_prompt_string() {
    let single = chat_request(&completion(r#"{"model":"m","prompt":"hello"}"#)).expect("chat");
    assert_eq!(single.messages.len(), 1);
    assert_eq!(single.messages[0].role, Role::User);
    assert_eq!(
        serde_json::to_value(&single.messages[0].content).expect("content"),
        Value::from("hello")
    );
    let many = chat_request(&completion(r#"{"model":"m","prompt":["a","b"]}"#)).expect("chat");
    assert_eq!(many.messages.len(), 2);
    assert_eq!(many.model.as_deref(), Some("m"));
    // the chat endpoint streams only when the completion request asked for a stream
    assert!(!many.stream);
    let streaming =
        chat_request(&completion(r#"{"model":"m","prompt":"hi","stream":true}"#)).expect("chat");
    assert!(streaming.stream);
}

#[test]
fn a_token_prompt_and_an_unmapped_prompt_fail_before_the_call() {
    let tokens = chat_request(&completion(r#"{"model":"m","prompt":[1,2]}"#)).expect_err("tokens");
    assert_eq!(tokens.status, 400);
    assert_eq!(tokens.error_type.as_deref(), Some("invalid_request_error"));
    let empty = completion(r#"{"model":"m","prompt":[]}"#);
    let failure = chat_request(&empty).expect_err("unmapped");
    assert_eq!(failure.status, 500);
    assert_eq!(failure.error_type, None);
    assert_eq!(
        failure.message,
        "Unmapped prompt format. Your prompt is neither a list of strings nor a string."
    );
}

#[test]
fn the_text_logprob_choices_reach_the_chat_call() {
    let request = completion(
        r#"{"model":"m","prompt":"hi","logit_bias":{"50256":-100},"logprobs":2,"top_logprobs":3}"#,
    );
    let chat = chat_request(&request).expect("chat");
    assert_eq!(
        chat.passthrough.get("logit_bias"),
        Some(&fixture(r#"{"50256": -100}"#))
    );
    assert_eq!(chat.passthrough.get("logprobs"), Some(&Value::from(2_i64)));
    assert_eq!(
        chat.passthrough.get("top_logprobs"),
        Some(&Value::from(3_i64))
    );
    // the typed flag stays empty, so one logprobs value is written and it is the text request's depth
    assert_eq!(chat.logprobs, None);
    let value = serde_json::to_value(&chat).expect("json");
    assert_eq!(value.get("logprobs"), Some(&Value::from(2_i64)));
    let plain = chat_request(&completion(r#"{"model":"m","prompt":"hi"}"#)).expect("chat");
    assert!(!plain.passthrough.contains_key("logit_bias"));
    assert!(!plain.passthrough.contains_key("logprobs"));
    assert!(!plain.passthrough.contains_key("top_logprobs"));
}

#[test]
fn the_guided_params_reach_the_chat_call_in_extra_body() {
    let request = completion(r#"{"model":"m","prompt":"hi","guided_choice":["a","b"]}"#);
    let chat = chat_request(&request).expect("chat");
    assert_eq!(
        chat.passthrough.get("extra_body"),
        Some(&fixture(r#"{"guided_choice": ["a", "b"]}"#))
    );
    let plain = chat_request(&completion(r#"{"model":"m","prompt":"hi"}"#)).expect("chat");
    assert!(!plain.passthrough.contains_key("extra_body"));
}

#[test]
fn logging_metadata_and_prompt_retention_stay_local() {
    let request = completion(
        r#"{"model":"m","prompt":"hi","metadata":{"trace":"local"},"prompt_cache_key":"cache-key","prompt_cache_retention":"24h","allowed_openai_params":["metadata","prompt_cache_retention"]}"#,
    );
    let chat = chat_request(&request).unwrap();
    assert_eq!(chat.passthrough["prompt_cache_key"], "cache-key");
    assert!(!chat.passthrough.contains_key("metadata"));
    assert!(!chat.passthrough.contains_key("prompt_cache_retention"));
}

#[test]
fn typed_body_overrides_join_the_openai_chat() {
    let request = completion(
        r#"{
          "model":"routed","prompt":"hi","temperature":0.5,"n":1,
          "extra_body":{"temperature":1,"top_p":0,"presence_penalty":-1,"frequency_penalty":2,
          "n":2,"max_tokens":20,"seed":45,"user":"alice","stop":"end","service_tier":"flex",
          "stream":true,"max_completion_tokens":21}
        }"#,
    );
    let mut expected = request.passthrough["extra_body"].clone();
    expected.as_object_mut().unwrap().remove("stream");
    let mut chat = chat_request(&request).unwrap();
    let staged = take_openai(&mut chat.passthrough, &[]);
    assert_eq!(chat.temperature, request.temperature);
    assert_eq!(chat.choice_count, Some(1));
    assert_eq!(chat.passthrough["extra_body"], fixture("{}"));
    let mut body = br#"{"temperature":0.5,"n":1}"#.to_vec();
    apply_openai(
        &mut body,
        request.logprobs,
        serde_json::from_value(staged).unwrap(),
    )
    .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
    assert!(!chat.stream);
    assert!(!chat.passthrough.contains_key("stream"));
}

#[test]
fn deployment_drops_apply_before_openai_overrides() {
    let request = completion(
        r#"{"model":"routed","prompt":"hi","temperature":1,"extra_body":{"temperature":0,"seed":32,"top_p":1}}"#,
    );
    let drops = ["extra_body.temperature".to_owned(), "seed".to_owned()];
    let mut chat = chat_request(&request).unwrap();
    let staged = take_openai(&mut chat.passthrough, &drops);
    assert_eq!(chat.temperature, Some(Number::from(1_i64)));
    assert_eq!(chat.seed, None);
    assert_eq!(chat.top_p, None);
    assert_eq!(staged, fixture(r#"{"top_p":1}"#));
}

#[test]
fn openai_overrides_reject_routing_controls() {
    let mut request = completion(r#"{"model":"routed","prompt":"hi"}"#);
    request.passthrough.insert(
        "_text_openai_overrides".to_owned(),
        fixture(r#"{"api_base":"hidden","model":"hidden","user":"alice"}"#),
    );
    let mut chat = chat_request(&request).unwrap();
    assert!(!chat.passthrough.contains_key("_text_openai_overrides"));
    assert!(take_openai(&mut chat.passthrough, &[]).is_null());
    assert_eq!(chat.user, None);
    assert_eq!(chat.model.as_deref(), Some("routed"));
    assert!(!chat.passthrough.contains_key("api_base"));
    assert!(!chat.passthrough.contains_key("model"));
}

async fn logprobs_flag(
    target: &ChatDeployment,
    call_drop: Option<bool>,
    supported: &[&str],
) -> Result<Option<bool>, String> {
    let source = Arc::new(CatalogSnapshot::default());
    let flags = Capabilities::live(&source, &KeyCache::default());
    let config = Reasoning::for_model("o3-mini", flags, None);
    let mut request = chat(r#"{"model":"routed","messages":[{"role":"user","content":"hi"}]}"#);
    let fields = &mut request.passthrough;
    fields.insert("logprobs".to_owned(), Value::from(3_i64));
    if let Some(flag) = call_drop {
        fields.insert("drop_params".to_owned(), Value::Bool(flag));
    }
    let listed: Vec<String> = supported.iter().copied().map(str::to_owned).collect();
    prepare(&mut request, target, &config, &[], |_| Some(listed.clone()))
        .await
        .map_err(|error| error.to_string())?;
    assert!(!request.passthrough.contains_key("logprobs"));
    Ok(request.logprobs)
}

#[tokio::test]
async fn logprobs_uses_deployment_and_global_drop_settings() {
    let mut target = deployment("openai/o3-mini");
    target.drop_policy.drop_params = Some(true);
    assert_eq!(logprobs_flag(&target, None, &[]).await, Ok(None));
    let error = logprobs_flag(&target, Some(false), &[]).await.unwrap_err();
    assert!(error.contains("logprobs"), "{error}");
    target.global_drop_params = true;
    assert_eq!(logprobs_flag(&target, Some(false), &[]).await, Ok(None));
    let kept = logprobs_flag(&target, Some(false), &["logprobs"]).await;
    assert_eq!(kept, Ok(Some(true)));
}

#[test]
fn best_of_and_echo_reach_the_chat_call() {
    let request = completion(
        r#"{"model":"m","prompt":"hi","best_of":2,"echo":false,"additional_drop_params":["echo"],"allowed_openai_params":[]}"#,
    );
    let chat = chat_request(&request).expect("chat");
    assert_eq!(chat.passthrough.get("best_of"), Some(&Value::from(2_i64)));
    assert_eq!(chat.passthrough.get("echo"), Some(&Value::Bool(false)));
    let drops = chat.passthrough.get("additional_drop_params");
    assert_eq!(drops, Some(&fixture(r#"["echo"]"#)));
    let allowed = chat.passthrough.get("allowed_openai_params");
    assert_eq!(allowed, Some(&fixture("[]")));
    let nulls = completion(r#"{"model":"m","prompt":"hi","best_of":null,"echo":null}"#);
    let plain = chat_request(&nulls).expect("chat");
    assert!(!plain.passthrough.contains_key("best_of"));
    assert!(!plain.passthrough.contains_key("echo"));
    assert!(!plain.passthrough.contains_key("allowed_openai_params"));
}

#[test]
fn a_parameter_the_text_config_does_not_support_is_a_400() {
    let request = chat(
        r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"max_completion_tokens":4}"#,
    );
    let Err(failure) = text_request(&deployment("openai/gpt-4o"), &request, "gpt-4o") else {
        panic!("max_completion_tokens must be refused");
    };
    assert_eq!(failure.status, 400);
    assert_eq!(failure.error_type.as_deref(), Some("invalid_request_error"));
    assert_eq!(failure.param, None);
}

#[test]
fn functions_keep_their_place_in_the_chat_passthrough() {
    let request = completion(
        r#"{"model":"m","prompt":"hi","functions":[{"name":"f","parameters":{"type":"object"}}]}"#,
    );
    let chat = chat_request(&request).expect("chat");
    let Some(functions) = chat.passthrough.get("functions") else {
        panic!("functions left the chat passthrough");
    };
    assert_eq!(functions.pointer("/0/name"), Some(&Value::from("f")));
}

#[test]
fn the_chat_route_drops_the_nulls_of_a_converted_text_answer() {
    let text = response(
        r#"{"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"upstream","choices":[{"text":"Hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5,"completion_tokens_details":null,"prompt_tokens_details":null},"system_fingerprint":null}"#,
    );
    let body = chat_completion_body(&text, 1_794_865_546, Some("client-model")).expect("body");
    let value: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(
        value,
        fixture(
            r#"{"id": "cmpl-1", "created": 1794865546, "model": "client-model", "object": "chat.completion", "choices": [{"finish_reason": "stop", "index": 0, "message": {"content": "Hello", "role": "assistant"}}], "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}"#
        )
    );
}

#[test]
fn the_fine_tuned_answer_keeps_its_text_shape_with_the_client_model() {
    let text = response(
        r#"{"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"upstream","choices":[{"text":"Hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5},"system_fingerprint":null}"#,
    );
    let body = text_completion_body(&text, Some("ft-babbage")).expect("body");
    let value: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(value.get("object"), Some(&Value::from("text_completion")));
    assert_eq!(value.get("model"), Some(&Value::from("ft-babbage")));
    assert_eq!(value.get("system_fingerprint"), None);
    assert_eq!(
        value.pointer("/choices/0/text"),
        Some(&Value::from("Hello"))
    );
}

// The text route's chat-deployment answer keeps its null fields but writes no system fingerprint
#[test]
fn the_text_answer_keeps_its_nulls_but_never_a_null_system_fingerprint() {
    let text = response(
        r#"{"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"upstream","choices":[{"text":"Hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5},"system_fingerprint":null}"#,
    );
    let body = text_answer_body(&text).expect("body");
    let value: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(value.get("object"), Some(&Value::from("text_completion")));
    assert_eq!(value.get("model"), Some(&Value::from("upstream")));
    assert_eq!(
        value.pointer("/choices/0/text"),
        Some(&Value::from("Hello"))
    );
    assert_eq!(
        value.pointer("/usage/total_tokens"),
        Some(&Value::from(5_i64))
    );
    // the route writes the response's own null logprobs and drops only the null fingerprint
    assert_eq!(value.pointer("/choices/0/logprobs"), Some(&Value::Null));
    assert_eq!(value.get("system_fingerprint"), None);
}

#[test]
fn a_chat_answer_becomes_the_text_response_the_route_writes() {
    let chat: ChatResponse = serde_json::from_str(
        r#"{"id":"chatcmpl-1","object":"chat.completion","created":1700000000,"model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
    )
    .expect("chat response");
    let converted = text_completion_response(chat);
    assert_eq!(converted.object, "text_completion");
    assert_eq!(converted.created, 1_700_000_000);
    assert_eq!(converted.choices[0].text.as_deref(), Some("Hello"));
    assert_eq!(converted.choices[0].logprobs, None);
    assert_eq!(
        converted.usage.as_ref().map(|usage| usage.total_tokens),
        Some(5)
    );
    assert_eq!(converted.system_fingerprint, None);
}
