use crate::client_auth_headers::lookup::{ServerAuthHeaders, lookup_server_auth};
use crate::request_headers::client_headers::{
    MCP_AUTH_HEADER, mcp_auth_header, server_auth_headers,
};
use crate::request_headers::raw_headers::RawHeaders;
use crate::server_record::MCPServer;
use secrecy::SecretString;
use std::collections::BTreeMap;
mod tests;

#[derive(Clone, Debug)]
pub enum ServerAuthHeader {
    PerServer(BTreeMap<String, SecretString>),
    Shared(SecretString),
}

#[derive(Debug)]
pub struct McpRequestHeaders {
    pub mcp_auth_header: Option<SecretString>,
    pub server_auth_headers: ServerAuthHeaders,
    pub raw_headers: BTreeMap<String, SecretString>,
}

#[must_use]
pub fn server_auth_header(
    server: &MCPServer,
    per_server: Option<&ServerAuthHeaders>,
    shared: Option<&str>,
) -> Option<ServerAuthHeader> {
    if let Some(headers) = per_server.and_then(|headers| {
        lookup_server_auth(
            headers,
            server.fields.alias.as_deref(),
            server.fields.server_name.as_deref(),
            server.fields.access_groups.as_deref().unwrap_or_default(),
        )
    }) {
        return Some(ServerAuthHeader::PerServer(headers.clone()));
    }
    shared.map(|value| ServerAuthHeader::Shared(SecretString::from(value.to_owned())))
}

#[must_use]
pub fn extract_mcp_headers(headers: &RawHeaders) -> McpRequestHeaders {
    let raw_headers = headers
        .items()
        .into_iter()
        .map(|(name, value)| (name.to_owned(), SecretString::from(value.to_owned())))
        .collect();
    McpRequestHeaders {
        mcp_auth_header: mcp_auth_header(headers, MCP_AUTH_HEADER),
        server_auth_headers: server_auth_headers(headers),
        raw_headers,
    }
}
