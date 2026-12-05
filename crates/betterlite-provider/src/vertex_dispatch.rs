use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatCall, VertexChatDispatch, VertexChatRequest, VertexFrameStream,
};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use http::HeaderMap;

use crate::operation::{OperationError, OperationRequest, OperationResult};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;

mod body;
mod convert;
mod error;
#[rustfmt::skip]
mod execution;
mod frames;
pub mod gemini;
mod options;
pub mod partner;
mod route;
pub mod runtime;
mod tests;

pub use execution::{LegacyEncodingError, LegacyState};
pub use runtime::VertexChatRuntime;

// B010 registered the unit adapter; the installed operation carries the call, the startup settings and the composition.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VertexAi;

#[derive(Clone)]
pub struct VertexAiRequest {
    pub call: VertexChatRequest,
    pub settings: VertexDispatchSettings,
    // absent until the server installs the composition, so a bare adapter answers UnavailableAdapter
    pub runtime: Option<Arc<dyn VertexChatDispatch>>,
}

impl fmt::Debug for VertexAiRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VertexAiRequest")
            .field("call", &self.call)
            .field("settings", &self.settings)
            .field("runtime_installed", &self.runtime.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub struct VertexAiPrepared {
    request: VertexAiRequest,
    // execute leaves the framed stream here for decode, which is the only part of an answer Upstream cannot carry
    frames: Arc<Mutex<Option<VertexFrameStream>>>,
}

impl fmt::Debug for VertexAiPrepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VertexAiPrepared")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

// The reply as either the body the route sends or the frames it relays; no shared JSON type holds a stream.
pub enum VertexAiResult {
    Complete { body: Vec<u8>, headers: HeaderMap },
    Stream(VertexFrameStream),
}

impl Adapter for VertexAi {
    const NAME: &'static str = "vertex_ai";

    fn prepare(
        &self,
        request: &OperationRequest,
        _deployment: &Deployment,
        _catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        let OperationRequest::VertexAi(vertex) = request else {
            return Err(OperationError::UnsupportedOperation {
                provider: String::from(Self::NAME),
                operation: String::from("provider endpoint"),
            });
        };
        Ok(PreparedRequest::VertexAi(VertexAiPrepared {
            request: vertex.clone(),
            frames: Arc::new(Mutex::new(None)),
        }))
    }

    fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        _deployment: &Deployment,
    ) -> impl Future<Output = Result<Upstream, OperationError>> + Send {
        async move {
            let PreparedRequest::VertexAi(prepared) = prepared else {
                return Err(OperationError::UnavailableAdapter {
                    provider: String::from(Self::NAME),
                });
            };
            let Some(runtime) = prepared.request.runtime.as_ref() else {
                return Err(OperationError::UnavailableAdapter {
                    provider: String::from(Self::NAME),
                });
            };
            let answer = runtime
                .dispatch(VertexChatCall {
                    request: &prepared.request.call,
                    settings: &prepared.request.settings,
                    client,
                })
                .await
                .map_err(error::failure)?;
            match answer {
                VertexChatAnswer::Complete { body, headers } => {
                    Ok(Upstream::Buffered(UpstreamResponse {
                        status: 200,
                        headers,
                        body,
                    }))
                }
                VertexChatAnswer::Stream { frames, headers } => {
                    let mut slot = prepared
                        .frames
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *slot = Some(frames);
                    Ok(Upstream::Buffered(UpstreamResponse {
                        status: 200,
                        headers,
                        body: Vec::new(),
                    }))
                }
            }
        }
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        let PreparedRequest::VertexAi(prepared) = prepared else {
            return Err(OperationError::UnavailableAdapter {
                provider: String::from(Self::NAME),
            });
        };
        let frames = prepared
            .frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(frames) = frames {
            return Ok(OperationResult::VertexAi(VertexAiResult::Stream(frames)));
        }
        let Upstream::Buffered(response) = upstream else {
            return Err(OperationError::UnsupportedOperation {
                provider: String::from(Self::NAME),
                operation: String::from("streamed upstream"),
            });
        };
        Ok(OperationResult::VertexAi(VertexAiResult::Complete {
            body: response.body,
            headers: response.headers,
        }))
    }
}
