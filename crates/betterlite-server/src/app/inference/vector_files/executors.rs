mod tests;

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Answer, Engine, Executor as RoutedExecutor};
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use opentelemetry::{Context, context::FutureExt as _};
use strum::VariantArray as _;

use super::calls::catalog::ModelHint;
use super::calls::destination::Destinations;
use super::calls::{FileRoute, VectorFileCalls};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::CallExecutors;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::state::ServerState;

// The table hands model-less calls directly to the executor. Check routed input before deployment merging.
pub(crate) struct FileRouting {
    pub(crate) engine: Arc<dyn Engine>,
    pub(crate) destinations: Destinations,
}

struct CheckedDestination(Option<ModelHint>);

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
        if request.call_type.parse::<FileRoute>().is_err() {
            return self.engine.routed(request, executor, blocking).await;
        }
        let hint = self.destinations.resolve(&request.args)?;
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
            context
                .get::<AttemptScope>()
                .and_then(|scope| scope.logging.as_ref())
        });
        let checked = context.get::<CheckedDestination>();
        let hint = checked.and_then(|entry| entry.0.as_ref());
        let mut body = if checked.is_some() {
            Box::pin(self.calls.invoke(self.route, &request.args, logging, hint)).await?
        } else {
            Box::pin(self.calls.call(self.route, &request.args, logging)).await?
        };
        if let Json::Object(fields) = &mut body {
            fields
                .entry("_hidden_params".to_owned())
                .or_insert(Json::Null);
        }
        request.args.shift_remove("api_key");
        let update = MetadataUpdate {
            logging,
            call_type: &request.call_type,
            model: hint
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
        Ok(GenericOutcome::Json(body))
    }
}
