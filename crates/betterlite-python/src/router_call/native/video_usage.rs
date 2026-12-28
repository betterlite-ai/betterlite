use std::convert::Infallible;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::resolution::ResolutionError;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::fallback_attempts::metadata::ROUTER_METADATA_BUCKETS;
use betterlite_router::model_catalog_lookup::error::LookupError;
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
use betterlite_router::router_observations::counter::CounterSink;
use betterlite_router::routing_state::metadata::COUNTED_TOKENS_KEY;
use betterlite_router_ports::proxy_router::model_info::InstalledRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_types::ports::Answer;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use futures_util::FutureExt as _;
use serde_json::Number;

use super::{ProxyRouter, RouterCaches, WrapperClock};

struct Usage<T: ?Sized> {
    inner: Arc<T>,
    router: Arc<ProxyRouter>,
    counters: Arc<dyn CounterSink>,
    clock: Arc<dyn WrapperClock>,
}

type VideoList = Usage<dyn GenericAttempt>;

pub(super) fn install(
    fallbacks: &mut Arc<dyn GenericFallbacks>,
    router: &Arc<ProxyRouter>,
    caches: &RouterCaches,
    clock: &Arc<dyn WrapperClock>,
) {
    *fallbacks = Arc::new(Usage {
        inner: Arc::clone(fallbacks),
        router: Arc::clone(router),
        counters: Arc::clone(&caches.counters),
        clock: Arc::clone(clock),
    });
}

#[async_trait]
impl GenericFallbacks for Usage<dyn GenericFallbacks> {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        self.inner.update(model, request, metadata_key)
    }

    async fn run(&self, run: Box<FallbackRun>, attempt: Arc<dyn GenericAttempt>) -> Answer {
        let name = run
            .request
            .get("original_generic_function")
            .and_then(as_text);
        if name != Some("avideo_list") {
            return self.inner.run(run, attempt).await;
        }
        let list = VideoList {
            inner: attempt,
            router: Arc::clone(&self.router),
            counters: Arc::clone(&self.counters),
            clock: Arc::clone(&self.clock),
        };
        self.inner.run(run, Arc::new(list)).await
    }
}

#[async_trait]
impl GenericAttempt for VideoList {
    async fn call(&self, mut request: RequestMap) -> Answer {
        // The deployment defaults can replace model_group, and every fallback chooses a new model.
        let group = request.get("model").and_then(as_text).map(str::to_owned);
        let mut kwargs = RequestMap::new();
        for key in ROUTER_METADATA_BUCKETS {
            if let Some(Json::Object(fields)) = request.get_mut(key) {
                fields.shift_remove(COUNTED_TOKENS_KEY);
                kwargs.insert(key.to_owned(), Json::Object(fields.clone()));
            }
        }
        let result = self.inner.call(request).await?;
        let GenericOutcome::Json(Json::Object(page)) = result else {
            return Ok(result);
        };
        let rows = group_rows(&self.router, group.as_deref())
            .map_err(|error| plain_error(&error.to_string()))?;
        let headers = ResponseHeadersRequest {
            response: Response::Object(page),
            model_group: group.as_deref(),
            request_kwargs: Some(&kwargs),
            model_list: rows.as_deref(),
            metadata: self,
            cache: self,
            now: SystemTime::from(self.clock.now()),
        };
        let stamped = set_response_headers(headers)
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        let Response::Object(body) = stamped else {
            return Err(GenericError::from(plain_error(
                "expected a video list dictionary",
            )));
        };
        Ok(GenericOutcome::Json(Json::Object(body)))
    }
}

fn group_rows(
    router: &ProxyRouter,
    group: Option<&str>,
) -> Result<Option<Vec<DeploymentSpec>>, LookupError> {
    let snapshot = router.catalog_snapshot();
    let lookup = router.catalog_queries(&snapshot).lookup;
    group
        .map(|name| lookup.get_model_list(Some(name), None))
        .transpose()
}

#[derive(Debug, thiserror::Error)]
enum MetadataError {
    #[error("the local video model group lookup did not finish synchronously")]
    Pending,
    #[error(transparent)]
    Group(#[from] GroupInfoError<ResolutionError>),
}

#[async_trait]
impl GroupMetadata for VideoList {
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
impl UsageCounterCache for VideoList {
    type Error = Infallible;

    async fn batch_get(&self, keys: &[String]) -> Result<Option<Vec<Option<Json>>>, Self::Error> {
        let values = keys.iter().map(|key| {
            self.counters
                .read(key)
                .map(|count| Json::Number(Number::from(count)))
        });
        Ok(Some(values.collect()))
    }
}
