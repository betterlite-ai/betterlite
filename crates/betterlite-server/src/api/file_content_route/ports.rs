use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_stream_logging::FileContentStreamingResponse;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::error::StatusError;
use indexmap::IndexMap;

// what litellm.afile_content answered with when it buffered the body
pub(crate) struct BufferedReply {
    pub(crate) status: u16,
    pub(crate) headers: IndexMap<String, String>,
    pub(crate) body: Vec<u8>,
}

// the values get_streaming_file_content_response reads off the stream's hidden params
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
    Buffered(BufferedReply),
    Streamed(Box<StreamedReply>),
    // the SDK answered without response.response, which only reachable after the success status was enqueued
    MissingResponse(String),
}

#[derive(Debug)]
pub(crate) enum OpenFailure {
    // the provider's own status, type, param and message
    Status(Box<StatusError>),
    // any other exception LiteLLM's handler catches, reported as a 500
    Failure(String),
}

// everything the route settled before the provider call: the id, the provider, the data it sends and its trusted snapshot
pub(crate) struct OpenCall {
    pub(crate) file_id: String,
    pub(crate) provider: String,
    pub(crate) data: JsonObject,
    pub(crate) stream: bool,
    pub(crate) trusted: Option<TrustedCredentials>,
}

#[async_trait]
pub(crate) trait ContentOpener: Send + Sync {
    async fn open(&self, call: OpenCall) -> Result<OpenedContent, OpenFailure>;
}

// B124's update_request_status and post_call_failure_hook, injected until the proxy hook object exists
#[async_trait]
pub(crate) trait ContentHooks: Send + Sync {
    fn success_status(&self, call_id: &str);

    async fn post_call_failure(&self, data: &JsonObject, auth: &UserAPIKeyAuth, error: &str);
}

// the production hooks are silent until B124 wires the proxy hook object into this route
#[derive(Debug, Default)]
pub(crate) struct SilentHooks;

impl ContentHooks for SilentHooks {
    fn success_status(&self, _call_id: &str) {}

    async fn post_call_failure(&self, _data: &JsonObject, _auth: &UserAPIKeyAuth, _error: &str) {}
}
