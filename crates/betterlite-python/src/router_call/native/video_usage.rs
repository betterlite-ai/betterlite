use super::{GenericOutcome, ProxyRouter, RouterCaches};
use async_trait::async_trait;
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::{decisions::Json, resolution::ResolutionError};
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::fallback_attempts::metadata::ROUTER_METADATA_BUCKETS;
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::group::ModelGroupInfo as GroupInfo;
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::GroupSources;
use betterlite_router::model_group_usage::counters::UsageCounterCache;
use betterlite_router::model_group_usage::metadata::GroupMetadata;
use betterlite_router::model_group_usage::response_headers as usage_headers;
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_observations::logged::{deployment_usage, request_facts};
use betterlite_router::router_observations::usage::DeploymentUsage;
use betterlite_router::routing_state::metadata::COUNTED_TOKENS_KEY;
use betterlite_router_ports::proxy_router::deployment_info::deployment_model_info;
use betterlite_router_ports::proxy_router::model_info::InstalledRouter;
use betterlite_sdk::call_setup::RequestMap as Args;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericRequest, GenericStream};
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError as Error};
use betterlite_sdk::router_generic::RouterGenericParts;
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use futures_util::FutureExt as _;
use serde_json::Number;
use std::{convert::Infallible, sync::Arc, time::SystemTime};
const LIST: &str = "avideo_list";
pub(crate) const COMPLETE_TEXT_STREAM: &str = "_router_text_complete";
struct Observed<T>(T, Arc<Usage>);
pub(in crate::router_call) struct List(pub(in crate::router_call) Executor);
struct Usage(Arc<ProxyRouter>, RouterCaches, Arc<dyn WrapperClock>);
pub(super) fn install(
    parts: &mut RouterGenericParts,
    entries: &mut [(String, Executor)],
    router: &Arc<ProxyRouter>,
    caches: &RouterCaches,
) {
    for (_, executor) in entries.iter_mut().filter(|(name, _)| name == LIST) {
        *executor = Arc::new(List(Arc::clone(executor)));
    }
    let clock = Arc::clone(&parts.completion.parts.clock);
    let usage = Usage(Arc::clone(router), caches.clone(), clock);
    parts.fallbacks = Arc::new(Observed(Arc::clone(&parts.fallbacks), Arc::new(usage)));
}
#[async_trait]
impl GenericCallExecutor for List {
    async fn call(&self, mut request: GenericRequest) -> Answer {
        if request.call_type == "video_list" {
            request.args.shift_remove("model_info");
        }
        // Deployment defaults can restore stale credits right up to the usage callback.
        clear_usage_credit(&mut request.args);
        self.0.call(request).await
    }
}

fn clear_usage_credit(args: &mut Args) {
    for key in ROUTER_METADATA_BUCKETS {
        if let Some(Json::Object(fields)) = args.get_mut(key) {
            fields.shift_remove(COUNTED_TOKENS_KEY);
        }
    }
}
#[async_trait]
impl GenericFallbacks for Observed<Arc<dyn GenericFallbacks>> {
    fn update(&self, model: &str, request: &mut Args, metadata_key: &str) -> Result<(), Error> {
        self.0.update(model, request, metadata_key)
    }
    async fn run(&self, run: Box<FallbackRun>, attempt: Arc<dyn GenericAttempt>) -> Answer {
        let function = run.request.get("original_generic_function");
        if function.and_then(as_text) != Some(LIST) {
            return self.0.run(run, attempt).await;
        }
        let list = Observed(attempt, Arc::clone(&self.1));
        self.0.run(run, Arc::new(list)).await
    }
}
#[async_trait]
impl GenericAttempt for Observed<Arc<dyn GenericAttempt>> {
    async fn call(&self, request: Args) -> Answer {
        // Deployment defaults can replace model_group, and every fallback chooses a new model.
        let model_group = request.get("model").and_then(as_text);
        let result = self.0.call(request.clone()).await?;
        let GenericOutcome::Json(Json::Object(page)) = result else {
            return Ok(result);
        };
        let response = Response::Object(page);
        let body = self.stamp(response, model_group, &request).await?;
        Ok(GenericOutcome::Json(Json::Object(body)))
    }
}

impl<T: Sync> Observed<T> {
    async fn stamp(
        &self,
        response: Response,
        model_group: Option<&str>,
        request: &Args,
    ) -> Result<Args, GenericError> {
        let usage @ Usage(router, _, clock) = self.1.as_ref();
        let snapshot = router.catalog_snapshot();
        let rows = router
            .catalog_queries(&snapshot, &router.indexes_snapshot())
            .lookup
            .get_model_list(model_group, None)
            .map_err(|error| plain_error(&error.to_string()))?;
        let headers = usage_headers::ResponseHeadersRequest {
            response,
            model_group,
            request_kwargs: Some(request),
            model_list: Some(&rows),
            metadata: usage,
            cache: usage,
            now: SystemTime::from(clock.now()),
        };
        let stamped = usage_headers::set_response_headers(headers).await;
        match stamped.map_err(|err| plain_error(&err.to_string()))? {
            Response::Object(body) | Response::Attributed(body) => Ok(body),
            Response::Absent | Response::Stream | Response::Opaque => {
                Err(GenericError::from(plain_error("missing routed response")))
            }
        }
    }
}

pub(crate) fn install_text(entries: &mut [(String, Executor)], native: &super::NativeRouter) {
    for (name, executor) in entries {
        if name == "atext_completion"
            && let Ok(router) = native.endpoints.source.current()
        {
            let clock = Arc::clone(&native.endpoints.parts.completion.parts.clock);
            let usage = Usage(router, native.caches.clone(), clock);
            *executor = Arc::new(Observed(Arc::clone(executor), Arc::new(usage)));
        }
    }
}

#[async_trait]
impl GenericCallExecutor for Observed<Executor> {
    async fn call(&self, mut request: GenericRequest) -> Answer {
        clear_usage_credit(&mut request.args);
        let args = request.args.clone();
        let reply = self.0.call(request).await?;
        let GenericOutcome::Stream(inner) = reply else {
            return Ok(reply);
        };
        let facts = request_facts(&args);
        let response = Response::Attributed(inner.hidden_params());
        let mut route = self.stamp(response, facts.model_group, &args).await?;
        if args.get("complete_response") == Some(&Json::Bool(true)) {
            route.insert(COMPLETE_TEXT_STREAM.to_owned(), Json::Bool(true));
        }
        let options = args.get("stream_options").cloned().unwrap_or(Json::Null);
        route.insert("_router_text_stream_options".to_owned(), options);
        if let (Some(id), Some(group)) = (facts.deployment_id, facts.model_group)
            && tracks_usage(&self.1.0, id, group)
            && let Some(Json::Object(headers)) = route.get_mut("additional_headers")
            && let Some(Json::Number(rpm)) = headers.get_mut("x-ratelimit-remaining-requests")
            && let Some(left) = rpm.as_i64()
        {
            *rpm = Number::from(left.saturating_sub(1));
        }
        Ok(GenericOutcome::Stream(Box::new(Stamped(inner, route))))
    }
}

fn tracks_usage(router: &ProxyRouter, id: &str, group: &str) -> bool {
    let catalog = router.catalog_snapshot();
    let deployment = catalog
        .id_index
        .get(id)
        .and_then(|index| catalog.models.get(*index));
    deployment.is_some_and(|found| {
        deployment_model_info(router, found, group).is_ok_and(|info| {
            let fields = info.as_ref().unwrap_or(&found.model_info);
            deployment_usage(found, fields) != DeploymentUsage::default()
        })
    })
}

pub(crate) struct Stamped(pub(crate) Box<dyn GenericStream>, pub(crate) Args);

#[async_trait]
impl GenericStream for Stamped {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        self.0.next_chunk().await
    }
    async fn close(&mut self) {
        self.0.close().await;
    }
    fn hidden_params(&self) -> Args {
        self.1.clone()
    }
    fn has_buffered_provider_output(&self) -> bool {
        self.0.has_buffered_provider_output()
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        self.0.chunks()
    }
    fn messages(&self) -> Option<Vec<Json>> {
        self.0.messages()
    }
    fn model(&self) -> Option<String> {
        self.0.model()
    }
}
#[async_trait]
impl GroupMetadata for Usage {
    type Error = GroupInfoError<ResolutionError>;
    async fn cached_group_info(&self, model_group: &str) -> Result<Option<GroupInfo>, Self::Error> {
        let installed = InstalledRouter::new(&self.0);
        let snapshot = &installed.snapshot;
        let catalog = CatalogSnapshot { catalog: snapshot };
        let resolution = &installed.resolution;
        let cost_map = &self.0.cost_map_snapshot();
        let sources = GroupSources {
            deployment_info: &installed.metadata(&catalog),
            providers: &ContextProviderResolver { resolution },
            parameters: &ChatParams {
                resolution,
                cost_map,
            },
            cost_map,
            fast_mode_catalog: &self.0.fast_mode,
        };
        let indexes = self.0.indexes_snapshot();
        let queries = self.0.catalog_queries(snapshot, &indexes);
        let mut keys = ModelCostKeys::default();
        // The Python router uses only the local cost map. Its registry lock cannot cross an await.
        let read = queries.cached_model_group_info(&sources, model_group, &mut keys);
        read.now_or_never().unwrap_or(Ok(None))
    }
}
#[async_trait]
impl UsageCounterCache for Usage {
    type Error = Infallible;
    async fn batch_get(&self, keys: &[String]) -> Result<Option<Vec<Option<Json>>>, Self::Error> {
        let counts = keys.iter().map(|key| self.1.counters.read(key));
        let values = counts.map(|value| value.map(Number::from).map(Json::Number));
        Ok(Some(values.collect()))
    }
}
