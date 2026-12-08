use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_mcp::mcp::tool_call::error::CallError;
use betterlite_server_mcp::mcp::tool_call::headers::{
    HeaderInput, prepare_headers, select_credential,
};
use betterlite_server_mcp::mcp::tool_call::resolve::{Lookup, resolve_server};
use betterlite_server_mcp::mcp::upstream_auth::Headers;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Deserialize)]
pub(crate) struct Input {
    servers: Vec<MCPServer>,
    owners: BTreeMap<String, String>,
    server_name: String,
    name: String,
    global_header: Option<SecretString>,
    per_server: Option<ServerAuthHeaders>,
    oauth: Option<Headers>,
    raw: Headers,
    hook: Option<Headers>,
}
#[derive(Serialize)]
struct Output {
    status: u16,
    server_id: Option<String>,
    headers: BTreeMap<String, String>,
}

const SETTINGS: RegistrySettings = RegistrySettings {
    public_mcp_servers: Vec::new(),
    public_hub_strict: false,
    internal_ip_ranges: None,
};

pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        let registry = ServerRegistry::new(SETTINGS, input.servers.clone(), Vec::new());
        let owners = ToolOwners {
            mapping: input.owners.clone(),
        };
        let policy = PrefixPolicy::default();
        let stdio = PayloadRules::default().stdio;
        let lookup = Lookup {
            registry: &registry,
            owners: &owners,
            policy: &policy,
            stdio: &stdio,
        };
        let output = match resolve_server(&lookup, &input.server_name, &input.name) {
            Ok(server) => preview(input, server)?,
            Err(error) => Output {
                status: if matches!(error, CallError::Forbidden(_)) {
                    403
                } else {
                    400
                },
                server_id: None,
                headers: BTreeMap::new(),
            },
        };
        Ok(serde_json::to_value(output)?)
    }
}
fn plain(headers: &Headers) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect()
}

fn preview(input: &Input, server: &MCPServer) -> Result<Output, Box<HelperError>> {
    let credential = select_credential(
        server,
        input.per_server.as_ref(),
        input.global_header.as_ref(),
    );
    let raw: Vec<_> = input
        .raw
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let static_headers = server.fields.static_headers.as_ref().map(secret_headers);
    let headers = prepare_headers(
        &HeaderInput {
            server,
            credential: credential.as_ref(),
            oauth: input.oauth.as_ref(),
            raw: &raw,
            auth: None,
        },
        static_headers.as_ref(),
        input.hook.as_ref(),
    )
    .or_value_error()?;
    Ok(Output {
        status: 200,
        server_id: Some(server.fields.server_id.clone()),
        headers: plain(&headers),
    })
}

fn secret_headers(values: &BTreeMap<String, String>) -> Headers {
    values
        .iter()
        .map(|(name, value)| (name.clone(), SecretString::from(value.clone())))
        .collect()
}
