use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;
use indexmap::IndexMap;

use betterlite_models::decisions::Json;

pub(crate) type JsonObject = IndexMap<String, Json>;

// LiteLLM's ProxyLogging raises these through its hooks; the route maps each one to its answer
#[derive(Debug, thiserror::Error)]
pub(crate) enum HookError {
    #[error("{}", .0.message)]
    Proxy(Box<ProxyException>),
    #[error("{status}: {detail}")]
    Http { status: u16, detail: String },
    #[error("{message}")]
    Other { message: String },
}

// The exception post_call_failure_hook sees, whichever branch raised it
pub(crate) struct FailureInfo<'failure> {
    pub(crate) proxy: Option<&'failure ProxyException>,
    pub(crate) message: String,
    pub(crate) status: Option<u16>,
}

pub(crate) struct PreCallCall<'call> {
    pub(crate) key: Option<&'call UserAPIKeyAuth>,
    pub(crate) data: &'call JsonObject,
    pub(crate) call_type: &'call str,
}

pub(crate) struct FailureCall<'call> {
    pub(crate) key: Option<&'call UserAPIKeyAuth>,
    pub(crate) data: &'call JsonObject,
    pub(crate) exception: &'call FailureInfo<'call>,
}

// The slice of LiteLLM's ProxyLogging this route calls; B8399 swaps its ProxyLogging in later
#[async_trait]
pub(crate) trait RealtimeSecretHooks: Send + Sync {
    async fn pre_call_hook(&self, call: PreCallCall<'_>) -> Result<JsonObject, HookError>;

    // ast-grep-ignore: no-long-names - LiteLLM's hook name
    async fn post_call_failure_hook(&self, call: FailureCall<'_>) -> Result<(), HookError>;
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PassThroughHooks;

#[async_trait]
impl RealtimeSecretHooks for PassThroughHooks {
    async fn pre_call_hook(&self, call: PreCallCall<'_>) -> Result<JsonObject, HookError> {
        Ok(call.data.clone())
    }

    async fn post_call_failure_hook(&self, _call: FailureCall<'_>) -> Result<(), HookError> {
        Ok(())
    }
}
