use betterlite_logging::logging_metadata::exception::ExceptionFacts;

use crate::request_error_span::close_error_span;

pub(crate) trait MessagesDiagnostics: Send + Sync {
    fn log_exception(&self, call_id: Option<&str>, message: &str, disconnected: bool);

    fn close_error_span(&self, status: u16, facts: &ExceptionFacts);
}

pub(crate) struct TracingDiagnostics;

impl MessagesDiagnostics for TracingDiagnostics {
    fn log_exception(&self, call_id: Option<&str>, message: &str, disconnected: bool) {
        let identifier = call_id.unwrap_or("None");
        if disconnected {
            tracing::info!(
                litellm_call_id = identifier,
                "litellm.proxy.proxy_server._handle_llm_api_exception(): client disconnected, upstream LLM request cancelled - litellm_call_id={identifier}"
            );
            return;
        }
        tracing::error!(
            litellm_call_id = identifier,
            "litellm.proxy.proxy_server._handle_llm_api_exception(): Exception occured - litellm_call_id={identifier} - {message}"
        );
    }

    // The route has no OTel span slot or server logger until B10156 wires them in, so the shared
    // close_error_span returns before it does anything; no test can observe this body's mutation.
    #[cfg_attr(test, mutants::skip)]
    fn close_error_span(&self, status: u16, facts: &ExceptionFacts) {
        let mut span = None;
        close_error_span(&mut span, None, false, status, Some(facts));
    }
}
