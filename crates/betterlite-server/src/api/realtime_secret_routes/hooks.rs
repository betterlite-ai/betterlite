use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;
use indexmap::IndexMap;

use betterlite_models::decisions::Json;

pub type JsonObject = IndexMap<String, Json>;

#[derive(Debug, thiserror::Error)]
pub enum HookError {
    #[error("{}", .0.message)]
    Proxy(Box<ProxyException>),
    #[error("{status}: {detail}")]
    Http { status: u16, detail: String },
    #[error("{message}")]
    Other { message: String },
}

pub struct FailureInfo<'failure> {
    pub proxy: Option<&'failure ProxyException>,
    pub message: String,
    pub status: Option<u16>,
}

pub struct PreCallCall<'call> {
    pub key: Option<&'call UserAPIKeyAuth>,
    pub data: &'call JsonObject,
    pub call_type: &'call str,
}

pub struct FailureCall<'call> {
    pub key: Option<&'call UserAPIKeyAuth>,
    pub data: &'call JsonObject,
    pub exception: &'call FailureInfo<'call>,
}

#[async_trait]
pub trait RealtimeSecretHooks: Send + Sync {
    async fn pre_call_hook(&self, call: PreCallCall<'_>) -> Result<JsonObject, HookError>;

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
