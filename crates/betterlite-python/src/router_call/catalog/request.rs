use super::edits::Live;
use super::{NativeErrorPayload, encode, invalid, native};
use betterlite_config::sections::router_weights::Weights;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::{Json as Field, Object};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::lar1_routing::metadata::Lar1Metadata;
use betterlite_router::model_catalog_lookup::listing::get_all_deployments;
use betterlite_router::router_core::{candidates::deployment_ids, no_deployment::NoDeployment};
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
use tokio::task::JoinSet;
#[derive(Deserialize)]
pub(super) struct Selection {
    pub(super) model: String,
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
    #[serde(default, rename = "_excluded_deployment_ids")]
    pub(super) excluded: Vec<String>,
    #[serde(default, rename = "_retry_skipped_deployment_ids")]
    pub(super) skipped: Vec<String>,
    pub(super) routing_strategy: Option<String>,
    #[serde(flatten)]
    pub(super) prompt: Object,
}
impl Options {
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
    let permit = Arc::clone(&live.admission).acquire_owned().await.ok()?;
    let counter = Arc::clone(&live.counter);
    let payload = serde_json::to_vec(&(&facts.input, &facts.messages)).ok()?;
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || {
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
    tasks.join_next().await?.ok()?
}
pub(super) async fn select_healthy(
    live: &Live,
    catalog: &DeploymentCatalog,
    context: StrategyContext<'_>,
    sync: bool,
) -> PyResult<String> {
    let (model, rows) = (context.model_group, context.deployments);
    if !context.route.request.specific_deployment
        && !catalog.model_names.contains(model)
        && let [row] = rows
        && row.id() == Some(model)
    {
        return encode(&row.to_json());
    }
    // Sync cost routing and groups configured with LAR-1 have no pool selector.
    let can_select = !sync && context.resolution.strategy != Strategy::Lar1;
    if can_select && let Some(selector) = Selector::of(context.resolution.strategy) {
        let mut random = (live.random)()?;
        let index = strategy::select(selector, context, &mut random)
            .await
            .map_err(|error| routing_error(model, &error))?;
        if let Some(row) = rows.get(index) {
            return encode(&row.to_json());
        }
    }
    let ids = if sync {
        deployment_ids(rows)
    } else {
        deployment_ids(&get_all_deployments(catalog, model, None, None))
    };
    let delay = live.services.min_cooldown(&ids);
    let cooling = live.services.cooldown_list();
    let error = NoDeployment::new(model.to_owned(), delay, false, cooling, ids);
    Err(routing_error(model, &RoutingError::from(error)))
}
pub(super) fn routing_error(model: &str, error: &RoutingError) -> PyErr {
    let (kind, status, name) = if let RoutingError::NoDeployment(limit) = error {
        let group = &limit.model;
        let time = limit.cooldown_time;
        let checks = limit.enable_pre_call_checks;
        let details = (group, time, checks, &limit.cooldown_list, &limit.model_ids);
        return match encode(&details) {
            Ok(text) => native(NativeErrorPayload::plain("RouterRateLimitError", text)),
            Err(failure) => failure,
        };
    } else if let RoutingError::Eligibility(EligibilityError::Blocked { model: provider }) = error {
        ("ServiceUnavailableError", 503, provider.as_str())
    } else if let RoutingError::Catalog(_) = error {
        ("BadRequestError", 400, model)
    } else {
        return invalid(error);
    };
    let mut payload = NativeErrorPayload::plain(kind, error.to_string());
    payload.model = Some(name.to_owned());
    payload.status_code = Some(status);
    native(payload)
}
