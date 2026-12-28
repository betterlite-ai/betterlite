use super::{GenericOutcome, ProxyRouter, RouterCaches, WrapperClock};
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
use betterlite_router::routing_state::metadata::COUNTED_TOKENS_KEY;
use betterlite_router_ports::proxy_router::model_info::InstalledRouter;
use betterlite_sdk::call_setup::RequestMap as Args;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError as Error};
use betterlite_sdk::router_generic::RouterGenericParts;
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use futures_util::FutureExt as _;
use serde_json::Number;
use std::{convert::Infallible, sync::Arc, time::SystemTime};
const LIST: &str = "avideo_list";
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
        for key in ROUTER_METADATA_BUCKETS {
            if let Some(Json::Object(fields)) = request.args.get_mut(key) {
                fields.shift_remove(COUNTED_TOKENS_KEY);
            }
        }
        self.0.call(request).await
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
        let usage = self.1.as_ref();
        let Usage(router, _, clock) = usage;
        let snapshot = router.catalog_snapshot();
        let found = router
            .catalog_queries(&snapshot)
            .lookup
            .get_model_list(model_group, None);
        let rows = found.map_err(|error| plain_error(&error.to_string()))?;
        let headers = usage_headers::ResponseHeadersRequest {
            response: Response::Object(page),
            model_group,
            request_kwargs: Some(&request),
            model_list: Some(&rows),
            metadata: usage,
            cache: usage,
            now: SystemTime::from(clock.now()),
        };
        let stamped = usage_headers::set_response_headers(headers).await;
        let Response::Object(body) = stamped.map_err(|err| plain_error(&err.to_string()))? else {
            return Err(GenericError::from(plain_error("expected a video page")));
        };
        Ok(GenericOutcome::Json(Json::Object(body)))
    }
}
#[derive(Debug, thiserror::Error)]
enum MetadataError {
    #[error("pending local group lookup")]
    Pending,
    #[error("video model group lookup failed: {0}")]
    Group(#[from] GroupInfoError<ResolutionError>),
}
#[async_trait]
impl GroupMetadata for Usage {
    type Error = MetadataError;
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
        let queries = self.0.catalog_queries(snapshot);
        let mut keys = ModelCostKeys::default();
        // The Python router uses only the local cost map. Its registry lock cannot cross an await.
        let read = queries.cached_model_group_info(&sources, model_group, &mut keys);
        Ok(read.now_or_never().ok_or(MetadataError::Pending)??)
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
