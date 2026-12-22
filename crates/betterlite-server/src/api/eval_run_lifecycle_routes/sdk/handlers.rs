use betterlite_core::api::eval_http::error::EvalHttpError;
use betterlite_core::api::eval_http::exchange::{
    EvalConnection, EvalExchange, EvalMethod, eval_exchange,
};
use betterlite_core::api::eval_run_lifecycle::handlers::{
    EvalRunHandlers, HttpRunHandlers, RunHandlerRequest,
};
use betterlite_error::dispatch::RawExceptionBody;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::evals::error::EvalsError;
use betterlite_openai::evals::types::{CancelRunResponse, Run, RunDeleteResponse};
use betterlite_openai::openai_base_config::Headers;

pub(super) struct ProxyHandlers<'deps>(pub(super) HttpRunHandlers<'deps>);

impl EvalRunHandlers for ProxyHandlers<'_> {
    fn get_run<'call>(
        &'call self,
        request: &'call RunHandlerRequest<'_>,
        logging: &'call mut LoggingState,
    ) -> impl Future<Output = Result<Run, EvalHttpError>> + Send + 'call {
        let connection = EvalConnection {
            config: request.config,
            client: self.0.client,
            url: request.url,
            headers: request.headers,
        };
        let mut log = LogContext {
            state: logging,
            env: self.0.env,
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
            let config = connection.config;
            let result = config.transform_get_run_response(&reply.raw_response());
            // LiteLLM sees the provider error type in Run validation errors. Serde omits the input.
            if let Err(EvalsError::ReplyModel { .. }) = &result
                && let Ok(body) = serde_json::from_str::<RawExceptionBody>(&reply.text)
                && let Some(error) = body.error
                && error.kind.as_deref() == Some("invalid_request_error")
            {
                let invalid = config.get_error_class("invalid_request_error", 400, &Headers::new());
                return Err(EvalHttpError::Api(invalid));
            }
            result.map_err(EvalHttpError::from)
        }
    }

    fn cancel_run<'call>(
        &'call self,
        request: &'call RunHandlerRequest<'_>,
        logging: &'call mut LoggingState,
    ) -> impl Future<Output = Result<CancelRunResponse, EvalHttpError>> + Send + 'call {
        self.0.cancel_run(request, logging)
    }

    fn delete_run<'call>(
        &'call self,
        request: &'call RunHandlerRequest<'_>,
        logging: &'call mut LoggingState,
    ) -> impl Future<Output = Result<RunDeleteResponse, EvalHttpError>> + Send + 'call {
        self.0.delete_run(request, logging)
    }
}
