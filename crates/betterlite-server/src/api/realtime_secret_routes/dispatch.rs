use std::future::Future;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::realtime_http_calls::dispatch::{
    RealtimeHttpDispatch, RealtimeHttpRequest, SessionEndpoint as CoreEndpoint,
};
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_provider::api::realtime_http_transport::TransportDeps;
use betterlite_provider::api::realtime_http_transport::client::RealtimeClientSource;
use betterlite_provider::api::realtime_http_transport::error::RealtimeHttpError;
use betterlite_provider::api::realtime_http_transport::session::{
    SessionCall, SessionEndpoint as HttpEndpoint, session_post,
};
use chrono::Utc;

use crate::state::ServerState;

pub(crate) struct ServerDispatch<'server> {
    pub(crate) state: &'server ServerState,
    pub(crate) header_order: Vec<&'server str>,
}

impl RealtimeClientSource for ServerDispatch<'_> {
    fn client(&self) -> Result<ProxiedClient, ClientError> {
        Ok(self.state.shared.client.clone())
    }

    fn header_order(&self) -> &[&str] {
        &self.header_order
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DispatchFailure {
    #[error(transparent)]
    Http(#[from] RealtimeHttpError),
    #[error("the realtime calls endpoint is not served by this route")]
    Calls,
}

impl RealtimeHttpDispatch for ServerDispatch<'_> {
    type Error = DispatchFailure;

    fn exchange(
        &self,
        request: RealtimeHttpRequest<'_>,
        logging: &mut LoggingState,
    ) -> impl Future<Output = Result<UpstreamResponse, DispatchFailure>> + Send {
        self.perform(request, logging)
    }
}

impl ServerDispatch<'_> {
    async fn perform(
        &self,
        request: RealtimeHttpRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<UpstreamResponse, DispatchFailure> {
        let RealtimeHttpRequest::Session(session) = request else {
            return Err(DispatchFailure::Calls);
        };
        let env = pre_post_env(self.state);
        let mut context = LogContext {
            state: logging,
            env: &env,
        };
        let call = SessionCall {
            endpoint: endpoint(session.endpoint),
            api_base: session.api_base,
            api_key: session.api_key,
            request_data: session.request_data,
            model: Some(session.model),
            extra_headers: session.extra_headers,
            api_version: session.api_version,
            timeout: Some(session.timeout),
        };
        let deps = TransportDeps {
            config: session.provider,
            source: self,
            supplied: session.client,
            limits: ApiLimits::default(),
        };
        session_post(&deps, &call, &mut context)
            .await
            .map_err(DispatchFailure::Http)
    }
}

const fn endpoint(endpoint: CoreEndpoint) -> HttpEndpoint {
    match endpoint {
        CoreEndpoint::ClientSecrets => HttpEndpoint::ClientSecrets,
        CoreEndpoint::TranscriptionSessions => HttpEndpoint::TranscriptionSessions,
    }
}

fn pre_post_env(state: &ServerState) -> PrePostEnv<'_> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &state.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    }
}
