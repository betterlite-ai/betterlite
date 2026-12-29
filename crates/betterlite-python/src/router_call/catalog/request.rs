use super::edits::Live;
use super::{NativeErrorPayload, encode, invalid, native};
use betterlite_config::sections::router_weights::Weights;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::{Json as Field, Object};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError as Lookup;
use betterlite_router::lar1_routing::metadata::Lar1Metadata;
use betterlite_router::model_group_info::fields::text_list;
use betterlite_router::model_group_usage::access_filter::KeyGrants;
use betterlite_router::router_core::{error::RoutingError, pipeline::StrategyRoute as Route};
use betterlite_router::static_eligibility::error::EligibilityError;
use betterlite_router::static_eligibility::request::RequestFacts as Facts;
use betterlite_router::strategy::{self, Strategy as Selector, StrategyContext};
use betterlite_router::strategy_dispatch::override_resolution::resolve;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as Strategy;
use betterlite_router::strategy_dispatch::types::{Resolution, RoutingRequest};
use betterlite_tokenizer::count::request::{Message, TextInput, TokenRequest};
use pyo3::{PyErr, PyResult, Python, types::PyAnyMethods as _};
use pyo3_async_runtimes::tokio::get_runtime;
use serde::Deserialize;
use std::sync::Arc;
use tokio::{task::JoinSet, time::timeout};
#[derive(Deserialize)]
pub(super) struct Selection {
    pub(super) model: String,
    #[serde(default)]
    pub(super) disable_token_counter: bool,
    pub(super) messages: Option<Vec<Json>>,
    pub(super) input: Option<Json>,
    pub(super) specific_deployment: Option<bool>,
    pub(super) request_kwargs: Option<Options>,
}
#[derive(Default, Deserialize)]
pub(super) struct Options {
    pub(super) input: Option<Json>,
    instructions: Option<String>,
    tools: Option<Vec<Json>>,
    system: Option<Json>,
    response_format: Option<Json>,
    allowed_model_region: Option<String>,
    #[serde(rename = "_target_order")]
    order: Option<i64>,
    #[serde(rename = "_router_weights")]
    pub(super) weights: Option<Weights>,
    #[serde(rename = "_excluded_deployment_ids")]
    pub(super) excluded: Option<Vec<String>>,
    #[serde(rename = "_retry_skipped_deployment_ids")]
    pub(super) skipped: Option<Vec<String>>,
    #[serde(rename = "_encrypted_content_affinity_pinned")]
    pub(super) pinned: Option<bool>,
    pub(super) routing_strategy: Option<String>,
    #[serde(flatten)]
    pub(super) prompt: Object,
}
impl Options {
    pub(super) fn grants(&self, bucket: &str) -> Option<KeyGrants> {
        let metadata = self.prompt.get(bucket)?.as_object()?;
        let key = metadata.get("user_api_key_auth")?.as_object()?;
        let names = |field: &str| {
            let Some(Field::List(list)) = key.get(field) else {
                return Vec::new();
            };
            list.iter()
                .filter_map(Field::as_str)
                .map(str::to_owned)
                .collect()
        };
        Some(KeyGrants {
            models: names("models"),
            team_models: names("team_models"),
        })
    }
    pub(super) fn team(&self) -> Option<&str> {
        ["metadata", "litellm_metadata"].iter().find_map(|name| {
            let fields = self.prompt.get(*name)?.as_object()?;
            let team = fields.get("user_api_key_team_id")?.as_str();
            team.filter(|id| !id.is_empty())
        })
    }
    pub(super) fn metadata(&self) -> Result<Lar1Metadata, PyErr> {
        let fields = self.prompt.get("metadata").and_then(Field::as_object);
        let lar1 = fields.and_then(|metadata| metadata.get("lar1"));
        let bytes = lar1.map(serde_json::to_vec).transpose().map_err(invalid)?;
        let metadata = bytes.as_deref().map(Lar1Metadata::from_request_metadata);
        Ok(metadata.unwrap_or_default())
    }
    pub(super) fn inputs(&mut self, messages: Option<Vec<Json>>, input: Option<Json>) -> Facts {
        Facts {
            messages,
            input,
            instructions: self.instructions.take(),
            tools: self.tools.take().unwrap_or_default(),
            system: self.system.take(),
            response_format: self.response_format.is_some(),
            allowed_model_region: self.allowed_model_region.take(),
            target_order: self.order,
            input_token_count: None,
            compaction_pending: false,
        }
    }
}
pub(super) fn choose(route: &mut Route<'_>, model: &str) -> PyResult<Resolution> {
    let mut query = RoutingRequest {
        resolved_model: model,
        strategy: route.override_strategy,
        bindings: None,
    };
    let mut result = resolve(route.dispatch, &mut query, &route.scope);
    let Some(ignored) = result.ignored_override.take() else {
        return Ok(result);
    };
    let choices = ignored.supported.into_iter();
    let allowed: Vec<_> = choices.map(Strategy::wire_name).collect();
    Python::attach(|py| {
        let logging = py.import("logging")?;
        let logger = logging.call_method1("getLogger", ("LiteLLM Router",))?;
        let message =
            "Ignoring per-request routing_strategy override '%s'; supported overrides: %s.";
        logger.call_method1("warning", (message, ignored.raw, allowed))?;
        Ok(result)
    })
}
pub(super) async fn count(live: &Live, facts: &Facts, mode: Strategy) -> Option<usize> {
    if !mode.has_selector() || mode == Strategy::LeastBusy {
        return None;
    }
    let waiting = live.waiters.try_acquire().ok()?;
    let task = async move {
        let permit = Arc::clone(&live.admission).acquire_owned().await.ok()?;
        drop(waiting);
        let counter = Arc::clone(&live.counter);
        let payload = serde_json::to_vec(&(&facts.input, &facts.messages)).ok()?;
        let mut jobs = JoinSet::new();
        jobs.spawn_blocking(move || {
            let (text, messages): (Option<TextInput>, Option<Vec<Message>>) =
                serde_json::from_slice(&payload).ok()?;
            let request = TokenRequest {
                model: "",
                custom_tokenizer: None,
                text: text.as_ref(),
                messages: messages.as_deref(),
                count_response_tokens: Some(false),
                tools: None,
                tool_choice: None,
            };
            let result = get_runtime().block_on(counter.count(&request));
            drop(permit);
            result.ok()
        });
        jobs.join_next().await?.ok()?
    };
    timeout(live.timeout, task).await.ok()?
}
pub(super) async fn select_healthy(
    live: &Live,
    catalog: &DeploymentCatalog,
    context: StrategyContext<'_>,
    sync: bool,
    pinned: Option<bool>,
) -> PyResult<String> {
    let (model, rows) = (context.model_group, context.deployments);
    let request = context.route.request;
    let named = !request.specific_deployment && !catalog.model_names.contains(request.model);
    if let [row] = rows
        && ((!sync && pinned == Some(true)) || (named && row.id() == Some(request.model)))
    {
        return encode(&row.to_json());
    }
    // Sync cost routing and groups configured with LAR-1 have no pool selector.
    let mode = context.resolution.strategy;
    if mode != Strategy::Lar1
        && (!sync || mode != Strategy::CostBasedRouting)
        && let Some(selector) = Selector::of(mode)
    {
        let mut random = (live.random)()?;
        let index = strategy::select(selector, context, &mut random)
            .await
            .map_err(|error| routing_error(model, &error))?;
        if let Some(row) = rows.get(index) {
            return encode(&row.to_json());
        }
    }
    Err(limit(live, catalog, model))
}
pub(super) fn limit(live: &Live, catalog: &DeploymentCatalog, model: &str) -> PyErr {
    let lookup = live.router.catalog_queries(catalog).lookup;
    let keys = lookup.get_model_ids(Some(model), false);
    let ids = match text_list(&Json::List(keys), "model_ids") {
        Ok(ids) => ids,
        Err(error) => return invalid(error),
    };
    let delay = live.services.min_cooldown(&ids);
    let details = (model, delay, false, live.services.cooldown_list(), ids);
    match encode(&details) {
        Ok(text) => native(NativeErrorPayload::plain("RouterRateLimitError", text)),
        Err(failure) => failure,
    }
}
pub(super) fn routing_error(model: &str, error: &RoutingError) -> PyErr {
    let (kind, status, name) =
        if let RoutingError::Eligibility(EligibilityError::Blocked { model: provider }) = error {
            ("ServiceUnavailableError", 503, provider.as_str())
        } else if let RoutingError::Catalog(reason) = error {
            let name = match reason {
                Lookup::NoHealthyDeployments { model: target }
                | Lookup::OnlyStrategyMarkers { model: target }
                | Lookup::AmbiguousTeams { model: target } => target.as_str(),
                Lookup::Reserved { .. } | Lookup::UnindexedCandidate { .. } => model,
            };
            ("BadRequestError", 400, name)
        } else {
            return invalid(error);
        };
    let mut payload = NativeErrorPayload::plain(kind, error.to_string());
    payload.model = Some(name.to_owned());
    payload.status_code = Some(status);
    native(payload)
}
