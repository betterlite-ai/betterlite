use super::adoption::Streamed;
use super::continuation;
use super::ports::{FallbackResponse, FallbackStream, chain};
use super::{FallbackState, Phase, ResponsesStreamFallback, ResponsesStreamFallbackError, Step};
use crate::chat_stream_fallback::adoption::prepare;
use crate::chat_stream_fallback::ports::{Launch, StreamFailure};
use crate::chat_stream_fallback::responses_usage::partial_responses_usage;
use crate::fallback_attempts::metadata;
use crate::fallback_attempts::targets::update_kwargs_before_fallbacks;
use crate::fallback_plans::groups::fallbacks_disabled_for_request;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponseApiUsage;
const ORIGINAL_FUNCTION: &str = "_ageneric_api_call_with_fallbacks_responses_attempt";
impl ResponsesStreamFallback {
    pub(super) async fn recover(&mut self, failure: StreamFailure) -> Step {
        let ErrorClass::MidStreamFallback(details) = &failure.class else {
            let error = raised(&failure);
            self.ready.append(&mut self.held);
            return Step::Failed(self.stop(error).await);
        };
        let generated = if details.is_pre_first_chunk || details.generated_content.is_empty() {
            None
        } else {
            Some(details.generated_content.clone())
        };
        let usage = partial_responses_usage(
            &self.primary.collected_chunks(),
            self.primary.completed_response().as_ref(),
        );
        let launch = match self.prepare_launch(failure, generated.as_deref()) {
            Ok(launch) => launch,
            Err(error) => {
                self.ready.append(&mut self.held);
                return Step::Failed(self.stop(error).await);
            }
        };
        let launched = self.launcher.launch(launch).await;
        match launched {
            Ok(FallbackResponse::Stream(stream)) => self.install(stream, usage),
            Ok(FallbackResponse::NonStreaming {
                response,
                hidden_params,
            }) => {
                let prepared = prepare(hidden_params);
                self.adopt(&prepared);
                self.phase = Phase::Empty;
                Step::Deliver(Streamed::Response(response))
            }
            Err(stream_failure) => {
                let error = raised(&stream_failure);
                self.ready.append(&mut self.held);
                Step::Failed(self.stop(error).await)
            }
        }
    }
    fn install(
        &mut self,
        stream: Box<dyn FallbackStream>,
        usage: Option<ResponseApiUsage>,
    ) -> Step {
        let prepared = prepare(stream.hidden_params());
        self.adopt(&prepared);
        self.fallback = Some(FallbackState {
            stream,
            prepared,
            usage,
        });
        self.phase = Phase::Fallback;
        Step::Queued
    }
    fn prepare_launch(
        &mut self,
        failure: StreamFailure,
        generated: Option<&str>,
    ) -> Result<Launch, ResponsesStreamFallbackError> {
        let model_group = self.arguments.model_group.clone();
        self.kwargs.insert(
            String::from("original_function"),
            Json::Text(ORIGINAL_FUNCTION.to_owned()),
        );
        if let Some(text) = generated {
            let rewritten = continuation::continuation_input(self.kwargs.get("input"), text)?;
            self.kwargs.insert(String::from("input"), rewritten);
        }
        update_kwargs_before_fallbacks(
            &mut self.kwargs,
            &model_group,
            &self.arguments.aliases,
            "litellm_metadata",
        )?;
        let (fallbacks, context_window_fallbacks, content_policy_fallbacks) = self.chains();
        let raw_disable = matches!(self.kwargs.get("disable_fallbacks"), Some(Json::Bool(true)));
        let request_metadata = metadata::request_metadata(&self.kwargs);
        Ok(Launch {
            failure: trigger(failure),
            kwargs: self.kwargs.clone(),
            model_group,
            fallbacks,
            context_window_fallbacks,
            content_policy_fallbacks,
            include_fallback_errors: metadata::include_fallback_errors(&self.kwargs),
            disable_fallbacks: fallbacks_disabled_for_request(&request_metadata, raw_disable),
        })
    }
    fn chains(&self) -> (Json, Json, Json) {
        let arguments = &self.arguments;
        (
            chain(&self.kwargs, "fallbacks", &arguments.fallbacks),
            chain(
                &self.kwargs,
                "context_window_fallbacks",
                &arguments.context_window_fallbacks,
            ),
            chain(
                &self.kwargs,
                "content_policy_fallbacks",
                &arguments.content_policy_fallbacks,
            ),
        )
    }
    pub(super) async fn fail_attempt(
        &mut self,
        error: ResponsesStreamFallbackError,
    ) -> ResponsesStreamFallbackError {
        if !self.fallback_yielded {
            self.ready.append(&mut self.held);
        }
        self.stop(error).await
    }
}
pub(super) fn raised(failure: &StreamFailure) -> ResponsesStreamFallbackError {
    ResponsesStreamFallbackError::Raised {
        class: failure
            .original
            .clone()
            .unwrap_or_else(|| failure.class.clone()),
    }
}
fn trigger(failure: StreamFailure) -> ErrorClass {
    match failure.original {
        Some(class @ ErrorClass::ContentPolicyViolation(_)) => class,
        Some(_) | None => failure.class,
    }
}
