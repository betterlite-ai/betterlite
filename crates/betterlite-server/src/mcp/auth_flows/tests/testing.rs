use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_mcp::bridge_mint::finish::{BridgeMintReady, BridgeRefreshReady, BridgeTokenBody};
use betterlite_mcp::bridge_mint::grant::{
    TextValue as MintTextValue, TokenResponse as MintTokenResponse, TokenText as MintTokenText,
};
use betterlite_mcp::credential_contracts::token_endpoint_auth::{
    TokenEndpointAuthMethod, TokenEndpointClientAuth,
};
use betterlite_mcp::envelope::models::SubjectType;
use betterlite_mcp::envelope::{EnvelopeIdentity, EnvelopeKeys};
use betterlite_mcp::gateway_dcr::oauth_error::{OauthError, OauthErrorCode};
use betterlite_mcp::oauth_identity_binding::{BindingDenied, EnforceCall, RefreshOwnership};
use betterlite_mcp::oauth_state::SealCipher;
use betterlite_mcp::oauth_state::sealed::BridgeAuthorizationCode;
use betterlite_mcp::redirect_trust::RedirectAllowlists;
use betterlite_mcp::server_record::binding::{BindingMode, CallerField};
use betterlite_mcp::server_record::{MCPOAuthIdentityBinding, MCPServer};
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};

use self::recorded::StoredCall;
use crate::failure_hook::ports::Clock;
use crate::mcp::auth_flows::{
    AuthFlows, BridgeMint, IdentityBinding, Random, RequestBase, StoredToken, UpstreamForm,
    UserAccess, UserTokenStore,
};
use crate::mcp::dcr_flows::mint::EphemeralDcrClient;
use crate::mcp::dcr_flows::tests::testing::{
    Calls, FakeClock, FakeFaults, FakeJoin, PROXY_BASE, SERVER, fixed_now, oauth_server, server,
    upstream,
};
use crate::mcp::dcr_flows::{StoreFailure, TransportFailure, UpstreamReply};
use crate::mcp::oauth_routes::ports::{FlowBody, FlowError, FlowReply, RequestParts, TokenArgs};

mod recorded;

pub(crate) const CLIENT_REDIRECT: &str = "https://proxy.example.test/client/cb";
pub(crate) const TOKEN_URL: &str = "https://idp.example.test/token";
pub(crate) const AUTHORIZATION_URL: &str = "https://idp.example.test/authorize";

pub(crate) type FlowFixture = AuthFlows<
    FakeJoin,
    FakeUsers,
    FakeBridge,
    FakeBinding,
    FakeForm,
    FakeFaults,
    FakeTokens,
    FakeEntropy,
>;

// The fake flows with every port wired, so one test owns the whole authorize or token arm.
pub(crate) struct World {
    pub(crate) join: FakeJoin,
    pub(crate) users: FakeUsers,
    pub(crate) bridge: FakeBridge,
    pub(crate) binding: FakeBinding,
    pub(crate) form: FakeForm,
    pub(crate) faults: FakeFaults,
    pub(crate) tokens: FakeTokens,
    pub(crate) entropy: FakeEntropy,
    pub(crate) cipher: FakeCipher,
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) base_url: String,
    pub(crate) allowlists: RedirectAllowlists,
}

impl Default for World {
    fn default() -> Self {
        Self {
            join: FakeJoin::default(),
            users: FakeUsers::default(),
            bridge: FakeBridge::default(),
            binding: FakeBinding::default(),
            form: FakeForm::default(),
            faults: FakeFaults::default(),
            tokens: FakeTokens::default(),
            entropy: FakeEntropy::default(),
            cipher: FakeCipher::default(),
            clock: Arc::new(FakeClock::new(fixed_now())),
            base_url: PROXY_BASE.to_owned(),
            allowlists: RedirectAllowlists::default(),
        }
    }
}

impl World {
    pub(crate) fn flows(&self) -> FlowFixture {
        let clock: Arc<dyn Clock> = Arc::<FakeClock>::clone(&self.clock);
        let base_url: Arc<dyn RequestBase> = Arc::new(FakeRequestBase::new(&self.base_url));
        let cipher: Arc<dyn SealCipher + Send + Sync> = Arc::new(self.cipher.clone());
        AuthFlows {
            join: self.join.clone(),
            users: self.users.clone(),
            bridge: self.bridge.clone(),
            binding: self.binding.clone(),
            form: self.form.clone(),
            faults: self.faults.clone(),
            tokens: self.tokens.clone(),
            entropy: self.entropy.clone(),
            base_url,
            cipher,
            clock,
            redirect_allowlists: Arc::new(self.allowlists.clone()),
        }
    }
}

pub(crate) trait FixtureSetup: Default {
    #[must_use]
    fn with_setup<Setup>(mut self, setup: Setup) -> Self
    where
        Setup: FnOnce(&mut Self),
    {
        setup(&mut self);
        self
    }
}

impl FixtureSetup for World {}

// The synthetic servers the doD names: test-oauth-1 on https://mcp.example.test/sse with an IdP.
pub(crate) fn flow_server(extra: &str) -> MCPServer {
    oauth_server(&format!(
        r#","authorization_url":"{AUTHORIZATION_URL}","token_url":"{TOKEN_URL}"{extra}"#
    ))
}

pub(crate) fn stored_client_server(extra: &str) -> MCPServer {
    flow_server(&format!(
        r#","client_id":"server-client","client_secret":"server-secret","token_endpoint_auth_method":"client_secret_basic"{extra}"#
    ))
}

pub(crate) fn delegate_server(extra: &str) -> MCPServer {
    server(
        SERVER,
        &format!(
            r#","auth_type":"oauth_delegate","authorization_url":"{AUTHORIZATION_URL}","token_url":"{TOKEN_URL}"{extra}"#
        ),
    )
}

pub(crate) fn relay_server() -> MCPServer {
    delegate_server(r#","dcr_bridge":true,"registration_url":"https://idp.example.test/register""#)
}

pub(crate) fn bridge_callback_server() -> MCPServer {
    delegate_server(r#","dcr_bridge":true"#)
}

pub(crate) fn enforced(existing_server: MCPServer) -> MCPServer {
    let mut server = existing_server;
    server.fields.oauth_identity_binding = Some(MCPOAuthIdentityBinding {
        mode: BindingMode::Enforce,
        issuer: "https://issuer.example.test".to_owned(),
        jwks_url: None,
        audiences: vec!["mcp".to_owned()],
        principal_claim: "email".to_owned(),
        caller_field: CallerField::UserEmail,
        require_email_verified: true,
    });
    server
}

pub(crate) fn ephemeral() -> EphemeralDcrClient {
    EphemeralDcrClient {
        client_id: "ephemeral-1".to_owned(),
        client_secret: Some(SecretString::from("ephemeral-secret")),
        token_endpoint_auth_method: Some(TokenEndpointAuthMethod::ClientSecretBasic),
    }
}

pub(crate) fn token_args<'flow>(
    request: &'flow RequestParts,
    server: &'flow MCPServer,
) -> TokenArgs<'flow> {
    TokenArgs {
        request,
        server,
        grant_type: "authorization_code",
        code: Some("raw-code"),
        redirect_uri: None,
        client_id: "caller-client",
        client_secret: None,
        code_verifier: None,
        refresh_token: None,
        scope: None,
        client_token_endpoint_auth_method: None,
    }
}

pub(crate) fn empty_client_auth() -> TokenEndpointClientAuth {
    TokenEndpointClientAuth {
        headers: BTreeMap::new(),
        body: BTreeMap::new(),
    }
}

// The transport boundary exposes the form's secrets for the assertions that check what was sent.
pub(crate) fn exposed(values: &[(String, SecretString)]) -> Vec<(String, String)> {
    values
        .iter()
        .map(|(key, value)| (key.clone(), value.expose_secret().to_owned()))
        .collect()
}

pub(crate) fn field(body: &Json, name: &str) -> Json {
    let Json::Object(fields) = body else {
        panic!("the value is not a JSON object");
    };
    fields.get(name).cloned().unwrap_or(Json::Null)
}

pub(crate) fn json_body(reply: &FlowReply) -> Json {
    match &reply.body {
        FlowBody::Json(body) => body.clone(),
        FlowBody::Token(body) => {
            let text = serde_json::to_string(body.as_ref()).expect("the token reply serializes");
            serde_json::from_str(&text).expect("the token reply is JSON")
        }
        FlowBody::Redirect => panic!("the reply is a redirect, not a JSON body"),
    }
}

pub(crate) fn header_value(reply: &FlowReply, name: &str) -> Option<String> {
    reply
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

pub(crate) fn location(reply: &FlowReply) -> String {
    header_value(reply, "location").expect("the redirect carries a Location header")
}

#[derive(Clone, Default)]
pub(crate) struct FakeUsers {
    pub(crate) session: Option<String>,
    pub(crate) credential_user: Option<String>,
    pub(crate) gateway_credential: Option<()>,
    pub(crate) extracted: Option<String>,
    pub(crate) can_store: bool,
    pub(crate) reachable: bool,
    pub(crate) reach_error: Option<FlowError>,
    pub(crate) calls: Calls,
}

impl FixtureSetup for FakeUsers {}

impl UserAccess for FakeUsers {
    fn session_user_id(
        &self,
        _request: &RequestParts,
    ) -> impl Future<Output = Option<String>> + Send {
        self.calls.push("session".to_owned());
        ready(self.session.clone())
    }

    fn authorize_credential_user(
        &self,
        _request: &RequestParts,
        server_id: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        let entry = format!("credential_user {server_id}");
        self.calls.push(entry);
        ready(self.credential_user.clone())
    }

    fn uses_gateway_credential(
        &self,
        _request: &RequestParts,
    ) -> impl Future<Output = bool> + Send {
        self.calls.push("uses_gateway".to_owned());
        ready(self.gateway_credential.is_some())
    }

    fn extract_user_id(
        &self,
        _request: &RequestParts,
    ) -> impl Future<Output = Option<String>> + Send {
        self.calls.push("extract".to_owned());
        ready(self.extracted.clone())
    }

    fn can_store_credential(
        &self,
        _request: &RequestParts,
        admitted_user_id: Option<&str>,
        server_id: &str,
    ) -> impl Future<Output = bool> + Send {
        self.calls
            .push(format!("can_store {admitted_user_id:?} {server_id}"));
        ready(self.can_store)
    }

    fn user_can_reach(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<bool, FlowError>> + Send {
        self.calls.push(format!("reach {user_id} {server_id}"));
        self.reach_error.as_ref().map_or_else(
            || ready(Ok(self.reachable)),
            |error| ready(Err(error.clone())),
        )
    }
}

pub(crate) fn mint_ready(server: &MCPServer, subject: &str) -> BridgeMintReady {
    let keys = EnvelopeKeys::new(
        SecretString::from("0123456789abcdef0123456789abcdef"),
        SecretString::from("test-encryption-key"),
    )
    .expect("the test envelope keys are long enough");
    BridgeMintReady {
        identity: EnvelopeIdentity {
            server_id: server.fields.server_id.clone(),
            subject_type: SubjectType::UserId,
            subject: subject.to_owned(),
        },
        keys,
    }
}

pub(crate) fn oauth_error(status: u16, code: OauthErrorCode, description: &str) -> OauthError {
    OauthError {
        status,
        error: code,
        description: description.to_owned(),
    }
}

// The mint input the fake keeps; the real type stays inside the port and has no Debug or Clone.
#[derive(Clone, Default)]
pub(crate) struct FinishedMint {
    pub(crate) access_token: Option<String>,
    pub(crate) scope: Option<String>,
}

#[derive(Clone, Default)]
pub(crate) struct FakeBridge {
    pub(crate) mint_error: Option<OauthError>,
    pub(crate) refresh_error: Option<OauthError>,
    pub(crate) upstream_refresh_token: Option<String>,
    pub(crate) upstream_scope: Option<String>,
    pub(crate) finish_error: Option<OauthError>,
    pub(crate) calls: Calls,
    pub(crate) finished: Arc<Mutex<Vec<FinishedMint>>>,
}

impl FakeBridge {
    fn prepare_result<Output, Build>(
        error: Option<&OauthError>,
        build: Build,
    ) -> impl Future<Output = Result<Output, OauthError>> + Send
    where
        Output: Send,
        Build: FnOnce() -> Output,
    {
        match error {
            Some(error) => ready(Err(error.clone())),
            None => ready(Ok(build())),
        }
    }

    pub(crate) fn finish_failing(mut self, error: OauthError) -> Self {
        self.finish_error = Some(error);
        self
    }

    pub(crate) fn refresh_failing(mut self, error: OauthError) -> Self {
        self.refresh_error = Some(error);
        self
    }

    pub(crate) fn mint_failing(mut self, error: OauthError) -> Self {
        self.mint_error = Some(error);
        self
    }

    pub(crate) fn with_upstream_scope(mut self, scope: &str) -> Self {
        self.upstream_scope = Some(scope.to_owned());
        self
    }

    pub(crate) fn finished_mints(&self) -> Vec<FinishedMint> {
        self.finished
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn mint_preparation(
        &self,
        server: &MCPServer,
        identity: Option<&BridgeAuthorizationCode>,
    ) -> impl Future<Output = Result<BridgeMintReady, OauthError>> + Send {
        self.calls
            .push(format!("prepare_mint {}", server.fields.server_id));
        let subject = identity.map_or("presented-key", |sealed| sealed.litellm_user_id.as_str());
        Self::prepare_result(self.mint_error.as_ref(), || mint_ready(server, subject))
    }

    fn refresh_preparation(
        &self,
        server: &MCPServer,
    ) -> impl Future<Output = Result<BridgeRefreshReady, OauthError>> + Send {
        self.calls
            .push(format!("prepare_refresh {}", server.fields.server_id));
        match self.refresh_error.as_ref() {
            Some(error) => ready(Err(error.clone())),
            None => {
                let upstream_refresh_token = self
                    .upstream_refresh_token
                    .clone()
                    .unwrap_or_else(|| "upstream-refresh".to_owned());
                ready(Ok(BridgeRefreshReady {
                    ready: mint_ready(server, "sealed-user"),
                    upstream_refresh_token: SecretString::from(upstream_refresh_token),
                    upstream_scope: self.upstream_scope.clone(),
                }))
            }
        }
    }
}

// The recorded fields of the typed mint input, with the tokens exposed only for the assertions.
fn finished_mint(response: &MintTokenResponse) -> FinishedMint {
    let MintTokenResponse::Fields(fields) = response else {
        return FinishedMint::default();
    };
    let access_token = match fields.access_token.as_ref() {
        Some(MintTokenText::Text(secret)) => Some(secret.expose_secret().to_owned()),
        Some(MintTokenText::Other(_)) | None => None,
    };
    let scope = match fields.scope.as_ref() {
        Some(MintTextValue::Text(text)) => Some(text.clone()),
        Some(MintTextValue::Other(_)) | None => None,
    };
    FinishedMint {
        access_token,
        scope,
    }
}

impl BridgeMint for FakeBridge {
    fn prepare_mint(
        &self,
        _request: &RequestParts,
        server: &MCPServer,
        identity: Option<&BridgeAuthorizationCode>,
    ) -> impl Future<Output = Result<BridgeMintReady, OauthError>> + Send {
        self.mint_preparation(server, identity)
    }

    fn prepare_refresh(
        &self,
        server: &MCPServer,
        _refresh_token: Option<&str>,
    ) -> impl Future<Output = Result<BridgeRefreshReady, OauthError>> + Send {
        self.refresh_preparation(server)
    }

    fn finish_mint(
        &self,
        ready: &BridgeMintReady,
        server: &MCPServer,
        token_response: &MintTokenResponse,
        _now: DateTime<Utc>,
    ) -> Result<BridgeTokenBody, OauthError> {
        self.calls.push(format!(
            "finish_mint {} {}",
            server.fields.server_id, ready.identity.subject
        ));
        self.finished
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(finished_mint(token_response));
        self.finish_error.as_ref().map_or_else(
            || {
                Ok(BridgeTokenBody {
                    access_token: SecretString::from("bridge-access"),
                    expires_in: 900,
                    refresh_token: Some(SecretString::from("bridge-refresh")),
                })
            },
            |error| Err(error.clone()),
        )
    }
}

#[derive(Clone, Default)]
pub(crate) struct BindingSeen {
    pub(crate) user_id: Option<String>,
    pub(crate) grant_type: String,
    pub(crate) expected_nonce: Option<String>,
    pub(crate) refresh_ownership: Option<String>,
    pub(crate) token_fields: Vec<String>,
}

#[derive(Clone, Default)]
pub(crate) struct FakeBinding {
    pub(crate) proof: Option<String>,
    pub(crate) denial: Option<BindingDenied>,
    pub(crate) calls: Calls,
    pub(crate) seen: Arc<Mutex<Vec<BindingSeen>>>,
}

impl FakeBinding {
    pub(crate) fn denying(denial: BindingDenied) -> Self {
        Self {
            proof: None,
            denial: Some(denial),
            calls: Calls::default(),
            seen: Arc::default(),
        }
    }

    pub(crate) fn seen_calls(&self) -> Vec<BindingSeen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl IdentityBinding for FakeBinding {
    fn enforce_oauth_identity_binding(
        &self,
        call: &EnforceCall<'_>,
    ) -> impl Future<Output = Result<Option<String>, BindingDenied>> + Send {
        self.calls.push(format!("bind {}", call.grant_type));
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(BindingSeen {
                user_id: call.litellm_user_id.map(str::to_owned),
                grant_type: call.grant_type.to_owned(),
                expected_nonce: call.expected_nonce.map(str::to_owned),
                refresh_ownership: call.refresh_ownership.map(|ownership| match ownership {
                    RefreshOwnership::Proven => "proven".to_owned(),
                    RefreshOwnership::Presented(_token) => "presented".to_owned(),
                }),
                token_fields: match call.id_token {
                    Some(_) => vec!["id_token".to_owned()],
                    None => Vec::new(),
                },
            });
        self.denial.as_ref().map_or_else(
            || ready(Ok(self.proof.clone())),
            |denial| ready(Err(denial.clone())),
        )
    }
}

#[derive(Clone, Default)]
pub(crate) struct FormCall {
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) form: Vec<(String, String)>,
}

#[derive(Clone, Default)]
pub(crate) struct FakeForm {
    pub(crate) replies: Arc<Mutex<VecDeque<Result<UpstreamReply, TransportFailure>>>>,
    pub(crate) calls: Arc<Mutex<Vec<FormCall>>>,
}

impl FakeForm {
    pub(crate) fn with_reply(self, reply: UpstreamReply) -> Self {
        self.queue(Ok(reply));
        self
    }

    pub(crate) fn with_body(self, body: &str) -> Self {
        self.with_reply(upstream(200, body))
    }

    pub(crate) fn with_failure(self, failure: TransportFailure) -> Self {
        self.queue(Err(failure));
        self
    }

    pub(crate) fn recorded(&self) -> Vec<FormCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn queue(&self, reply: Result<UpstreamReply, TransportFailure>) {
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(reply);
    }
}

impl UpstreamForm for FakeForm {
    fn post_form(
        &self,
        url: &str,
        headers: &[(String, SecretString)],
        form: &[(String, SecretString)],
    ) -> impl Future<Output = Result<UpstreamReply, TransportFailure>> + Send {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(FormCall {
                url: url.to_owned(),
                headers: exposed(headers),
                form: exposed(form),
            });
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(|| Ok(upstream(200, r#"{"access_token":"upstream-access"}"#)));
        ready(reply)
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeTokens {
    pub(crate) store_error: Option<StoreFailure>,
    pub(crate) warm_error: Option<StoreFailure>,
    pub(crate) stores: Arc<Mutex<Vec<StoredCall>>>,
    pub(crate) warms: Arc<Mutex<Vec<StoredCall>>>,
}

impl FakeTokens {
    fn failing(store_error: Option<StoreFailure>, warm_error: Option<StoreFailure>) -> Self {
        Self {
            store_error,
            warm_error,
            stores: Arc::default(),
            warms: Arc::default(),
        }
    }

    pub(crate) fn store_failing(error: StoreFailure) -> Self {
        Self::failing(Some(error), None)
    }

    pub(crate) fn warm_failing(error: StoreFailure) -> Self {
        Self::failing(None, Some(error))
    }

    pub(crate) fn recorded_stores(&self) -> Vec<StoredCall> {
        self.stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn recorded_warms(&self) -> Vec<StoredCall> {
        self.warms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record_store(
        &self,
        call: StoredCall,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send {
        push_record(&self.stores, call);
        self.store_error
            .as_ref()
            .map_or_else(|| ready(Ok(())), |error| ready(Err(error.clone())))
    }
}

fn push_record(records: &Mutex<Vec<StoredCall>>, call: StoredCall) {
    let mut records = records.lock().unwrap_or_else(PoisonError::into_inner);
    records.push(call);
}

impl UserTokenStore for FakeTokens {
    fn store(
        &self,
        server: &MCPServer,
        user_id: &str,
        token: &StoredToken<'_>,
        identity_binding_proof: Option<&str>,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send {
        let _server_id = &server.fields.server_id;
        self.record_store(StoredCall::of(token, user_id, identity_binding_proof))
    }

    fn warm_cache(
        &self,
        server: &MCPServer,
        user_id: &str,
        token: &StoredToken<'_>,
        identity_binding_proof: Option<&str>,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send {
        async move {
            let _server_id = &server.fields.server_id;
            push_record(
                &self.warms,
                StoredCall::of(token, user_id, identity_binding_proof),
            );
            match self.warm_error.as_ref() {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeEntropy {
    counter: Arc<Mutex<usize>>,
    entered: Calls,
}

impl FakeEntropy {
    pub(crate) fn issued(&self) -> Vec<String> {
        self.entered.entries()
    }
}

impl Random for FakeEntropy {
    fn url_safe_token(&self, bytes: usize) -> String {
        let mut counter = self.counter.lock().unwrap_or_else(PoisonError::into_inner);
        *counter = counter.wrapping_add(1);
        let token = format!("entropy-{}-{bytes}", *counter);
        drop(counter);
        self.entered.push(token.clone());
        token
    }
}

pub(crate) struct FakeRequestBase {
    pub(crate) base: String,
}

impl FakeRequestBase {
    pub(crate) fn new(base: &str) -> Self {
        Self {
            base: base.to_owned(),
        }
    }
}

impl RequestBase for FakeRequestBase {
    fn request_base_url(&self, _request: &RequestParts) -> String {
        self.base.clone()
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeCipher {
    pub(crate) sealed: Arc<Mutex<Vec<String>>>,
}

impl FakeCipher {
    pub(crate) fn sealed(&self) -> Vec<String> {
        self.sealed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn sealed_json(&self, index: usize) -> Json {
        let sealed = self.sealed();
        let plain = sealed.get(index).expect("this cipher call happened");
        serde_json::from_str(plain).expect("the sealed plaintext is JSON")
    }
}

impl SealCipher for FakeCipher {
    fn encrypt(&self, plain: &str) -> String {
        self.sealed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(plain.to_owned());
        format!("enc:{plain}")
    }

    fn decrypt(&self, value: &str, _field: &str) -> Option<String> {
        value.strip_prefix("enc:").map(str::to_owned)
    }
}

pub(crate) fn sealed_state_json(cipher: &FakeCipher) -> Json {
    cipher.sealed_json(0)
}
