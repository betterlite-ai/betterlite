use super::{ListingRequest, error::Failure};
use crate::mcp::upstream_auth::stdio::build_stdio_env;
use crate::mcp::upstream_auth::tokens::extract_subject_token;
use crate::mcp::upstream_auth::{Headers, has_header};
use crate::mcp::upstream_client::{Caller, ClientRequest, PreparedClient, UpstreamClients};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_guardrails::mcp_jwt_signer::JwtSigner;
use betterlite_guardrails::mcp_jwt_signer::upstream_headers::{
    UpstreamRequest, inject_upstream_headers,
};
use betterlite_guardrails::mcp_token_claims::auth_identity;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;

pub(super) async fn prepare(
    clients: &UpstreamClients,
    server: &MCPServer,
    request: &ListingRequest<'_>,
    context: &mut McpContext,
    now: i64,
) -> Result<PreparedClient, Failure> {
    let mut headers = request.extra_headers.clone();
    if let Some(resolved) = clients
        .environment
        .static_headers(server, request.caller.auth, false)
        .await?
    {
        headers.extend(resolved);
    }
    let signed = sign_headers(clients, server, request, headers, now).await?;
    let subject_token = if server.fields.auth_type == Some(MCPAuth::Oauth2TokenExchange) {
        extract_subject_token(
            request.oauth2_headers,
            request.caller.raw_headers,
            request.caller.auth,
        )?
    } else {
        None
    };
    let mut input = ClientRequest {
        server,
        mcp_auth_header: request.mcp_auth_header,
        extra_headers: signed,
        stdio_env: build_stdio_env(server, request.caller.raw_headers),
        subject_token,
        caller: Caller {
            auth: request.caller.auth,
            raw_headers: request.caller.raw_headers,
            client_ip: request.caller.client_ip,
            root_path: request.caller.root_path,
        },
        protocol_override: None,
    };
    Ok(clients.create_client(&mut input, context).await?)
}

async fn sign_headers(
    clients: &UpstreamClients,
    server: &MCPServer,
    request: &ListingRequest<'_>,
    headers: Headers,
    now: i64,
) -> Result<Headers, Failure> {
    let Some(auth) = request.caller.auth else {
        return Ok(headers);
    };
    if server.fields.spec_path.is_some()
        || request.mcp_auth_header.is_some()
        || has_header(&headers, "authorization")
    {
        return Ok(headers);
    }
    let Some(signer) = clients.jwt_signer() else {
        return Ok(headers);
    };
    sign(&signer, auth, request, headers, now).await
}

async fn sign(
    signer: &JwtSigner,
    auth: &UserAPIKeyAuth,
    request: &ListingRequest<'_>,
    headers: Headers,
    now: i64,
) -> Result<Headers, Failure> {
    let (fields, jwt_claims) = auth_identity(auth)?;
    let extra: BTreeMap<_, _> = headers
        .iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect();
    let raw: BTreeMap<_, _> = request
        .caller
        .raw_headers
        .iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect();
    let input = UpstreamRequest {
        auth: Some(&fields),
        jwt_claims: jwt_claims.as_ref(),
        extra_headers: Some(&extra),
        raw_headers: Some(&raw),
        for_list_tools: true,
        tool_name: "",
        now,
    };
    let authorized = inject_upstream_headers(signer, &input).await?;
    Ok(authorized
        .into_iter()
        .map(|(name, value)| (name, SecretString::from(value)))
        .collect())
}
