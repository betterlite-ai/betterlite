use super::{Error, UpstreamClients};
use crate::mcp::upstream_auth::Headers;
use betterlite_config::sections::mcp_env_values::StdioPolicy;
use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::client::sessions::transport::StdioConfig;
use betterlite_mcp::server_payload::rules::MCP_STDIO_DISABLED_MESSAGE;
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret as _, SecretString};

pub fn stdio_config(
    server: &MCPServer,
    policy: &StdioPolicy,
    env: &mut Option<Headers>,
    cache_dir: &str,
) -> Result<Option<StdioConfig>, Error> {
    if !policy.enabled {
        return Err(Error::Forbidden(MCP_STDIO_DISABLED_MESSAGE.to_owned()));
    }
    if env.is_none() {
        *env = server.fields.env.as_ref().map(|values| {
            values
                .iter()
                .map(|(name, value)| (name.clone(), SecretString::from(value.clone())))
                .collect()
        });
    }
    if let Some(resolved) = env {
        resolved
            .entry("NPM_CONFIG_CACHE".to_owned())
            .or_insert_with(|| SecretString::from(cache_dir.to_owned()));
    }
    if let Some(command) = &server.fields.command {
        check_command(command, policy)?;
    }
    Ok(server
        .fields
        .command
        .as_ref()
        .zip(server.fields.args.as_ref())
        .map(|(command, args)| StdioConfig {
            command: command.clone(),
            args: args.clone(),
            env: env.as_ref().map(|resolved| {
                resolved
                    .iter()
                    .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
                    .collect()
            }),
        }))
}

fn check_command(command: &str, policy: &StdioPolicy) -> Result<(), Error> {
    let base = command
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let stripped = [".exe", ".cmd", ".bat", ".com"]
        .iter()
        .find_map(|extension| base.strip_suffix(extension))
        .unwrap_or(&base);
    if policy.allowed_commands.contains(&base) || policy.allowed_commands.contains(stripped) {
        return Ok(());
    }
    let allowed = policy
        .allowed_commands
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(Error::Forbidden(format!(
        "MCP stdio command '{command}' is not in the allowlist ([{allowed}]). Add it to LITELLM_MCP_STDIO_EXTRA_COMMANDS to allow this command."
    )))
}

impl UpstreamClients {
    #[must_use]
    pub fn skip_blocked_stdio(&self, server: &MCPServer, listing: &str) -> bool {
        if server.fields.transport != MCPTransport::Stdio || self.settings.stdio.enabled {
            return false;
        }
        tracing::debug!(
            "Skipping {listing} listing for MCP server {}: {MCP_STDIO_DISABLED_MESSAGE}",
            server.fields.name
        );
        true
    }
}
