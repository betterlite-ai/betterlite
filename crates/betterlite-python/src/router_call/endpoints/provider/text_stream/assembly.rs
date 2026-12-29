use super::super::{GenericError, Json, RequestMap, convert, error::internal, text_reply};
use super::{Output, Pricing, TEXT_COMPLETION_PROVIDER, TextStream, duration};
use betterlite_logging::{datadog_llm_obs::values::as_text, payload::response::object_field};
use betterlite_models::billed_tokens::custom::{CustomTokenUsage, custom_cost};
use betterlite_models::lookup::{info::ModelQuery, resolve::find_info};
use betterlite_models::price_fields::values::PricingValues;
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_openai::text_completion_transport::{
    error::TextCompletionError, stream::StreamState,
};
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use betterlite_streaming::streamed_response_assembly::cost::{CostError, CostInput, StreamLogging};
use betterlite_streaming::streamed_response_assembly::{
    Request, records::Chunk, stream_chunk_builder,
};
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
use rust_decimal::Decimal;
use std::time::Instant;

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
    let fields = keys.into_iter().filter_map(|key| {
        let supplied = args.get(key).filter(|value| !matches!(value, Json::Null));
        let value = supplied.or_else(|| object_field(model_info?, key))?;
        Some((key.to_owned(), value.clone()))
    });
    convert(&fields.collect::<RequestMap>())
}

fn token_rates(
    output: &Output,
    model: &str,
    provider: Option<&str>,
) -> Option<(Decimal, Decimal, Option<Decimal>, Option<Decimal>)> {
    let prices = &output.pricing.prices;
    let custom = prices.input.input_token.is_some() || prices.output.output_token.is_some();
    let models = &output.tokens.catalog;
    let base = output.pricing.base_model.as_deref().filter(|_| !custom);
    let candidates = [base, Some(model), output.pricing.request_model.as_deref()];
    let catalog = candidates.into_iter().flatten().find_map(|name| {
        let model = name.strip_prefix("openai/").unwrap_or(name);
        let query = ModelQuery { model, provider };
        let resolved = find_info(models, &BEDROCK_NAMES, &query).ok().flatten()?;
        let entry = models
            .entries
            .get(models.lookup.get(&resolved.key)?.as_ref())?;
        let rates = &entry.prices.values;
        rates.input.input_token.or(rates.output.output_token)?;
        Some(rates)
    });
    let ordinary = catalog.filter(|_| !custom).unwrap_or(prices);
    let (prompt, completion) = (ordinary.input.input_token, ordinary.output.output_token);
    let read = prices
        .cache
        .cache_read_input_token
        .or_else(|| catalog?.cache.cache_read_input_token);
    let write = prices
        .cache
        .cache_write_input_token
        .or_else(|| catalog?.cache.cache_write_input_token);
    prompt.or(completion)?;
    Some((
        prompt.unwrap_or_default(),
        completion.unwrap_or_default(),
        read,
        write,
    ))
}

impl StreamLogging for Output {
    fn provider(&self) -> Option<&str> {
        Some(TEXT_COMPLETION_PROVIDER)
    }

    fn response_cost(&self, input: &CostInput<'_>) -> Result<Option<Decimal>, CostError> {
        if let Some(price) = duration::price(&self.pricing.prices) {
            return duration::cost(price, self.pricing.started.elapsed());
        }
        let rates = token_rates(self, input.model, self.provider());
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

impl Pricing {
    pub(in crate::router_call::endpoints::provider) fn read(
        args: &RequestMap,
        asynchronous: bool,
    ) -> Result<Self, GenericError> {
        let prices = if asynchronous && args.get("stream") == Some(&Json::Bool(true)) {
            read_prices(args)?
        } else {
            PricingValues::default()
        };
        Ok(Self {
            base_model: args
                .get("base_model")
                .and_then(as_text)
                .or_else(|| as_text(object_field(args.get("model_info")?, "base_model")?))
                .map(str::to_owned),
            request_model: args.get("model").and_then(as_text).map(str::to_owned),
            prices,
            started: Instant::now(),
        })
    }
}

impl Output {
    async fn assemble(&self, rows: &[Chunk], now: i64) -> Result<Option<Json>, GenericError> {
        let request = Request {
            chunks: Some(rows),
            messages: self.prompt.as_deref(),
            count_prompt_tokens: None,
            logging: Some(self),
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
    pub(super) fn encode(&mut self, chunk: StreamChunk) -> Result<String, GenericError> {
        let shaped = shaped_chunk(chunk, "").map_err(internal)?;
        let text = serde_json::to_string(&shaped).map_err(internal)?;
        self.budget.charge(text.len()).map_err(internal)?;
        if let Some(decoded) = &mut self.decoded {
            decoded.push(serde_json::from_str(&text).map_err(internal)?);
        }
        Ok(text)
    }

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
            self.duration = None;
            None
        };
        self.terminal.set(answer);
        result.transpose().map_err(internal)
    }
}
