use crate::app::inference::failure_logging::FailureExit;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::model_registration::JsonObject;
use opentelemetry::Context;
use std::sync::{Arc, Mutex, PoisonError};

use crate::server::error::STREAM_FAILURE_MESSAGE;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::{
    envelope::WireField,
    error::{ErrorClass, class_message},
};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError, RouterStream};
use futures_util::{StreamExt as _, stream};
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::failure::{class_failure, router_failure, stream_failure};
use super::{SPECIFIC_DEPLOYMENT, routed, take_hidden_params};
use crate::app::inference::google_sdk_call::converted;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::{FailureParam, FailureType, ItemStream, StreamFailure};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;

#[derive(Clone)]
pub struct CompletionCall {
    pub(crate) failure: Arc<FailureExit>,
    pub(crate) logging: Arc<Mutex<LoggingState>>,
    pub(crate) router: Arc<RouterCompletion>,
    pub(crate) caller: Option<UserAPIKeyAuth>,
    pub(crate) tasks: TaskTracker,
    pub(crate) redactor: Arc<Redactor>,
}

impl CompletionCall {
    // getattr(llm_router, route_type): Router.acompletion is its own method, every other call type is the generic dispatch
    pub(super) async fn route(
        &self,
        mut request: RequestMap,
        specific_deployment: bool,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        if specific_deployment {
            let model = request.get("model").cloned();
            let pinned = model.ok_or(MessagesCallError::MissingModel)?;
            request.insert(SPECIFIC_DEPLOYMENT.to_owned(), pinned);
        }
        let handle = logging.map(|state| LoggingHandle {
            state,
            correlation: Arc::default(),
            deferred: Arc::default(),
        });
        let call = self
            .router
            .acompletion(request, handle.as_ref(), self.caller.as_ref());
        let answer = Box::pin(call).await.map_err(router_failure)?;
        completion_outcome(answer, &self.tasks, &self.redactor)
    }
}

pub fn completion_outcome(
    answer: AsyncAnswer,
    tasks: &TaskTracker,
    redactor: &Arc<Redactor>,
) -> Result<MessagesOutcome, MessagesCallError> {
    match answer {
        AsyncAnswer::Response(body) => routed(GenericOutcome::Json(*body)),
        AsyncAnswer::Stream(reader) => {
            let hidden =
                converted(reader.hidden_params()).map_err(|class| class_failure(&class))?;
            let open = OpenStream {
                reader: Some(reader),
                tasks: tasks.clone(),
            };
            Ok(MessagesOutcome::Stream {
                source: SharedSource {
                    items: chunk_items(open, redactor),
                    snapshot: None,
                    buffered: None,
                },
                hidden,
            })
        }
    }
}

// the router's stream until it ends; one that is dropped before its end still closes, so its deployment slot is released
pub(super) struct OpenStream {
    pub(super) reader: Option<Box<dyn RouterStream>>,
    pub(super) tasks: TaskTracker,
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        if let (Some(mut reader), Ok(runtime)) = (self.reader.take(), Handle::try_current()) {
            let closing = async move { reader.close().await };
            drop(self.tasks.spawn_on(closing, &runtime));
        }
    }
}

// The reader's metadata after the read polled under it, so a fallback adopted on a read that raised or ended still names the deployment
#[derive(Default)]
pub(crate) struct FirstRead(pub(crate) Mutex<Option<JsonObject>>);

pub(super) fn chunk_items(open: OpenStream, redactor: &Arc<Redactor>) -> ItemStream {
    stream::unfold(
        (open, Arc::clone(redactor)),
        |(mut current, redactor)| async move {
            let reader = current.reader.as_mut()?;
            let read = reader.next_chunk().await;
            if let Some(first) = Context::current().get::<FirstRead>() {
                let mut seen = first.0.lock().unwrap_or_else(PoisonError::into_inner);
                *seen = Some(reader.hidden_params());
            }
            let failed = match read {
                Ok(Some(Json::Object(mut body))) => {
                    let hidden = take_hidden_params(&mut body);
                    let chunk = StreamChunk {
                        body,
                        hidden,
                        kind: ChunkKind::ModelStream,
                    };
                    return Some((Ok(StreamItem::Chunk(chunk)), (current, redactor)));
                }
                Ok(Some(
                    Json::Null | Json::Text(_) | Json::Bool(_) | Json::Number(_) | Json::List(_),
                )) => Some(stream_failure("expected a chat chunk".to_owned())),
                Ok(None) => None,
                Err(error) => Some(raised(&error, &redactor)),
            };
            if let Some(mut done) = current.reader.take() {
                done.close().await;
            }
            failed.map(|failure| (Err(failure), (current, redactor)))
        },
    )
    .boxed()
}

fn raised(error: &RouterError, redactor: &Redactor) -> StreamFailure {
    let message = if matches!(
        error.class,
        ErrorClass::ApiConnection(_) | ErrorClass::ApiResponseValidation(_)
    ) {
        STREAM_FAILURE_MESSAGE.to_owned()
    } else {
        redactor.redact_internal_details(&class_message(&error.class))
    };
    let details = error.class.metadata();
    StreamFailure {
        status_code: Some(details.status_code),
        error_type: match details.error_type {
            WireField::Missing(_) => FailureType::Missing,
            WireField::Null => FailureType::Null,
            WireField::Text(text) => FailureType::Text(redactor.redact_internal_details(&text)),
        },
        param: match details.param {
            WireField::Missing(_) => FailureParam::Missing,
            WireField::Null => FailureParam::Null,
            WireField::Text(text) => FailureParam::Text(redactor.redact_internal_details(&text)),
        },
        ..stream_failure(message)
    }
}
