use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_cache::types::pipeline::RedisPipelineIncrement;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_usage::transform_response_api_usage;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::router_observations::RouterObservations;
use betterlite_router::router_observations::counter::{CounterError, CounterSink, Increment};
use betterlite_router::router_observations::logged::deployment_usage;
use betterlite_router::router_observations::success::{
    ObservationMetadata, RequestFacts, ResponseEvent, count_response_usage,
};
use betterlite_router::router_observations::usage::DeploymentUsage;
use betterlite_router::routing_state::metadata::COUNTED_TOKENS_KEY;
use betterlite_router_ports::proxy_router::deployment_info::deployment_model_info;
use chrono::Utc;
use num_traits::ToPrimitive as _;
use serde_json::Number;

use crate::app::inference::success_logging::write_back::write_back_edits;
use crate::routes::chat::Stepped;
use crate::state::ServerState;

pub(super) async fn record(stepped: &Stepped, deployment: &ChatDeployment, body: &JsonValue) {
    let Some(limits) = usage_limits(&stepped.server, deployment) else {
        return;
    };
    let usage = match transform_response_api_usage(body.get("usage")) {
        Ok(usage) => usage,
        Err(error) => {
            tracing::debug!(%error, "the chat response usage could not be read");
            return;
        }
    };
    let event = ResponseEvent {
        usage: &usage,
        request: RequestFacts {
            model_group: Some(&deployment.model_group),
            deployment_name: &deployment.litellm_model,
            deployment_id: Some(&deployment.model_id),
        },
        deployment: Some(&limits),
    };
    if let Some(tokens) = cache_usage(&stepped.server.shared.cache, &event).await {
        let marker = JsonValue::from_iter([(COUNTED_TOKENS_KEY, tokens)]);
        let edits = JsonMap::from_iter([("metadata".to_owned(), marker)]);
        write_back_edits(&stepped.hooked.logging, &JsonMap::new(), &edits);
    }
}

async fn cache_usage(cache: &DualCache<LocalMemoryOps>, event: &ResponseEvent<'_>) -> Option<i64> {
    let sink = SharedUsage {
        cache,
        pending: Mutex::new(Vec::new()),
    };
    let observations = RouterObservations { counters: &sink };
    let mut metadata = ObservationMetadata::default();
    count_response_usage(&observations, event, &mut metadata, Utc::now())?;
    let queued = sink
        .pending
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    cache.async_increment_cache_pipeline(&queued, false).await?;
    metadata.counted_tokens
}

fn usage_limits(server: &ServerState, deployment: &ChatDeployment) -> Option<DeploymentUsage> {
    let router = server.shared.router.get()?;
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    let spec = queries.lookup.get_deployment(&deployment.model_id).ok()??;
    let resolved = deployment_model_info(&router, spec, &deployment.model_group);
    match resolved {
        Ok(info) => Some(deployment_usage(
            spec,
            info.as_ref().unwrap_or(&spec.model_info),
        )),
        Err(error) => {
            tracing::debug!(%error, "the chat deployment's usage limits could not be read");
            None
        }
    }
}

// The router helper describes a synchronous batch, which the route awaits on the callback's shared cache.
struct SharedUsage<'cache> {
    cache: &'cache DualCache<LocalMemoryOps>,
    pending: Mutex<Vec<RedisPipelineIncrement>>,
}

impl CounterSink for SharedUsage<'_> {
    fn increment(&self, key: &str, value: i64, ttl: Duration) -> Result<(), CounterError> {
        self.increment_pipeline(&[Increment {
            key: key.to_owned(),
            value,
            ttl,
        }])
    }

    fn increment_pipeline(&self, increments: &[Increment]) -> Result<(), CounterError> {
        let batch = increments
            .iter()
            .map(|increment| {
                let amount = increment
                    .value
                    .to_f64()
                    .filter(|value| value.to_i64() == Some(increment.value))
                    .ok_or_else(|| CounterError::Rejected {
                        key: increment.key.clone(),
                    })?;
                Ok(RedisPipelineIncrement {
                    key: increment.key.clone(),
                    increment_value: amount,
                    ttl: i64::try_from(increment.ttl.as_secs()).ok(),
                })
            })
            .collect::<Result<Vec<_>, CounterError>>()?;
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(batch);
        Ok(())
    }

    fn read(&self, key: &str) -> Option<i64> {
        match self.cache.get_cache(key, true)? {
            Json::Number(number) => number.as_i64().or_else(|| {
                let amount = number.as_f64().filter(|amount| amount.fract() == 0.0_f64)?;
                amount.to_i64()
            }),
            Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
        }
    }

    fn write(&self, key: &str, value: i64, ttl: Option<Duration>) {
        let options = CacheOptions {
            ttl: ttl.as_ref().map(Duration::as_secs_f64),
            local_only: true,
            refresh_ttl: false,
        };
        self.cache
            .set_cache(key, &Json::Number(Number::from(value)), options);
    }
}

mod tests;
