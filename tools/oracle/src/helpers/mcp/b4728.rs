use std::collections::BTreeMap;

use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::rest_access::headers::extract_mcp_headers;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::api::mcp_rest_tool_execution::relay::relay_auth_exception;
use betterlite_server::api::mcp_rest_tools::facts::RequestFacts;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    status_code: u16,
    www_authenticate: Option<String>,
    server_name: String,
    base_url: Option<String>,
    request_path: String,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let raw = RawHeaders::from_pairs(&[]).or_value_error()?;
        let facts = RequestFacts {
            root: None,
            mcp: extract_mcp_headers(&raw),
            raw,
            plain_headers: BTreeMap::new(),
            client_ip: None,
            base_url: input.base_url.clone(),
            request_path: input.request_path.clone(),
        };
        let error = UpstreamAuthError {
            status_code: input.status_code,
            www_authenticate: input.www_authenticate.clone(),
            server_name: input.server_name.clone(),
        };
        let exception = relay_auth_exception(&error, Some(&facts));
        Ok(serde_json::json!({
            "status": exception.status_code,
            "detail": exception.detail,
            "www_authenticate": exception.headers.get("www-authenticate"),
        }))
    }
}
