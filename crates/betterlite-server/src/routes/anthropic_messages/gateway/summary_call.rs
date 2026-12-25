use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::summary_execution::completion::{
    ExecutorCompletion, SummaryCall, SummaryCallFailure, SummaryCompletion, answer_from_response,
};
use betterlite_core::api::summary_execution::extract::CompletionAnswer;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::Utc;
use uuid::Uuid;

use crate::app::inference::failure_logging::{FailureExit, call_exception};
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::logging::{LoggingRequest, build_state};

// the editor's summary call over the deployment the summary model names, logged as an acompletion of its own
pub(super) struct GatewayCompletion {
    pub(super) executor: Arc<ChatExecutor>,
    pub(super) summary_model: Option<String>,
    // None when the gateway's logging wiring did not start, so the call logs no row
    pub(super) exit: Option<SuccessExit>,
    // the wrapper's failure exit a failed summary call logs through on its own state
    pub(super) failure: Option<Arc<FailureExit>>,
    pub(super) loggers: Arc<dyn LoggerResolver>,
    pub(super) redactor: Arc<Redactor>,
}

impl GatewayCompletion {
    pub(super) fn deployment(&self) -> Result<&ChatDeployment, SummaryCallFailure> {
        let Some(group) = self.summary_model.as_deref() else {
            return Err(SummaryCallFailure {
                message: String::from("no summary model is configured"),
            });
        };
        self.executor
            .deployments
            .iter()
            .find(|deployment| deployment.model_group == group || deployment.litellm_model == group)
            .ok_or_else(|| SummaryCallFailure {
                message: format!("no model_list entry serves the summary model {group}"),
            })
    }

    // function_setup for router.acompletion(..., litellm_metadata=metadata): a call id of its own and the parent's attribution
    fn logging_state(&self, call: &SummaryCall<'_>) -> Option<LoggingState> {
        let mut data = match request_data(call) {
            Ok(data) => data,
            Err(error) => {
                tracing::warn!(%error, "the summary call is not logged");
                return None;
            }
        };
        let call_id = Uuid::new_v4().to_string();
        let built = build_state(LoggingRequest {
            data: &mut data,
            route_type: RouteType::Completion,
            start_time: Utc::now().fixed_offset(),
            call_id: &call_id,
            loggers: self.loggers.as_ref(),
            redactor: &self.redactor,
        });
        built
            .inspect_err(|error| tracing::warn!(%error, "the summary call is not logged"))
            .ok()
    }
}

// _call_summary_model's whole call_kwargs: user and allowed_model_region only when the editor set them
pub(super) fn request_data(call: &SummaryCall<'_>) -> Result<JsonMap, serde_json::Error> {
    let mut data = JsonMap::new();
    data.insert(
        String::from("messages"),
        serde_json::to_value(call.messages)?,
    );
    data.insert(
        String::from("model"),
        JsonValue::String(call.model.to_owned()),
    );
    data.insert(String::from("max_tokens"), JsonValue::from(call.max_tokens));
    data.insert(
        String::from("timeout"),
        JsonValue::from(call.timeout_seconds),
    );
    data.insert(
        String::from("litellm_metadata"),
        serde_json::to_value(call.metadata)?,
    );
    if let Some(user) = call.user {
        data.insert(String::from("user"), JsonValue::String(user.to_owned()));
    }
    if let Some(region) = call.allowed_model_region {
        data.insert(
            String::from("allowed_model_region"),
            JsonValue::String(region.to_owned()),
        );
    }
    Ok(data)
}

// the call's own success row, logged at once: nothing defers a call the proxy makes on its own
fn log_reply(exit: &SuccessExit, state: &Arc<Mutex<LoggingState>>, response: &ChatResponse) {
    match serde_json::to_value(response).and_then(serde_json::from_value::<Json>) {
        Ok(body) => {
            let reply = FullReply {
                result: SuccessResult::Chat(body),
                answered_at: Utc::now().fixed_offset(),
            };
            exit.log_full_reply(state, reply);
        }
        Err(error) => tracing::warn!(%error, "the summary reply is not logged"),
    }
}

#[async_trait]
impl SummaryCompletion for GatewayCompletion {
    async fn complete(
        &self,
        call: SummaryCall<'_>,
    ) -> Result<CompletionAnswer, SummaryCallFailure> {
        let deployment = self.deployment()?;
        // function_setup runs before the call, so the summary's own state carries its success row or its failure
        let state = self
            .logging_state(&call)
            .map(|state| Arc::new(Mutex::new(state)));
        let direct = ExecutorCompletion {
            executor: self.executor.as_ref(),
            deployment,
        };
        let answered = direct.respond(call).await;
        let response = match answered {
            Ok(response) => response,
            Err(failure) => {
                if let (Some(exit), Some(logged)) = (&self.failure, &state) {
                    Box::pin(exit.log_call(logged, summary_report(&failure))).await;
                }
                return Err(failure);
            }
        };
        if let (Some(exit), Some(logged)) = (&self.exit, &state) {
            log_reply(exit, logged, &response);
        }
        Ok(answer_from_response(&response))
    }
}

// the wrapper's report for a summary call that raised, stamped when it did; the editor then forwards the request uncompacted
fn summary_report(failure: &SummaryCallFailure) -> FailureReport {
    FailureReport {
        exception: Arc::new(call_exception(&failure.message, None, &[])),
        traceback: String::new(),
        start_time: None,
        end_time: Some(Utc::now().fixed_offset()),
    }
}
