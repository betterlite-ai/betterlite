use super::ServerFlows;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::oauth_routes::ports::{
    AuthorizeArgs, EphemeralDcrClient, FlowError, FlowReply, OauthFlows, RegisterArgs,
    RequestParts, ResolveArgs, SealedCode, TokenArgs,
};
use std::sync::Arc;

// All three routers own their port. Share the mint cache and per-server locks across them.
#[derive(Clone)]
pub struct Flows(pub Arc<ServerFlows>);

impl OauthFlows for Flows {
    fn resolve_ephemeral_dcr_client(
        &self,
        args: ResolveArgs<'_>,
    ) -> impl Future<Output = Result<Option<EphemeralDcrClient>, FlowError>> + Send {
        self.0.resolve_ephemeral_dcr_client(args)
    }
    fn authorize_with_server(
        &self,
        args: AuthorizeArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.0.authorize_with_server(args)
    }
    fn exchange_token_with_server(
        &self,
        args: TokenArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.0.exchange_token_with_server(args)
    }
    fn register_client_with_server(
        &self,
        args: RegisterArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.0.register_client_with_server(args)
    }
    fn redeem_passthrough_code(
        &self,
        code: Option<&str>,
        server: &MCPServer,
        code_verifier: Option<&str>,
    ) -> Result<Option<SealedCode>, FlowError> {
        self.0.redeem_passthrough_code(code, server, code_verifier)
    }
    fn client_supplied_redirect_uris(&self, value: Option<&JsonValue>) -> Option<Vec<String>> {
        self.0.client_supplied_redirect_uris(value)
    }
    fn request_base_url(&self, request: &RequestParts) -> String {
        self.0.request_base_url(request)
    }
}
