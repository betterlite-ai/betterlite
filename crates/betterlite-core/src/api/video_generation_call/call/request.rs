use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use super::VideoGenerationRequest;
use super::prepare::Prepared;
use crate::api::vector_store_http_write::service::{ClientKind, SuppliedClient};
use crate::api::video_generation_call::handler::GenerationHandlerRequest;
use crate::api::video_generation_call::providers::VideoGenerationProviders;
use crate::api::videos_http_transport::client::ClientSource;
use crate::api::videos_http_transport::video_config::Params;

pub(super) enum Polled<Output> {
    Ready(Output),
    StillWaiting,
}

pub(super) fn handler_request<'call, Providers>(
    request: VideoGenerationRequest,
    client: Option<&'call <Providers::Source as ClientSource>::Client>,
    is_async: bool,
    litellm_params: Params,
    prepared: Prepared<'call, Providers>,
) -> GenerationHandlerRequest<'call, Providers::Source>
where
    Providers: VideoGenerationProviders,
{
    GenerationHandlerRequest {
        model: prepared.model,
        prompt: request.prompt,
        custom_llm_provider: prepared.provider,
        litellm_params,
        optional_params: prepared.params,
        extra_headers: prepared.extra_headers,
        extra_body: prepared.extra_body,
        timeout: prepared.timeout,
        client: client.map(|transport| SuppliedClient {
            kind: if is_async {
                ClientKind::Asynchronous
            } else {
                ClientKind::Sync
            },
            transport,
        }),
    }
}

// The sync path polls once because a non-pending handler must answer immediately.
pub(super) fn poll_once<Running>(future: Running) -> Polled<Running::Output>
where
    Running: Future,
{
    let mut pinned = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    match pinned.as_mut().poll(&mut context) {
        Poll::Ready(outcome) => Polled::Ready(outcome),
        Poll::Pending => Polled::StillWaiting,
    }
}
