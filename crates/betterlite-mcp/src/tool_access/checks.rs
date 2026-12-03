mod tests;

#[must_use]
pub fn tool_is_granted(bare_tool_name: &str, allowed_tool_names: Option<&[String]>) -> bool {
    match allowed_tool_names {
        None => true,
        Some(names) => names.iter().any(|name| name == bare_tool_name),
    }
}

#[must_use]
pub fn server_is_allowed(allowed_mcp_servers: &[String], server_name: &str) -> bool {
    if allowed_mcp_servers.is_empty() {
        return false;
    }
    allowed_mcp_servers.iter().any(|name| name == server_name)
}
