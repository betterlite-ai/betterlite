use betterlite_core::api::eval_http::error::EvalHttpError;
use betterlite_core::api::eval_http::exchange::{
    EvalConnection, EvalExchange, EvalMethod, eval_exchange,
};
use betterlite_core::api::eval_run_lifecycle::DEFAULT_PROVIDER;
use betterlite_core::api::eval_run_lifecycle::error::EvalRunFailure;
use betterlite_core::api::eval_run_lifecycle::handlers::{
    EvalRunHandlers, HttpRunHandlers, RunHandlerRequest,
};
use betterlite_error::dispatch::{DispatchInput, RawException, RawExceptionBody, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::evals::error::EvalsError;
use betterlite_openai::evals::types::{CancelRunResponse, Run, RunDeleteResponse};
use tokio::sync::OnceCell;

use super::RunFailure;

const INVALID_REPLY: &str = "Invalid eval run reply";

pub(super) struct ProxyHandlers<'deps> {
    pub(super) http: HttpRunHandlers<'deps>,
    pub(super) invalid_reply: OnceCell<String>,
}

impl ProxyHandlers<'_> {
    pub(super) fn get_failure(self, mut failure: EvalRunFailure) -> RunFailure {
        if let Some(reply) = self.invalid_reply.into_inner() {
            // Pydantic includes the input in a validation error, but it carries no HTTP status.
            let error_str = serde_json::from_str::<RawExceptionBody>(&reply)
                .ok()
                .and_then(|body| body.error)
                .map_or(reply, |error| {
                    [error.message, error.kind, error.code, error.param]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join("\n")
                });
            // Dispatch checks timeouts before OpenAI phrases. A message on the exception
            // would replace error_str, so supply safe display text through the body.
            let input = DispatchInput::Raw(Box::new(RawException {
                model: String::new(),
                custom_llm_provider: DEFAULT_PROVIDER.to_owned(),
                error_str,
                status_code: None,
                status_code_is_synthesized: false,
                message: None,
                body: Some(RawExceptionBody {
                    kind: None,
                    param: None,
                    code: None,
                    message: Some(INVALID_REPLY.to_owned()),
                    error: None,
                }),
                exception_type: "ValidationError".to_owned(),
            }));
            failure.class = dispatch(&input, self.http.env.redactor);
            // The timeout preamble embeds error_str directly, bypassing the body.
            if let ErrorClass::Timeout(timeout) = &mut failure.class {
                INVALID_REPLY.clone_into(&mut timeout.context.message);
            }
        }
        RunFailure::Operation(Box::new(failure))
    }
}

impl EvalRunHandlers for ProxyHandlers<'_> {
    fn get_run<'call>(
        &'call self,
        request: &'call RunHandlerRequest<'_>,
        logging: &'call mut LoggingState,
    ) -> impl Future<Output = Result<Run, EvalHttpError>> + Send + 'call {
        let connection = EvalConnection {
            config: request.config,
            client: self.http.client,
            url: request.url,
            headers: request.headers,
        };
        let mut log = LogContext {
            state: logging,
            env: self.http.env,
        };
        async move {
            let exchange = EvalExchange {
                method: EvalMethod::Get,
                body: None,
                query: None,
                params: None,
                timeout: None,
                input: "",
                complete_input_dict: None,
            };
            let reply = eval_exchange(&connection, &exchange, &mut log).await?;
            let result = connection
                .config
                .transform_get_run_response(&reply.raw_response());
            if let Err(EvalsError::ReplyModel { .. }) = &result {
                // Keep the failed input for this call only. The SDK error retains the serde cause.
                drop(self.invalid_reply.set(reply.text));
            }
            result.map_err(EvalHttpError::from)
        }
    }

    fn cancel_run<'call>(
        &'call self,
        request: &'call RunHandlerRequest<'_>,
        logging: &'call mut LoggingState,
    ) -> impl Future<Output = Result<CancelRunResponse, EvalHttpError>> + Send + 'call {
        self.http.cancel_run(request, logging)
    }

    fn delete_run<'call>(
        &'call self,
        request: &'call RunHandlerRequest<'_>,
        logging: &'call mut LoggingState,
    ) -> impl Future<Output = Result<RunDeleteResponse, EvalHttpError>> + Send + 'call {
        self.http.delete_run(request, logging)
    }
}
