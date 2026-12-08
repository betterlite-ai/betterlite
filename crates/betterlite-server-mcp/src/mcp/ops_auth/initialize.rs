use std::collections::BTreeMap;
use std::future::Future;

use crate::mcp::ops_scoping::denial::{Denial, ErrorDetail};
use betterlite_mcp::server_record::MCPServer;

pub struct InitializeAccess<'request> {
    pub allowed: &'request [MCPServer],
    // The caller projects api_key presence from its admitted principal, never from an inbound header.
    pub has_api_key: bool,
    pub requested: Option<&'request [String]>,
}

pub async fn check_access<Probe>(
    access: &InitializeAccess<'_>,
    scoped_denial: Probe,
) -> Result<(), Denial>
where
    Probe: Future<Output = Denial>,
{
    if !access.allowed.is_empty() || !access.has_api_key {
        return Ok(());
    }
    if access.requested.is_some_and(|names| !names.is_empty()) {
        return Err(scoped_denial.await);
    }
    Err(Denial::Forbidden { detail: ErrorDetail { error: "The key has no MCP servers granted, or none of its granted servers is loaded and allowed for this client IP. Grant servers or access groups to the key, its team, or its organization (object_permission.mcp_servers), check the server's allowed IPs, and reconnect.".to_owned() } })
}

#[must_use]
pub fn merge_instructions(
    servers: &[MCPServer],
    cached: &BTreeMap<String, String>,
) -> Option<String> {
    let texts: Vec<_> = servers
        .iter()
        .filter_map(|server| {
            let fields = &server.fields;
            let configured = fields
                .instructions
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty());
            let text = configured.or_else(|| {
                if fields.spec_path.is_some() {
                    return None;
                }
                cached
                    .get(&fields.server_id)
                    .map(|value| value.trim())
                    .filter(|value| !value.is_empty())
            })?;
            let label = fields
                .alias
                .as_deref()
                .or(fields.server_name.as_deref())
                .unwrap_or(&fields.name);
            Some((label, text))
        })
        .collect();
    match texts.as_slice() {
        [] => None,
        [(_label, text)] => Some((*text).to_owned()),
        many => Some(
            many.iter()
                .map(|(label, text)| format!("[{label}]\n{text}"))
                .collect::<Vec<_>>()
                .join("\n\n---\n\n"),
        ),
    }
}
