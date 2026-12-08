use betterlite_db::oauth_token_resolution::ports::{TokenRequest, TokenRequestBuilder};
use betterlite_db::oauth_token_resolution::{EnforceRequest, OauthBindingPort};
use betterlite_mcp::rest_access::user_tokens::token_server::TokenServerView;
use betterlite_mcp::server_record::MCPServer;

pub(super) struct BindingView<'server, Binding> {
    pub(super) binding: &'server Binding,
}

impl<'server, Binding> OauthBindingPort for BindingView<'server, Binding>
where
    Binding: OauthBindingPort<Server = MCPServer>,
{
    type Server = TokenServerView<'server>;
    type Ownership = Binding::Ownership;
    type Denied = Binding::Denied;

    async fn enforce(
        &self,
        request: &EnforceRequest<'_, Self::Server, Self::Ownership>,
    ) -> Result<Option<String>, Self::Denied> {
        let original = EnforceRequest {
            server: request.server.server,
            token_response: request.token_response,
            user_id: request.user_id,
            grant_type: request.grant_type,
            ownership: request.ownership,
        };
        self.binding.enforce(&original).await
    }

    async fn proof_matches(
        &self,
        server: &Self::Server,
        user_id: &str,
        stored_proof: Option<&str>,
    ) -> bool {
        self.binding
            .proof_matches(server.server, user_id, stored_proof)
            .await
    }
}

pub(super) struct BuilderView<'builder, Builder> {
    pub(super) builder: &'builder Builder,
}

impl<Builder> TokenRequestBuilder<TokenServerView<'_>> for BuilderView<'_, Builder>
where
    Builder: TokenRequestBuilder<MCPServer>,
{
    type Error = Builder::Error;

    fn token_request(&self, server: &TokenServerView<'_>) -> Result<TokenRequest, Self::Error> {
        self.builder.token_request(server.server)
    }
}
