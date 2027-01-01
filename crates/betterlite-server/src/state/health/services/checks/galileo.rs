use std::sync::Mutex;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_logging::exporter_options::health::{
    HealthState as IntegrationState, IntegrationHealthStatus,
};
use betterlite_logging::galileo::delivery::config::GalileoConfig;
use betterlite_logging::galileo::delivery::headers::Header;
use betterlite_logging::galileo::delivery::health::{HealthState, check};
use betterlite_logging::galileo::delivery::transport::{HttpResponse, Transport, TransportError};
use betterlite_logging::galileo::delivery::{GalileoDelivery, State};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use tokio::runtime::Handle;
use tokio::task::JoinSet;
use url::{Url, form_urlencoded};

use crate::health_services::service_probes::ServiceTestError;

use super::service_error;

pub(super) async fn probe(
    config: GalileoConfig,
    client: ProxiedClient,
) -> Result<IntegrationHealthStatus, ServiceTestError> {
    let delivery = GalileoDelivery {
        config,
        state: Mutex::new(State::default()),
    };
    let transport = HealthTransport {
        client,
        runtime: Handle::current(),
    };
    let mut tasks = JoinSet::new();
    drop(tasks.spawn_blocking(move || check(&delivery, &transport)));
    let answer = tasks
        .join_next()
        .await
        .ok_or_else(|| service_error("the Galileo health check did not start"))?
        .map_err(service_error)?;
    let result = match answer.status {
        HealthState::Healthy => IntegrationHealthStatus::healthy(),
        HealthState::Unhealthy => IntegrationHealthStatus {
            status: IntegrationState::Unhealthy,
            error_message: answer.error_message,
        },
    };
    Ok(result)
}

struct HealthTransport {
    client: ProxiedClient,
    runtime: Handle,
}

impl HealthTransport {
    fn exchange(
        &self,
        method: Method,
        url: &str,
        headers: &[Header],
        body: RequestBody,
    ) -> Result<HttpResponse, TransportError> {
        let error = |reason| TransportError {
            url: url.to_owned(),
            reason,
        };
        let endpoint = Url::parse(url).map_err(|source| error(source.to_string()))?;
        let mut wire_headers = HeaderMap::new();
        for header in headers {
            let name = HeaderName::from_bytes(header.name.as_bytes())
                .map_err(|source| error(source.to_string()))?;
            let mut value = HeaderValue::from_str(header.value.expose_secret())
                .map_err(|source| error(source.to_string()))?;
            value.set_sensitive(true);
            wire_headers.insert(name, value);
        }
        let request = OutboundRequest {
            method,
            url: endpoint,
            query: Vec::new(),
            headers: wire_headers,
            body,
            deadline: Duration::from_secs(10),
        };
        let reply = self
            .runtime
            .block_on(self.client.send_buffered(request))
            .map_err(|source| error(source.to_string()))?;
        Ok(HttpResponse {
            status: reply.status,
            body: String::from_utf8_lossy(&reply.body).into_owned(),
        })
    }
}

impl Transport for HealthTransport {
    fn get(&self, url: &str, headers: &[Header]) -> Result<HttpResponse, TransportError> {
        self.exchange(Method::GET, url, headers, RequestBody::Empty)
    }

    fn post_form(
        &self,
        url: &str,
        headers: &[Header],
        form: &[(&str, &str)],
    ) -> Result<HttpResponse, TransportError> {
        let form_body = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form.iter().copied())
            .finish();
        let body = RequestBody::Bytes {
            content_type: HeaderValue::from_static("application/x-www-form-urlencoded"),
            data: form_body.into_bytes(),
        };
        self.exchange(Method::POST, url, headers, body)
    }

    fn post_json(
        &self,
        url: &str,
        headers: &[Header],
        payload: &IndexMap<String, Json>,
    ) -> Result<HttpResponse, TransportError> {
        let bytes = serde_json::to_vec(payload).map_err(|error| TransportError {
            url: url.to_owned(),
            reason: error.to_string(),
        })?;
        self.exchange(Method::POST, url, headers, RequestBody::Json(bytes))
    }
}
