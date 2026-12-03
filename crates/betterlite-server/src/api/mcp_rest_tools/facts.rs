use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::trusted_network::request::{
    NetworkRequest, get_mcp_client_ip, is_request_from_trusted_proxy,
};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use betterlite_mcp::oauth_resource::base_url::{RequestOrigin, get_request_base_url};
use betterlite_mcp::request_headers::raw_headers::{
    DUPLICATE_AUTHORIZATION_DETAIL, DuplicateAuthorization, RawHeaders,
};
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
use betterlite_mcp::rest_access::headers::{McpRequestHeaders, extract_mcp_headers};
use serde::Deserialize;

use crate::mcp::catalog_guard::guard::CallerContext;

use super::error::ToolListError;
use super::flow::ToolListRequest;

#[derive(Default, Deserialize)]
#[serde(default)]
struct KeyHash {
    #[serde(rename = "api_key")]
    api_key_hash: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallerFacts {
    pub user_id: Option<String>,
    pub team_id: Option<String>,
    pub end_user_id: Option<String>,
    pub api_key_hash: Option<String>,
    pub tool_search_enabled: bool,
}

impl CallerFacts {
    pub fn read(auth: &UserAPIKeyAuth) -> Result<Self, ToolListError> {
        // UserAPIKeyAuth is Serialize-only, so its MCP view and hashed key are read through the wire form
        let mcp = McpAuth::from_auth(auth).map_err(|error| {
            ToolListError::Internal(format!("the caller's auth record is not readable: {error}"))
        })?;
        let text = serde_json::to_string(auth).map_err(|error| {
            ToolListError::Internal(format!("the caller's auth record is not readable: {error}"))
        })?;
        let key: KeyHash = serde_json::from_str(&text).map_err(|error| {
            ToolListError::Internal(format!("the caller's auth record is not readable: {error}"))
        })?;
        Ok(Self {
            user_id: mcp.user_id,
            team_id: mcp.team_id,
            end_user_id: mcp.end_user_id,
            api_key_hash: key.api_key_hash,
            tool_search_enabled: mcp
                .object_permission
                .and_then(|permission| permission.mcp_tool_search_enabled)
                .unwrap_or(false),
        })
    }

    #[must_use]
    pub fn context(&self) -> CallerContext {
        CallerContext {
            user_id: self.user_id.clone(),
            team_id: self.team_id.clone(),
            end_user_id: self.end_user_id.clone(),
            api_key_hash: self.api_key_hash.clone(),
        }
    }
}

pub struct RequestFacts {
    pub raw: RawHeaders,
    pub mcp: McpRequestHeaders,
    pub plain_headers: BTreeMap<String, String>,
    pub client_ip: Option<String>,
    pub base_url: Option<String>,
    pub request_path: String,
}

impl RequestFacts {
    pub fn read(
        request: &ToolListRequest<'_>,
        network: &TrustedNetworkSettings,
    ) -> Result<Self, ToolListError> {
        let raw = RawHeaders::from_pairs(request.header_pairs).map_err(duplicate_authorization)?;
        let mcp = extract_mcp_headers(&raw);
        let plain_headers = raw
            .items()
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        let forwarded_for = raw.lookup("x-forwarded-for");
        let forwarded_proto = raw.lookup("x-forwarded-proto");
        let network_request = NetworkRequest {
            peer: request.peer,
            x_forwarded_for: forwarded_for,
            x_forwarded_proto: forwarded_proto,
            host: raw.lookup("host"),
            scheme: "",
        };
        let client_ip = get_mcp_client_ip(&network_request, network);
        let origin = RequestOrigin {
            base_url: request.base_url.unwrap_or_default(),
            x_forwarded_proto: forwarded_proto,
            x_forwarded_host: raw.lookup("x-forwarded-host"),
            x_forwarded_port: raw.lookup("x-forwarded-port"),
            from_trusted_proxy: is_request_from_trusted_proxy(&network_request, network),
        };
        let base_url = get_request_base_url(&network.proxy_base_url, &origin).ok();
        let request_path = request
            .original_path
            .unwrap_or(request.request_path)
            .to_owned();
        Ok(Self {
            raw,
            mcp,
            plain_headers,
            client_ip,
            base_url,
            request_path,
        })
    }
}

fn duplicate_authorization(error: DuplicateAuthorization) -> ToolListError {
    ToolListError::Access(RestAccessError::Http {
        status: DuplicateAuthorization::STATUS.as_u16(),
        detail: RestDetail::Text(DUPLICATE_AUTHORIZATION_DETAIL.to_owned()),
    })
}
