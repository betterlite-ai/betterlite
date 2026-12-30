use super::super::{
    EndpointError, GenericError, Json, convert, error::internal, fields::text_at,
    resources::cost_engine, text_options, text_reply,
};
use super::{
    Answer, GenericOutcome, Output, Relay, RequestMap, TextSession, TextStream,
    chat::{self, Chat},
    duration,
    http::PendingStream,
    loads_stream_duration_settings,
};
use crate::cost::engine::Engine;
use betterlite_core::cost::context::response_time::ResponseTiming;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::recording::identity::metadata::{base_model, uses_custom_pricing};
use betterlite_core::cost::recording::{CostCalculation as _, CostRequest, PortFailure};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_logging::fields::timestamps::Moment;
use betterlite_logging::payload::response::object_field;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_openai::text_completion_transport::stream::next_chunk;
use betterlite_openai::text_completion_transport::{
    error::TextCompletionError, stream::StreamState,
};
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamChunk};
use betterlite_streaming::streamed_response_assembly::{
    Request,
    cost::response_cost_value,
    records::Chunk,
    response::{ChatResponse, Response},
    stream_chunk_builder,
};
use chrono::Utc;
use rust_decimal::Decimal;
use std::{collections::BTreeMap, mem, sync::Arc};

mod tests;

pub(in crate::router_call::endpoints) struct Route {
    pub(in crate::router_call::endpoints) chat: Option<chat::Policy>,
    model: String,
    provider: String,
    base: Option<String>,
    deployment: Option<String>,
    custom: bool,
    options: RequestMap,
    prices: RequestMap,
    start: Moment,
}

impl Route {
    pub(in crate::router_call::endpoints) fn take(
        args: &mut RequestMap,
        session: &TextSession,
    ) -> Result<Option<Self>, GenericError> {
        let Some((mut prices, options)) = text_options::stream_billing(args)? else {
            return Ok(None);
        };
        let requested = args.get("model").and_then(as_text).unwrap_or_default();
        let supplied = text_at(args, "custom_llm_provider")?;
        let (selected, bare) = text_options::target(requested, supplied.as_deref(), session);
        let provider = selected.to_owned();
        let model = bare.to_owned();
        let info = args
            .get("model_info")
            .and_then(|data| object_field(data, "id"));
        let deployment = info.and_then(as_text).map(str::to_owned);
        let custom = uses_custom_pricing(args).map_err(EndpointError::Invalid)?;
        prices.insert("litellm_provider".to_owned(), Json::Text(provider.clone()));
        Ok(Some(Self {
            chat: (provider == "openai")
                .then(|| chat::policy(session, args, &model))
                .transpose()?,
            base: base_model(args).map_err(EndpointError::Invalid)?,
            model,
            provider,
            deployment,
            custom,
            options,
            prices,
            start: Moment::DateTime(Utc::now().fixed_offset()),
        }))
    }

    fn engine(&self, shared: &Arc<Engine>) -> Result<Arc<Engine>, GenericError> {
        let (true, Some(id)) = (self.custom, &self.deployment) else {
            return Ok(Arc::clone(shared));
        };
        // A caller override must never change prices for another stream.
        let mut catalog = shared.settings.lookup.model_cost.load();
        let snapshot = Arc::make_mut(&mut catalog);
        let raw = serde_json::value::to_raw_value(&self.prices).map_err(internal)?;
        let mut entries = snapshot.cost_map.entries.clone();
        entries.insert(id.clone(), raw);
        snapshot.cost_map = Arc::new(ModelCostMap {
            entries,
            vertex: snapshot.cost_map.vertex.clone(),
        });
        cost_engine(catalog)
    }

    async fn cost(
        &self,
        shared: &Arc<Engine>,
        answer: &ChatResponse,
    ) -> Result<Decimal, PortFailure> {
        let end = Moment::DateTime(Utc::now().fixed_offset());
        let usage = convert(&answer.usage)?;
        let hidden = convert(&answer.hidden_params)?;
        let response = ResponseView::Typed(TypedResponse {
            kind: ResponseKind::TextCompletion,
            model: Some(&answer.model),
            usage: BillingUsage::Mapping(&usage),
            service_tier: answer.service_tier.as_deref(),
            hidden_params: Some(&hidden),
        });
        self.calculate(shared, &response, end).await
    }

    async fn calculate(
        &self,
        shared: &Arc<Engine>,
        response: &ResponseView<'_>,
        end: Moment,
    ) -> Result<Decimal, PortFailure> {
        let logging = LoggingView {
            model: Some(&self.model),
            params: None,
            timing: Some(ResponseTiming {
                start_time: Some(&self.start),
                end_time: Some(&end),
                now: &end,
            }),
        };
        let request = CostRequest {
            model: &self.model,
            cache_hit: None,
            custom_llm_provider: Some(&self.provider),
            base_model: self.base.as_deref(),
            call_type: "atext_completion",
            optional_params: &self.options,
            custom_pricing: self.custom,
            prompt: "",
            standard_built_in_tools_params: &RequestMap::new(),
            router_model_id: self.deployment.as_deref(),
            data_residency: None,
            vertex_location: None,
            region_name: None,
            body: None,
            logging,
            response,
        };
        let engine = self.engine(shared)?;
        Ok(engine.calculate(&request).await?.amount)
    }
}

pub(super) enum Pump {
    Text(Box<StreamState<TextCompletionError>>),
    Chat(Box<Chat>),
}

impl Output {
    async fn assemble(&self, rows: &[Chunk], now: i64) -> Result<Option<Json>, GenericError> {
        let request = Request {
            chunks: Some(rows),
            messages: self.prompt.as_deref(),
            count_prompt_tokens: None,
            logging: None,
            costs: &NoCosts,
            counter: &self.tokens.counter,
            metadata: None,
            now,
        };
        let hooks = silent_hooks().map_err(internal)?;
        let mut reply = stream_chunk_builder(&request, &hooks)
            .await
            .map_err(internal)?;
        if let (Some(route), Some(Response::Chat(answer))) = (&self.route, &mut reply)
            && answer.usage.cost.is_none()
        {
            match route.cost(&self.costs, answer).await {
                Ok(amount) if amount > Decimal::ZERO => {
                    answer.usage.cost = Some(amount);
                    if let Some(value) = response_cost_value(amount) {
                        answer
                            .hidden_params
                            .insert("response_cost".to_owned(), value);
                    }
                }
                Ok(_) => {}
                Err(error) => tracing::debug!(%error, "Could not price streamed text usage"),
            }
        }
        reply.as_ref().map(convert).transpose()
    }
}

pub(super) fn encode(stream: &mut TextStream, chunk: StreamChunk) -> Result<String, GenericError> {
    stream.output.late_usage |=
        stream.output.route.is_some() && chunk.hidden_params.contains_key("usage");
    let shaped = shaped_chunk(chunk, "").map_err(internal)?;
    let text = serde_json::to_string(&shaped).map_err(internal)?;
    stream.budget.charge(text.len()).map_err(internal)?;
    if let Some(decoded) = &mut stream.decoded {
        decoded.push(serde_json::from_str(&text).map_err(internal)?);
    }
    Ok(text)
}

fn provider_history(pump: Pump) -> Result<(Vec<Chunk>, i64), GenericError> {
    let (records, now) = match pump {
        Pump::Chat(chat) => chat.history(),
        Pump::Text(source) => source.into_history(),
    };
    let mut rows: Vec<Chunk> = convert(&records)?;
    // The builder reads _hidden_params while the transport serializes hidden_params.
    for (row, record) in rows.iter_mut().zip(records) {
        row.hidden_params = Some(JsonValue::Object(record.hidden_params));
    }
    Ok((rows, now))
}

pub(super) async fn finalize(
    stream: &mut TextStream,
    pump: Pump,
    report: Option<StreamChunk>,
) -> Result<Option<Vec<u8>>, GenericError> {
    let answer = if let Some(mut history) = stream.decoded.take() {
        let usage = match pump {
            Pump::Text(source) => source.usage(),
            Pump::Chat(_) => None,
        };
        Some(text_reply::from_buffer(&mut history, &stream.output, usage.as_ref()).await?)
    } else {
        let (history, now) = provider_history(pump)?;
        stream.output.assemble(&history, now).await?
    };
    let usage = answer.as_ref().and_then(|body| object_field(body, "usage"));
    let result = if stream.output.complete {
        answer.as_ref().map(serde_json::to_vec)
    } else if let Some(mut chunk) = report {
        chunk.usage = usage.map(convert).transpose()?;
        let tier = "service_tier";
        let served = answer.as_ref().and_then(|body| object_field(body, tier));
        if let Some(value @ Json::Text(_)) = served {
            chunk.extra.insert(tier.to_owned(), convert(value)?);
        }
        Some(serde_json::to_vec(&encode(stream, chunk)?))
    } else if stream.output.late_usage {
        stream.duration = None;
        let key = "_router_text_finish_usage";
        usage.map(|value| serde_json::to_vec(&BTreeMap::from([(key, value)])))
    } else {
        None
    };
    let payload = result.transpose().map_err(internal)?;
    stream.exhaustion_pending = payload.is_some();
    stream.terminal.set(answer);
    Ok(payload)
}

pub(super) async fn read_chunk(
    stream: &mut TextStream,
    pump: &mut Pump,
) -> Result<Option<StreamChunk>, GenericError> {
    let first = !mem::replace(&mut stream.opened, true);
    duration::check(&stream.errors, stream.duration)?;
    match pump {
        Pump::Chat(chat) => chat.next(&stream.errors, first).await,
        Pump::Text(source) => next_chunk(source)
            .await
            .transpose()
            .map_err(|error| stream.errors.iteration(error, first)),
    }
}
pub(super) async fn start(
    session: &TextSession,
    mut stream: Box<TextStream>,
    send: PendingStream,
) -> Answer {
    if stream.decoded.is_none() {
        let settings = loads_stream_duration_settings(&session.environment).map_err(internal)?;
        stream.pending = Some((send, settings.max_streaming_duration_seconds));
        return Ok(GenericOutcome::Stream(stream));
    }
    open(&mut stream, send).await?;
    Ok(GenericOutcome::Stream(Box::new(Relay::Text(stream))))
}
pub(super) async fn open(stream: &mut TextStream, send: PendingStream) -> Result<(), GenericError> {
    let state = send.await.map_err(|error| stream.errors.send(error))?;
    stream.pump = Some(Pump::Text(Box::new(state)));
    Ok(())
}
