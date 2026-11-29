use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponseApiUsage;

use crate::chat_stream_fallback::adoption::prepare;
use crate::chat_stream_fallback::ports::{Launch, StreamFailure};
use crate::fallback_attempts::metadata;
use crate::fallback_attempts::targets::update_kwargs_before_fallbacks;
use crate::fallback_plans::groups::fallbacks_disabled_for_request;

use super::adoption::Streamed;
use super::continuation;
use super::error::ResponsesStreamFallbackError;
use super::ports::{FallbackResponse, FallbackStream, chain};
use super::state::{FallbackState, Phase};
use super::{ResponsesStreamFallback, Step};

// The kwargs value the fallback walk re-enters on; the port, not a callable, is what carries the attempt.
const ORIGINAL_FUNCTION: &str = "_ageneric_api_call_with_fallbacks_responses_attempt";

impl ResponsesStreamFallback {
    // stream_with_fallbacks' MidStreamFallbackError arm: enter the fallback walk with the held announcement in hand.
    pub(super) async fn recover(&mut self, failure: StreamFailure) -> Step {
        let ErrorClass::MidStreamFallback(details) = &failure.class else {
            let error = raised(&failure);
            self.replay_held();
            return Step::Failed(self.stop(error).await);
        };
        let generated = if details.is_pre_first_chunk || details.generated_content.is_empty() {
            None
        } else {
            Some(details.generated_content.clone())
        };
        let usage = self.partial_usage();
        let launch = match self.prepare_launch(&failure, generated.as_deref()) {
            Ok(launch) => launch,
            Err(error) => {
                self.replay_held();
                return Step::Failed(self.stop(error).await);
            }
        };
        match self.launcher.launch(launch).await {
            Ok(FallbackResponse::Stream(stream)) => self.install(stream, usage).await,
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
                self.replay_held();
                Step::Failed(self.stop(error).await)
            }
        }
    }

    // FallbackResponsesStreamWrapper.adopt_fallback_headers, then the async for over the replacement.
    async fn install(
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
        self.pull_fallback().await
    }

    // initial_kwargs' fallback request: the continuation input, the router's own kwargs update, then the walk's arguments.
    fn prepare_launch(
        &mut self,
        failure: &StreamFailure,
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

    // initial_kwargs.get(key, self.key): a request may carry its own chain, and an explicit null overrides it.
    fn chains(&self) -> (Json, Json, Json) {
        (
            chain(&self.kwargs, "fallbacks", &self.arguments.fallbacks),
            chain(
                &self.kwargs,
                "context_window_fallbacks",
                &self.arguments.context_window_fallbacks,
            ),
            chain(
                &self.kwargs,
                "content_policy_fallbacks",
                &self.arguments.content_policy_fallbacks,
            ),
        )
    }

    // _aresponses_fallback_attempt's except arm: the held announcement reaches the client only when no fallback item did.
    pub(super) async fn fail_attempt(
        &mut self,
        error: ResponsesStreamFallbackError,
    ) -> ResponsesStreamFallbackError {
        if !self.fallback_yielded {
            self.replay_held();
        }
        self.stop(error).await
    }
}

// A failed fallback surfaces its original exception when it carries one, then stops the walk.
pub(super) fn raised(failure: &StreamFailure) -> ResponsesStreamFallbackError {
    ResponsesStreamFallbackError::Raised {
        class: failure
            .original
            .clone()
            .unwrap_or_else(|| failure.class.clone()),
    }
}

// The content-policy dispatch branch matches on the trigger's own type, so a refusal's envelope is unwrapped here.
fn trigger(failure: &StreamFailure) -> ErrorClass {
    match &failure.original {
        Some(class @ ErrorClass::ContentPolicyViolation(_)) => class.clone(),
        Some(_) | None => failure.class.clone(),
    }
}
