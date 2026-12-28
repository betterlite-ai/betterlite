mod tests;

use super::Ports;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::request_headers::client_headers::{
    MCP_ACCESS_GROUPS_HEADER, MCP_SERVERS_HEADER,
};
use betterlite_server_base::credential_headers::CREDENTIAL_HEADER_NAMES;
use http::HeaderMap;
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
        // Request intake checks the caller's permissions for noncredential controls.
        let excluded: Vec<_> = headers
            .keys()
            .filter(|header| {
                let name = header.as_str();
                let matches = |key: &String| key.eq_ignore_ascii_case(name);
                let scoped = name.starts_with("x-mcp-")
                    && ![MCP_SERVERS_HEADER, MCP_ACCESS_GROUPS_HEADER].contains(&name);
                let upstream = scan.upstream_credential_names.iter().any(matches)
                    && !scan.identity_header_names.iter().any(matches);
                CREDENTIAL_HEADER_NAMES.contains(&name)
                    || scoped
                    || upstream
                    || scan.client_side_auth_header_name.eq_ignore_ascii_case(name)
                    || scan.custom_key_header_name.as_ref().is_some_and(matches)
            })
            .cloned()
            .collect();
        for name in excluded {
            headers.remove(name);
        }
    }
}
