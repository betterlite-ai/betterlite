use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_stream_logging::FileContentStreamingResponse;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::error::StatusError;
use indexmap::IndexMap;

use super::open::KwargsError;

pub(crate) struct BufferedReply {
    pub(crate) status: u16,
    pub(crate) headers: IndexMap<String, String>,
    pub(crate) body: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct StreamHidden {
    pub(crate) model_id: String,
    pub(crate) cache_key: String,
    pub(crate) api_base: String,
}

pub(crate) struct StreamedReply {
    pub(crate) headers: IndexMap<String, String>,
    pub(crate) response: FileContentStreamingResponse,
    pub(crate) hidden: StreamHidden,
}

pub(crate) enum OpenedContent {
    Buffered(Option<BufferedReply>, String),
    Streamed(Box<StreamedReply>),
}

#[derive(Debug)]
pub(crate) enum OpenFailure {
    Status(Box<StatusError>),
    Failure(String),
    Kwargs(Box<KwargsError>),
}

pub(crate) struct OpenCall {
    pub(crate) file_id: String,
    pub(crate) provider: String,
    pub(crate) data: JsonObject,
    pub(crate) stream: bool,
    pub(crate) trusted: Option<TrustedCredentials>,
}

// The catalog a request reads once at its start; None is the flow's no-router state.
pub(crate) trait CatalogSlot<Catalog>: Send + Sync {
    fn current(&self) -> Option<Arc<Catalog>>;
}

#[async_trait]
pub(crate) trait ContentOpener: Send + Sync {
    async fn open(&self, call: OpenCall) -> Result<OpenedContent, OpenFailure>;
}

#[async_trait]
pub(crate) trait ContentHooks: Send + Sync {
    fn success_status(&self, call_id: &str);

    async fn post_call_failure(&self, data: &JsonObject, auth: &UserAPIKeyAuth, error: &str);
}

#[derive(Debug, Default)]
pub(crate) struct SilentHooks;

#[async_trait]
impl ContentHooks for SilentHooks {
    fn success_status(&self, _call_id: &str) {}

    async fn post_call_failure(&self, _data: &JsonObject, _auth: &UserAPIKeyAuth, _error: &str) {}
}
