use super::call::{Entry, call};
use super::convert::{EmbeddingArguments, EmbeddingCallWire};
use super::error::CallFailure;
use super::session::{EmbeddingSession, secret_text};
use crate::completion::setup::global_credentials;
use betterlite_core::operation::embedding::provider_index;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::call_helpers::response_metadata::{
    OVERHEAD_MS, RESPONSE_MS, ResponseStamp, TimingMetrics, stamp_response_metadata,
};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::embedding::{EmbeddingRecord, EmbeddingVector};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Serialize;
use serde_json::Number;
use std::collections::BTreeMap;
// What Python reads back: the fields it builds an EmbeddingResponse from, the hidden params and the timing.
#[derive(Debug, Serialize)]
pub(crate) struct EmbeddingAnswer {
    pub(crate) object: String,
    pub(crate) model: String,
    pub(crate) data: Vec<Json>,
    // a dict, so Python's Usage validates it the way LiteLLM's own Usage(**dict) does
    pub(crate) usage: Json,
    pub(crate) hidden_params: HiddenParams,
    pub(crate) response_headers: BTreeMap<String, String>,
    pub(crate) response_ms: f64,
}
pub(crate) async fn routed_answer(
    session: &EmbeddingSession,
    mut wire: EmbeddingCallWire,
    asynchronous: bool,
) -> Result<EmbeddingAnswer, CallFailure> {
    let arguments = &mut wire.arguments;
    let mock = arguments.mock_response.as_ref().filter(|_| asynchronous);
    if matches!(mock, Some(Json::Text(text)) if text == "error") {
        return call(session, wire, Entry::Async).await;
    }
    let stamp_provider = mock.is_some();
    if !stamp_provider && arguments.headers.as_ref().is_none_or(BTreeMap::is_empty) {
        return call(session, wire, Entry::Sync).await;
    }
    let key = secret_text(arguments.api_key.as_ref());
    let globals = global_credentials(&wire.settings);
    let resolved = session.resolve(arguments, key.as_ref(), &globals)?;
    // Gemini reads the router's validated headers during preparation, before the OpenAI header hook.
    if resolved.provider.slug() == "gemini"
        && let Some(headers) = arguments.headers.take()
    {
        let fields = headers
            .into_iter()
            .map(|(name, value)| (name, Json::Text(value)))
            .collect();
        arguments
            .extra
            .insert("headers".to_owned(), Json::Object(fields));
    }
    // Routed mocks need the wrapped metadata and the async provider stamp.
    let mut answer = call(session, wire, Entry::Sync).await?;
    if stamp_provider {
        let provider = Json::Text(resolved.provider.slug().to_owned());
        answer
            .hidden_params
            .insert("custom_llm_provider".to_owned(), provider);
    }
    Ok(answer)
}
// The values the logging object keeps beside a response.
pub(crate) struct HiddenFacts<'facts> {
    pub(crate) call_id: &'facts str,
    pub(crate) api_base: Option<&'facts str>,
    pub(crate) litellm_model: &'facts str,
    pub(crate) model_id: Option<&'facts Json>,
    pub(crate) provider: Option<&'facts str>,
    // set_hidden_params runs inside LiteLLM's @client wrapper, which an awaited answer never reaches
    pub(crate) wrapped: bool,
}
#[must_use]
pub(crate) fn hidden_params(
    facts: &HiddenFacts<'_>,
    cost: Json,
    additional_headers: AdditionalHeaders,
    response_ms: f64,
    overhead_ms: Option<f64>,
) -> HiddenParams {
    let mut timing = TimingMetrics::new();
    timing.insert(RESPONSE_MS.to_owned(), response_ms);
    if let Some(overhead) = overhead_ms {
        timing.insert(OVERHEAD_MS.to_owned(), overhead);
    }
    let api_base = facts
        .api_base
        .map_or(Json::Null, |base| Json::Text(base.to_owned()));
    let mut hidden = HiddenParams::new();
    let stamp = ResponseStamp {
        timing,
        // the logging object's callback_duration_ms, 0.0 because betterlite runs no callbacks
        callback_duration_ms: 0.0_f64,
        phases: None,
        call_id: Some(facts.call_id),
        api_base: Some(api_base),
        model_id: Some(facts.model_id.map_or(Json::Null, Clone::clone)),
        response_cost: cost,
        additional_headers: Some(additional_headers),
        model_name: Some(facts.litellm_model),
    };
    stamp_response_metadata(&mut hidden, stamp);
    if let Some(provider) = facts.provider {
        hidden.insert(
            String::from("custom_llm_provider"),
            Json::Text(provider.to_owned()),
        );
    }
    // an awaited answer never runs the wrapper's set_hidden_params, so only the provider stamp survives
    if !facts.wrapped {
        hidden.retain(|name, _| name.as_str() == "custom_llm_provider");
    }
    hidden
}
// LiteLLM prices a request against the custom pair when both halves are given, and the catalog otherwise
#[must_use]
pub(crate) fn response_cost(
    arguments: &EmbeddingArguments,
    catalog: &ModelCatalog,
    model: &str,
    provider: &str,
    prompt_tokens: u32,
) -> Json {
    let custom = arguments
        .input_cost_per_token
        .zip(arguments.output_cost_per_token)
        .map(|(input, _output)| input);
    let price = custom.or_else(|| catalog_price(catalog, model, provider));
    let Some(cost) = price.and_then(|unit| unit.checked_mul(Decimal::from(prompt_tokens))) else {
        return Json::Null;
    };
    cost.to_f64()
        .and_then(Number::from_f64)
        .map_or(Json::Null, Json::Number)
}
fn catalog_price(catalog: &ModelCatalog, model: &str, provider: &str) -> Option<Decimal> {
    let prefixed = format!("{provider}/{model}");
    let entry = catalog
        .entries
        .get(model)
        .or_else(|| catalog.entries.get(&prefixed))?;
    entry.prices.values.input.input_token
}
// mock_embedding's Usage(prompt_tokens=10, completion_tokens=0) keeps total_tokens at its 0 default
#[must_use]
pub(crate) fn mock_usage() -> Json {
    let mut usage = IndexMap::new();
    usage.insert(
        String::from("prompt_tokens"),
        Json::Number(Number::from(10_u32)),
    );
    usage.insert(
        String::from("completion_tokens"),
        Json::Number(Number::from(0_u32)),
    );
    usage.insert(
        String::from("total_tokens"),
        Json::Number(Number::from(0_u32)),
    );
    Json::Object(usage)
}
pub(crate) fn record_json(record: &EmbeddingRecord) -> Json {
    let mut fields = IndexMap::new();
    fields.insert(String::from("object"), Json::Text(record.object.clone()));
    fields.insert(
        String::from("index"),
        Json::Number(Number::from(provider_index(record))),
    );
    let vector = match &record.embedding {
        EmbeddingVector::Base64(text) => Json::Text(text.clone()),
        EmbeddingVector::Score(score) => Json::Number(score.value.clone()),
        EmbeddingVector::Floats(values) => {
            Json::List(values.iter().cloned().map(Json::Number).collect())
        }
    };
    fields.insert(String::from("embedding"), vector);
    Json::Object(fields)
}
