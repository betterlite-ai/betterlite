use super::super::{GenericError, Json, RequestMap, convert, error::internal, text_reply};
use super::ResponseTokens;
use super::{Output, TEXT_COMPLETION_PROVIDER, TextStream, duration};
use betterlite_logging::payload::response::object_field;
use betterlite_models::billed_tokens::custom::{CustomTokenUsage, custom_cost};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::price_fields::values::PricingValues;
use betterlite_openai::text_completion_transport::{
    error::TextCompletionError, stream::StreamState,
};
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use betterlite_streaming::streamed_response_assembly::cost::{CostError, CostInput, StreamLogging};
use betterlite_streaming::streamed_response_assembly::{
    Request, records::Chunk, stream_chunk_builder,
};
use rust_decimal::Decimal;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn read_prices(args: &RequestMap) -> Result<PricingValues, GenericError> {
    let keys = [
        "input_cost_per_token",
        "output_cost_per_token",
        "cache_read_input_token_cost",
        "cache_creation_input_token_cost",
        "cost_per_second",
        "input_cost_per_second",
        "output_cost_per_second",
    ];
    let model_info = args.get("model_info");
    let fields: RequestMap = keys
        .into_iter()
        .filter_map(|key| {
            let value = args
                .get(key)
                .or_else(|| model_info.and_then(|info| object_field(info, key)))
                .filter(|value| !matches!(value, Json::Null))?;
            Some((key.to_owned(), value.clone()))
        })
        .collect();
    convert(&fields)
}

struct Logging<'a> {
    catalog: &'a ModelCatalog,
    prices: &'a PricingValues,
    elapsed: Duration,
}

fn token_rates(
    prices: &PricingValues,
    catalog: Option<&PricingValues>,
) -> Option<(Decimal, Decimal, Option<Decimal>, Option<Decimal>)> {
    let prompt = prices
        .input
        .input_token
        .or_else(|| catalog?.input.input_token);
    let completion = prices
        .output
        .output_token
        .or_else(|| catalog?.output.output_token);
    let read = prices
        .cache
        .cache_read_input_token
        .or_else(|| catalog?.cache.cache_read_input_token);
    let write = prices
        .cache
        .cache_write_input_token
        .or_else(|| catalog?.cache.cache_write_input_token);
    if prompt.is_none() && completion.is_none() {
        return None;
    }
    Some((
        prompt.unwrap_or_default(),
        completion.unwrap_or_default(),
        read,
        write,
    ))
}

impl StreamLogging for Logging<'_> {
    fn provider(&self) -> Option<&str> {
        Some(TEXT_COMPLETION_PROVIDER)
    }

    fn response_cost(&self, input: &CostInput<'_>) -> Result<Option<Decimal>, CostError> {
        let catalog = self
            .catalog
            .metadata(input.model)
            .filter(|item| Some(item.provider) == self.provider())
            .and_then(|entry| self.catalog.entries.get(entry.model))
            .map(|entry| &entry.prices.values);
        let prices = self.prices;
        if let Some(price) = duration::price(prices) {
            return duration::cost(price, self.elapsed);
        }
        let rates = token_rates(prices, catalog);
        let details = input.usage.prompt_tokens_details.as_ref();
        let usage = CustomTokenUsage {
            prompt_tokens: input.usage.prompt_tokens,
            completion_tokens: input.usage.completion_tokens,
            cached_tokens: details
                .and_then(|block| block.cached_tokens)
                .unwrap_or_default(),
            cache_creation_tokens: details
                .and_then(|block| block.cache_write_tokens)
                .unwrap_or_default(),
        };
        let billed = custom_cost(usage, rates, None, None).map_err(|error| CostError {
            message: error.to_string(),
        })?;
        Ok(billed.and_then(|(input_cost, output_cost)| input_cost.checked_add(output_cost)))
    }
}

impl Output {
    pub(in crate::router_call::endpoints::provider) fn read(
        args: &mut RequestMap,
        asynchronous: bool,
        tokens: &Arc<ResponseTokens>,
    ) -> Result<Self, GenericError> {
        let complete = text_reply::take_complete_response(args)?;
        let prices = if asynchronous && args.get("stream") == Some(&Json::Bool(true)) {
            read_prices(args)?
        } else {
            PricingValues::default()
        };
        Ok(Self {
            prices,
            started: Instant::now(),
            publish_hidden_usage: asynchronous && !args.contains_key("stream_options"),
            complete,
            tokens: Arc::clone(tokens),
            prompt: None,
        })
    }

    async fn assemble(&self, rows: &[Chunk], now: i64) -> Result<Option<Json>, GenericError> {
        let logging = Logging {
            catalog: &self.tokens.catalog,
            prices: &self.prices,
            elapsed: self.started.elapsed(),
        };
        let request = Request {
            chunks: Some(rows),
            messages: self.prompt.as_deref(),
            count_prompt_tokens: None,
            logging: Some(&logging),
            costs: &NoCosts,
            counter: &self.tokens.counter,
            metadata: None,
            now,
        };
        let hooks = silent_hooks().map_err(internal)?;
        let reply = stream_chunk_builder(&request, &hooks).await;
        reply.map_err(internal)?.as_ref().map(convert).transpose()
    }
}

impl TextStream {
    pub(super) async fn finalize(
        &mut self,
        pump: StreamState<TextCompletionError>,
        report: Option<StreamChunk>,
    ) -> Result<Option<Vec<u8>>, GenericError> {
        let answer = if let Some(mut history) = self.decoded.take() {
            let usage = pump.usage();
            Some(text_reply::from_buffer(&mut history, &self.output, usage.as_ref()).await?)
        } else {
            let (records, now) = pump.into_history();
            let history: Vec<Chunk> = convert(&records)?;
            self.output.assemble(&history, now).await?
        };
        let usage = answer.as_ref().and_then(|body| object_field(body, "usage"));
        let result = if self.output.complete {
            answer.as_ref().map(serde_json::to_vec)
        } else if let Some(mut chunk) = report {
            chunk.usage = usage.map(convert).transpose()?;
            Some(serde_json::to_vec(&self.encode(chunk)?))
        } else {
            if self.output.publish_hidden_usage
                && let (Some(hidden), Some(total)) = (&mut self.hidden, usage)
            {
                hidden.insert("usage".to_owned(), total.clone());
            }
            None
        };
        self.terminal.set(answer);
        result.transpose().map_err(internal)
    }
}
