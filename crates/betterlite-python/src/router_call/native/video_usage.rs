use super::{GenericOutcome, ProxyRouter, RouterCaches, WrapperClock};
use async_trait::async_trait;
use betterlite_logging::datadog_llm_obs::values::{as_text, mapping_field};
use betterlite_models::{
    decisions::Json, model_catalog_keys::ModelCostKeys, resolution::ResolutionError,
};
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
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericRequest, error::GenericError,
};
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use betterlite_sdk::router_generic::RouterGenericParts;
use futures_util::FutureExt as _;
use serde_json::Number;
use std::{convert::Infallible, sync::Arc, time::SystemTime};
struct Usage {
    inner: Executor,
    router: Arc<ProxyRouter>,
    caches: RouterCaches,
    clock: Arc<dyn WrapperClock>,
}
pub(super) fn install(
    parts: &RouterGenericParts,
    entries: &mut [(String, Executor)],
    router: &Arc<ProxyRouter>,
    caches: &RouterCaches,
) {
    for (_, inner) in entries.iter_mut().filter(|(name, _)| name == "avideo_list") {
        *inner = Arc::new(Usage {
            inner: Arc::clone(inner),
            router: Arc::clone(router),
            caches: caches.clone(),
            clock: Arc::clone(&parts.completion.parts.clock),
        });
    }
}
#[async_trait]
impl GenericCallExecutor for Usage {
    async fn call(&self, mut request: GenericRequest) -> Answer {
        // Deployment defaults can restore stale credits right up to the usage callback.
        for key in ROUTER_METADATA_BUCKETS {
            if let Some(Json::Object(fields)) = request.args.get_mut(key) {
                fields.shift_remove(COUNTED_TOKENS_KEY);
            }
        }
        let args = request.args.clone();
        let result = self.inner.call(request).await?;
        let GenericOutcome::Json(Json::Object(page)) = result else {
            return Ok(result);
        };
        self.stamp(&args, page).await
    }
}
impl Usage {
    async fn stamp(&self, args: &Args, page: Args) -> Answer {
        // The selected deployment survives a fallback even if metadata defaults override model_group.
        let group = mapping_field(args, "litellm_metadata")
            .and_then(|metadata| metadata.get("deployment_model_name"))
            .and_then(as_text);
        let snapshot = self.router.catalog_snapshot();
        let rows = self
            .router
            .catalog_queries(&snapshot)
            .lookup
            .get_model_list(group, None)
            .map_err(|error| plain_error(&error.to_string()))?;
        let headers = usage_headers::ResponseHeadersRequest {
            response: Response::Object(page),
            model_group: group,
            request_kwargs: Some(args),
            model_list: Some(&rows),
            metadata: self,
            cache: self,
            now: SystemTime::from(self.clock.now()),
        };
        let stamped = usage_headers::set_response_headers(headers).await;
        let Response::Object(body) = stamped.map_err(|error| plain_error(&error.to_string()))?
        else {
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
        let installed = InstalledRouter::new(&self.router);
        let snapshot = &installed.snapshot;
        let catalog = CatalogSnapshot { catalog: snapshot };
        let resolution = &installed.resolution;
        let cost_map = &self.router.cost_map_snapshot();
        let sources = GroupSources {
            deployment_info: &installed.metadata(&catalog),
            providers: &ContextProviderResolver { resolution },
            parameters: &ChatParams {
                resolution,
                cost_map,
            },
            cost_map,
            fast_mode_catalog: &self.router.fast_mode,
        };
        let queries = self.router.catalog_queries(snapshot);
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
        let counts = keys.iter().map(|key| self.caches.counters.read(key));
        let values = counts.map(|value| value.map(Number::from).map(Json::Number));
        Ok(Some(values.collect()))
    }
}
