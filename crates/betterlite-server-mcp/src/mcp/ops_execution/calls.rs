use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use secrecy::SecretString;

use crate::mcp::ops_execution::types::Call;
use crate::mcp::upstream_auth::{Headers, RawHeaders};

// The credential and header fields every MCP tool dispatch passes to its local registry or manager
pub struct CallContext<'call> {
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub mcp_auth_header: Option<SecretString>,
    pub server_auth_headers: Option<&'call ServerAuthHeaders>,
    pub oauth2_headers: Option<&'call Headers>,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
    pub root_path: &'call str,
}

impl<'call> CallContext<'call> {
    #[must_use]
    pub const fn from_call(call: &'call Call<'_>, mcp_auth_header: Option<SecretString>) -> Self {
        Self {
            auth: call.auth,
            mcp_auth_header,
            server_auth_headers: call.server_auth_headers,
            oauth2_headers: call.oauth2_headers,
            raw_headers: call.raw_headers,
            client_ip: call.client_ip,
            root_path: call.root_path,
        }
    }
}
