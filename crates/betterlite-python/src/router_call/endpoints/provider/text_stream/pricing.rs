use super::super::{EndpointError, convert, fields::text_at, text_options};
use super::{GenericError, Json, RequestMap, TextSession, chat, internal};
use crate::cost::engine::Engine;
use crate::cost::settings::Settings;
use betterlite_core::cost::completion::args::CompletionArgs;
use betterlite_core::cost::context::response_time::ResponseTiming;
use betterlite_core::cost::image_dispatch::options::SizePattern;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::recording::identity::metadata::{base_model, uses_custom_pricing};
use betterlite_core::cost::recording::{
    CostRequest, answer_parts::AnswerParts, breakdown::Capture,
};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_logging::datadog_llm_obs::values::{as_text, mapping_field};
use betterlite_logging::fields::timestamps::Moment;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::builtin::is_generalized_model_info;
use betterlite_models::request_pricing::{entry::build_custom_pricing_entry, fields::same_value};
use betterlite_models::source::CatalogSnapshot;
use betterlite_router_ports::proxy_router::model_info::tables::live_registration_info;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_streaming::streamed_response_assembly::response::ChatResponse;
use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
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
    opened: Option<Arc<ModelCostMap>>,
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
        let Some((billed, options)) = text_options::stream_billing(args)? else {
            return Ok(None);
        };
        let requested = args.get("model").and_then(as_text).unwrap_or_default();
        let supplied = text_at(args, "custom_llm_provider")?;
        let (selected, bare) = text_options::target(requested, supplied.as_deref(), session);
        let (provider, model) = (selected.to_owned(), bare.to_owned());
        let info = mapping_field(args, "model_info").and_then(|row| row.get("id"));
        let deployment = info.and_then(as_text).map(str::to_owned);
        let prices = registration(args, &provider, billed);
        let router = Weak::clone(&registered.0.lock().unwrap_or_else(PoisonError::into_inner));
        Ok(Some(Self {
            custom: uses_custom_pricing(args).map_err(EndpointError::Invalid)?,
            base: base_model(args).map_err(EndpointError::Invalid)?,
            chat: (provider == "openai")
                .then(|| chat::policy(session, args, &model))
                .transpose()?,
            opened: router.upgrade().map(|live| live.cost_map_snapshot()),
            router,
            model,
            provider,
            deployment,
            options,
            prices,
            start: Moment::DateTime(clock().fixed_offset()),
            clock,
        }))
    }

    fn catalog(&self, engine: &Engine) -> Result<Arc<CatalogSnapshot>, GenericError> {
        let mut catalog = engine.settings.lookup.model_cost.load();
        let router = self.router.upgrade();
        let latest = router.as_ref().map(|live| live.cost_map_snapshot());
        if let Some(map) = latest.as_ref().or(self.opened.as_ref()) {
            Arc::make_mut(&mut catalog).cost_map = Arc::clone(map);
        }
        let (true, Some(id)) = (self.custom, &self.deployment) else {
            return Ok(catalog);
        };
        let name = router.map_or_else(|| id.clone(), |live| registered_key(&live, id));
        let mut prices = self.prices.clone();
        if let Some(opened) = &self.opened {
            let initial = entry(opened, &name)?;
            let mut current = entry(&catalog.cost_map, &name)?;
            // A later registration supersedes only the request fields it changed.
            prices.retain(|key, value| {
                let previous = initial.get(key);
                let changed = |rate: &Json| previous.is_none_or(|old| !same_value(old, rate));
                changed(value) && !current.get(key).is_some_and(changed)
            });
            if prices.is_empty() {
                return Ok(catalog);
            }
            current.extend(prices);
            prices = current;
        }
        let mut entries = catalog.cost_map.entries.clone();
        entries.insert(name, to_raw_value(&prices).map_err(internal)?);
        let vertex = catalog.cost_map.vertex.clone();
        Arc::make_mut(&mut catalog).cost_map = Arc::new(ModelCostMap { entries, vertex });
        Ok(catalog)
    }

    pub(super) fn cost(
        &self,
        engine: &Engine,
        answer: &ChatResponse,
    ) -> impl Future<Output = Result<Decimal, GenericError>> {
        let catalog = self.catalog(engine);
        async move {
            let snapshot = catalog?;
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
            self.calculate(engine, snapshot, &response, (self.clock)())
                .await
        }
    }

    async fn calculate(
        &self,
        engine: &Engine,
        catalog: Arc<CatalogSnapshot>,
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
        let parts = AnswerParts::read(&request).map_err(internal)?;
        let args = parts.completion_args(&request);
        charge_at(engine, catalog, &args, now).await
    }
}

// The request's entry for the deployment: a caller's own credentials make a fresh one, priced from its model_info and pricing params alone.
fn registration(args: &RequestMap, provider: &str, mut prices: RequestMap) -> RequestMap {
    let info = mapping_field(args, "model_info");
    if let Some(own) = info.filter(|row| row.contains_key("original_model_id")) {
        prices.clone_from(own);
        prices.extend(build_custom_pricing_entry(provider, args, None));
    }
    let rate = |key: &str| args.get(key).is_some_and(|value| *value != Json::Null);
    // LiteLLM registers the call's provider over the deployment's entry only for these rates.
    if (rate("input_cost_per_token") && rate("output_cost_per_token"))
        || PER_SECOND.split_whitespace().any(rate)
    {
        prices.insert(
            "litellm_provider".to_owned(),
            Json::Text(provider.to_owned()),
        );
    }
    prices
}

// Registration files a deployment id that names a catalog model under that model's key.
fn registered_key(live: &ProxyRouter, id: &str) -> String {
    let cost = live.lookup.model_cost.load();
    let mut guard = live.registry.lock().unwrap_or_else(PoisonError::into_inner);
    let registry = &mut *guard;
    let found = live_registration_info(live, id, &registry.model_cost, &mut registry.keys);
    let info = found.now_or_never().flatten();
    let rules = &cost.catalog.generalizations;
    let builtin = info.filter(|row| !is_generalized_model_info(&registry.model_cost, row, rules));
    drop(guard);
    let Some(Json::Text(key)) = builtin.and_then(|mut row| row.shift_remove("key")) else {
        return id.to_owned();
    };
    key
}

fn entry(map: &ModelCostMap, name: &str) -> Result<RequestMap, GenericError> {
    let Some(raw) = map.entries.get(name) else {
        return Ok(RequestMap::new());
    };
    serde_json::from_str(raw.get()).map_err(internal)
}

async fn charge_at(
    engine: &Engine,
    catalog: Arc<CatalogSnapshot>,
    args: &CompletionArgs<'_>,
    now: DateTime<Utc>,
) -> Result<Decimal, GenericError> {
    let settings = &engine.settings;
    let local = Settings {
        lookup: settings.lookup.over(catalog),
        pattern: SizePattern::new().map_err(internal)?,
        models: settings.models.clone(),
        database: settings.database.clone(),
        discount: settings.discount.clone(),
        margin: settings.margin.clone(),
    };
    Engine { settings: local }
        .charge(args, &mut || SystemTime::from(now), None::<&mut Capture>)
        .await
        .map_err(internal)
}
