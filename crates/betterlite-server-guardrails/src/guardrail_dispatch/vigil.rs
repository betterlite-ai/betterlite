use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::tls::TlsPolicy;
use betterlite_guardrails::vigil_guard::analysis::AnalyzePayload;
use betterlite_guardrails::vigil_guard::handler_protocol::{
    AsyncPostHandler, HttpResponse, RequestTimeout,
};
use betterlite_guardrails::vigil_guard::transient::TransportError;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError as HttpTransportError;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http::tls::apply_policy;
use futures_util::future::BoxFuture;
use http::{HeaderMap, Method, StatusCode};
use url::Url;

pub(super) struct VigilPost {
    pub(super) base: ProxiedClient,
    pub(super) tls: TlsPolicy,
    pub(super) cached: Mutex<Option<ProxiedClient>>,
}

impl VigilPost {
    pub(super) async fn client(&self, connect: Duration) -> Result<ProxiedClient, TransportError> {
        if connect == self.base.limits.connect_timeout {
            return Ok(self.base.clone());
        }
        let cached = self
            .cached
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(client) = cached.filter(|client| client.limits.connect_timeout == connect) {
            return Ok(client);
        }
        let limits = TransportLimits {
            connect_timeout: connect,
            ..self.base.limits
        };
        let base = self.base.clone();
        let tls = self.tls.clone();
        // Loading a configured CA file can block. Keep the startup client's shutdown boundary.
        let built = self
            .base
            .tracker
            .spawn_blocking(move || {
                let builder =
                    apply_policy(base_builder(), &tls).map_err(|_error| TransportError::Other)?;
                let mut client = ProxiedClient::build(builder, &base.policy, limits)
                    .map_err(|_error| TransportError::Other)?;
                client.network_mock = base.network_mock;
                client.tracker = base.tracker;
                Ok::<_, TransportError>(client)
            })
            .await
            .map_err(|_error| TransportError::Other)??;
        *self.cached.lock().unwrap_or_else(PoisonError::into_inner) = Some(built.clone());
        Ok(built)
    }
}

const fn map_transport(error: &HttpTransportError) -> TransportError {
    match error {
        HttpTransportError::Connect(_) => TransportError::Connect,
        HttpTransportError::ConnectTimeout(_) => TransportError::ConnectTimeout,
        HttpTransportError::Deadline(_) => TransportError::Timeout,
        HttpTransportError::Body(_)
        | HttpTransportError::BodyTooLarge { .. }
        | HttpTransportError::HeadersTooLarge { .. } => TransportError::RemoteProtocol,
        HttpTransportError::Rejected(_)
        | HttpTransportError::Build(_)
        | HttpTransportError::Request(_)
        | HttpTransportError::InvalidHeader { .. }
        | HttpTransportError::MultipartContentType { .. }
        | HttpTransportError::MultipartBoundaryHeader { .. }
        | HttpTransportError::MultipartBoundary { .. }
        | HttpTransportError::Mock(_)
        | HttpTransportError::Closed
        | HttpTransportError::DrainTimeout { .. }
        | HttpTransportError::TooManyRedirects { .. }
        | HttpTransportError::RedirectTarget { .. }
        | HttpTransportError::RedirectUrl { .. }
        | HttpTransportError::RedirectUserinfo
        | HttpTransportError::RedirectScheme { .. }
        | HttpTransportError::InsecureRedirect
        | HttpTransportError::RedirectBody => TransportError::Other,
    }
}
impl AsyncPostHandler for VigilPost {
    fn post<'call>(
        &'call self,
        url: &str,
        headers: &HeaderMap,
        json: &AnalyzePayload,
        timeout: RequestTimeout,
    ) -> BoxFuture<'call, Result<HttpResponse, TransportError>> {
        let request = match (Url::parse(url), serde_json::to_vec(json)) {
            (Ok(parsed_url), Ok(body)) => Ok(OutboundRequest {
                method: Method::POST,
                url: parsed_url,
                query: Vec::new(),
                headers: headers.clone(),
                body: RequestBody::Json(body),
                deadline: timeout.total,
            }),
            (Err(_), _) | (_, Err(_)) => Err(TransportError::Other),
        };
        Box::pin(async move {
            let outbound = request?;
            let answer = self
                .client(timeout.connect)
                .await?
                .send_buffered(outbound)
                .await
                .map_err(|error| map_transport(&error))?;
            let status = StatusCode::from_u16(answer.status)
                .map_err(|_error| TransportError::RemoteProtocol)?;
            Ok(HttpResponse {
                status,
                body: answer.body,
            })
        })
    }
}
