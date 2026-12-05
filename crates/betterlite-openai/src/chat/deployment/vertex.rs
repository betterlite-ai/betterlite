use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use futures_util::Stream;
use http::HeaderMap;
use secrecy::SecretString;

use crate::chat::ChatRequest;

// main.py's two completion entries: vertex_ai uses the normal one, vertex_ai_beta the beta one
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VertexEntry {
    Normal,
    Beta,
}

// the values a vertex_ai deployment and the request hand the dispatch, copied from the ChatDeployment
#[derive(Debug, Clone)]
pub struct VertexChatRequest {
    pub entry: VertexEntry,
    pub model: String,
    pub request: ChatRequest,
    pub project: Option<String>,
    pub location: Option<String>,
    pub credentials: Option<SecretString>,
    // the model_list parameter name each pinned value came from, kept until the dispatch merges them
    pub project_alias: Option<&'static str>,
    pub location_alias: Option<&'static str>,
    pub credentials_alias: Option<&'static str>,
    // the other pinned name of each pair, which a truthy first alias leaves in the provider's options
    pub project_secondary: Option<(&'static str, String)>,
    pub location_secondary: Option<(&'static str, String)>,
    pub credentials_secondary: Option<(&'static str, SecretString)>,
    // the deployment's litellm_params.base_model, which the Gemini route reads before the model name
    pub base_model: Option<Json>,
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub timeout: Duration,
}

// the startup snapshot travels beside the call, so a reload never changes a request already dispatched
pub struct VertexChatCall<'call> {
    pub request: &'call VertexChatRequest,
    pub settings: &'call VertexDispatchSettings,
    // the deployment's own client, so its ssl_verify and proxy settings reach the provider request
    pub client: &'call ProxiedClient,
}

// A frame failure keeps its own source chain until the relay renders the stream's abort.
pub type VertexFrameFailure = Box<dyn std::error::Error + Send + Sync>;
pub type VertexFrameStream =
    Pin<Box<dyn Stream<Item = Result<Vec<u8>, VertexFrameFailure>> + Send>>;
pub type VertexChatFuture<'call> =
    Pin<Box<dyn Future<Output = Result<VertexChatAnswer, VertexChatFailure>> + Send + 'call>>;

// The answer in the shape the call asked for: the body bytes the route sends, or the frames it relays
pub enum VertexChatAnswer {
    Complete {
        body: Vec<u8>,
        headers: HeaderMap,
    },
    Stream {
        frames: VertexFrameStream,
        headers: HeaderMap,
    },
}

// why the dispatch refused a call before the provider answered it, so the seam keeps the cause typed
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VertexRejection {
    Cache,
    Body,
    InlineMedia,
    Credentials,
    Target,
    Flag,
    Refused,
    Catalog,
}

#[derive(Debug)]
pub enum VertexChatFailure {
    // the provider answered with an error status and its own body
    Provider {
        status: u16,
        headers: HeaderMap,
        body: Vec<u8>,
    },
    Timeout,
    Transport {
        source: TransportError,
    },
    Encode {
        source: serde_json::Error,
    },
    // a dispatch setting or credential the call cannot use, answered as a request error whose kind names the cause
    Rejected {
        status: u16,
        kind: VertexRejection,
        message: String,
    },
    // a route this build installs no operation for
    Unsupported {
        operation: &'static str,
    },
}

impl From<serde_json::Error> for VertexChatFailure {
    fn from(source: serde_json::Error) -> Self {
        Self::Encode { source }
    }
}

// The whole vertex_ai chat composition behind one object, so the executor never names a provider crate.
pub trait VertexChatDispatch: Send + Sync {
    fn dispatch<'call>(&'call self, call: VertexChatCall<'call>) -> VertexChatFuture<'call>;
}
