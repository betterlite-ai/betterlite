mod tests;

use super::Ports;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_mcp::mcp::catalog_guard::headers::{
    HeaderSanitizeContext, logging_safe_mcp_headers,
};
use http::{HeaderMap, header::HOST};
use std::iter::once;
use std::sync::Arc;

pub(super) const SECRET_FIELDS: &str = "secret_fields";

pub(super) struct RestPreCall {
    pub(super) ports: Arc<Ports>,
    pub(super) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for RestPreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        // The REST handlers still read the original parts for upstream authentication.
        let mut request = input.request.clone();
        self.ports.filter_headers(&mut request.headers).await;
        let result = self
            .step
            .pre_call(PreCallInput {
                request: &request,
                ..input
            })
            .await;
        let mut output = result.map_err(|mut error| {
            error.data.remove(SECRET_FIELDS);
            error
        })?;
        output.data.remove(SECRET_FIELDS);
        output
            .logging
            .model_call_details
            .shift_remove(SECRET_FIELDS);
        Ok(output)
    }
}

impl Ports {
    pub(super) async fn filter_headers(&self, headers: &mut HeaderMap) {
        let scan = self.scan().await;
        // Use empty values to classify names without copying live credentials out of the header map.
        let names = headers
            .keys()
            .map(|name| (name.as_str().to_owned(), String::new()))
            .collect();
        let safe = logging_safe_mcp_headers(&names, &HeaderSanitizeContext::from(&scan));
        // The real request's Host still identifies the URL unless a server uses it as a credential.
        let protected_host = scan
            .upstream_credential_names
            .iter()
            .map(String::as_str)
            .chain(scan.custom_key_header_name.as_deref())
            .chain(once(scan.client_side_auth_header_name.as_str()))
            .any(|name| name.eq_ignore_ascii_case(HOST.as_str()));
        let excluded: Vec<_> = headers
            .keys()
            .filter(|name| {
                (name.as_str() != HOST.as_str() || protected_host)
                    && !safe.get(name.as_str()).is_some_and(String::is_empty)
            })
            .cloned()
            .collect();
        for name in excluded {
            headers.remove(name);
        }
    }
}
