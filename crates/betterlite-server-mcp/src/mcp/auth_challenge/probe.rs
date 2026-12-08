mod tests;

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use futures_util::future::join_all;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue, InvalidHeaderValue};
use http::{Method, Request};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use thiserror::Error;

use super::preemptive::Challenge;
use super::{ChallengePorts, RequestScope, RequestView};
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::routing::forwarded_authorization;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeAnswer {
    pub status: u16,
    pub www_authenticate: Option<String>,
}

#[derive(Debug, Error)]
pub enum ProbeRequestError {
    #[error("invalid MCP probe request")]
    Request(#[from] http::Error),
    #[error("invalid MCP probe authorization header")]
    Authorization(#[from] InvalidHeaderValue),
}

#[derive(Serialize)]
pub struct ProbeBody {
    jsonrpc: &'static str,
    id: &'static str,
    method: &'static str,
    params: ProbeParams,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProbeParams {
    protocol_version: &'static str,
    capabilities: BTreeMap<String, bool>,
    client_info: ProbeClient,
}

#[derive(Serialize)]
struct ProbeClient {
    name: &'static str,
    version: &'static str,
}

pub fn probe_request(
    url: &str,
    authorization: &SecretString,
) -> Result<Request<ProbeBody>, ProbeRequestError> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(url)
        .header(ACCEPT, "application/json, text/event-stream")
        .header(CONTENT_TYPE, "application/json");
    if !authorization.expose_secret().is_empty() {
        let mut header = HeaderValue::from_str(authorization.expose_secret())?;
        header.set_sensitive(true);
        builder = builder.header(AUTHORIZATION, header);
    }
    let body = ProbeBody {
        jsonrpc: "2.0",
        id: "litellm-mcp-auth-probe",
        method: "initialize",
        params: ProbeParams {
            protocol_version: "2025-06-18",
            capabilities: BTreeMap::new(),
            client_info: ProbeClient {
                name: "litellm-mcp-auth-probe",
                version: "1.0.0",
            },
        },
    };
    Ok(builder.body(body)?)
}

pub async fn check_passthrough_auth<P>(
    ports: &P,
    view: &RequestView<'_>,
    scope: &RequestScope<'_>,
) -> Result<(), McpHttpError>
where
    P: ChallengePorts,
{
    let Some(forwarded) = forwarded_authorization(view.headers) else {
        return Ok(());
    };
    let authorization = SecretString::from(forwarded);
    let allowed = ports.allowed_servers(scope).await?;
    let targets: Vec<_> = allowed
        .iter()
        .filter(|server| server.is_oauth_passthrough())
        .collect();
    let answers = join_all(targets.iter().map(|server| {
        ports.probe(
            server.fields.url.as_deref().unwrap_or_default(),
            &authorization,
            Duration::from_secs(5),
        )
    }))
    .await;
    for (server, answer) in targets.iter().zip(answers) {
        if answer.status == 401 {
            return Err(Challenge::Resource {
                invalid_token: true,
            }
            .into_http(view, &server.fields.name));
        }
        if answer.status == 403 {
            return Err(McpHttpError {
                status: 403,
                detail: JsonValue::String("Forbidden".to_owned()),
                headers: Vec::new(),
            });
        }
    }
    Ok(())
}
