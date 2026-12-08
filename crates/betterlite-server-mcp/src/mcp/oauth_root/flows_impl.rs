mod tests;

use std::future::Future;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue as ConfigJson;
use betterlite_db::mcp_stored_contracts::{JsonValue as StoredJson, MCPTokenEndpointAuthMethod};
use betterlite_mcp::oauth_state::SealCipher;
use betterlite_mcp::oauth_state::redirect_uris;
use betterlite_mcp::oauth_state::sealed::{
    PassthroughAuthorizationCode, RedeemError, redeem_passthrough_code,
};
use betterlite_mcp::server_build::Decryptor;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;

use crate::mcp::auth_flows::{
    AuthFlows, BridgeMint, IdentityBinding, Random, RequestBase, UpstreamForm, UserAccess,
    UserTokenStore,
};
use crate::mcp::dcr_flows::mint::resolve_ephemeral_client;
use crate::mcp::dcr_flows::register::register_client_with_server;
use crate::mcp::dcr_flows::{ClientStore, DcrFlows, DiscoveryJoin, FaultRenderer, UpstreamHttp};
use crate::mcp::oauth_routes::ports::{
    AuthorizeArgs, EphemeralDcrClient, FlowError, FlowReply, OauthFlows, RegisterArgs,
    RequestParts, ResolveArgs, SealedCode, TokenArgs,
};

// The production OauthFlows: every port method is one call into the flow module that owns it.
#[rustfmt::skip]
pub struct OauthFlowsImpl<Join, Http, Faults, Store, Crypt, AJoin, Users, Bridge, Binding, Form, AFaults, Tokens, Entropy> {
    pub dcr: DcrFlows<Join, Http, Faults, Store, Crypt>,
    pub auth: AuthFlows<AJoin, Users, Bridge, Binding, Form, AFaults, Tokens, Entropy>,
    pub cipher: Arc<dyn SealCipher + Send + Sync>,
    pub base_url: Arc<dyn RequestBase>,
}

#[rustfmt::skip]
impl<Join, Http, Faults, Store, Crypt, AJoin, Users, Bridge, Binding, Form, AFaults, Tokens, Entropy> OauthFlows for OauthFlowsImpl<Join, Http, Faults, Store, Crypt, AJoin, Users, Bridge, Binding, Form, AFaults, Tokens, Entropy>
where
    Join: DiscoveryJoin + Sync,
    Http: UpstreamHttp,
    Faults: FaultRenderer,
    Store: ClientStore,
    Crypt: Decryptor,
    AJoin: DiscoveryJoin + Sync,
    Users: UserAccess,
    Bridge: BridgeMint,
    Binding: IdentityBinding,
    Form: UpstreamForm,
    AFaults: FaultRenderer,
    Tokens: UserTokenStore,
    Entropy: Random + Sync,
{
    fn resolve_ephemeral_dcr_client(
        &self,
        args: ResolveArgs<'_>,
    ) -> impl Future<Output = Result<Option<EphemeralDcrClient>, FlowError>> + Send {
        let base_url = self.base_url.request_base_url(args.request);
        async move { resolve_ephemeral_client(&self.dcr, args, &base_url).await }
    }

    fn authorize_with_server(
        &self,
        args: AuthorizeArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.auth.authorize_with_server(args)
    }

    fn exchange_token_with_server(
        &self,
        args: TokenArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        self.auth.exchange_token_with_server(args)
    }

    fn register_client_with_server(
        &self,
        args: RegisterArgs<'_>,
    ) -> impl Future<Output = Result<FlowReply, FlowError>> + Send {
        let base_url = self.base_url.request_base_url(args.request);
        async move { register_client_with_server(&self.dcr, args, &base_url).await }
    }

    fn redeem_passthrough_code(
        &self,
        code: Option<&str>,
        server: &MCPServer,
        code_verifier: Option<&str>,
    ) -> Result<Option<SealedCode>, FlowError> {
        let sealed = redeem_passthrough_code(
            code,
            &server.fields.server_id,
            code_verifier,
            self.cipher.as_ref(),
        )
        .map_err(|error| redeem_error(&error))?;
        Ok(sealed.map(sealed_code))
    }

    // B7530 reads the stored contract type; the port carries the config's JSON value.
    fn client_supplied_redirect_uris(&self, value: Option<&ConfigJson>) -> Option<Vec<String>> {
        let stored = stored_json(value?);
        redirect_uris::client_supplied_redirect_uris(Some(&stored))
    }

    fn request_base_url(&self, request: &RequestParts) -> String {
        self.base_url.request_base_url(request)
    }
}

// The config's serde_json value as the stored-contract type, variant by variant and without a size cap.
fn stored_json(value: &ConfigJson) -> StoredJson {
    match value {
        ConfigJson::Null => StoredJson::Null,
        ConfigJson::Bool(flag) => StoredJson::Bool(*flag),
        ConfigJson::Number(number) => StoredJson::Number(number.clone()),
        ConfigJson::String(text) => StoredJson::String(text.clone()),
        ConfigJson::Array(entries) => StoredJson::Array(entries.iter().map(stored_json).collect()),
        ConfigJson::Object(fields) => StoredJson::Object(
            fields
                .iter()
                .map(|(name, entry)| (name.clone(), stored_json(entry)))
                .collect(),
        ),
    }
}

fn sealed_code(sealed: PassthroughAuthorizationCode) -> SealedCode {
    SealedCode {
        upstream_code: sealed.upstream_code,
        client_id: Some(sealed.client_id),
        client_secret: sealed.client_secret.map(|stored| stored.0),
        token_endpoint_auth_method: sealed
            .token_endpoint_auth_method
            .map(auth_method_text)
            .map(str::to_owned),
    }
}

fn redeem_error(error: &RedeemError) -> FlowError {
    FlowError {
        status: StatusCode::BAD_REQUEST,
        detail: Json::Text(error.to_string()),
    }
}

const fn auth_method_text(method: MCPTokenEndpointAuthMethod) -> &'static str {
    match method {
        MCPTokenEndpointAuthMethod::ClientSecretBasic => "client_secret_basic",
        MCPTokenEndpointAuthMethod::ClientSecretPost => "client_secret_post",
    }
}
