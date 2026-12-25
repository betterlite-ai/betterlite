use super::{Headers, RawHeaders};
use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::server_record::MCPServer;
use secrecy::SecretString;

#[must_use]
pub fn build_stdio_env(server: &MCPServer, headers: &RawHeaders) -> Option<Headers> {
    if server.fields.transport != MCPTransport::Stdio {
        return None;
    }
    let configured = server
        .fields
        .env
        .as_ref()
        .filter(|values| !values.is_empty())?;
    let mut resolved = Headers::new();
    for (name, value) in configured {
        let template = value
            .trim()
            .strip_prefix("${X-")
            .and_then(|tail| tail.strip_suffix('}'))
            .filter(|tail| !tail.is_empty() && !tail.contains('}'));
        if let Some(suffix) = template {
            if let Some(header) = headers
                .iter()
                .rev()
                .find(|(key, _value)| key.eq_ignore_ascii_case(&format!("x-{suffix}")))
                .map(|(_key, header_value)| header_value)
            {
                resolved.insert(name.clone(), header.clone());
            }
        } else {
            resolved.insert(name.clone(), SecretString::from(value.clone()));
        }
    }
    Some(resolved)
}
