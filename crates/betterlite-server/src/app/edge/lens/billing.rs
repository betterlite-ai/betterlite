use std::collections::BTreeMap;
use std::str;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::trusted_network::request::{NetworkRequest, get_mcp_client_ip};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_error::envelope::is_unsafe_header_name;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::structured::Payload;
use betterlite_redis::request_batch::lock;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_mcp::lens_billing::completion::{
    BillingError, InternalAuthorizer, OutboundError, ReservationRelease,
};
use betterlite_server_mcp::lens_billing::internal_request::{
    CHAT_PATH, ClientIp, Incoming, InternalRequest, RequestBuildError,
};
use betterlite_server_mcp::lens_inference::request_body::AnalysisBody;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use secrecy::SecretString;
use serde::Deserialize;

use super::chat::analysis_scope;
use crate::auth::failures::{StageFailure, stage_failure_response};
use crate::budget_services::BudgetReleaser;
use crate::state::ServerState;
use crate::virtual_key_auth::internal_job::{self, Authorized, Job, JobClient};

// 16 MiB: a non-streaming completion capped at 4096 tokens, or an error envelope, stays far below this
pub(crate) const ANSWER_LIMIT: usize = 16_777_216;

#[derive(Deserialize)]
struct ErrorFields {
    message: String,
    #[serde(rename = "type")]
    error_type: Option<String>,
    param: Option<String>,
    code: Option<String>,
    litellm_call_id: Option<String>,
    provider_specific_fields: Option<BTreeMap<String, Payload>>,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorFields,
}

fn response_headers(reply: &Response) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    for (name, value) in reply.headers() {
        if is_unsafe_header_name(name.as_str()) {
            continue;
        }
        let Ok(text) = value.to_str() else {
            tracing::warn!(header = %name, "a refused chat call's header is not text and is left out");
            continue;
        };
        headers.insert(name.as_str().to_owned(), text.to_owned());
    }
    headers
}

// openai_exception_handler wrote this reply, so its envelope and headers are the ProxyException the worker route writes again
pub(crate) async fn refusal(reply: Response) -> BillingError {
    let status = reply.status().as_u16();
    let headers = response_headers(&reply);
    let body = match to_bytes(reply.into_body(), ANSWER_LIMIT).await {
        Ok(body) => body,
        Err(error) => {
            return BillingError::Http {
                status: 500,
                detail: error.to_string(),
            };
        }
    };
    let Ok(envelope) = serde_json::from_slice::<ErrorEnvelope>(&body) else {
        return match str::from_utf8(&body) {
            Ok(text) => BillingError::Http {
                status,
                detail: text.to_owned(),
            },
            Err(_invalid) => BillingError::Http {
                status: 500,
                detail: "the chat error body is not UTF-8".to_owned(),
            },
        };
    };
    let fields = envelope.error;
    let exception = ProxyException {
        message: fields.message,
        error_type: fields.error_type.unwrap_or_default(),
        param: fields.param,
        code: fields.code.unwrap_or_else(|| status.to_string()),
        openai_code: None,
        headers,
        provider_specific_fields: fields.provider_specific_fields.unwrap_or_default(),
    };
    BillingError::Proxy {
        status,
        exception: Box::new(exception),
        call_id: fields.litellm_call_id,
    }
}

// the Lens ports hand the runner no identity, so the authorizer parks it under the request's own privacy cell
#[derive(Default)]
pub struct Identities {
    pub(super) held: Mutex<Vec<(Weak<Mutex<PrivacyContext>>, Authorized)>>,
}

impl Identities {
    pub fn park(&self, request: &InternalRequest, authorized: Authorized) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        // an entry whose worker request ended without a chat call is dropped here, so the list only holds live requests
        held.retain(|(owner, _)| owner.strong_count() > 0);
        held.push((Arc::downgrade(&request.privacy.0), authorized));
    }

    pub fn take(&self, request: &InternalRequest) -> Option<Authorized> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let position = held.iter().position(|(owner, _)| {
            owner
                .upgrade()
                .is_some_and(|live| Arc::ptr_eq(&live, &request.privacy.0))
        })?;
        Some(held.swap_remove(position).1)
    }
}

pub(crate) fn header_map(request: &InternalRequest) -> Result<HeaderMap, OutboundError> {
    let mut headers = HeaderMap::new();
    for (name, value) in &request.headers {
        let header =
            HeaderName::from_bytes(name.as_bytes()).map_err(|source| OutboundError::Name {
                name: name.clone(),
                source,
            })?;
        let text = HeaderValue::from_str(value).map_err(|source| OutboundError::Value {
            name: name.clone(),
            source,
        })?;
        headers.append(header, text);
    }
    Ok(headers)
}

fn internal_uri(request: &InternalRequest) -> Result<Uri, OutboundError> {
    // the scheme and server LiteLLM's internal Request carries, so the principal projection reads the worker's scheme
    let (host, port) = &request.server;
    Uri::builder()
        .scheme(request.scheme.as_str())
        .authority(format!("{host}:{port}"))
        .path_and_query(CHAT_PATH)
        .build()
        .map_err(OutboundError::Uri)
}

// authorize_internal_virtual_key: the stored key hash, the in-process request and its body
pub struct JobAuthorizer {
    pub server: Arc<ServerState>,
    pub identities: Arc<Identities>,
}

impl JobAuthorizer {
    async fn admit(
        &self,
        key_id: &str,
        request: &InternalRequest,
    ) -> Result<Authorized, BillingError> {
        let request_data: JsonObject = serde_json::from_slice(&request.body)
            .map_err(|error| BillingError::Request(RequestBuildError::Body(error)))?;
        let key_hash = SecretString::from(key_id.to_owned());
        let master = self
            .server
            .config
            .general_settings
            .master_key
            .clone()
            .unwrap_or_else(|| SecretString::from(String::new()));
        let headers = header_map(request)?;
        let uri = internal_uri(request)?;
        let job = Job {
            key_hash: &key_hash,
            request_data,
            uri: &uri,
            headers: &headers,
            bytes: &request.body,
        };
        // Request.client: the address get_mcp_client_ip resolved, which allowed_ips and the principal read
        let context = match &request.client {
            Some((address, _port)) => Context::current_with_value(JobClient(address.clone())),
            None => Context::current(),
        };
        match Box::pin(internal_job::authorize(&self.server, &master, job))
            .with_context(context)
            .await
        {
            Ok(authorized) => Ok(authorized),
            Err(error) => Err(admission_error(*error.failure).await),
        }
    }
}

async fn admission_error(failure: StageFailure) -> BillingError {
    if let StageFailure::ResolvedKey(failed) = &failure
        && matches!(failed.source.as_ref(), AuthFailure::BudgetExceeded { .. })
    {
        return BillingError::BudgetExceeded;
    }
    // Preflight runs before the protected authorization block. Central checks already raised a proxy exception.
    if let StageFailure::AuthRequestPolicy(error) = failure {
        return BillingError::Http {
            status: error.code.parse().unwrap_or(500),
            detail: error.message,
        };
    }
    if let StageFailure::AuthAdmission(exception) = failure {
        return BillingError::Proxy {
            status: exception.code.parse().unwrap_or(500),
            exception,
            call_id: None,
        };
    }
    refusal(stage_failure_response(&failure)).await
}

#[async_trait]
impl InternalAuthorizer for JobAuthorizer {
    async fn authorize(
        &self,
        key_id: &str,
        request: &InternalRequest,
        _data: &AnalysisBody<'_>,
    ) -> Result<(), BillingError> {
        let mut context = Context::current();
        if context
            .get::<ReservationSlot<ReservationHandle>>()
            .is_none()
        {
            context = context.with_value(ReservationSlot::<ReservationHandle>::default());
        }
        let admission = self.admit(key_id, request);
        let authorized = analysis_scope(&self.server, request, context, admission).await?;
        if let Some(reservation) = &authorized.reservation {
            request.reservation.set(reservation.clone());
        }
        self.identities.park(request, authorized);
        Ok(())
    }
}

// release_unbound_budget_reservation over the proxy's one budget releaser
pub struct BudgetRelease {
    pub releaser: Arc<BudgetReleaser>,
}

#[async_trait]
impl ReservationRelease for BudgetRelease {
    async fn release(&self, reservation: &ReservationHandle) {
        // A mounted worker already has a cancellation-safe tracked release, awaited before the response.
        if let Some(slot) = Context::current().get::<ReservationSlot<ReservationHandle>>()
            && let Some(live) = lock(&slot.0).as_ref()
            && Arc::ptr_eq(&live.0, &reservation.0)
        {
            return;
        }
        if let Err(error) = self.releaser.release(reservation).await {
            tracing::error!(%error, "the Lens analysis budget reservation could not be released");
        }
    }
}

// IPAddressUtils.get_mcp_client_ip against the worker's own request and the proxy's trusted network settings
pub struct TrustedClientIp {
    pub settings: Arc<TrustedNetworkSettings>,
}

impl ClientIp for TrustedClientIp {
    fn get_mcp_client_ip(&self, incoming: &Incoming) -> Option<String> {
        let peer = incoming.client.map(|address| address.ip().to_string());
        let request = NetworkRequest {
            peer: peer.as_deref(),
            x_forwarded_for: incoming.x_forwarded_for.as_deref(),
            x_forwarded_proto: incoming.x_forwarded_proto.as_deref(),
            host: incoming.host.as_deref(),
            scheme: incoming.scheme(),
        };
        get_mcp_client_ip(&request, &self.settings)
    }
}
