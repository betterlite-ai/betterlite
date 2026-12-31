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
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_streaming::streamed_response_assembly::response::ChatResponse;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::value::to_raw_value;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::SystemTime;
mod tests;

// The router whose registered cost map prices its streams, as litellm.model_cost does; assembly binds it once built.
#[derive(Default)]
pub(in crate::router_call) struct Registered(pub(in crate::router_call) Mutex<Weak<ProxyRouter>>);
const PER_SECOND: &str = "input_cost_per_second output_cost_per_second cost_per_second";

pub(in crate::router_call::endpoints) struct Route {
    pub(in crate::router_call::endpoints) chat: Option<chat::Policy>,
    model: String,
    provider: String,
    base: Option<String>,
    router: Weak<ProxyRouter>,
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
        registered: &Registered,
        clock: fn() -> DateTime<Utc>,
    ) -> Result<Option<Self>, GenericError> {
        let Some((mut prices, options)) = text_options::stream_billing(args)? else {
            return Ok(None);
        };
        let requested = args.get("model").and_then(as_text).unwrap_or_default();
        let supplied = text_at(args, "custom_llm_provider")?;
        let (selected, unprefixed) = text_options::target(requested, supplied.as_deref(), session);
        let provider = selected.to_owned();
        let model = unprefixed.to_owned();
        let info = args
            .get("model_info")
            .and_then(|data| object_field(data, "id"));
        let deployment = info.and_then(as_text).map(str::to_owned);
        let custom = uses_custom_pricing(args).map_err(EndpointError::Invalid)?;
        let rate = |key: &str| args.get(key).is_some_and(|value| *value != Json::Null);
        // LiteLLM registers the call's provider over the deployment's entry only for these rates.
        if (rate("input_cost_per_token") && rate("output_cost_per_token"))
            || PER_SECOND.split_whitespace().any(rate)
        {
            prices.insert("litellm_provider".to_owned(), Json::Text(provider.clone()));
        }
        let base = base_model(args).map_err(EndpointError::Invalid)?;
        Ok(Some(Self {
            chat: (provider == "openai")
                .then(|| chat::policy(session, args, &model))
                .transpose()?,
            base,
            router: Weak::clone(&registered.0.lock().unwrap_or_else(PoisonError::into_inner)),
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
        let router = self.router.upgrade();
        let registered = router.as_deref().map(ProxyRouter::cost_map_snapshot);
        let overlay = self.deployment.as_ref().filter(|_| self.custom);
        if registered.is_none() && overlay.is_none() {
            return Ok(Arc::clone(shared));
        }
        // The router's map is read at the charge, and neither it nor a caller override reaches another stream.
        let mut catalog = shared.settings.lookup.model_cost.load();
        let snapshot = Arc::make_mut(&mut catalog);
        let mut map = registered.unwrap_or_else(|| Arc::clone(&snapshot.cost_map));
        if let Some(name) = overlay {
            let mut entries = map.entries.clone();
            entries.insert(name.clone(), to_raw_value(&self.prices).map_err(internal)?);
            let vertex = map.vertex.clone();
            map = Arc::new(ModelCostMap { entries, vertex });
        }
        snapshot.cost_map = map;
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
