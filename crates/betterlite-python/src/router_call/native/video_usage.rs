use std::{convert::Infallible, sync::Arc, time::SystemTime};

use async_trait::async_trait;
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::resolution::ResolutionError;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::fallback_attempts::metadata::ROUTER_METADATA_BUCKETS;
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::GroupSources;
use betterlite_router::model_group_usage::counters::UsageCounterCache;
use betterlite_router::model_group_usage::metadata::GroupMetadata;
use betterlite_router::model_group_usage::response_headers::{
    ResponseHeadersRequest, set_response_headers,
};
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::routing_state::metadata::COUNTED_TOKENS_KEY;
use betterlite_router_ports::proxy_router::model_info::InstalledRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, error::GenericError,
};
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use betterlite_sdk::router_generic::RouterGenericParts;
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use futures_util::FutureExt as _;
use serde_json::Number;

use super::{ProxyRouter, RouterCaches, WrapperClock};

const LIST: &str = "avideo_list";
struct Observed<T>(T, Arc<Usage>);
struct Fresh(Executor);
struct Usage {
    router: Arc<ProxyRouter>,
    caches: RouterCaches,
    clock: Arc<dyn WrapperClock>,
}

pub(super) fn install(
    parts: &mut RouterGenericParts,
    entries: &mut [(String, Executor)],
    router: &Arc<ProxyRouter>,
    caches: &RouterCaches,
) {
    for (_, executor) in entries.iter_mut().filter(|(name, _)| name == LIST) {
        *executor = Arc::new(Fresh(Arc::clone(executor)));
    }
    let usage = Usage {
        router: Arc::clone(router),
        caches: caches.clone(),
        clock: Arc::clone(&parts.completion.parts.clock),
    };
    parts.fallbacks = Arc::new(Observed(Arc::clone(&parts.fallbacks), Arc::new(usage)));
}
#[async_trait]
impl GenericCallExecutor for Fresh {
    async fn call(&self, mut request: GenericRequest) -> Answer {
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
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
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
    async fn call(&self, request: RequestMap) -> Answer {
        // Deployment defaults can replace model_group, and every fallback chooses a new model.
        let group = request.get("model").and_then(as_text).map(str::to_owned);
        let kwargs = ROUTER_METADATA_BUCKETS
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), request.get(key)?.clone())))
            .collect();
        let result = self.0.call(request).await?;
        let GenericOutcome::Json(Json::Object(page)) = result else {
            return Ok(result);
        };
        let usage = self.1.as_ref();
        let snapshot = usage.router.catalog_snapshot();
        let lookup = usage.router.catalog_queries(&snapshot).lookup;
        let rows = lookup
            .get_model_list(group.as_deref(), None)
            .map_err(|error| plain_error(&error.to_string()))?;
        let headers = ResponseHeadersRequest {
            response: Response::Object(page),
            model_group: group.as_deref(),
            request_kwargs: Some(&kwargs),
            model_list: Some(&rows),
            metadata: usage,
            cache: usage,
            now: SystemTime::from(usage.clock.now()),
        };
        let stamped = set_response_headers(headers)
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        let Response::Object(body) = stamped else {
            return Err(GenericError::from(plain_error("expected a video page")));
        };
        Ok(GenericOutcome::Json(Json::Object(body)))
    }
}

#[derive(Debug, thiserror::Error)]
enum MetadataError {
    #[error("the local video model group lookup did not finish synchronously")]
    Pending,
    #[error(transparent)]
    Group(#[from] GroupInfoError<ResolutionError>),
}
#[async_trait]
impl GroupMetadata for Usage {
    type Error = MetadataError;
    async fn cached_group_info(
        &self,
        model_group: &str,
    ) -> Result<Option<ModelGroupInfo>, Self::Error> {
        let installed = InstalledRouter::new(&self.router);
        let catalog = CatalogSnapshot {
            catalog: &installed.snapshot,
        };
        let resolution = &installed.resolution;
        let costs = self.router.cost_map_snapshot();
        let sources = GroupSources {
            deployment_info: &installed.metadata(&catalog),
            providers: &ContextProviderResolver { resolution },
            parameters: &ChatParams {
                resolution,
                cost_map: &costs,
            },
            cost_map: &costs,
            fast_mode_catalog: &self.router.fast_mode,
        };
        let queries = self.router.catalog_queries(&installed.snapshot);
        let mut keys = ModelCostKeys::default();
        // The Python router uses only the local cost map. Its registry lock cannot cross an await.
        let read = queries.cached_model_group_info(&sources, model_group, &mut keys);
        read.now_or_never()
            .ok_or(MetadataError::Pending)?
            .map_err(MetadataError::Group)
    }
}
#[async_trait]
impl UsageCounterCache for Usage {
    type Error = Infallible;
    async fn batch_get(&self, keys: &[String]) -> Result<Option<Vec<Option<Json>>>, Self::Error> {
        let counters = &self.caches.counters;
        let values = keys.iter().map(|key| {
            counters
                .read(key)
                .map(|count| Json::Number(Number::from(count)))
        });
        Ok(Some(values.collect()))
    }
}
