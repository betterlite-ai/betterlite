#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use rstest::rstest;

use crate::rag_query_call::chunks::{
    ContentItem, ContextChunk, ModelAnswer, add_search_results_to_response, build_context_message,
    extract_documents_from_search, extract_query_from_messages, get_top_chunks_from_rerank,
};
use crate::rag_query_call::error::RagQueryError;

const SEARCH: &str = r#"{"object":"vector_store.search_results.page","data":[{"content":[{"type":"text","text":"alpha"}],"file_id":"file-1"}]}"#;
const RERANK: &str = r#"{"id":"rerank-1","results":[],"meta":null}"#;

fn json(source: &str) -> Json {
    serde_json::from_str(source).expect("the fixture is JSON")
}

fn message_list(source: &str) -> Vec<Json> {
    serde_json::from_str(source).expect("the fixture is a message list")
}

fn search(source: &str) -> VectorStoreSearchResponse {
    serde_json::from_str(source).expect("the fixture is a search response")
}

fn rerank(source: &str) -> RerankResponse {
    serde_json::from_str(source).expect("the fixture is a rerank response")
}

fn answer(source: &str) -> ModelAnswer {
    ModelAnswer::parse(&json(source)).expect("the fixture is a model answer")
}

fn item(kind: Option<&str>, text: Option<&str>) -> ContentItem {
    ContentItem {
        kind: kind.map(str::to_owned),
        text: text.map(str::to_owned),
    }
}

fn result_chunk(content: Option<Vec<ContentItem>>, text: Option<&str>) -> ContextChunk {
    ContextChunk::Result {
        content,
        text: text.map(str::to_owned),
    }
}

fn message_fields(answer: &ModelAnswer, index: usize) -> &JsonObject {
    let message = answer.choices[index]
        .message
        .as_ref()
        .expect("the fixture keeps a message");
    &message.fields
}

fn provider_fields(answer: &ModelAnswer, index: usize) -> &JsonObject {
    let Json::Object(fields) = &message_fields(answer, index)["provider_specific_fields"] else {
        panic!("the provider fields are an object");
    };
    fields
}

#[test]
fn query_text_returns_none_for_an_empty_message_list() {
    assert_eq!(extract_query_from_messages(&[]), None);
}

#[test]
fn query_text_reads_only_the_last_message() {
    let messages =
        message_list(r#"[{"role":"user","content":"first"},{"role":"user","content":"second"}]"#);
    assert_eq!(
        extract_query_from_messages(&messages),
        Some(String::from("second"))
    );
}

#[test]
fn query_text_returns_a_string_content_as_it_is() {
    let messages = message_list(r#"[{"role":"user","content":"what is this"}]"#);
    assert_eq!(
        extract_query_from_messages(&messages),
        Some(String::from("what is this"))
    );
}

#[test]
fn query_text_returns_an_empty_string_content() {
    let messages = message_list(r#"[{"role":"user","content":""}]"#);
    assert_eq!(extract_query_from_messages(&messages).as_deref(), Some(""));
}

#[test]
fn query_text_takes_the_first_text_part() {
    let messages = message_list(
        r#"[{"content":[{"type":"image_url","image_url":{"url":"x"}},{"type":"text","text":"alpha"},{"type":"text","text":"beta"}]}]"#,
    );
    assert_eq!(
        extract_query_from_messages(&messages),
        Some(String::from("alpha"))
    );
}

#[test]
fn query_text_skips_a_text_part_without_the_text_key() {
    let messages =
        message_list(r#"[{"content":[{"type":"text"},{"type":"text","text":"later"}]}]"#);
    assert_eq!(
        extract_query_from_messages(&messages),
        Some(String::from("later"))
    );
}

#[test]
fn query_text_returns_none_for_a_null_text_part() {
    let messages = message_list(r#"[{"content":[{"type":"text","text":null}]}]"#);
    assert_eq!(extract_query_from_messages(&messages), None);
}

#[test]
fn query_text_skips_parts_that_are_not_text() {
    let messages = message_list(r#"[{"content":[{"type":"image","text":"skipped"},5]}]"#);
    assert_eq!(extract_query_from_messages(&messages), None);
}

#[test]
fn query_text_returns_none_without_content() {
    let messages = message_list(r#"[{"role":"user"}]"#);
    assert_eq!(extract_query_from_messages(&messages), None);
}

#[test]
fn query_text_returns_none_for_a_non_object_last_message() {
    let messages = message_list(r#"["plain",5]"#);
    assert_eq!(extract_query_from_messages(&messages), None);
}

#[test]
fn query_text_returns_none_for_a_non_text_content() {
    let messages = message_list(r#"[{"content":5}]"#);
    assert_eq!(extract_query_from_messages(&messages), None);
}

#[test]
fn context_message_prefixes_every_answer() {
    let message = build_context_message(&[]);
    assert_eq!(message, json(r#"{"role":"user","content":"Context:\n\n"}"#));
}

#[test]
fn context_message_appends_the_text_of_each_content_item() {
    let chunk = result_chunk(
        Some(vec![
            item(Some("text"), Some("alpha")),
            item(Some("image"), Some("skipped")),
            item(Some("text"), Some("")),
            item(Some("text"), None),
        ]),
        None,
    );
    let message = build_context_message(&[chunk]);
    assert_eq!(
        message,
        json(r#"{"role":"user","content":"Context:\n\nalpha\n\nskipped\n\n"}"#)
    );
}

#[test]
fn context_message_skips_items_without_text() {
    let chunk = result_chunk(Some(vec![item(None, None)]), None);
    let message = build_context_message(&[chunk]);
    assert_eq!(message, json(r#"{"role":"user","content":"Context:\n\n"}"#));
}

#[test]
fn context_message_uses_a_results_own_text_only_without_content() {
    let empty = result_chunk(Some(Vec::new()), Some("first"));
    let missing = result_chunk(None, Some("second"));
    let message = build_context_message(&[empty, missing]);
    assert_eq!(
        message,
        json(r#"{"role":"user","content":"Context:\n\nfirst\n\nsecond\n\n"}"#)
    );
}

#[test]
fn context_message_adds_an_empty_results_text() {
    let chunk = result_chunk(None, Some(""));
    let message = build_context_message(&[chunk]);
    assert_eq!(
        message,
        json(r#"{"role":"user","content":"Context:\n\n\n\n"}"#)
    );
}

#[test]
fn context_message_appends_text_chunks() {
    let chunks = [ContextChunk::Text(String::from("plain"))];
    let message = build_context_message(&chunks);
    assert_eq!(
        message,
        json(r#"{"role":"user","content":"Context:\n\nplain\n\n"}"#)
    );
}

#[test]
fn context_message_skips_a_result_without_content_or_text() {
    let chunk = result_chunk(None, None);
    let message = build_context_message(&[chunk]);
    assert_eq!(message, json(r#"{"role":"user","content":"Context:\n\n"}"#));
}

#[test]
fn context_message_prefers_content_items_over_the_results_text() {
    let chunk = result_chunk(Some(vec![item(Some("text"), Some("item"))]), Some("own"));
    let message = build_context_message(&[chunk]);
    assert_eq!(
        message,
        json(r#"{"role":"user","content":"Context:\n\nitem\n\n"}"#)
    );
}

#[test]
fn documents_collects_only_the_text_items() {
    let response = search(
        r#"{"data":[{"content":[{"type":"text","text":"alpha"},{"type":"image","text":"skip"},{"type":"text","text":""},{"type":"text"}]},{"content":[]},{"file_id":"file-2"}]}"#,
    );
    assert_eq!(
        extract_documents_from_search(&response).unwrap(),
        vec![String::from("alpha")]
    );
}

#[test]
fn documents_reads_every_search_result() {
    let response = search(
        r#"{"data":[{"content":[{"type":"text","text":"alpha"}]},{"content":[{"type":"text","text":"beta"}]}]}"#,
    );
    assert_eq!(
        extract_documents_from_search(&response).unwrap(),
        vec![String::from("alpha"), String::from("beta")]
    );
}

#[test]
fn documents_absent_data_is_empty() {
    let response = search("{}");
    assert!(extract_documents_from_search(&response).unwrap().is_empty());
}

#[test]
fn documents_null_data_is_a_null_list() {
    let response = search(r#"{"data":null}"#);
    let error = extract_documents_from_search(&response).unwrap_err();
    assert!(matches!(error, RagQueryError::NullList { field: "data" }));
}

#[test]
fn documents_wrong_data_type_is_a_field_error() {
    let response = search(r#"{"data":5}"#);
    let error = extract_documents_from_search(&response).unwrap_err();
    assert!(matches!(error, RagQueryError::Field { field: "data", .. }));
}

#[test]
fn documents_null_content_is_a_null_list() {
    let response = search(r#"{"data":[{"content":null,"file_id":"file-1"}]}"#);
    let error = extract_documents_from_search(&response).unwrap_err();
    assert!(matches!(
        error,
        RagQueryError::NullList { field: "content" }
    ));
}

#[test]
fn documents_wrong_content_type_is_a_field_error() {
    let response = search(r#"{"data":[{"content":"alpha","file_id":"file-1"}]}"#);
    let error = extract_documents_from_search(&response).unwrap_err();
    assert!(matches!(
        error,
        RagQueryError::Field {
            field: "content",
            ..
        }
    ));
}

#[test]
fn top_chunks_keeps_the_rerank_order_and_repeats() {
    let response = search(
        r#"{"data":[{"content":[{"type":"text","text":"a"}]},{"content":[{"type":"text","text":"b"}]},{"content":[{"type":"text","text":"c"}]}]}"#,
    );
    let reranked = rerank(
        r#"{"results":[{"index":2,"relevance_score":0.9},{"index":0,"relevance_score":0.8},{"index":2,"relevance_score":0.7}]}"#,
    );
    let hits = get_top_chunks_from_rerank(&response, &reranked).unwrap();
    let names: Vec<&str> = hits
        .iter()
        .map(|hit| hit.content.as_ref().unwrap()[0].text.as_deref().unwrap())
        .collect();
    assert_eq!(names, vec!["c", "a", "c"]);
}

#[test]
fn top_chunks_skips_an_index_past_the_end() {
    let response = search(r#"{"data":[{"content":[{"type":"text","text":"a"}]}]}"#);
    let reranked = rerank(
        r#"{"results":[{"index":1,"relevance_score":0.9},{"index":99,"relevance_score":0.8},{"index":0,"relevance_score":0.7}]}"#,
    );
    let hits = get_top_chunks_from_rerank(&response, &reranked).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].content.as_ref().unwrap()[0].text.as_deref(),
        Some("a")
    );
}

#[test]
fn top_chunks_reads_a_negative_index_from_the_end() {
    let response = search(
        r#"{"data":[{"content":[{"type":"text","text":"a"}]},{"content":[{"type":"text","text":"b"}]},{"content":[{"type":"text","text":"c"}]}]}"#,
    );
    let reranked = rerank(
        r#"{"results":[{"index":-1,"relevance_score":0.9},{"index":-3,"relevance_score":0.8}]}"#,
    );
    let hits = get_top_chunks_from_rerank(&response, &reranked).unwrap();
    let names: Vec<&str> = hits
        .iter()
        .map(|hit| hit.content.as_ref().unwrap()[0].text.as_deref().unwrap())
        .collect();
    assert_eq!(names, vec!["c", "a"]);
}

#[test]
fn top_chunks_rejects_an_index_below_the_length() {
    let response = search(
        r#"{"data":[{"content":[{"type":"text","text":"a"}]},{"content":[{"type":"text","text":"b"}]}]}"#,
    );
    let reranked = rerank(r#"{"results":[{"index":-3,"relevance_score":0.9}]}"#);
    let error = get_top_chunks_from_rerank(&response, &reranked).unwrap_err();
    assert!(matches!(
        error,
        RagQueryError::RerankIndex { index: -3, len: 2 }
    ));
}

#[test]
fn top_chunks_null_results_is_a_null_list() {
    let response = search(r#"{"data":[]}"#);
    let reranked = rerank(r#"{"results":null}"#);
    let error = get_top_chunks_from_rerank(&response, &reranked).unwrap_err();
    assert!(matches!(
        error,
        RagQueryError::NullList { field: "results" }
    ));
}

#[test]
fn top_chunks_absent_results_is_a_null_list() {
    let response = search(r#"{"data":[]}"#);
    let reranked = rerank(r#"{"id":"rerank-1"}"#);
    let error = get_top_chunks_from_rerank(&response, &reranked).unwrap_err();
    assert!(matches!(
        error,
        RagQueryError::NullList { field: "results" }
    ));
}

#[test]
fn top_chunks_requires_a_search_data_list() {
    let response = search(r#"{"data":null}"#);
    let reranked = rerank(RERANK);
    let error = get_top_chunks_from_rerank(&response, &reranked).unwrap_err();
    assert!(matches!(error, RagQueryError::NullList { field: "data" }));
}

#[rstest]
#[case(0_usize)]
#[case(1_usize)]
fn attach_sets_search_results_on_every_choice_message(#[case] index: usize) {
    let mut parsed = answer(
        r#"{"id":"chat-1","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"hi"}},{"index":1,"finish_reason":"stop","message":{"role":"assistant","content":"there"}}]}"#,
    );
    let response = search(SEARCH);
    add_search_results_to_response(&mut parsed, &response, None).unwrap();
    let expected = json(SEARCH);
    let fields = provider_fields(&parsed, index);
    assert_eq!(fields.get("search_results"), Some(&expected));
    assert!(fields.get("rerank_results").is_none());
}

#[test]
fn attach_keeps_the_existing_provider_fields() {
    let mut parsed = answer(
        r#"{"choices":[{"message":{"role":"assistant","content":"hi","provider_specific_fields":{"kept":true}}}]}"#,
    );
    let response = search(SEARCH);
    add_search_results_to_response(&mut parsed, &response, None).unwrap();
    let fields = provider_fields(&parsed, 0);
    assert_eq!(fields.get("kept"), Some(&json("true")));
    assert_eq!(fields.get("search_results"), Some(&json(SEARCH)));
}

#[test]
fn attach_sets_rerank_results_only_when_given() {
    let mut parsed = answer(r#"{"choices":[{"message":{"role":"assistant","content":"hi"}}]}"#);
    let response = search(SEARCH);
    let reranked = rerank(RERANK);
    add_search_results_to_response(&mut parsed, &response, Some(&reranked)).unwrap();
    let fields = provider_fields(&parsed, 0);
    assert_eq!(fields.get("rerank_results"), Some(&json(RERANK)));
}

#[test]
fn attach_replaces_null_provider_fields() {
    let mut parsed = answer(
        r#"{"choices":[{"message":{"role":"assistant","content":"hi","provider_specific_fields":null}}]}"#,
    );
    let response = search(SEARCH);
    add_search_results_to_response(&mut parsed, &response, None).unwrap();
    let fields = provider_fields(&parsed, 0);
    assert_eq!(fields.get("search_results"), Some(&json(SEARCH)));
}

#[test]
fn attach_rejects_a_non_object_provider_fields() {
    let mut parsed = answer(
        r#"{"choices":[{"message":{"role":"assistant","content":"hi","provider_specific_fields":"kept"}}]}"#,
    );
    let response = search(SEARCH);
    let error = add_search_results_to_response(&mut parsed, &response, None).unwrap_err();
    assert!(matches!(
        error,
        RagQueryError::Field {
            field: "provider_specific_fields",
            ..
        }
    ));
}

#[test]
fn attach_skips_a_choice_without_a_message() {
    let mut parsed = answer(r#"{"choices":[{"index":0,"finish_reason":"stop"}]}"#);
    let response = search(SEARCH);
    add_search_results_to_response(&mut parsed, &response, None).unwrap();
    assert!(parsed.choices[0].message.is_none());
    assert!(
        !parsed.choices[0]
            .fields
            .contains_key("provider_specific_fields")
    );
}
