use std::collections::BTreeMap;

use betterlite_mcp::wire_compat::result_conversion::GatewayTool;
use betterlite_router::semantic_math::DIMENSION_PROBE_TEXT;
use betterlite_router::semantic_router::select::TOP_K;
use indexmap::IndexMap;

use super::SemanticMCPToolFilter;
use super::error::{SemanticFilterError, ToolFilterContextWindowError, is_context_window_error};
use super::filter_failed;
use super::router::ToolRouter;
use super::tool::{SemanticTool, tools_by_names};
use crate::mcp::search_handlers::ports::RouterEmbedders;

pub(super) async fn has_tools_missing_from_index<T>(
    filter: &SemanticMCPToolFilter,
    available: &[T],
) -> bool
where
    T: SemanticTool + Send + Sync,
{
    let state = filter.state.lock().await;
    available.iter().any(|tool| {
        let name = tool.name();
        !name.is_empty() && !state.tool_names.contains(name)
    })
}

// _tools_missing_from_index: a later tool with a name already seen replaces the earlier one in place, as the source's dict comprehension does
async fn missing_tools<'tool, T>(
    filter: &SemanticMCPToolFilter,
    available: &'tool [T],
) -> IndexMap<String, &'tool T>
where
    T: SemanticTool + Send + Sync,
{
    let state = filter.state.lock().await;
    let mut missing = IndexMap::new();
    for tool in available {
        let name = tool.name().to_owned();
        if !name.is_empty() && !state.tool_names.contains(&name) {
            missing.insert(name, tool);
        }
    }
    missing
}

pub(super) async fn ensure_tools_indexed<T>(
    filter: &SemanticMCPToolFilter,
    available: &[T],
) -> Result<(), SemanticFilterError>
where
    T: SemanticTool + Send + Sync,
{
    if !has_tools_missing_from_index(filter, available).await {
        return Ok(());
    }
    let _sync = filter.index_sync_lock.lock().await;
    let missing = missing_tools(filter, available).await;
    if missing.is_empty() {
        return Ok(());
    }
    let has_router = filter.state.lock().await.tool_router.is_some();
    if !has_router && filter.settings.top_k < 1 {
        return Err(SemanticFilterError::TopK {
            top_k: filter.settings.top_k,
        });
    }
    index_missing(filter, &missing).await
}

async fn index_missing<T>(
    filter: &SemanticMCPToolFilter,
    missing: &IndexMap<String, &T>,
) -> Result<(), SemanticFilterError>
where
    T: SemanticTool + Send + Sync,
{
    let mut names = Vec::with_capacity(missing.len());
    let mut descriptions = Vec::with_capacity(missing.len());
    for (name, tool) in missing {
        names.push(name.clone());
        descriptions.push(tool.description());
    }
    // an empty SemanticRouter learns its index width through the blocking encoder before its async add embeds through the async one
    if filter.state.lock().await.tool_router.is_none() {
        probe_width(filter).await?;
    }
    let aembedding = filter.encoders.aembedding.as_ref();
    let vectors = embed_texts(filter, aembedding, &descriptions).await?;
    let mut state = filter.state.lock().await;
    let refreshed = match state.tool_router.as_mut() {
        Some(router) => {
            router.add(&names, vectors, filter.settings.similarity_threshold)?;
            None
        }
        None => Some(ToolRouter::new(
            &names,
            vectors,
            filter.settings.top_k,
            filter.settings.similarity_threshold,
        )?),
    };
    if let Some(router) = refreshed {
        state.tool_router = Some(router);
    }
    state.tool_names.extend(names);
    drop(state);
    tracing::info!(
        tool_count = descriptions.len(),
        "Semantic tool filter indexed request-time tools missing from the startup index"
    );
    Ok(())
}

pub(super) async fn install_tools(
    filter: &SemanticMCPToolFilter,
    tools: &[GatewayTool],
) -> Result<(), SemanticFilterError> {
    // semantic-router's local sync upserts the utterances sorted and deduplicated by their key, route, utterance, function schemas and metadata
    let utterances: BTreeMap<String, (String, String)> = tools
        .iter()
        .map(|tool| {
            let name = tool.name().to_owned();
            let description = SemanticTool::description(tool);
            (
                format!("{name}: {description} | None | {{}}"),
                (name, description),
            )
        })
        .collect();
    let (names, descriptions): (Vec<String>, Vec<String>) = utterances.into_values().unzip();
    let mut state = filter.state.lock().await;
    state.context_window_error = None;
    // _build_router fills its tool map before the router embeds, so a failed build still records the names it saw
    state.tool_names = tools.iter().map(|tool| tool.name().to_owned()).collect();
    drop(state);
    // SemanticRouter's constructor embeds the probe and then the utterances, both through the blocking encoder
    let built = async {
        probe_width(filter).await?;
        let embedding = filter.encoders.embedding.as_ref();
        let vectors = embed_texts(filter, embedding, &descriptions).await?;
        ToolRouter::new(&names, vectors, TOP_K, filter.settings.similarity_threshold)
    }
    .await;
    match built {
        Ok(router) => {
            filter.state.lock().await.tool_router = Some(router);
            tracing::info!(tool_count = tools.len(), "Built semantic router with tools");
            Ok(())
        }
        Err(error) => fail_install(filter, error).await,
    }
}

async fn fail_install(
    filter: &SemanticMCPToolFilter,
    error: SemanticFilterError,
) -> Result<(), SemanticFilterError> {
    let context_window = is_context_window_error(&error);
    let original_error = error.to_string();
    {
        let mut state = filter.state.lock().await;
        state.tool_router = None;
        if context_window {
            state.context_window_error = Some(original_error);
        }
    }
    tracing::error!(error = %error, "Failed to build semantic router");
    if context_window { Ok(()) } else { Err(error) }
}

// the probe's vector is dropped: semantic-router keeps only its width, and the routes' own rows are compared when an add meets them
async fn probe_width(filter: &SemanticMCPToolFilter) -> Result<(), SemanticFilterError> {
    let probe = [DIMENSION_PROBE_TEXT.to_owned()];
    let _probe = embed_texts(filter, filter.encoders.embedding.as_ref(), &probe).await?;
    Ok(())
}

async fn embed_texts(
    filter: &SemanticMCPToolFilter,
    encoder: &dyn RouterEmbedders,
    texts: &[String],
) -> Result<Vec<Vec<f64>>, SemanticFilterError> {
    let embedder = encoder.embedder(&filter.settings.embedding_model);
    let vectors = embedder.embed(texts).await?;
    if vectors.len() != texts.len() {
        return Err(SemanticFilterError::VectorCount {
            expected: texts.len(),
            returned: vectors.len(),
        });
    }
    Ok(vectors)
}

async fn matched_names(
    filter: &SemanticMCPToolFilter,
    query: &str,
    available_names: &[String],
    limit: usize,
) -> Result<Vec<String>, SemanticFilterError> {
    let embedding = filter.encoders.embedding.as_ref();
    let mut vectors = embed_texts(filter, embedding, &[query.to_owned()]).await?;
    let query_vector = vectors.pop().ok_or(SemanticFilterError::VectorCount {
        expected: 1,
        returned: 0,
    })?;
    let mut state = filter.state.lock().await;
    let Some(router) = state.tool_router.as_mut() else {
        return Ok(Vec::new());
    };
    router.top_k = router.top_k.max(limit);
    let matched = router.select(&query_vector, available_names, limit);
    drop(state);
    matched.map_err(SemanticFilterError::Math)
}

pub(super) async fn apply<T>(
    filter: &SemanticMCPToolFilter,
    query: &str,
    available: &[T],
    limit: usize,
) -> Result<Vec<T>, ToolFilterContextWindowError>
where
    T: SemanticTool + Clone + Send + Sync,
{
    if let Err(error) = ensure_tools_indexed(filter, available).await {
        return filter_failed(filter, available, &error);
    }
    if filter.state.lock().await.tool_router.is_none() {
        tracing::warn!("Semantic router could not be built from the request's tools");
        return Ok(available.to_vec());
    }
    let available_names: Vec<String> = available
        .iter()
        .map(|tool| tool.name().to_owned())
        .filter(|name| !name.is_empty())
        .collect();
    if available_names.is_empty() {
        return Ok(available.to_vec());
    }
    let matched = match matched_names(filter, query, &available_names, limit).await {
        Ok(names) => names,
        Err(error) => return filter_failed(filter, available, &error),
    };
    let filtered = tools_by_names(&matched, available, &filter.settings.prefix_separator);
    if filtered.is_empty() {
        return Ok(available.to_vec());
    }
    Ok(filtered)
}
