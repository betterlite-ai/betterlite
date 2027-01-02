use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::response_synthetic_events::stamping::{
    CostTarget, ResponsesCostCalculator,
};
use betterlite_core::api::responses_stream_hooks::{
    ResponsesStreamHooks,
    ports::{
        FailureDelivery, PortFailure, ResponsesStreamFailureTarget, ResponsesStreamSuccessTarget,
        SuccessDeploymentHook,
    },
};
use betterlite_core::stream_log_assembly::responses::logging_usage;
use betterlite_error::error::class_message;
use betterlite_logging::logging_failure::FailureReport;
// ast-grep-ignore: no-long-names - use the shared failure logger's usage and cost projection
use betterlite_logging::logging_failure::partial_usage::record_partial_usage_for_failure as record_partial;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::{LoggingState, correlation::CorrelationContext};
use betterlite_logging::logging_success::dispatch::dispatch_success_handlers;
use betterlite_logging::logging_success::handler::{
    SuccessHandler, async_success_handler, success_handler,
};
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, SuccessHandlerDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::{RequestMap, hooks::success_deployment_hook};
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use rust_decimal::Decimal;
use tokio::runtime::Handle;
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::super::Provider;
use super::ResponsesBridge;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::sdk_hooks::SdkHooks;
use crate::proxy_logging::failure_ports::dispatch::run_failure;

pub(super) struct Callbacks {
    pub(super) logging: Arc<StreamLoggingObject>,
    pub(super) success: Arc<OwnedSuccessHandler>,
    failure: Arc<FailureExit>,
    pub(super) failed: AtomicBool,
    sdk: Arc<SdkHooks>,
    // Every spawned hook holds this registration even if the client drops the driver mid-drain.
    _registration: TaskTrackerToken,
}

impl Callbacks {
    pub(super) fn new(
        bridge: &ResponsesBridge,
        provider: &Provider,
        logging: LoggingState,
    ) -> Self {
        let state = StreamLoggingState {
            logging,
            correlation: CorrelationContext::default(),
        };
        let dispatch = SuccessHandlerDispatch {
            callbacks: Arc::clone(&bridge.callbacks),
        };
        Self {
            logging: Arc::new(StreamLoggingObject {
                slot: Mutex::new(Some(state)),
                dispatch: Arc::new(dispatch),
            }),
            success: Arc::clone(&bridge.callbacks),
            failure: Arc::clone(&bridge.failure),
            failed: AtomicBool::new(false),
            sdk: Arc::clone(&provider.sdk),
            _registration: bridge.state.shared.http.tracker.token(),
        }
    }

    pub(super) fn hooks<'call>(
        self: &Arc<Self>,
        provider: &'call Provider,
    ) -> ResponsesStreamHooks<'call> {
        ResponsesStreamHooks {
            cache: None,
            cache_handler: None,
            success: Some(Arc::<Self>::clone(self)),
            failure: Some(Arc::<Self>::clone(self)),
            metadata: None,
            success_hook: Some(Arc::<Self>::clone(self)),
            chunk_hooks: Vec::new(),
            clock: Arc::clone(&self.success.clock),
            redactor: &provider.server.executor.redactor,
        }
    }

    fn take(&self) -> Option<StreamLoggingState> {
        self.logging
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn restore(&self, state: StreamLoggingState) {
        *self
            .logging
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(state);
    }
}

#[async_trait]
impl SuccessDeploymentHook for Callbacks {
    async fn success_deployment_hook(
        &self,
        request_data: &RequestMap,
        response: &Json,
        call_type: &str,
    ) -> Result<Json, PortFailure> {
        success_deployment_hook(&self.sdk.deployment, request_data, response, call_type)
            .await
            .map_err(|error| PortFailure {
                message: error.to_string(),
            })
    }
}

#[async_trait]
impl ResponsesStreamSuccessTarget for Callbacks {
    async fn dispatch_success_handlers(&self, request: SuccessRequest) {
        if let Some(mut held) = self.take() {
            let handler = SuccessHandler::from(self.success.as_ref());
            dispatch_success_handlers(&handler, &mut held.logging, &mut held.correlation, &request)
                .await;
            self.restore(held);
        }
    }

    async fn async_success_handler(&self, request: &SuccessRequest) {
        if let Some(mut held) = self.take() {
            let handler = SuccessHandler::from(self.success.as_ref());
            async_success_handler(&handler, &mut held.logging, &mut held.correlation, request)
                .await;
            self.restore(held);
        }
    }

    fn success_handler(&self, request: &SuccessRequest) {
        if let Some(mut held) = self.take() {
            let handler = SuccessHandler::from(self.success.as_ref());
            success_handler(&handler, &mut held.logging, &mut held.correlation, request);
            self.restore(held);
        }
    }

    fn deferred_armed(&self) -> bool {
        self.logging
            .read(&mut |state| state.parked.on_complete.is_some())
            .unwrap_or(false)
    }
}

fn report(delivery: &FailureDelivery) -> FailureReport {
    let class = &delivery.exception;
    let exception = failure_facts(class_name(class), class_message(class), class_status(class));
    FailureReport {
        exception: Arc::new(exception),
        traceback: delivery.traceback_exception.clone(),
        start_time: Some(delivery.start_time),
        end_time: Some(delivery.end_time),
    }
}

#[async_trait]
impl ResponsesStreamFailureTarget for Callbacks {
    async fn async_failure_handler(&self, delivery: &FailureDelivery) -> Result<(), PortFailure> {
        let handle = Handle::try_current().map_err(|error| PortFailure {
            message: error.to_string(),
        })?;
        let logging = Arc::clone(&self.logging);
        let runtime = Arc::clone(&self.failure.runtime);
        let event = report(delivery);
        self.failure
            .runtime
            .executor
            .tasks
            .spawn_blocking(move || {
                logging.edit(&mut |state| run_failure(&runtime, state, &event, Some(&handle)));
            })
            .await
            .map_err(|error| PortFailure {
                message: error.to_string(),
            })
    }

    fn failure_handler(&self, delivery: &FailureDelivery) -> Result<(), PortFailure> {
        let event = report(delivery);
        self.logging
            .edit(&mut |state| run_failure(&self.failure.runtime, state, &event, None));
        Ok(())
    }
}

#[async_trait]
impl ResponsesCostCalculator for Callbacks {
    type Error = ResponseRewriteError;

    async fn response_cost(&self, target: &CostTarget<'_>) -> Result<Option<Decimal>, Self::Error> {
        let response = match target {
            CostTarget::Model(model) => SuccessResult::Typed(transcode(*model)?),
            CostTarget::Object(fields) => SuccessResult::Other(Json::Object((*fields).clone())),
        };
        let Some(mut held) = self.take() else {
            return Ok(None);
        };
        let priced = match &self.success.cost {
            Some(cost) => cost.response_cost(&mut held.logging, &response).await,
            None => None,
        };
        // The driver prices the failed terminal before spawning handlers that read this slot.
        if self.failed.load(Ordering::Relaxed)
            && let Json::Object(fields) = response.response()
            && let Some(Json::Object(usage)) = fields.get("usage")
            && let Ok(projected) = logging_usage(usage)
        {
            record_partial(
                &mut held.logging,
                &projected,
                priced.unwrap_or(Decimal::ZERO),
            );
        }
        self.restore(held);
        Ok(priced)
    }
}
