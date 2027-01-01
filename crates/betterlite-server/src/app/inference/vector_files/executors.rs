mod tests;

use std::convert::Infallible;
use std::sync::{Arc, Weak};
use std::time::{Instant, SystemTime};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router::model_group_usage::counters::UsageCounterCache;
use betterlite_router::model_group_usage::metadata::GroupMetadata;
use betterlite_router::model_group_usage::response_headers::{
    ResponseHeadersRequest, set_response_headers,
};
use betterlite_router::router_core::headers::{Response, response_total_token_count};
use betterlite_router::router_observations::RouterObservations;
use betterlite_router::router_observations::counter::CounterSink;
use betterlite_router::router_observations::logged::{deployment_usage, model_info_id};
use betterlite_router::router_observations::usage::{UsageIncrement, increment_deployment_usage};
use betterlite_router::routing_state::metadata::{COUNTED_TOKENS_KEY, LITELLM_METADATA_CHANNEL};
use betterlite_router_ports::proxy_router::deployment_info::deployment_model_info;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Answer, Engine, Executor as RoutedExecutor};
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use chrono::{DateTime, Utc};
use opentelemetry::{Context, context::FutureExt as _};
use serde_json::Number;
use strum::VariantArray as _;

use super::calls::{CheckedDestination, FileRoute, VectorFileCalls, destination, public_argument};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::CallExecutors;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::success_logging::write_back::write_back_edits;
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::source;
use crate::state::ServerState;

// The table hands model-less calls directly to the executor. Check routed input before deployment merging.
pub(crate) struct FileRouting {
    pub(crate) engine: Arc<dyn Engine>,
}

#[async_trait]
impl Engine for FileRouting {
    async fn dispatch(&self, request: GenericRequest) -> Answer {
        self.engine.dispatch(request).await
    }

    async fn passthrough(&self, request: GenericRequest) -> Answer {
        self.engine.passthrough(request).await
    }

    async fn routed(
        &self,
        mut request: GenericRequest,
        executor: RoutedExecutor,
        blocking: bool,
    ) -> Answer {
        let Ok(route) = request.call_type.parse::<FileRoute>() else {
            return self.engine.routed(request, executor, blocking).await;
        };
        let hint = destination::resolve(route, &request.args)?;
        if let Some(selected) = &hint {
            request.args.shift_remove("specific_deployment");
            request.args.shift_remove("api_key");
            request
                .args
                .insert("model".to_owned(), Json::Text(selected.target.clone()));
        }
        let context = Context::current_with_value(CheckedDestination(hint));
        self.engine
            .routed(request, executor, blocking)
            .with_context(context)
            .await
    }
}

struct Executor {
    state: Weak<ServerState>,
    route: FileRoute,
    calls: Arc<VectorFileCalls>,
    metadata: Arc<AttemptMetadata>,
    clock: Arc<dyn WrapperClock>,
}

pub(crate) fn vector_file_executors(
    state: &Arc<ServerState>,
) -> Result<CallExecutors, RouterCallsError> {
    let calls = Arc::new(VectorFileCalls::new(state));
    let metadata = Arc::new(router_metadata(state)?);
    let clock: Arc<dyn WrapperClock> = Arc::new(SdkRuntime {
        start: Instant::now(),
    });
    Ok(FileRoute::VARIANTS
        .iter()
        .map(|&route| {
            let executor: Arc<dyn GenericCallExecutor> = Arc::new(Executor {
                state: Arc::downgrade(state),
                route,
                calls: Arc::clone(&calls),
                metadata: Arc::clone(&metadata),
                clock: Arc::clone(&clock),
            });
            (<&str>::from(route).to_owned(), executor)
        })
        .collect())
}

#[async_trait]
impl GenericCallExecutor for Executor {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.clock.now();
        let context = Context::current();
        let logging = request.logging.as_ref().or_else(|| {
            let scope = context.get::<AttemptScope>()?;
            scope.logging.as_ref()
        });
        let mut body = Box::pin(self.calls.call(self.route, &request.args, logging)).await?;
        if let Json::Object(fields) = &mut body {
            fields
                .entry("_hidden_params".to_owned())
                .or_insert(Json::Null);
        }
        request.args.retain(|key, val| public_argument(key, val));
        let routed = context.get::<CheckedDestination>();
        let update = MetadataUpdate {
            logging,
            call_type: &request.call_type,
            model: routed
                .and_then(|entry| entry.0.as_ref())
                .and_then(|selected| selected.concrete_model.as_deref())
                .or_else(|| text(&request.args, "model")),
            request: &request.args,
            times: CallTimes {
                start,
                end: self.clock.now(),
            },
            answer: None,
        };
        update_answer(self.metadata.as_ref(), &mut body, update).await;
        if routed.is_some()
            && let Json::Object(fields) = &mut body
            && let Some(state) = self.state.upgrade()
        {
            routed_headers(&state, &request.args, fields, logging).await;
        }
        Ok(GenericOutcome::Json(body))
    }
}

struct GroupUsage<'call> {
    router: &'call Arc<ProxyRouter>,
    counters: &'call dyn CounterSink,
    now: DateTime<Utc>,
}

#[async_trait]
impl GroupMetadata for GroupUsage<'_> {
    type Error = GroupInfoError<ResolutionError>;

    async fn cached_group_info(&self, group: &str) -> Result<Option<ModelGroupInfo>, Self::Error> {
        source::model_group_info(self.router, group)
    }
}

#[async_trait]
impl UsageCounterCache for GroupUsage<'_> {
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

async fn routed_headers(
    state: &ServerState,
    args: &RequestMap,
    fields: &mut RequestMap,
    logging: Option<&LoggingHandle>,
) {
    let Some(Json::Object(metadata)) = args.get(LITELLM_METADATA_CHANNEL) else {
        return;
    };
    let (Some(router), Some(runtime), Some(group)) = (
        state.shared.router.get(),
        &state.token_limits,
        text(metadata, "model_group"),
    ) else {
        return;
    };
    let seconds = i64::try_from((state.executor.clock)()).ok();
    let Some(now) = seconds.and_then(|value| DateTime::from_timestamp(value, 0)) else {
        tracing::warn!("the vector file usage timestamp is out of range");
        return;
    };
    let usage = GroupUsage {
        router: &router,
        counters: runtime.counters.as_ref(),
        now,
    };
    if let Some(tokens) = usage.record(group, metadata, fields)
        && let Some(handle) = logging
    {
        let marker = JsonValue::from_iter([(COUNTED_TOKENS_KEY, tokens)]);
        let edits = JsonMap::from_iter([(LITELLM_METADATA_CHANNEL.to_owned(), marker)]);
        write_back_edits(&handle.state, &JsonMap::new(), &edits);
    }
    if let Some(Json::Object(hidden)) = fields.get_mut("_hidden_params") {
        usage.stamp(group, args, hidden).await;
    }
}

impl GroupUsage<'_> {
    fn record(&self, group: &str, metadata: &RequestMap, fields: &RequestMap) -> Option<i64> {
        let deployment_id = model_info_id(metadata)?;
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        let lookup = self.router.catalog_queries(&snapshot, &indexes).lookup;
        let spec = lookup
            .get_deployment(deployment_id)
            .inspect_err(|error| tracing::debug!(%error, "could not read vector file deployment"))
            .ok()??;
        let info = deployment_model_info(self.router, spec, group)
            .inspect_err(
                |error| tracing::debug!(%error, "could not read vector file deployment limits"),
            )
            .ok()?;
        let limits = deployment_usage(spec, info.as_ref().unwrap_or(&spec.model_info));
        let increment = UsageIncrement {
            deployment_id,
            deployment_name: text(metadata, "deployment")?,
            total_tokens: i64::try_from(response_total_token_count(fields)).unwrap_or(i64::MAX),
            rpm_increment: 1,
        };
        let observations = RouterObservations {
            counters: self.counters,
        };
        increment_deployment_usage(&observations, &increment, Some(&limits), self.now)
            .inspect_err(|error| tracing::debug!(%error, "could not count vector file usage"))
            .ok()??;
        Some(increment.total_tokens)
    }

    async fn stamp(&self, group: &str, args: &RequestMap, hidden: &mut RequestMap) {
        let snapshot = self.router.catalog_snapshot();
        let rows = self
            .router
            .catalog_queries(&snapshot, &self.router.indexes_snapshot())
            .lookup
            .get_model_list(Some(group), None);
        let models = match rows {
            Ok(models) => models,
            Err(error) => {
                tracing::debug!(%error, "could not read vector file model group");
                return;
            }
        };
        let request = ResponseHeadersRequest {
            response: Response::Attributed(hidden.clone()),
            model_group: Some(group),
            request_kwargs: Some(args),
            model_list: Some(&models),
            metadata: self,
            cache: self,
            now: SystemTime::from(self.now),
        };
        if let Ok(Response::Attributed(stamped)) = set_response_headers(request)
            .await
            .inspect_err(|error| tracing::debug!(%error, "could not read vector file usage"))
        {
            *hidden = stamped;
        }
    }
}
