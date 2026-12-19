mod classify;
mod tests;

use std::error::Error;
use std::time::Duration;

use crate::oauth_resource::resource_identity::redact_mcp_resource_url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    UrlCredentials,
    Deadline,
    Header,
    Unreachable,
    Timeout,
    Http(u16),
    Interrupted,
    ContentType,
    InvalidResponse,
    InvalidRpc(i32),
    Closed,
    Terminated,
    Rpc(i32),
}

#[must_use]
pub fn known_connection_error_message(
    error: &(dyn Error + 'static),
    url: Option<&str>,
    timeout: Duration,
) -> Option<String> {
    let kind = classify::classify(error)?;
    Some(match kind {
        Kind::UrlCredentials => "Credentials embedded in an MCP URL are not allowed. Remove them and configure Basic authentication instead.".to_owned(),
        Kind::Deadline => format!(
            "Failed to connect to MCP server: no valid MCP response received from {} within {:.0}s. Check network access (DNS, egress rules, firewalls) and that the server answers MCP requests.",
            redact_mcp_resource_url(url).as_deref().unwrap_or("the server"),
            timeout.as_secs_f64(),
        ),
        Kind::Header => "Failed to connect to MCP server: a request header is malformed. Check static headers for leading/trailing spaces or illegal characters.".to_owned(),
        Kind::Unreachable => "Failed to connect to MCP server: the server is unreachable. Check the URL and that the server is running.".to_owned(),
        Kind::Timeout => "Failed to connect to MCP server: the connection timed out.".to_owned(),
        Kind::Http(status) => format!("Failed to connect to MCP server: it returned HTTP {status}."),
        Kind::Interrupted => "Failed to connect to MCP server: the connection was interrupted. Check the server and network connection, then retry.".to_owned(),
        Kind::ContentType => "Failed to connect to MCP server: the endpoint returned an unsupported content type. Check that the URL is an MCP endpoint, not a web page, and matches the selected transport.".to_owned(),
        Kind::InvalidResponse => "Failed to connect to MCP server: the endpoint returned invalid JSON or an invalid MCP response. Check the MCP endpoint URL and the server's protocol implementation.".to_owned(),
        Kind::InvalidRpc(code) => format!("Failed to connect to MCP server: the endpoint returned invalid JSON or an invalid MCP response (JSON-RPC code {code}). Check the MCP endpoint URL and the server's protocol implementation."),
        Kind::Closed => "Failed to connect to MCP server: the connection was closed before the request completed. Check that the server stays running and returns a complete MCP response, then retry.".to_owned(),
        Kind::Terminated => "Failed to connect to MCP server: the MCP session was terminated. Check that the URL points to an MCP endpoint and matches the selected transport, then retry to start a new session.".to_owned(),
        Kind::Rpc(code) => format!("Failed to connect to MCP server: the MCP request failed (JSON-RPC code {code}). Check that the endpoint supports MCP initialization and tool listing, and check the upstream server logs."),
    })
}
