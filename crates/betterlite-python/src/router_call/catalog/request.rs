use super::{Arc, Live, Payload, PyErr, PyResult, Python, Reply, Strategy, selection::View};
use super::{BTreeMap, Duration, Semaphore, VALUE_ERROR, checked, encode, get_runtime, native};
use betterlite_config::sections::router_weights::Weights;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_catalog::error::CatalogLookupError as Lookup;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::lar1_routing::metadata::Lar1Metadata;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::model_group_info::fields::text_list;
use betterlite_router::model_group_usage::access_filter::KeyGrants;
use betterlite_router::router_core::route::RouteRequest;
use betterlite_router::router_core::{error::RoutingError, pipeline::StrategyRoute as Route};
use betterlite_router::static_eligibility::error::EligibilityError;
use betterlite_router::static_eligibility::request::RequestFacts as Facts;
use betterlite_router::strategy::{self, Strategy as Selector, StrategyContext as Context};
use betterlite_router::strategy_dispatch::override_resolution::resolve;
use betterlite_router::strategy_dispatch::types::{Resolution, RoutingRequest};
use betterlite_tokenizer::count::wire::TokenRequestWire;
use pyo3::exceptions::{PyRuntimeError, PyTimeoutError};
use pyo3::types::PyAnyMethods as _;
use serde::Deserialize;
use tokio::{task::JoinSet, time::timeout};
#[derive(Deserialize)]
pub(super) struct Selection {
    pub(super) model: String,
    #[serde(default)]
    pub(super) disable_token_counter: bool,
    #[serde(default)]
    pub(super) model_alias_map: BTreeMap<String, String>,
    pub(super) messages: Option<Vec<Json>>,
    pub(super) input: Option<Json>,
    pub(super) specific_deployment: Option<bool>,
    pub(super) request_kwargs: Option<Options>,
}
#[derive(Default, Deserialize)]
pub(super) struct Options {
    model: Option<String>,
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
    pub(super) prompt: JsonObject,
}
impl Options {
    fn principal(&self, bucket: &str) -> Option<&JsonObject> {
        let Json::Object(fields) = self.prompt.get(bucket)? else {
            return None;
        };
        let Json::Object(key) = fields.get("user_api_key_auth")? else {
            return None;
        };
        Some(key)
    }
    pub(super) fn grants(&self, bucket: &str) -> Option<KeyGrants> {
        let key = self.principal(bucket)?;
        let names = |field: &str| {
            let Some(Json::List(items)) = key.get(field) else {
                return Vec::new();
            };
            items
                .iter()
                .filter_map(|item| match item {
                    Json::Text(name) => Some(name.clone()),
                    Json::Null
                    | Json::Bool(_)
                    | Json::Number(_)
                    | Json::List(_)
                    | Json::Object(_) => None,
                })
                .collect()
        };
        Some(KeyGrants {
            models: names("models"),
            team_models: names("team_models"),
        })
    }
    pub(super) fn apply_team_name<'req>(&'req self, request: &mut RouteRequest<'req>) {
        let authority = request.authority;
        let (None, true) = (authority.team_id, authority.proxy_admin) else {
            return;
        };
        let group = ["metadata", "litellm_metadata"]
            .into_iter()
            .find_map(|bucket| {
                let Json::Object(fields) = self.prompt.get(bucket)? else {
                    return None;
                };
                text(fields, "model_group")
            });
        // The admin exception requires an explicit name, even after lookup found a team row.
        if let Some(model) = self.model.as_deref().or(group) {
            request.model = model;
        } else {
            request.authority.proxy_admin = false;
        }
    }
    pub(super) fn authority(&self) -> Authority<'_> {
        let buckets = ["metadata", "litellm_metadata"];
        let principal = buckets.iter().find_map(|bucket| self.principal(bucket));
        let role = principal.and_then(|key| text(key, "user_role"));
        let team_id = buckets.iter().find_map(|name| {
            let Json::Object(fields) = self.prompt.get(*name)? else {
                return None;
            };
            text(fields, "user_api_key_team_id").filter(|value| !value.is_empty())
        });
        Authority {
            team_id,
            proxy_admin: role == Some("proxy_admin"),
        }
    }
    pub(super) fn metadata(&self) -> Result<Lar1Metadata, PyErr> {
        let Some(Json::Object(fields)) = self.prompt.get("metadata") else {
            return Ok(Lar1Metadata::default());
        };
        let lar1 = fields.get("lar1");
        let bytes = checked(lar1.map(serde_json::to_vec).transpose())?;
        let values = bytes.as_deref().map(Lar1Metadata::from_request_metadata);
        Ok(values.unwrap_or_default())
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
    let result = resolve(route.dispatch, &mut query, &route.scope);
    if let Some(ignored) = &result.ignored_override {
        let raw = ignored.raw.as_deref().unwrap_or_default();
        let choices = ignored.supported.iter().copied();
        let allowed: Vec<_> = choices.map(Strategy::wire_name).collect();
        warn(&format!(
            "Ignoring per-request routing_strategy override '{raw}'; supported overrides: {allowed:?}."
        ))?;
    }
    Ok(result)
}
pub(super) fn warn(message: &str) -> PyResult<()> {
    Python::attach(|py| {
        let logging = py.import("logging")?;
        let logger = logging.call_method1("getLogger", ("LiteLLM Router",))?;
        logger.call_method1("warning", (message,))?;
        Ok(())
    })
}
type Count = PyResult<Option<usize>>;
type Slots = Arc<Semaphore>;
pub(super) async fn run_count<F>(slots: &Slots, queue: &Semaphore, ttl: Duration, job: F) -> Count
where
    F: FnOnce() -> Option<usize> + Send + 'static,
{
    let Ok(waiting) = queue.try_acquire() else {
        return Err(PyRuntimeError::new_err("token counter overloaded"));
    };
    let task = async move {
        let permit = checked(Arc::clone(slots).acquire_owned().await)?;
        drop(waiting);
        let mut jobs = JoinSet::new();
        jobs.spawn_blocking(move || {
            let _slot = permit;
            job()
        });
        let joined = checked(jobs.join_next().await.transpose())?;
        checked(joined.ok_or("token counter stopped"))
    };
    timeout(ttl, task)
        .await
        .map_err(|_elapsed| PyTimeoutError::new_err("token counter timed out"))?
}
pub(super) async fn count(live: &Live, facts: &Facts, mode: Strategy) -> Count {
    if !mode.has_selector() || mode == Strategy::LeastBusy {
        return Ok(None);
    }
    let counter = Arc::clone(&live.counter);
    let (text, messages) = (facts.input.clone(), facts.messages.clone().map(Json::List));
    run_count(&live.admission, &live.waiters, live.timeout, move || {
        let input = BTreeMap::from([("text", text), ("messages", messages)]);
        let wire = TokenRequestWire::deserialize(serde_json::to_value(input).ok()?).ok()?;
        let request = wire.request(None);
        get_runtime().block_on(counter.count(&request)).ok()
    })
    .await
}
pub(super) async fn select_healthy(view: &View, ctx: Context<'_>, sync: bool) -> Reply {
    let (model, rows) = (ctx.model_group, ctx.deployments);
    let mode = ctx.resolution.strategy;
    let supported = mode != Strategy::Lar1 && (!sync || mode != Strategy::CostBasedRouting);
    if supported && let Some(selector) = Selector::of(mode) {
        let mut random = (view.data.live.random)()?;
        let result = strategy::select(selector, ctx, &mut random).await;
        let index = result.map_err(|error| routing_error(model, &error))?;
        if let Some(row) = rows.get(index) {
            return encode(&row.to_json());
        }
    }
    // Sync keeps the common lookup name even if a further alias chose the strategy.
    limit(view, if sync { view.common() } else { model })
}
pub(super) fn limit(view: &View, model: &str) -> Reply {
    let services = &view.data.live.services;
    let lookup = view.data.lookup(&view.snapshot);
    let items = Json::List(lookup.get_model_ids(Some(model), false));
    let ids = checked(text_list(&items, "model_ids"))?;
    let delay = services.min_cooldown(&ids);
    let body = encode(&(model, delay, false, services.cooldown_list(), ids))?;
    Err(native(Payload::plain("RouterRateLimitError", body)))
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
            return native(Payload::plain(VALUE_ERROR, error.to_string()));
        };
    let mut payload = Payload::plain(kind, error.to_string());
    payload.model = Some(name.to_owned());
    payload.status_code = Some(status);
    native(payload)
}
