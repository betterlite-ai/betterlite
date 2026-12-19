use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::api::vector_store_records::records::vector::{
    VectorStoreResultContent, VectorStoreSearchResponse, VectorStoreSearchResult,
};
use serde::{Deserialize, Serialize};

use crate::rag_query_call::error::RagQueryError;

pub const CONTENT_PREFIX_STRING: &str = "Context:\n\n";
const SEARCH_RESULTS_KEY: &str = "search_results";
const RERANK_RESULTS_KEY: &str = "rerank_results";
const PROVIDER_FIELDS_KEY: &str = "provider_specific_fields";
const TEXT_TYPE: &str = "text";

mod tests;

// A content part as RAGQuery reads it; the pipeline builds a Result whose text stays None.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentItem {
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ContextChunk {
    Result {
        #[serde(default)]
        content: Option<Vec<ContentItem>>,
        #[serde(default)]
        text: Option<String>,
    },
    Text(String),
}

// A finished answer as add_search_results_to_response rewrites it, with every provider field kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelAnswer {
    #[serde(default)]
    pub choices: Vec<AnswerChoice>,
    #[serde(flatten)]
    pub fields: JsonObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<AnswerMessage>,
    #[serde(flatten)]
    pub fields: JsonObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerMessage {
    #[serde(flatten)]
    pub fields: JsonObject,
}

impl ModelAnswer {
    pub fn parse(body: &Json) -> Result<Self, RagQueryError> {
        let wire = serde_json::to_value(body)?;
        let answer = serde_json::from_value(wire)?;
        Ok(answer)
    }
}

#[must_use]
pub fn extract_query_from_messages(messages: &[Json]) -> Option<String> {
    let Json::Object(fields) = messages.last()? else {
        return None;
    };
    let content = fields.get("content")?;
    match content {
        Json::Text(text) => Some(text.clone()),
        Json::List(parts) => {
            for part in parts {
                let Json::Object(part_fields) = part else {
                    continue;
                };
                if !matches!(
                    part_fields.get("type"),
                    Some(Json::Text(kind)) if kind == TEXT_TYPE
                ) {
                    continue;
                }
                let Some(part_text) = part_fields.get("text") else {
                    continue;
                };
                return match part_text {
                    Json::Text(value) => Some(value.clone()),
                    Json::Null
                    | Json::Bool(_)
                    | Json::Number(_)
                    | Json::List(_)
                    | Json::Object(_) => None,
                };
            }
            None
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_) => None,
    }
}

#[must_use]
pub fn build_context_message(chunks: &[ContextChunk]) -> Json {
    let mut content = String::from(CONTENT_PREFIX_STRING);
    for chunk in chunks {
        match chunk {
            ContextChunk::Result {
                content: Some(items),
                ..
            } if !items.is_empty() => {
                append_item_texts(&mut content, items);
            }
            ContextChunk::Result {
                text: Some(text), ..
            }
            | ContextChunk::Text(text) => {
                content.push_str(text);
                content.push_str("\n\n");
            }
            ContextChunk::Result { .. } => {}
        }
    }
    let mut message = JsonObject::new();
    message.insert(String::from("role"), Json::Text(String::from("user")));
    message.insert(String::from("content"), Json::Text(content));
    Json::Object(message)
}

fn append_item_texts(content: &mut String, items: &[ContentItem]) {
    for item in items {
        let Some(text) = item.text.as_deref() else {
            continue;
        };
        if !text.is_empty() {
            content.push_str(text);
            content.push_str("\n\n");
        }
    }
}

pub fn search_results(
    search: &VectorStoreSearchResponse,
) -> Result<&[VectorStoreSearchResult], RagQueryError> {
    match (&search.data, search.extra.get("data")) {
        (Some(data), _) => Ok(data.as_slice()),
        (None, None) => Ok(&[]),
        (None, Some(extra)) if extra.is_null() => Err(RagQueryError::NullList { field: "data" }),
        (None, Some(_)) => Err(RagQueryError::Field {
            field: "data",
            expected: "a list",
        }),
    }
}

fn result_content(
    hit: &VectorStoreSearchResult,
) -> Result<&[VectorStoreResultContent], RagQueryError> {
    match (&hit.content, hit.extra.get("content")) {
        (Some(items), _) => Ok(items.as_slice()),
        (None, None) => Ok(&[]),
        (None, Some(extra)) if extra.is_null() => Err(RagQueryError::NullList { field: "content" }),
        (None, Some(_)) => Err(RagQueryError::Field {
            field: "content",
            expected: "a list",
        }),
    }
}

pub fn extract_documents_from_search(
    search: &VectorStoreSearchResponse,
) -> Result<Vec<String>, RagQueryError> {
    let mut documents = Vec::new();
    for result in search_results(search)? {
        for item in result_content(result)? {
            if item.type_name.as_deref() != Some(TEXT_TYPE) {
                continue;
            }
            if let Some(text) = &item.text
                && !text.is_empty()
            {
                documents.push(text.clone());
            }
        }
    }
    Ok(documents)
}

pub fn get_top_chunks_from_rerank(
    search: &VectorStoreSearchResponse,
    rerank: &RerankResponse,
) -> Result<Vec<VectorStoreSearchResult>, RagQueryError> {
    let hits = search_results(search)?;
    let Some(results) = &rerank.results else {
        return Err(RagQueryError::NullList { field: "results" });
    };
    let len_count = i64::try_from(hits.len()).unwrap_or(i64::MAX);
    let mut top = Vec::new();
    for result in results {
        let index = result.index;
        let position = if index < 0_i64 {
            match index.checked_add(len_count) {
                Some(position) => position,
                None => {
                    return Err(RagQueryError::RerankIndex {
                        index,
                        len: hits.len(),
                    });
                }
            }
        } else {
            index
        };
        if position < 0_i64 {
            return Err(RagQueryError::RerankIndex {
                index,
                len: hits.len(),
            });
        }
        if let Some(hit) = usize::try_from(position)
            .ok()
            .and_then(|slot| hits.get(slot))
        {
            top.push(hit.clone());
        }
    }
    Ok(top)
}

pub fn add_search_results_to_response(
    answer: &mut ModelAnswer,
    search: &VectorStoreSearchResponse,
    rerank: Option<&RerankResponse>,
) -> Result<(), RagQueryError> {
    let search_json = stored(search)?;
    let rerank_json = match rerank {
        Some(response) => Some(stored(response)?),
        None => None,
    };
    for choice in &mut answer.choices {
        let Some(message) = &mut choice.message else {
            continue;
        };
        let fields = message
            .fields
            .entry(String::from(PROVIDER_FIELDS_KEY))
            .or_insert_with(|| Json::Object(JsonObject::new()));
        if matches!(fields, Json::Null) {
            *fields = Json::Object(JsonObject::new());
        }
        let Json::Object(provider_fields) = fields else {
            return Err(RagQueryError::Field {
                field: PROVIDER_FIELDS_KEY,
                expected: "an object",
            });
        };
        provider_fields.insert(String::from(SEARCH_RESULTS_KEY), search_json.clone());
        if let Some(rerank_value) = &rerank_json {
            provider_fields.insert(String::from(RERANK_RESULTS_KEY), rerank_value.clone());
        }
    }
    Ok(())
}

fn stored<T>(value: &T) -> Result<Json, RagQueryError>
where
    T: Serialize,
{
    let wire = serde_json::to_value(value)?;
    let now = serde_json::from_value(wire)?;
    Ok(now)
}
