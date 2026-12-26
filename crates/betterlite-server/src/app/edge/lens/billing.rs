use std::sync::Arc;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use axum::response::Response;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::trusted_network::request::{NetworkRequest, get_mcp_client_ip};
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::request_batch::lock;
use betterlite_server_base::middleware::budget_release::ReservationReleaser as _;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_mcp::lens_billing::completion::{
    BillingError, InternalAuthorizer, ReservationRelease,
};
use betterlite_server_mcp::lens_billing::internal_request::{
    CHAT_PATH, ClientIp, Incoming, InternalCaller, InternalRequest,
};
use betterlite_server_mcp::lens_inference::request_body::AnalysisBody;
use secrecy::SecretString;
use serde::Deserialize;

use crate::auth::failures::stage_failure_response;
use crate::budget_services::BudgetReleaser;
use crate::state::ServerState;
use crate::virtual_key_auth::internal_job::{self, Authorized, InternalJobError, Job};

const INTERNAL_ERROR: u16 = 500;
const NO_MASTER_KEY: &str = "Lens analysis needs general_settings.master_key";

// the error envelope a refused auth stage or chat call answers with
#[derive(Deserialize)]
struct Rendered {
    error: RenderedError,
}

#[derive(Deserialize)]
struct RenderedError {
    message: String,
    #[serde(rename = "type", default)]
    error_type: Option<String>,
}

// a refusal's status, error type and message, the message being the raw body when it is not the error envelope
struct Refusal {
    status: u16,
    error_type: Option<String>,
    detail: String,
}

pub(super) fn internal_error(detail: &str) -> BillingError {
    BillingError::Http {
        status: INTERNAL_ERROR,
        detail: detail.to_owned(),
    }
}

// the in-process request's ASGI headers, which build_request fills with the JSON content type
pub(super) fn request_headers(request: &InternalRequest) -> Result<HeaderMap, BillingError> {
    let mut headers = HeaderMap::with_capacity(request.headers.len());
    for (name, value) in &request.headers {
        let parsed_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| internal_error(&error.to_string()))?;
        let parsed_value =
            HeaderValue::from_str(value).map_err(|error| internal_error(&error.to_string()))?;
        headers.insert(parsed_name, parsed_value);
    }
    Ok(headers)
}

async fn rendered(response: Response) -> Refusal {
    let status = response.status().as_u16();
    let bytes = match to_bytes(response.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return Refusal {
                status,
                error_type: None,
                detail: error.to_string(),
            };
        }
    };
    match serde_json::from_slice::<Rendered>(&bytes) {
        Ok(envelope) => Refusal {
            status,
            error_type: envelope.error.error_type,
            detail: envelope.error.message,
        },
        Err(_error) => Refusal {
            status,
            error_type: None,
            detail: String::from_utf8_lossy(&bytes).into_owned(),
        },
    }
}

// _handle_llm_api_exception's ProxyException passes complete's 402 handler, so a chat refusal keeps its own status
pub(super) async fn chat_refusal(response: Response) -> BillingError {
    let refusal = rendered(response).await;
    BillingError::Http {
        status: refusal.status,
        detail: refusal.detail,
    }
}

// complete's except litellm.BudgetExceededError answers 402; every other auth refusal goes up as raised
async fn authorization_failure(error: &InternalJobError) -> BillingError {
    let refusal = rendered(stage_failure_response(&error.failure)).await;
    let budget = ProxyErrorTypes::BudgetExceeded.to_string();
    if refusal.error_type.as_deref() == Some(budget.as_str()) {
        return BillingError::BudgetExceeded;
    }
    BillingError::Http {
        status: refusal.status,
        detail: refusal.detail,
    }
}

// request.state.budget_reservation: what the admission reserved, which complete releases whether or not the key passed
fn stamp(reservation: &ReservationSlot<ReservationHandle>, request: &InternalRequest) {
    let stamped = lock(&reservation.0).take();
    if let Some(handle) = stamped {
        request.reservation.set(handle);
    }
}

// authorize_internal_virtual_key: the key layer's internal job path, leaving its identity and reservation on request.state
pub(crate) struct KeyJobs {
    pub(crate) server: Arc<ServerState>,
}

impl KeyJobs {
    // a recovered key comes back without request.state.principal, so it is projected the way the job path projects any key
    fn caller(
        &self,
        authorized: Authorized,
        uri: &Uri,
        headers: &HeaderMap,
    ) -> Result<InternalCaller, BillingError> {
        let principal = match authorized.principal {
            Some(principal) => principal,
            None => internal_job::job_principal(&self.server, uri, headers, &authorized.token)
                .map_err(|error| internal_error(&error.to_string()))?,
        };
        Ok(InternalCaller {
            token: authorized.token,
            principal,
        })
    }
}

#[async_trait]
impl InternalAuthorizer for KeyJobs {
    async fn authorize(
        &self,
        key_id: &str,
        request: &InternalRequest,
        data: &AnalysisBody<'_>,
    ) -> Result<(), BillingError> {
        let Some(master) = self.server.config.general_settings.master_key.as_ref() else {
            return Err(internal_error(NO_MASTER_KEY));
        };
        let request_data = serde_json::to_value(data)
            .and_then(serde_json::from_value::<JsonObject>)
            .map_err(|error| internal_error(&error.to_string()))?;
        let headers = request_headers(request)?;
        let uri = Uri::from_static(CHAT_PATH);
        let key_hash = SecretString::from(key_id.to_owned());
        let reservation = ReservationSlot::<ReservationHandle>::default();
        let job = Job {
            key_hash: &key_hash,
            request_data,
            uri: &uri,
            headers: &headers,
            bytes: &request.body,
            reservation: reservation.clone(),
        };
        let outcome = Box::pin(internal_job::authorize(&self.server, master, job)).await;
        stamp(&reservation, request);
        let authorized = match outcome {
            Ok(authorized) => authorized,
            Err(error) => return Err(authorization_failure(&error).await),
        };
        let caller = self.caller(authorized, &uri, &headers)?;
        *lock(&request.caller.0) = Some(caller);
        Ok(())
    }
}

// release_unbound_budget_reservation through the spend counters the release layer uses
pub(crate) struct UnboundRelease {
    pub(crate) releaser: Arc<BudgetReleaser>,
}

#[async_trait]
impl ReservationRelease for UnboundRelease {
    async fn release(&self, reservation: &ReservationHandle) {
        if let Err(error) = self.releaser.release(reservation).await {
            tracing::error!(%error, "Lens could not release the analysis call's budget reservation");
        }
    }
}

// IPAddressUtils.get_mcp_client_ip over the worker's own request and the proxy's trusted network settings
pub(crate) struct McpClientIp {
    pub(crate) server: Arc<ServerState>,
}

impl ClientIp for McpClientIp {
    fn get_mcp_client_ip(&self, incoming: &Incoming) -> Option<String> {
        let peer = incoming.client.map(|address| address.ip().to_string());
        let request = NetworkRequest {
            peer: peer.as_deref(),
            x_forwarded_for: incoming.x_forwarded_for.as_deref(),
            x_forwarded_proto: incoming.x_forwarded_proto.as_deref(),
            host: incoming.host.as_deref(),
            scheme: incoming.scheme(),
        };
        get_mcp_client_ip(&request, &self.server.trusted_network.settings)
    }
}
