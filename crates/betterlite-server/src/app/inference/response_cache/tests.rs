#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_cache::backend::memory::MemoryCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::cache_key::request::CacheKeyRequest;
use betterlite_cache::cache_key::value::KeyValue;
use betterlite_cache::configuration::cache::{Backend, Cache};
use betterlite_cache::embedding_merge::response::{CachedEmbeddingResponse, Embedding};
use betterlite_cache::embedding_merge::usage::Usage;
use betterlite_cache::envelope::request::EnvelopeRequest;
use betterlite_cache::replay::{CacheHit, ReplayRequest, Replayed, replay_cached_result};
use betterlite_cache::types::cache_type::{CacheMode, LiteLlmCacheType};
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_cache::types::control::DynamicCacheControl;
use betterlite_cache::types::embedding::EmbeddingPayload;
use betterlite_cache::types::semantic::SemanticCacheScope;
use betterlite_cache::write_completion::result::CacheableResult;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_core::operation::embedding::provider_index;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::embedding::{
    EmbeddingRecord, EmbeddingResponse, EmbeddingUsage, EmbeddingVector, PromptTokensDetails,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_setup::RequestMap;
use chrono::Utc;
use rstest::rstest;
use serde_json::Number;

use super::embedding::{client_answer, merged_answer, stored_embeddings};
use super::facade::slot_facade;
use super::kwargs::{call_kwargs, formed_kwargs};
use super::replay::{AnswerShape, CachedAnswer, GatewayReplay};
use super::stored_chat;

pub(crate) fn deployment() -> ChatDeployment {
    let yaml = "model_list:\n  - model_name: cached-group\n    litellm_params:\n      model: openai/up\n      api_base: http://upstream.test\n";
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    ChatDeployment::resolve(
        config.model_list.first().unwrap(),
        &OpenAiDefaults::default(),
    )
    .unwrap()
}

fn data(body: &str) -> JsonMap {
    serde_json::from_str(body).unwrap()
}

fn text(value: &str) -> KeyValue {
    KeyValue::String(value.to_owned())
}

#[test]
fn kwargs_put_the_group_in_metadata_and_keep_the_deployment_model() {
    let body =
        data(r#"{"model":"cached-group","messages":[],"metadata":{"user_api_key":"hashed"}}"#);
    let kwargs = call_kwargs(&deployment(), &body, Some("messages"), true).unwrap();
    assert_eq!(kwargs.get("model"), Some(&text("openai/up")));
    assert_eq!(kwargs.get("caching"), Some(&KeyValue::Bool(true)));
    let Some(KeyValue::Object(metadata)) = kwargs.get("metadata") else {
        panic!("the kwargs carry no metadata object");
    };
    assert_eq!(metadata.get("model_group"), Some(&text("cached-group")));
    assert_eq!(metadata.get("user_api_key"), Some(&text("hashed")));
}

#[rstest]
#[case::client_off(r#"{"messages":[],"caching":false}"#, true, false)]
#[case::router_off(r#"{"messages":[]}"#, false, false)]
#[case::router_on(r#"{"messages":[]}"#, true, true)]
fn kwargs_let_the_client_caching_win(
    #[case] body: &str,
    #[case] router: bool,
    #[case] expected: bool,
) {
    let kwargs = call_kwargs(&deployment(), &data(body), Some("messages"), router).unwrap();
    assert_eq!(kwargs.get("caching"), Some(&KeyValue::Bool(expected)));
}

#[test]
fn kwargs_keep_the_router_order_for_the_key() {
    let body = data(r#"{"model":"cached-group","temperature":0.5,"messages":[],"stream":true}"#);
    let kwargs = call_kwargs(&deployment(), &body, Some("messages"), false).unwrap();
    let names: Vec<&str> = kwargs.keys().map(String::as_str).collect();
    // the route holds the request in serde_json's Map and that map sorts its keys, so the request's own fields come in name order (docs/deviations/B9560.yaml)
    assert_eq!(
        names,
        [
            "model",
            "api_base",
            "messages",
            "caching",
            "stream",
            "temperature",
            "metadata"
        ]
    );
}

#[test]
fn formed_kwargs_keep_the_router_order() {
    let args: RequestMap = serde_json::from_str(
        r#"{"model":"anthropic/claude-sonnet-4-20250514","api_base":"http://upstream","caching":true,"max_tokens":16,"messages":[],"stream":true}"#,
    )
    .unwrap();
    let (model, kwargs) = formed_kwargs(&args).unwrap();
    assert_eq!(model, "anthropic/claude-sonnet-4-20250514");
    let names: Vec<&str> = kwargs.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "model",
            "api_base",
            "caching",
            "max_tokens",
            "messages",
            "stream"
        ]
    );
}

pub(crate) fn chat_dict(content: &str) -> CacheValue {
    let message = BTreeMap::from([
        ("role".to_owned(), CacheValue::Text("assistant".to_owned())),
        ("content".to_owned(), CacheValue::Text(content.to_owned())),
    ]);
    let choice = BTreeMap::from([
        ("index".to_owned(), CacheValue::Integer(0)),
        ("message".to_owned(), CacheValue::Object(message)),
        (
            "finish_reason".to_owned(),
            CacheValue::Text("stop".to_owned()),
        ),
    ]);
    let usage = BTreeMap::from([
        ("prompt_tokens".to_owned(), CacheValue::Integer(3)),
        ("completion_tokens".to_owned(), CacheValue::Integer(2)),
        ("total_tokens".to_owned(), CacheValue::Integer(5)),
    ]);
    CacheValue::Object(BTreeMap::from([
        (
            "id".to_owned(),
            CacheValue::Text("chatcmpl-cached".to_owned()),
        ),
        (
            "object".to_owned(),
            CacheValue::Text("chat.completion".to_owned()),
        ),
        ("created".to_owned(), CacheValue::Integer(1_700_000_000)),
        ("model".to_owned(), CacheValue::Text("up".to_owned())),
        (
            "choices".to_owned(),
            CacheValue::Array(vec![CacheValue::Object(choice)]),
        ),
        ("usage".to_owned(), CacheValue::Object(usage)),
    ]))
}

fn replayed(value: CacheValue, stream: bool) -> Replayed<CachedAnswer> {
    let request = ReplayRequest {
        stream,
        converted_stream_requested: false,
        agentic_loop_depth: 0,
        model: "up",
        custom_llm_provider: None,
        elapsed: Duration::from_millis(2),
    };
    replay_cached_result(
        CacheHit::Stored(value),
        CachingSupportedCallType::Acompletion,
        &request,
        &GatewayReplay,
    )
    .unwrap()
}

#[test]
fn chat_hit_answers_the_stored_body_marked_as_a_hit() {
    let Replayed::Response(_, answer) = replayed(chat_dict("hello world"), false) else {
        panic!("a cached chat answer replays as a response");
    };
    let AnswerShape::Body(body) = answer.shape else {
        panic!("a non-streamed hit answers one body");
    };
    assert_eq!(
        body.get("id"),
        Some(&Json::Text("chatcmpl-cached".to_owned()))
    );
    assert_eq!(answer.hidden.get("cache_hit"), Some(&Json::Bool(true)));
    assert!(answer.hidden.contains_key("_response_ms"));
}

#[test]
fn chat_store_leaves_the_hidden_params_out() {
    let body = JsonObject::from([
        ("id".to_owned(), Json::Text("chatcmpl-1".to_owned())),
        ("_hidden_params".to_owned(), Json::Object(JsonObject::new())),
    ]);
    let stored = stored_chat(body);
    let CacheableResult::Chat(Json::Object(kept)) = stored else {
        panic!("a chat answer is stored as a chat result");
    };
    assert!(!kept.contains_key("_hidden_params"));
    assert!(kept.contains_key("id"));
}

fn first_choice(chunk: &JsonObject) -> &JsonObject {
    let Some(Json::List(choices)) = chunk.get("choices") else {
        panic!("a replayed chunk carries its choices");
    };
    let Some(Json::Object(choice)) = choices.first() else {
        panic!("a replayed chunk's first choice is an object");
    };
    choice
}

fn chunk_content(chunk: &JsonObject) -> Option<&Json> {
    let Some(Json::Object(delta)) = first_choice(chunk).get("delta") else {
        return None;
    };
    delta.get("content")
}

fn stream_chunks(content: &str) -> Vec<JsonObject> {
    let Replayed::Stream(answer) = replayed(chat_dict(content), true) else {
        panic!("a streamed request replays the cached answer as a stream");
    };
    let AnswerShape::Chunks(chunks) = answer.shape else {
        panic!("a streamed hit answers chunks");
    };
    chunks
}

#[rstest]
#[case::two_words("hello world", &["hello ", "world"])]
#[case::leading_space(" a  b ", &[" a  ", "b "])]
#[case::one_word("single", &["single"])]
fn stream_hit_splits_one_choice_into_words(#[case] content: &str, #[case] words: &[&str]) {
    let chunks = stream_chunks(content);
    let replayed: Vec<Option<&Json>> = chunks.iter().map(chunk_content).collect();
    let expected: Vec<Json> = words
        .iter()
        .map(|word| Json::Text((*word).to_owned()))
        .collect();
    assert_eq!(replayed, expected.iter().map(Some).collect::<Vec<_>>());
}

#[test]
fn stream_hit_finishes_and_counts_on_the_last_chunk_only() {
    let chunks = stream_chunks("hello world");
    let (Some(first), Some(last)) = (chunks.first(), chunks.last()) else {
        panic!("two words replay as two chunks");
    };
    assert_eq!(first_choice(first).get("finish_reason"), Some(&Json::Null));
    let stop = Json::Text("stop".to_owned());
    assert_eq!(first_choice(last).get("finish_reason"), Some(&stop));
    assert!(!first.contains_key("usage"));
    assert!(last.contains_key("usage"));
    assert_eq!(
        first.get("object"),
        Some(&Json::Text("chat.completion.chunk".to_owned()))
    );
}

fn floats(values: &[i64]) -> Vec<Number> {
    values.iter().map(|value| Number::from(*value)).collect()
}

fn cached_batch(data: Vec<Option<Embedding>>) -> CachedEmbeddingResponse {
    CachedEmbeddingResponse {
        model: Some("embed-up".to_owned()),
        data,
        usage: Some(Usage {
            prompt_tokens: 2,
            completion_tokens: 0,
            total_tokens: 2,
            prompt_tokens_details: None,
        }),
        hidden_params: HiddenParams::new(),
        response_headers: None,
    }
}

#[test]
fn embed_complete_hit_answers_a_list_of_embeddings() {
    let cached = cached_batch(vec![Some(Embedding {
        embedding: EmbeddingPayload::Vector(floats(&[1, 2])),
        index: 0,
    })]);
    let data = cached.data.into_iter().flatten().collect();
    let answer = client_answer(cached.model, data, &cached.usage.unwrap_or_default()).unwrap();
    assert_eq!(answer.object, "list");
    assert_eq!(answer.model, "embed-up");
    let [record] = answer.data.as_slice() else {
        panic!("one cached input answers one embedding");
    };
    assert_eq!(record.object, "embedding");
    assert_eq!(record.embedding, EmbeddingVector::Floats(floats(&[1, 2])));
    assert_eq!(answer.usage.prompt_tokens, 2);
}

#[test]
fn embed_partial_hit_fills_the_gaps_in_input_order() {
    let cached = cached_batch(vec![
        Some(Embedding {
            embedding: EmbeddingPayload::Vector(floats(&[1])),
            index: 0,
        }),
        None,
    ]);
    let fresh = EmbeddingResponse {
        object: "list".to_owned(),
        data: vec![EmbeddingRecord {
            object: "embedding".to_owned(),
            embedding: EmbeddingVector::Floats(floats(&[9])),
            index: 0,
        }],
        model: "embed-up".to_owned(),
        usage: EmbeddingUsage {
            prompt_tokens: 1,
            completion_tokens: 0,
            completion_tokens_details: None,
            prompt_tokens_details: None,
            total_tokens: 1,
        },
    };
    let merged = merged_answer(cached, &fresh, Utc::now()).unwrap();
    let indexes: Vec<u32> = merged.data.iter().map(|record| record.index).collect();
    assert_eq!(indexes, [0, 1]);
    let [_, filled] = merged.data.as_slice() else {
        panic!("two inputs answer two embeddings");
    };
    assert_eq!(filled.embedding, EmbeddingVector::Floats(floats(&[9])));
    assert_eq!(merged.usage.prompt_tokens, 3);
}

#[rstest]
#[case::score("-0.125", EmbeddingPayload::Score("-0.125".parse().unwrap()))]
#[case::zero("0", EmbeddingPayload::Score(Number::from(0_u32)))]
#[case::vector("[1,2]", EmbeddingPayload::Vector(floats(&[1, 2])))]
#[case::base64(r#""AAAB""#, EmbeddingPayload::Text("AAAB".to_owned()))]
fn cache_conversions_preserve_embedding_shape(
    #[case] wire: &str,
    #[case] payload: EmbeddingPayload,
) {
    let response: EmbeddingResponse = serde_json::from_str(&format!(
        r#"{{"object":"list","model":"embed-up","data":[{{"index":7,"object":"embedding","embedding":{wire}}}],"usage":{{"prompt_tokens":0,"total_tokens":0}}}}"#
    )).unwrap();
    let CacheableResult::Embedding(stored) = stored_embeddings(&response).unwrap() else {
        panic!("expected an embedding cache record");
    };
    assert_eq!(stored.data[0].embedding.as_ref(), Some(&payload));
    let item = Embedding {
        embedding: payload,
        index: 7,
    };
    let hit = client_answer(stored.model, vec![item], &Usage::default()).unwrap();
    assert_eq!(hit, response);
    let merged = merged_answer(cached_batch(vec![None]), &response, Utc::now()).unwrap();
    assert_eq!(merged.data[0].embedding, response.data[0].embedding);
}

#[test]
fn cached_score_preserves_the_provider_index() {
    let score = Embedding {
        embedding: EmbeddingPayload::Score(Number::from(0_u32)),
        index: 4_294_967_296,
    };
    let response = client_answer(None, vec![score], &Usage::default()).unwrap();
    assert_eq!(provider_index(&response.data[0]), 4_294_967_296);
    let CacheableResult::Embedding(stored) = stored_embeddings(&response).unwrap() else {
        panic!("expected an embedding cache record");
    };
    assert_eq!(stored.data[0].index, Some(4_294_967_296));
}

#[rstest]
#[case::both(r#"{"image_count":2,"query_count":1}"#, 5, 3)]
#[case::image(r#"{"image_count":2}"#, 5, 2)]
#[case::query(r#"{"query_count":1}"#, 3, 3)]
fn partial_hit_sums_zero_token_details_once(
    #[case] counts: &str,
    #[case] images: u64,
    #[case] queries: u64,
) {
    let mut cached = cached_batch(vec![None]);
    cached.usage = Some(Usage {
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens: 0,
        prompt_tokens_details: Some(serde_json::from_str(counts).unwrap()),
    });
    let fresh: EmbeddingResponse = serde_json::from_str(
        r#"{"object":"list","model":"embed-up","data":[{"index":0,"object":"embedding","embedding":[1]}],
        "usage":{"prompt_tokens":0,"total_tokens":0,"prompt_tokens_details":{"image_count":3,"query_count":2,"cached_tokens":1,"audio_tokens":4}}}"#
    ).unwrap();
    let merged = merged_answer(cached, &fresh, Utc::now()).unwrap();
    assert_eq!(merged.usage.total_tokens, 0);
    let Some(PromptTokensDetails::Billed(details)) = merged.usage.prompt_tokens_details else {
        panic!("merged usage must include billed units");
    };
    assert_eq!(details.image_count, Some(images));
    assert_eq!(details.query_count, Some(queries));
    assert_eq!(details.cached_tokens, Some(1));
    assert_eq!(details.audio_tokens, Some(4));
    let wire = serde_json::to_value(details).unwrap();
    assert_eq!(wire.get("text_tokens"), Some(&JsonValue::Null));
    assert_eq!(wire.get("image_tokens"), Some(&JsonValue::Null));
    assert_eq!(wire.get("video_tokens"), Some(&JsonValue::Null));
}

pub(crate) fn cache_over(backend: Backend, cache_type: LiteLlmCacheType) -> Arc<Cache> {
    Arc::new(Cache {
        backend,
        cache_type,
        namespace: None,
        redis_flush_size: None,
        ttl: None,
        mode: CacheMode::DefaultOn,
        supported_call_types: vec![CachingSupportedCallType::Acompletion],
        semantic_cache_scope: SemanticCacheScope::Key,
    })
}

pub(crate) fn memory_cache() -> Arc<Cache> {
    let operations = LocalMemoryOps::new(1024, Arc::new(|| 0.0_f64)).unwrap();
    let backend = Backend::Memory(Box::new(MemoryCache { operations }));
    cache_over(backend, LiteLlmCacheType::Local)
}

fn keyed(key: &str) -> EnvelopeRequest {
    EnvelopeRequest {
        cache_key: Some(key.to_owned()),
        key: CacheKeyRequest {
            params: Vec::new(),
            metadata: None,
            litellm_metadata: None,
            litellm_params: None,
            cache_control: None,
        },
        control: DynamicCacheControl::default(),
    }
}

#[tokio::test]
async fn slot_facade_reads_back_what_it_wrote_through_the_held_cache() {
    let facade = slot_facade(
        &memory_cache(),
        Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    )
    .unwrap();
    let stored = chat_dict("cached");
    facade
        .async_add_cache(None, &mut keyed("slot-key"), &stored)
        .await;
    let read = facade.async_get_cache(None, &mut keyed("slot-key")).await;
    assert_eq!(read, Some(stored));
}

#[tokio::test]
async fn slot_facade_misses_a_key_it_never_wrote() {
    let facade = slot_facade(
        &memory_cache(),
        Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    )
    .unwrap();
    assert_eq!(
        facade
            .async_get_cache(None, &mut keyed("never-written"))
            .await,
        None
    );
}
