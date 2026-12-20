use betterlite_core::api::response_synthetic_events::python_value::has_content;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_sdk::rag_query_call::chunks::{
    AnswerChoice, ContextChunk, ModelAnswer, add_search_results_to_response, build_context_message,
    extract_documents_from_search, extract_query_from_messages, get_top_chunks_from_rerank,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    ExtractQuery {
        messages: Value,
    },
    ContextMessage {
        chunks: Value,
    },
    Documents {
        search: Value,
    },
    TopChunks {
        search: Value,
        rerank: Value,
    },
    AttachResults {
        choices: Value,
        search: Value,
        #[serde(default)]
        rerank: Value,
    },
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::ExtractQuery { messages } => {
                let parsed: Vec<Json> =
                    serde_json::from_value(messages.clone()).or_value_error()?;
                let query = extract_query_from_messages(&parsed);
                Ok(json!({"query": serde_json::to_value(&query).or_value_error()?}))
            }
            Input::ContextMessage { chunks } => {
                let parsed: Vec<ContextChunk> =
                    serde_json::from_value(chunks.clone()).or_value_error()?;
                let message = build_context_message(&parsed);
                Ok(json!({"message": serde_json::to_value(&message).or_value_error()?}))
            }
            Input::Documents { search } => documents(search),
            Input::TopChunks { search, rerank } => top_chunks(search, rerank),
            Input::AttachResults {
                choices,
                search,
                rerank,
            } => attach(choices, search, rerank),
        }
    }
}

fn documents(search: &Value) -> HelperResult {
    let response: VectorStoreSearchResponse =
        serde_json::from_value(search.clone()).or_value_error()?;
    let found = extract_documents_from_search(&response).or_value_error()?;
    Ok(json!({"documents": serde_json::to_value(&found).or_value_error()?}))
}

fn top_chunks(search: &Value, rerank: &Value) -> HelperResult {
    let response: VectorStoreSearchResponse =
        serde_json::from_value(search.clone()).or_value_error()?;
    let reranked: RerankResponse = serde_json::from_value(rerank.clone()).or_value_error()?;
    let found = get_top_chunks_from_rerank(&response, &reranked).or_value_error()?;
    Ok(json!({"chunks": serde_json::to_value(&found).or_value_error()?}))
}

fn attach(choices: &Value, search: &Value, rerank: &Value) -> HelperResult {
    let body: Json = serde_json::from_value(json!({"choices": choices})).or_value_error()?;
    let mut answer = ModelAnswer::parse(&body).or_value_error()?;
    let response: VectorStoreSearchResponse =
        serde_json::from_value(search.clone()).or_value_error()?;
    let reranked = rerank_response(rerank)?;
    add_search_results_to_response(&mut answer, &response, reranked.as_ref()).or_value_error()?;
    let fields: Vec<Value> = answer.choices.iter().map(provider_field).collect();
    Ok(json!({"provider_fields": fields}))
}

// Python's "if rerank_results:" decides the key; a falsy or null response writes none.
fn rerank_response(rerank: &Value) -> Result<Option<RerankResponse>, Box<HelperError>> {
    let declared: Json = serde_json::from_value(rerank.clone()).or_value_error()?;
    if !has_content(&declared) {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_value(rerank.clone()).or_value_error()?,
    ))
}

fn provider_field(choice: &AnswerChoice) -> Value {
    let Some(message) = &choice.message else {
        return Value::Null;
    };
    let Some(fields) = message.fields.get("provider_specific_fields") else {
        return Value::Null;
    };
    serde_json::to_value(fields).unwrap_or(Value::Null)
}
