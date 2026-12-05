mod tests;

use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_db::mcp_stored_contracts::{MCPAuth, MCPTransport};
use betterlite_mcp::credential_contracts::auth_spec::AuthResolution;
use betterlite_mcp::outbound_credentials::{
    adapter::{to_server_spec, to_subject},
    resolver::{Collaborators, UpstreamCredentialProvider, source::resolve_with_source},
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::mcp::upstream_auth::Headers;
use betterlite_server::mcp::upstream_client::resolution::{
    LegacyState, choose_headers, legacy_source,
};
use betterlite_server::mcp::upstream_client::stdio::stdio_config;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Error as IoError;
use tokio::runtime::Builder;

#[derive(Deserialize)]
pub(crate) struct Input {
    server: MCPServer,
    enabled: bool,
    #[serde(rename = "override")]
    supplied: Option<SecretString>,
    headers: Headers,
}

#[derive(Serialize)]
struct Output {
    status: u16,
    source: String,
    env: Option<BTreeMap<String, String>>,
    forwarded: BTreeMap<String, String>,
}

pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        let output = if input.server.fields.transport == MCPTransport::Stdio {
            let mut policy = PayloadRules::default().stdio;
            policy.enabled = input.enabled;
            match stdio_config(&input.server, &policy, &mut None, "/tmp/.npm_mcp_cache") {
                Ok(stdio) => Output {
                    forwarded: plain_headers(&input.headers),
                    status: 200,
                    source: "not-applicable".to_owned(),
                    env: stdio.and_then(|value| value.env),
                },
                Err(error) => Output {
                    forwarded: BTreeMap::new(),
                    status: error.response().status_code,
                    source: "unresolved".to_owned(),
                    env: None,
                },
            }
        } else if !input.server.fields.is_byok {
            v2(input)?
        } else {
            Output {
                status: 200,
                source: legacy(input).to_string(),
                env: None,
                forwarded: plain_headers(&input.headers),
            }
        };
        Ok(serde_json::to_value(output)?)
    }
}

fn plain_headers(headers: &Headers) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect()
}

fn v2(input: &Input) -> Result<Output, Box<HelperError>> {
    let spec = to_server_spec(&input.server)
        .or_value_error()?
        .ok_or_else(|| IoError::other("v2 case requires a spec"))?;
    let provider = UpstreamCredentialProvider {
        collaborators: Collaborators::default(),
    };
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let credential = runtime
        .block_on(resolve_with_source(
            &provider,
            &to_subject(None, None),
            &spec,
        ))
        .or_value_error()?;
    let mut headers = input.headers.clone();
    let (_keep, source) = choose_headers(
        spec.config.kind(),
        credential.auth.header_name(),
        credential.source,
        &mut headers,
    );
    Ok(Output {
        status: 200,
        source: source.to_string(),
        env: None,
        forwarded: plain_headers(&headers),
    })
}

fn legacy(input: &Input) -> AuthResolution {
    let state = LegacyState {
        aws: input.server.fields.auth_type == Some(MCPAuth::AwsSigv4),
        supplied: input.supplied.is_some(),
        value: input.server.fields.authentication_token.is_some(),
    };
    let name = input
        .supplied
        .is_none()
        .then_some(input.server.fields.upstream_token_header.as_deref())
        .flatten();
    legacy_source(state, &input.headers, name)
}
