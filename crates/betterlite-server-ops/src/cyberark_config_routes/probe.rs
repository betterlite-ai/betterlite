use super::{error::RouteError, operations::Success, state::CyberArkState};
use betterlite_secret_managers::secret_read_dispatch::http_transport::{
    DEFAULT_TIMEOUT, HttpMethod, HttpRequest, MAX_RESPONSE_BYTES, RequestHeader, TlsVerification,
};
use std::sync::PoisonError;

impl CyberArkState {
    pub(super) async fn probe(&self) -> Result<Success, RouteError> {
        let client = self
            .runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .control
            .cyberark_client()
            .ok_or(RouteError::NotCyberArk)?;
        let authorization = client.authorization().await.map_err(RouteError::Login)?;
        let settings = client.settings();
        let request = HttpRequest {
            method: HttpMethod::Get,
            url: format!("{}/whoami", settings.api_base),
            headers: vec![("authorization", RequestHeader::Secret(authorization))],
            body: None,
            timeout: DEFAULT_TIMEOUT,
            follow_redirects: false,
            tls: if settings.verify_tls {
                TlsVerification::Enabled
            } else {
                TlsVerification::Disabled
            },
            certificate: None,
            max_response_bytes: MAX_RESPONSE_BYTES,
        };
        let reply = self
            .exchange
            .send(request)
            .await
            .map_err(RouteError::Probe)?;
        if !(200..300).contains(&reply.status) {
            return Err(RouteError::ProbeStatus);
        }
        Ok(Success {
            status: "success",
            message: format!(
                "Successfully connected to CyberArk Conjur at {}",
                settings.api_base
            ),
        })
    }
}
