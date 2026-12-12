use super::{error::RouteError, operations::Success, state::VaultState};
use betterlite_secret_managers::secret_read_dispatch::http_transport::{
    DEFAULT_TIMEOUT, HttpMethod, HttpRequest, MAX_RESPONSE_BYTES, RequestHeader,
};
use std::sync::PoisonError;

pub(super) async fn test_connection(state: &VaultState) -> Result<Success, RouteError> {
    let client = state
        .runtime
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .control
        .vault_client()
        .ok_or(RouteError::NotVault)?;
    let token = client.request_token().await.map_err(RouteError::Login)?;
    let mut headers = vec![("x-vault-token", RequestHeader::Secret(token))];
    if let Some(namespace) = client.vault_login_namespace() {
        headers.push((
            "x-vault-namespace",
            RequestHeader::Plain(namespace.to_owned()),
        ));
    }
    let request = HttpRequest {
        method: HttpMethod::Get,
        url: format!("{}/v1/auth/token/lookup-self", client.vault_addr()),
        headers,
        body: None,
        timeout: DEFAULT_TIMEOUT,
        follow_redirects: false,
        tls: state.tls.clone(),
        certificate: None,
        max_response_bytes: MAX_RESPONSE_BYTES,
    };
    let reply = state
        .exchange
        .send(request)
        .await
        .map_err(RouteError::Probe)?;
    if !(200..300).contains(&reply.status) {
        return Err(RouteError::ProbeStatus);
    }
    Ok(Success {
        status: "success",
        message: format!("Successfully connected to Vault at {}", client.vault_addr()),
    })
}
