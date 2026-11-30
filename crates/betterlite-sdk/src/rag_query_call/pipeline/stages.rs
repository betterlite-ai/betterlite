use betterlite_context::call_context::CallContext;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use betterlite_openai::api::vector_store_records::records::vector::{
    VectorStoreSearchResponse, VectorStoreSearchResult,
};
use rust_decimal::Decimal;

use crate::rag_query_call::chunks::{self, ContentItem, ContextChunk};
use crate::rag_query_call::error::RagQueryError;
use crate::rag_query_call::params::{
    DEFAULT_RERANK_TOP_N, DEFAULT_SEARCH_PROVIDER, DEFAULT_TOP_K, Declared, RerankSettings,
    RetrievalConfig, SearchParams,
};
use crate::rag_query_call::pipeline::billing::rerank_cost;
use crate::rag_query_call::pipeline::{QuerySteps, RerankStepCall, SearchStepCall};

pub(super) fn query_text(messages: &Json) -> Result<String, RagQueryError> {
    let Json::List(items) = messages else {
        return Err(RagQueryError::Field {
            field: "messages",
            expected: "a list",
        });
    };
    match chunks::extract_query_from_messages(items) {
        Some(query) if !query.is_empty() => Ok(query),
        Some(_) | None => Err(RagQueryError::NoQuery),
    }
}

pub(super) async fn search_step<Metadata, Client>(
    steps: &dyn QuerySteps<Metadata, Client>,
    context: &CallContext<'_, Metadata, Client>,
    config: &RetrievalConfig,
    query: &str,
    params: &SearchParams,
) -> Result<VectorStoreSearchResponse, RagQueryError>
where
    Metadata: Sync,
    Client: Sync,
{
    let max_num_results = match config.top_k {
        Declared::Absent => Some(DEFAULT_TOP_K),
        Declared::Null => None,
        Declared::Value(value) => Some(value),
    };
    let custom_llm_provider = match &config.custom_llm_provider {
        Declared::Absent => Some(DEFAULT_SEARCH_PROVIDER),
        Declared::Null => None,
        Declared::Value(provider) => Some(provider.as_str()),
    };
    steps
        .search(
            context,
            &SearchStepCall {
                vector_store_id: &config.vector_store_id,
                query,
                max_num_results,
                custom_llm_provider,
                params,
            },
        )
        .await
}

pub(super) fn search_price<Metadata, Client>(
    steps: &dyn QuerySteps<Metadata, Client>,
    config: &RetrievalConfig,
    response: &VectorStoreSearchResponse,
) -> Decimal
where
    Metadata: Sync,
    Client: Sync,
{
    match &config.custom_llm_provider {
        Declared::Null => Decimal::ZERO,
        Declared::Absent => priced_search(steps, DEFAULT_SEARCH_PROVIDER, response),
        Declared::Value(provider) => priced_search(steps, provider, response),
    }
}

fn priced_search<Metadata, Client>(
    steps: &dyn QuerySteps<Metadata, Client>,
    provider: &str,
    response: &VectorStoreSearchResponse,
) -> Decimal
where
    Metadata: Sync,
    Client: Sync,
{
    let model = provider.contains('/').then_some(provider);
    steps
        .search_cost(provider, model, response)
        .and_then(|cost| cost.prompt_cost.checked_add(cost.completion_cost))
        .unwrap_or(Decimal::ZERO)
}

pub(super) async fn rerank_step<Metadata, Client>(
    steps: &dyn QuerySteps<Metadata, Client>,
    context: &CallContext<'_, Metadata, Client>,
    fields: Option<&JsonObject>,
    search: &VectorStoreSearchResponse,
    query: &str,
) -> Result<(Option<RerankResponse>, Decimal), RagQueryError>
where
    Metadata: Sync,
    Client: Sync,
{
    let Some(settings) = rerank_settings(fields)? else {
        return Ok((None, Decimal::ZERO));
    };
    let documents = chunks::extract_documents_from_search(search)?;
    let Some(call) = rerank_call(&settings, documents, query)? else {
        return Ok((None, Decimal::ZERO));
    };
    let reranked = steps.rerank(context, &call).await?;
    let cost = rerank_cost(&reranked)?;
    Ok((Some(reranked), cost))
}

fn rerank_settings(fields: Option<&JsonObject>) -> Result<Option<RerankSettings>, RagQueryError> {
    let Some(declared_fields) = fields else {
        return Ok(None);
    };
    let settings = RerankSettings::from_fields(declared_fields)?;
    Ok(settings.enabled.then_some(settings))
}

fn rerank_call<'call>(
    settings: &'call RerankSettings,
    documents: Vec<String>,
    query: &'call str,
) -> Result<Option<RerankStepCall<'call>>, RagQueryError> {
    if documents.is_empty() {
        return Ok(None);
    }
    let model = match settings.model.as_ref() {
        Some(Json::Text(model)) => model.as_str(),
        Some(Json::Null) | None => return Err(RagQueryError::MissingField("model")),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(RagQueryError::Field {
                field: "model",
                expected: "a string",
            });
        }
    };
    let top_n = match settings.top_n {
        Declared::Absent => Some(DEFAULT_RERANK_TOP_N),
        Declared::Null => None,
        Declared::Value(value) => Some(value),
    };
    Ok(Some(RerankStepCall {
        model,
        query,
        documents: documents.into_iter().map(RerankDocument::Text).collect(),
        top_n,
    }))
}

pub(super) fn context_chunks(
    search: &VectorStoreSearchResponse,
    rerank: Option<&RerankResponse>,
) -> Result<Vec<ContextChunk>, RagQueryError> {
    match rerank {
        Some(reranked) => Ok(chunks::get_top_chunks_from_rerank(search, reranked)?
            .iter()
            .map(context_chunk)
            .collect()),
        None => Ok(chunks::search_results(search)?
            .iter()
            .map(context_chunk)
            .collect()),
    }
}

fn context_chunk(hit: &VectorStoreSearchResult) -> ContextChunk {
    let content = hit.content.as_ref().map(|items| {
        items
            .iter()
            .map(|item| ContentItem {
                kind: item.type_name.clone(),
                text: item.text.clone(),
            })
            .collect()
    });
    ContextChunk::Result {
        content,
        text: None,
    }
}

pub(super) fn with_context_message(
    messages: &Json,
    context: Json,
) -> Result<Vec<Json>, RagQueryError> {
    let Json::List(items) = messages else {
        return Err(RagQueryError::Field {
            field: "messages",
            expected: "a list",
        });
    };
    let Some((last, earlier)) = items.split_last() else {
        return Err(RagQueryError::NoQuery);
    };
    let mut modified = Vec::with_capacity(items.len().saturating_add(1));
    modified.extend_from_slice(earlier);
    modified.push(context);
    modified.push(last.clone());
    Ok(modified)
}
