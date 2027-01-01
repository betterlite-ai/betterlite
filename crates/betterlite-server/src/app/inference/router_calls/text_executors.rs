mod stream;
pub(super) mod tests;

use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::operation::text_stream::TextStreamResult;
use betterlite_error::error::class_message;
use betterlite_error::parse::extract_facts;
use betterlite_error::status::status_error_class;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::{class_status, plain_error};
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::RouterCompletion;
use opentelemetry::Context;
use serde_json::Number;

use self::stream::TextChunks;
use super::error::RouterCallsError;
use super::{CallExecutors, RouterSeam, chat_target};
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::failure_logging::{FailureExit, call_exception};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_completion::chat_target::{ChatTarget, record_attempt};
use crate::app::inference::router_routing::single::Intake;
use crate::server::ServerError;
use crate::state::ServerState;

pub(crate) const COMPLETION: &str = "atext_completion";
pub(crate) const EMBEDDING: &str = "aembedding";

struct TextExecutor {
    state: Weak<ServerState>,
    target: ChatTarget,
    metadata: Arc<dyn ResponseMetadataUpdater>,
    clock: Arc<dyn WrapperClock>,
    failure: FailureExit,
}

pub(super) fn text_executors(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    completion: &RouterCompletion,
) -> Result<CallExecutors, RouterCallsError> {
    let failure = FailureExit::for_server(state)
        .map_err(|error| RouterCallsError::Logging(Box::new(ServerError::from(error))))?;
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(TextExecutor {
        state: Arc::downgrade(state),
        target: chat_target(state, seam),
        clock: Arc::clone(&completion.parts.clock),
        metadata: Arc::clone(&completion.parts.metadata),
        failure,
    });
    Ok(vec![
        (COMPLETION.to_owned(), Arc::clone(&executor)),
        (EMBEDDING.to_owned(), executor),
    ])
}

pub(crate) struct ProviderCall<'call> {
    pub(crate) server: Arc<ServerState>,
    pub(crate) request: &'call GenericRequest,
    pub(crate) row: ChatDeployment,
    pub(crate) fields: JsonMap,
    pub(crate) intake: Option<&'call Intake>,
}

pub(crate) enum Output {
    Message(Json),
    Stream(TextStreamResult),
}

pub(crate) struct Answer {
    pub(crate) output: Output,
    pub(crate) headers: HeaderMap,
    pub(crate) time: Duration,
    pub(crate) hidden: HiddenParams,
}

pub(crate) fn failed(status: u16, message: &str) -> GenericError {
    let facts = extract_facts(&[], Some(status));
    let class = status_error_class(&facts, message, "openai", None, None);
    GenericError::from(class.unwrap_or_else(|| plain_error(message)))
}

// Deployment credentials and router controls must never become provider body fields.
fn sdk_fields(request: &GenericRequest) -> Result<JsonMap, GenericError> {
    let mut fields = JsonMap::new();
    for name in "model prompt input stream encoding_format dimensions user".split_whitespace() {
        if let Some(value) = request.args.get(name) {
            fields.insert(name.to_owned(), converted(value)?);
        }
    }
    Ok(fields)
}

impl TextExecutor {
    async fn dispatch(
        &self,
        request: &GenericRequest,
    ) -> Result<(Answer, ChatDeployment), GenericError> {
        let server = self
            .state
            .upgrade()
            .ok_or_else(|| plain_error("the server has stopped"))?;
        let row = self
            .target
            .pick(&request.args)
            .map_err(|error| GenericError::from(error.class))?;
        let context = Context::current();
        // An embedding for a nested cache lookup has its own inputs.
        let intake = context.get::<Intake>().filter(|sent| {
            request
                .logging
                .as_ref()
                .is_some_and(|handle| Arc::ptr_eq(&handle.state, &sent.logging))
        });
        let fields = match intake {
            Some(sent) => sent.fields.clone(),
            None => sdk_fields(request)?,
        };
        let mut call = ProviderCall {
            server,
            request,
            row,
            fields,
            intake,
        };
        let answer = match request.call_type.as_str() {
            COMPLETION => Box::pin(call.complete()).await?,
            EMBEDDING => Box::pin(call.embed()).await?,
            name => return Err(GenericError::UnknownCallType(name.to_owned())),
        };
        Ok((answer, call.row))
    }

    async fn answered(
        &self,
        request: &GenericRequest,
        times: CallTimes,
        answer: Answer,
        row: ChatDeployment,
    ) -> Result<GenericOutcome, GenericError> {
        let model = text_of(&request.args, "model");
        let (body, stream) = match answer.output {
            Output::Message(value) => (Some(value), None),
            Output::Stream(value) => (None, Some(value)),
        };
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: &request.call_type,
            model: model.as_deref(),
            request: &request.args,
            times,
            answer: body.as_ref(),
        };
        let mut hidden = hidden_params(&row, &answer.headers, answer.time);
        hidden.extend(answer.hidden);
        self.metadata.update(Some(&mut hidden), update).await;
        if let Some(stream) = stream {
            return Ok(GenericOutcome::Stream(Box::new(TextChunks {
                body: stream.body,
                hidden,
                model,
            })));
        }
        let Some(Json::Object(mut object)) = body else {
            return Err(failed(500, "the provider response must be an object"));
        };
        object.insert("_hidden_params".to_owned(), Json::Object(hidden));
        Ok(GenericOutcome::Json(Json::Object(object)))
    }
}

#[async_trait]
impl GenericCallExecutor for TextExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.clock.now();
        if let Some(handle) = &request.logging {
            record_attempt(handle, &request.args)
                .map_err(|error| GenericError::from(error.class))?;
        }
        let result = Box::pin(self.dispatch(&request)).await;
        let times = CallTimes {
            start,
            end: self.clock.now(),
        };
        match result {
            Ok((answer, row)) => self.answered(&request, times, answer, row).await,
            Err(error) => {
                if let Some(handle) = &request.logging {
                    let class = error.class();
                    let exception =
                        call_exception(&class_message(&class), class_status(&class), &[]);
                    let report = FailureReport {
                        exception: Arc::new(exception),
                        traceback: String::new(),
                        start_time: Some(start),
                        end_time: Some(times.end),
                    };
                    Box::pin(self.failure.log_call(&handle.state, report)).await;
                }
                Err(error)
            }
        }
    }
}

fn hidden_params(row: &ChatDeployment, headers: &HeaderMap, time: Duration) -> HiddenParams {
    let provider = ResponseHeaders::from(headers);
    let additional = process_response_headers(HeaderSource::Upstream(&provider.0));
    let millis = Number::from_f64(time.as_secs_f64().mul_add(1000.0, 0.0));
    HiddenParams::from([
        ("model_id".to_owned(), Json::Text(row.model_id.clone())),
        ("api_base".to_owned(), Json::Text(row.api_base.clone())),
        (
            "model_group".to_owned(),
            Json::Text(row.model_group.clone()),
        ),
        ("additional_headers".to_owned(), Json::Object(additional)),
        (
            "_response_ms".to_owned(),
            millis.map_or(Json::Null, Json::Number),
        ),
    ])
}
