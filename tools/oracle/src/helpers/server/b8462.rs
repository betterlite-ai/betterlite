mod tests;

use betterlite_guardrails::mcp_jwt_signer::incoming_token::IncomingTokenError;
use betterlite_guardrails::mcp_jwt_signer::sign_request::SignError;
use betterlite_guardrails::mcp_token_claims::ClaimError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::credential_contracts::errors::{CredError, Unauthorized};
use betterlite_mcp::discovery_slots::error::DiscoveryUnavailable;
use betterlite_mcp::faults::list_outcomes::ListCarrier;
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_mcp::wire_compat::errors::{HttpException, UpstreamAuthError};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::mcp::tool_listing::error::{Failure, ListingError, map_failure};
use betterlite_server::mcp::tool_listing::names::prefix_tools;
use betterlite_server::mcp::upstream_client::ClientError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::pending;
use std::io::{Error as IoError, ErrorKind};
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Builder;
use tokio::time::timeout;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Names,
    Http,
    Credential,
    Signer,
    Discovery,
    Auth,
    Timeout,
    Connection,
    Other,
}

#[derive(Deserialize)]
pub(crate) struct Input {
    kind: Kind,
    server: MCPServer,
    add_prefix: bool,
    status: u16,
    challenge: Option<String>,
    header: String,
}

#[derive(Serialize)]
struct Output {
    names: Vec<String>,
    owners: BTreeMap<String, String>,
    error: Option<ListCarrier>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let mut output = Output {
            names: Vec::new(),
            owners: BTreeMap::new(),
            error: None,
        };
        if matches!(input.kind, Kind::Names) {
            let tool: McpTool = serde_json::from_str(r#"{"name":"search","inputSchema":{}}"#)?;
            let mut owners = ToolOwners::default();
            let tools = prefix_tools(
                &[tool],
                &input.server,
                &PrefixPolicy::default(),
                input.add_prefix,
                &mut owners,
            )
            .or_value_error()?;
            output.names = tools.into_iter().map(|entry| entry.name).collect();
            output.owners = owners.mapping;
        } else {
            let source = failure(input)?;
            let ListingError::Failed { carrier, .. } = map_failure(
                source,
                &input.server.fields.name,
                input.server.is_dcr_bridge(),
            );
            output.error = Some(carrier);
        }
        Ok(serde_json::to_value(output)?)
    }
}

fn failure(input: &Input) -> Result<Failure, Box<HelperError>> {
    Ok(match input.kind {
        Kind::Http | Kind::Credential => http_failure(input),
        Kind::Signer => Failure::Sign(signer_error(input.status)?),
        Kind::Discovery => Failure::Client(ClientError::Discovery(
            DiscoveryUnavailable::ChangedRepeatedly,
        )),
        Kind::Auth => Failure::UpstreamAuth(UpstreamAuthError {
            status_code: input.status,
            www_authenticate: input.challenge.clone(),
            server_name: "original".to_owned(),
        }),
        Kind::Connection => Failure::Connection(IoError::from(ErrorKind::ConnectionReset)),
        Kind::Timeout => {
            let runtime = Builder::new_current_thread().enable_all().build()?;
            let result = runtime.block_on(async { timeout(Duration::ZERO, pending::<()>()).await });
            let elapsed = result
                .err()
                .ok_or_else(|| IoError::other("timer did not expire"))?;
            Failure::Timeout(elapsed)
        }
        Kind::Other => Failure::Session(SessionError::Runtime(Arc::new(SdkError::SessionClosed))),
        Kind::Names => {
            return Err(Box::<HelperError>::from(IoError::other(
                "names cannot produce a failure",
            )));
        }
    })
}

fn http_failure(input: &Input) -> Failure {
    let response = HttpException {
        status_code: input.status,
        detail: String::new(),
        headers: input
            .challenge
            .iter()
            .map(|value| (input.header.clone(), value.clone()))
            .collect(),
    };
    if matches!(input.kind, Kind::Credential) {
        Failure::Client(ClientError::Credential {
            response,
            source: Box::new(CredError::Unauthorized(Unauthorized {
                detail: String::new(),
                www_authenticate: input.challenge.clone(),
                body: None,
                claims: None,
            })),
        })
    } else {
        Failure::Http(response)
    }
}

fn signer_error(status: u16) -> Result<SignError, Box<HelperError>> {
    match status {
        401 => Ok(SignError::Verification {
            source: IncomingTokenError::NotYetValid,
        }),
        403 => Ok(SignError::Claims(ClaimError::MissingRequiredClaims {
            missing: vec!["sub".to_owned()],
        })),
        _ => Err(Box::<HelperError>::from(IoError::other(
            "signer status must be 401 or 403",
        ))),
    }
}
