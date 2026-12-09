use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::thread_runs::error::ThreadRunsError;
use betterlite_openai::thread_runs::records::RunEvent;
use futures_util::stream::BoxStream;

use super::errors::ExceptionView;

pub(crate) type RunEventSource = BoxStream<'static, Result<RunEvent, RunStreamFailure>>;

// What entered iterator, replacement iterator and late audit can report besides a plain failure.
#[derive(Debug)]
pub(crate) enum RunStreamFailure {
    // an openai SDK exception from the provider iterator
    Provider(ThreadRunsError),
    // a plain Python exception, whose str() is the whole message
    Plain(String),
    // FastAPI's HTTPException: the generator rethrows it instead of framing it
    Http(HttpExceptionView),
    // the generator's own failure: serializing an event or replacing the hook stream
    Exception(ExceptionView),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpExceptionView {
    pub(crate) status: u16,
    pub(crate) message: String,
}

// A hook can raise an HTTPException (a replacement) or break some other way.
#[derive(Debug)]
pub(crate) enum RunHookError {
    Http(HttpExceptionView),
    Broken(String),
}

// B8394/B8395's proxy hook operations as this route calls them. B8399 wires the real
// ProxyLogging object here once it exists; until then every hook passes through.
#[async_trait]
pub(crate) trait RunHooks: Send + Sync {
    // async_post_call_streaming_hook: one call on the entered iterator, which it may replace
    async fn streaming(
        &self,
        key: Option<&UserAPIKeyAuth>,
        events: RunEventSource,
        data: &JsonMap,
    ) -> Result<RunEventSource, RunHookError>;

    // post_call_failure_hook: reports the failure and may return a replacement HTTPException
    async fn failure(
        &self,
        key: Option<&UserAPIKeyAuth>,
        failure: &ExceptionView,
        data: &JsonMap,
    ) -> Result<Option<HttpExceptionView>, RunHookError>;

    // update_request_status(status="success"), scheduled and never awaited
    fn success_status(&self, call_id: &str);
}

pub(crate) struct PassThroughHooks;

#[async_trait]
impl RunHooks for PassThroughHooks {
    async fn streaming(
        &self,
        _key: Option<&UserAPIKeyAuth>,
        events: RunEventSource,
        _data: &JsonMap,
    ) -> Result<RunEventSource, RunHookError> {
        Ok(events)
    }

    async fn failure(
        &self,
        _key: Option<&UserAPIKeyAuth>,
        _failure: &ExceptionView,
        _data: &JsonMap,
    ) -> Result<Option<HttpExceptionView>, RunHookError> {
        Ok(None)
    }

    fn success_status(&self, _call_id: &str) {}
}
