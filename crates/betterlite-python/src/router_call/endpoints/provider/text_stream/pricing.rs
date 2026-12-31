use super::super::{EndpointError, convert, fields::text_at, resources::cost_engine, text_options};
use super::{GenericError, Json, RequestMap, TextSession, chat, internal, object_field};
use crate::cost::engine::Engine;
use crate::cost::settings::SettingsWire;
use betterlite_core::cost::context::response_time::ResponseTiming;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::recording::identity::metadata::{base_model, uses_custom_pricing};
use betterlite_core::cost::recording::{
    CostRequest, answer_parts::AnswerParts, breakdown::Capture,
};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_logging::fields::timestamps::Moment;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_sdk::completion_request::ports::RetainedPricing;
use betterlite_streaming::streamed_response_assembly::response::ChatResponse;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::value::to_raw_value;
use std::{sync::Arc, time::SystemTime};
mod tests;

pub(in crate::router_call::endpoints) struct Route {
    pub(in crate::router_call::endpoints) chat: Option<chat::Policy>,
    model: String,
    provider: String,
    base: Option<String>,
    registered: RequestMap,
    deployment: Option<String>,
    custom: bool,
    options: RequestMap,
    prices: RequestMap,
    start: Moment,
    clock: fn() -> DateTime<Utc>,
}

impl Route {
    pub(in crate::router_call::endpoints) fn take(
        args: &mut RequestMap,
        session: &TextSession,
        pricing: &RetainedPricing,
        clock: fn() -> DateTime<Utc>,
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
        let base = base_model(args).map_err(EndpointError::Invalid)?;
        // Another deployment's id can name the base model, and the router registered its prices.
        let registered = base.as_deref().map(|key| pricing.registered_pricing(key));
        Ok(Some(Self {
            chat: (provider == "openai")
                .then(|| chat::policy(session, args, &model))
                .transpose()?,
            base,
            registered: registered.unwrap_or_default(),
            model,
            provider,
            deployment,
            custom,
            options,
            prices,
            start: Moment::DateTime(clock().fixed_offset()),
            clock,
        }))
    }

    fn engine(&self, shared: &Arc<Engine>) -> Result<Arc<Engine>, GenericError> {
        let deployment = self.deployment.as_ref().filter(|_| self.custom);
        let base = self.base.as_ref().filter(|_| !self.registered.is_empty());
        if deployment.is_none() && base.is_none() {
            return Ok(Arc::clone(shared));
        }
        // A caller override must never change prices for another stream.
        let mut catalog = shared.settings.lookup.model_cost.load();
        let snapshot = Arc::make_mut(&mut catalog);
        let mut entries = snapshot.cost_map.entries.clone();
        for (key, prices) in [(base, &self.registered), (deployment, &self.prices)] {
            if let Some(name) = key {
                entries.insert(name.clone(), to_raw_value(prices).map_err(internal)?);
            }
        }
        snapshot.cost_map = Arc::new(ModelCostMap {
            entries,
            vertex: snapshot.cost_map.vertex.clone(),
        });
        let mut engine = cost_engine(catalog, SettingsWire::default())?;
        engine
            .settings
            .discount
            .clone_from(&shared.settings.discount);
        engine.settings.margin.clone_from(&shared.settings.margin);
        Ok(Arc::new(engine))
    }

    pub(super) async fn cost(
        &self,
        shared: &Arc<Engine>,
        answer: &ChatResponse,
    ) -> Result<Decimal, GenericError> {
        let usage = convert(&answer.usage)?;
        let mut hidden: IndexMap<String, Json> = convert(&answer.hidden_params)?;
        // The stream wrapper writes the deployment's provider over the one the transport reported.
        let provider = Json::Text(self.provider.clone());
        hidden.insert("custom_llm_provider".to_owned(), provider);
        let response = ResponseView::Typed(TypedResponse {
            kind: ResponseKind::TextCompletion,
            model: Some(&answer.model),
            usage: BillingUsage::Mapping(&usage),
            service_tier: answer.service_tier.as_deref(),
            hidden_params: Some(&hidden),
        });
        self.calculate(shared, &response, (self.clock)()).await
    }

    async fn calculate(
        &self,
        shared: &Arc<Engine>,
        response: &ResponseView<'_>,
        now: DateTime<Utc>,
    ) -> Result<Decimal, GenericError> {
        let end = Moment::DateTime(now.fixed_offset());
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
        let parts = AnswerParts::read(&request).map_err(internal)?;
        let args = parts.completion_args(&request);
        engine
            .charge(&args, &mut || SystemTime::from(now), None::<&mut Capture>)
            .await
            .map_err(internal)
    }
}
