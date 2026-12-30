use axum::extract::{Path, Request, State};
use axum::response::Response;
use betterlite_core::api::request_form::values::FormParts;
use betterlite_mcp::gateway_dcr::models::is_gateway_dcr_client_id;
use betterlite_mcp::gateway_dcr::ports::{MintProxyCredential, ReloadUser};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::gateway_dcr::subject_token::ExchangeSubjectToken;
use betterlite_mcp::gateway_token::grants::{TokenForm, TokenPorts, aggregate_token};
use betterlite_mcp::gateway_token::support::reply::TokenReply;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_mcp::server_record::MCPServer;
use chrono::Utc;
use futures_util::future::BoxFuture;
use secrecy::SecretString;

use super::reply::{flow_error_response, server_not_found, token_reply_response};
use super::{required_form, signing_setup};
use crate::mcp::oauth_root::{
    JwtSigner, OauthRoot, RootState, server_by_name_or_id, single_oauth2_server, trusted_snapshot,
};
use crate::mcp::oauth_routes::ports::{OauthFlows, RequestParts, RouteAuth, TokenArgs};
use crate::mcp::oauth_routes::wire::{flow_reply_response, query_parameters};
use betterlite_server_base::request_form::last_value;

// The form parse and FastAPI's required fields, then the gateway client branch or a server exchange.
#[rustfmt::skip]
pub(crate) fn token_endpoint<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    State(root): RootState<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>,
    path: Option<Path<String>>,
    request: Request,
) -> BoxFuture<'static, Response>
where
    Flows: OauthFlows + 'static,
    Signer: JwtSigner + 'static,
    Guard: ClaimBackend + 'static,
    Reload: ReloadUser + 'static,
    Mint: MintProxyCredential + 'static,
    Subject: ExchangeSubjectToken<Context> + Send + Sync + 'static,
    Context: Send + Sync + 'static,
    Auth: RouteAuth + 'static,
{
    Box::pin(async move {
        let (parts, body) = request.into_parts();
        let snapshot = trusted_snapshot(&root.trusted_network, &parts);
        let query_name = query_parameters(parts.uri.query())
            .get("mcp_server_name")
            .cloned();
        let form = match required_form(Request::from_parts(parts, body), &["grant_type", "client_id"]).await {
            Ok(form) => form,
            Err(response) => return *response,
        };
        let server_name = path.map(|Path(name)| name).or(query_name);
        if server_name.is_none() && is_gateway_dcr_client_id(last_value(&form, "client_id")) {
            let token_form = aggregate_form(&form);
            return token_reply_response(aggregate_reply(&root, &snapshot, &token_form).await);
        }
        token_exchange(&root, &snapshot, &form, server_name.as_deref()).await
    })
}

#[rustfmt::skip]
fn token_exchange<'call, Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    root: &'call OauthRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>,
    snapshot: &'call RequestParts,
    form: &'call FormParts,
    server_name: Option<&'call str>,
) -> BoxFuture<'call, Response>
where
    Flows: OauthFlows,
    Signer: Sync,
    Guard: Sync,
    Reload: Sync,
    Mint: Sync,
    Subject: Sync,
    Context: Sync,
    Auth: Sync,
{
    Box::pin(async move {
        let client_id = last_value(form, "client_id").unwrap_or_default();
        let caller_ip = snapshot.client_ip.as_deref();
        let mut server = server_by_name_or_id(&root.registry, server_name.unwrap_or(client_id), caller_ip).await;
        if server.is_none() && server_name.is_none() {
            server = single_oauth2_server(&root.registry, caller_ip).await;
        }
        let Some(found) = server else {
            return server_not_found();
        };
        let client_secret = last_value(form, "client_secret").map(|secret| SecretString::from(secret.to_owned()));
        let args = exchange_args(snapshot, &found, form, client_id, client_secret.as_ref());
        let exchange = root.flows.exchange_token_with_server(args).await;
        match exchange {
            Ok(reply) => flow_reply_response(reply),
            Err(error) => flow_error_response(error),
        }
    })
}

fn exchange_args<'call>(
    request: &'call RequestParts,
    server: &'call MCPServer,
    form: &'call FormParts,
    client_id: &'call str,
    client_secret: Option<&'call SecretString>,
) -> TokenArgs<'call> {
    let grant_type = last_value(form, "grant_type").unwrap_or_default();
    TokenArgs {
        request,
        server,
        grant_type,
        code: last_value(form, "code"),
        redirect_uri: last_value(form, "redirect_uri"),
        client_id,
        client_secret,
        code_verifier: last_value(form, "code_verifier"),
        refresh_token: last_value(form, "refresh_token"),
        scope: last_value(form, "scope"),
        // ast-grep-ignore: no-long-names - the token argument struct carries LiteLLM's keyword name
        client_token_endpoint_auth_method: None,
    }
}

fn aggregate_form(form: &FormParts) -> TokenForm<'_> {
    let grant_type = last_value(form, "grant_type").unwrap_or_default();
    TokenForm {
        grant_type: Some(grant_type),
        code: last_value(form, "code"),
        redirect_uri: last_value(form, "redirect_uri"),
        client_id: last_value(form, "client_id"),
        code_verifier: last_value(form, "code_verifier"),
        refresh_token: last_value(form, "refresh_token"),
        resource: last_value(form, "resource"),
        subject_token: last_value(form, "subject_token"),
        subject_token_type: last_value(form, "subject_token_type"),
        requested_token_type: last_value(form, "requested_token_type"),
    }
}

// The aggregate grant: the request-scoped ports B4676 reads, with a registry snapshot it can hold.
#[rustfmt::skip]
fn aggregate_reply<'call, Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    root: &'call OauthRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>,
    snapshot: &'call RequestParts,
    token_form: &'call TokenForm<'call>,
) -> BoxFuture<'call, TokenReply>
where
    Flows: OauthFlows,
    Guard: ClaimBackend,
    Reload: ReloadUser,
    Mint: MintProxyCredential,
    Signer: Sync,
    Auth: Sync,
    Subject: ExchangeSubjectToken<Context> + Sync,
    Context: Sync,
{
    Box::pin(async move {
        let setup = signing_setup(root.master_key.as_ref(), &root.signing);
        let base_url = root.flows.request_base_url(snapshot);
        let registry = registry_snapshot(&root.registry).await;
        let ports = TokenPorts {
            registry: &registry,
            cipher: &root.cipher,
            base_url: &base_url,
            entropy: root.entropy.as_ref(),
            reload_user: &root.reload_user,
            mint_proxy_credential: &root.mint_proxy_credential,
            guard: &root.guard,
            exchange_subject_token: &root.subject_tokens,
            exchange_context: &root.exchange_context,
        };
        aggregate_token(&setup, token_form, &ports, root.clock.now().with_timezone(&Utc)).await
    })
}

// B4676 holds a &ServerRegistry across awaits, so the live registry is copied out of its lock first.
async fn registry_snapshot(registry: &SharedRegistry) -> ServerRegistry {
    let servers: Vec<MCPServer> = {
        let read = registry.read().await;
        read.get_registry().into_iter().cloned().collect()
    };
    ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        Vec::new(),
        servers,
    )
}
