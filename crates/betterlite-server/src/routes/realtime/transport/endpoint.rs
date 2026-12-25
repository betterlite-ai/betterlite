use betterlite_core::api::realtime_http_calls::dispatch::{RealtimeHttpRequest, SessionEndpoint};
use betterlite_core::api::realtime_http_calls::provider::RealtimeHttpConfig;
use betterlite_http::client_kind::SuppliedClient;
use betterlite_http::proxy::ProxiedClient;
use betterlite_provider::api::realtime_http_transport::calls::CallsCall;
use betterlite_provider::api::realtime_http_transport::session::{
    SessionCall, SessionEndpoint as HttpEndpoint,
};

// The one provider call an SDK request carries, with what its transport deps take.
pub(super) enum EndpointCall<'call> {
    Session(SessionCall<'call>),
    Calls(CallsCall<'call>),
}

pub(super) struct EndpointRequest<'call> {
    pub(super) call: EndpointCall<'call>,
    pub(super) config: Option<&'call RealtimeHttpConfig>,
    pub(super) supplied: Option<SuppliedClient<'call, ProxiedClient>>,
}

#[cfg_attr(test, mutants::skip)]
pub(super) const fn endpoint_request(request: RealtimeHttpRequest<'_>) -> EndpointRequest<'_> {
    match request {
        RealtimeHttpRequest::Session(session) => EndpointRequest {
            call: EndpointCall::Session(SessionCall {
                endpoint: http_endpoint(session.endpoint),
                api_base: session.api_base,
                api_key: session.api_key,
                request_data: session.request_data,
                model: Some(session.model),
                extra_headers: session.extra_headers,
                api_version: session.api_version,
                timeout: Some(session.timeout),
            }),
            config: session.provider,
            supplied: session.client,
        },
        RealtimeHttpRequest::Calls(calls) => EndpointRequest {
            call: EndpointCall::Calls(CallsCall {
                api_base: calls.api_base,
                ephemeral_key: calls.ephemeral_key,
                sdp: calls.sdp,
                model: Some(calls.model),
                session: calls.session,
                extra_headers: calls.extra_headers,
                api_version: calls.api_version,
                timeout: Some(calls.timeout),
            }),
            config: calls.provider,
            supplied: calls.client,
        },
    }
}

#[cfg_attr(test, mutants::skip)]
const fn http_endpoint(endpoint: SessionEndpoint) -> HttpEndpoint {
    match endpoint {
        SessionEndpoint::ClientSecrets => HttpEndpoint::ClientSecrets,
        SessionEndpoint::TranscriptionSessions => HttpEndpoint::TranscriptionSessions,
    }
}
