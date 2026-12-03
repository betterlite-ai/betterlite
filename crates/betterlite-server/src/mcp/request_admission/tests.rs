#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::{AdmittedUserReload, ReadFault, TeamLimits, UserReads};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_mcp::bridge_credentials::envelope_keys_from_master_key;
use betterlite_mcp::envelope::models::SubjectType;
use betterlite_mcp::envelope::{EnvelopeIdentity, UpstreamTokenGrant, mint_envelope};
use betterlite_mcp::oauth_resource::base_url::RequestOrigin;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::session_credentials::resolve_session_signing_keys;
use betterlite_mcp::session_tokens::mint_session_token;
use betterlite_mcp::types::{SessionPrincipal, SessionSigningKeys, SessionTokenKind};
use betterlite_secrets::secret_codec::OsNonces;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use http::{HeaderMap, Method};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::RwLock;

use super::derived_keys::DerivedKeys;
use super::gateway_session::GateStatus;
use super::{
    Admitted, ArmContext, AuthFailure, BridgeSelection, KeyAuthenticator, McpRequest,
    PerServerHeaders, RequestAdmission, RequestAdmissionError, RequestAdmissionSettings,
};
use crate::mcp::admission_fallback::challenge::{ChallengeContext, ChallengeResponse};
use crate::mcp::live_admission::{
    AdmissionGates, AdmissionRequest, AdmittedKeyStore, GateFailure, KeyReadFailure, LiveAdmission,
    LiveAdmissionSettings,
};

pub(crate) const MASTER_KEY: &str = "test-master-key-long-enough";

pub(crate) type Calls = Arc<Mutex<Vec<String>>>;
pub(crate) type TestAdmission = RequestAdmission<AuthScript, Store, Gates, UserStore, NoLimits>;
pub(crate) type Problem = RequestAdmissionError<io::Error, io::Error>;

pub(crate) fn fixed_now() -> DateTime<Utc> {
    "2026-01-01T00:00:00Z".parse().unwrap()
}

fn new_calls() -> Calls {
    Arc::new(Mutex::new(Vec::new()))
}

fn push(calls: &Calls, entry: String) {
    calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(entry);
}

pub(crate) fn recorded(calls: &Calls) -> Vec<String> {
    calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

#[derive(Clone)]
pub(crate) struct AuthScript {
    pub result: Result<UserAPIKeyAuth, AuthFailure>,
    pub calls: Calls,
}

impl KeyAuthenticator for AuthScript {
    fn authenticate(
        &self,
        api_key: &str,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AuthFailure>> + Send {
        push(&self.calls, format!("auth:{api_key}"));
        ready(self.result.clone())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyScript {
    Admitted,
    Refused,
    Other,
}

#[derive(Clone)]
pub(crate) struct Store {
    pub key: UserAPIKeyAuth,
    pub script: KeyScript,
    pub calls: Calls,
}

impl AdmittedKeyStore for Store {
    type KeyFault = io::Error;
    type UserFault = io::Error;

    fn now(&self) -> DateTime<Utc> {
        fixed_now()
    }

    fn has_database(&self) -> bool {
        true
    }

    fn key_by_hash(
        &self,
        key_hash: &str,
        check_db_only: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, KeyReadFailure<io::Error>>> + Send {
        push(&self.calls, format!("key:{key_hash}:{check_db_only}"));
        ready(match self.script {
            KeyScript::Admitted => Ok(self.key.clone()),
            KeyScript::Refused => Err(KeyReadFailure::Refused),
            KeyScript::Other => Err(KeyReadFailure::Other(io::Error::other("boom"))),
        })
    }

    fn user_by_id(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Option<LiteLLMUserTable>, io::Error>> + Send {
        push(&self.calls, format!("store-user:{user_id}"));
        ready(Ok(None))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateScript {
    Allow,
    Unclassified,
    Budget,
    Outage,
    Rejected,
}

#[derive(Clone)]
pub(crate) struct Gates {
    pub pre_db: GateScript,
    pub route: GateScript,
    pub common: GateScript,
    pub calls: Calls,
}

fn gate_result(script: GateScript) -> Result<(), GateFailure<io::Error>> {
    match script {
        GateScript::Allow => Ok(()),
        GateScript::Unclassified => Err(GateFailure::Unclassified),
        GateScript::Budget => Err(GateFailure::BudgetExceeded {
            status: 429,
            message: String::from("over budget"),
        }),
        GateScript::Outage => Err(GateFailure::DatabaseUnavailable {
            message: String::from("database down"),
        }),
        GateScript::Rejected => Err(GateFailure::Rejected(io::Error::other("blocked"))),
    }
}

// The fake gates reject with a plain error, which never carries an HTTP status of its own
impl GateStatus for io::Error {
    fn is_auth_admission_failure(&self) -> bool {
        false
    }
}

impl AdmissionGates for Gates {
    type Rejection = io::Error;

    fn pre_db_read_checks(
        &self,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<io::Error>>> + Send {
        push(&self.calls, String::from("pre_db"));
        ready(gate_result(self.pre_db))
    }

    fn route_allowed(
        &self,
        _key: &UserAPIKeyAuth,
        _request: &AdmissionRequest,
    ) -> Result<(), GateFailure<io::Error>> {
        push(&self.calls, String::from("route"));
        gate_result(self.route)
    }

    fn common_checks(
        &self,
        _key: &UserAPIKeyAuth,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<io::Error>>> + Send {
        push(&self.calls, String::from("common"));
        ready(gate_result(self.common))
    }
}

#[derive(Clone)]
pub(crate) struct UserStore {
    pub row: Option<LiteLLMUserTable>,
    pub fault: Option<ReadFault>,
    pub calls: Calls,
}

impl UserReads for UserStore {
    fn has_database(&self) -> bool {
        true
    }

    fn user_by_id(
        &self,
        user_id: &str,
        fresh: bool,
    ) -> impl Future<Output = Result<Option<LiteLLMUserTable>, ReadFault>> + Send {
        push(&self.calls, format!("user:{user_id}:{fresh}"));
        ready(
            self.fault
                .as_ref()
                .map_or_else(|| Ok(self.row.clone()), |fault| Err(fault.clone())),
        )
    }

    fn object_permission(
        &self,
        _object_permission_id: &str,
        _fresh: bool,
    ) -> impl Future<Output = Result<Option<LiteLLMObjectPermissionTable>, ReadFault>> + Send {
        ready(Ok(None))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct NoLimits;

impl TeamLimits for NoLimits {
    fn team_rpm_limits(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Option<BTreeMap<String, BTreeMap<String, i64>>>> + Send {
        ready(None)
    }
}

pub(crate) struct Harness {
    pub master_key: Option<SecretString>,
    pub signing: SigningConfig,
    pub header_name: String,
    pub auth: AuthScript,
    pub store: Store,
    pub gates: Gates,
    pub users: UserStore,
    pub calls: Calls,
    pub registry: SharedRegistry,
    pub derived_keys: Arc<DerivedKeys>,
}

pub(crate) fn harness(servers: &[&str]) -> Harness {
    let calls = new_calls();
    Harness {
        master_key: Some(SecretString::from(MASTER_KEY.to_owned())),
        signing: SigningConfig::Absent,
        header_name: String::from("x-mcp-auth"),
        auth: AuthScript {
            result: Ok(key_auth(r#"{"user_id":"test-user"}"#)),
            calls: Arc::clone(&calls),
        },
        store: Store {
            key: key_auth(r#"{"user_id":"test-user"}"#),
            script: KeyScript::Admitted,
            calls: Arc::clone(&calls),
        },
        gates: Gates {
            pre_db: GateScript::Allow,
            route: GateScript::Allow,
            common: GateScript::Allow,
            calls: Arc::clone(&calls),
        },
        users: UserStore {
            row: Some(user_row("test-user")),
            fault: None,
            calls: Arc::clone(&calls),
        },
        calls,
        registry: registry(servers),
        derived_keys: Arc::new(DerivedKeys::default()),
    }
}

impl Harness {
    pub(crate) fn admission(&self) -> TestAdmission {
        self.admission_with(self.gates.clone())
    }

    pub(crate) fn admission_with<G>(
        &self,
        gates: G,
    ) -> RequestAdmission<AuthScript, Store, G, UserStore, NoLimits>
    where
        G: AdmissionGates,
    {
        RequestAdmission {
            settings: RequestAdmissionSettings {
                master_key: self.master_key.clone(),
                signing: self.signing.clone(),
                client_side_auth_header_name: self.header_name.clone(),
            },
            authenticator: self.auth.clone(),
            live: LiveAdmission {
                store: self.store.clone(),
                gates,
                settings: LiveAdmissionSettings::default(),
            },
            users: AdmittedUserReload {
                users: self.users.clone(),
                team_limits: NoLimits,
            },
            derived_keys: Arc::clone(&self.derived_keys),
        }
    }
}

pub(crate) async fn admit(
    harness: &Harness,
    headers: &[(&str, &str)],
    route: &str,
) -> Result<Admitted, Problem> {
    // The admission future is larger than clippy's large-futures ceiling, so it is boxed here
    Box::pin(async move {
        let owned: Vec<(Vec<u8>, Vec<u8>)> = headers
            .iter()
            .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
            .collect();
        let pairs: Vec<(&[u8], &[u8])> = owned
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_slice()))
            .collect();
        harness
            .admission()
            .admit_mcp_request(McpRequest {
                headers: &pairs,
                route,
                client_ip: None,
                challenge: challenge_context(route),
                admission: admission_request(route),
                registry: &harness.registry,
            })
            .await
    })
    .await
}

pub(crate) fn server(source: &str) -> MCPServer {
    serde_json::from_str(source).unwrap()
}

pub(crate) fn registry(records: &[&str]) -> SharedRegistry {
    let servers: Vec<MCPServer> = records.iter().copied().map(server).collect();
    Arc::new(RwLock::new(ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        servers,
        Vec::new(),
    )))
}

pub(crate) fn key_auth(fields: &str) -> UserAPIKeyAuth {
    let parsed: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(parsed)).unwrap()
}

pub(crate) fn user_row(user_id: &str) -> LiteLLMUserTable {
    serde_json::from_str(&format!(r#"{{"user_id":"{user_id}"}}"#)).unwrap()
}

pub(crate) fn challenge_of(error: Problem) -> ChallengeResponse {
    match error {
        RequestAdmissionError::Challenge(challenge) => challenge,
        other @ (RequestAdmissionError::Headers(_)
        | RequestAdmissionError::Auth(_)
        | RequestAdmissionError::Live(_)
        | RequestAdmissionError::Reload(_)
        | RequestAdmissionError::Http { .. }
        | RequestAdmissionError::Anonymous(_)) => panic!("expected a challenge, got {other:?}"),
    }
}

pub(crate) fn www_authenticate(challenge: &ChallengeResponse) -> String {
    for (name, value) in &challenge.headers {
        if name.eq_ignore_ascii_case("www-authenticate") {
            return value.clone();
        }
    }
    panic!("the challenge carries a WWW-Authenticate header");
}

pub(crate) fn is_anonymous(auth: &UserAPIKeyAuth) -> bool {
    let identity = key_identity(auth);
    identity.user_id.is_none() && identity.token_hash.is_none()
}

pub(crate) fn http_failure(status: u16) -> AuthFailure {
    AuthFailure::Http {
        status,
        detail: JsonValue::String(String::from("Invalid or expired credential")),
        headers: Vec::new(),
    }
}

pub(crate) fn proxy_failure(code: &str) -> AuthFailure {
    AuthFailure::Proxy {
        code: Some(code.to_owned()),
        message: String::from("proxy rejected the credential"),
    }
}

pub(crate) fn challenge_context(path: &str) -> ChallengeContext<'_> {
    ChallengeContext {
        proxy_base_url: None,
        origin: RequestOrigin {
            base_url: "http://testserver/",
            x_forwarded_proto: None,
            x_forwarded_host: None,
            x_forwarded_port: None,
            from_trusted_proxy: false,
        },
        server_root_path: "/",
        original_path: None,
        path,
        app_root_path: None,
        root_path: None,
    }
}

pub(crate) fn admission_request(route: &str) -> AdmissionRequest {
    AdmissionRequest {
        route: route.to_owned(),
        method: Method::POST,
        headers: HeaderMap::new(),
        client_ip: None,
        body: Bytes::new(),
    }
}

pub(crate) fn bridge_selection(source: &str, requested_name: &str) -> BridgeSelection {
    BridgeSelection {
        requested_name: requested_name.to_owned(),
        server: server(source),
    }
}

pub(crate) struct ArmFixture {
    pub oauth2_headers: BTreeMap<String, String>,
    pub server_headers: PerServerHeaders,
    pub mcp_auth_header: Option<String>,
    pub litellm_api_key: String,
    pub explicit_key: bool,
}

impl ArmFixture {
    pub(crate) fn empty() -> Self {
        Self {
            oauth2_headers: BTreeMap::new(),
            server_headers: BTreeMap::new(),
            mcp_auth_header: None,
            litellm_api_key: String::new(),
            explicit_key: false,
        }
    }

    pub(crate) fn context<'request>(
        &self,
        registry: &'request SharedRegistry,
        route: &'request str,
    ) -> ArmContext<'request> {
        ArmContext {
            admission: admission_request(route),
            challenge: challenge_context(route),
            route,
            client_ip: None,
            registry,
            mcp_servers: None,
            litellm_api_key: SecretString::from(self.litellm_api_key.clone()),
            explicit_key: self.explicit_key,
            mcp_auth_header: self.mcp_auth_header.clone(),
            server_headers: self.server_headers.clone(),
            oauth2_headers: self.oauth2_headers.clone(),
            raw_headers: Vec::new(),
        }
    }
}

pub(crate) fn envelope_for(subject_type: SubjectType, subject: &str) -> String {
    let identity = EnvelopeIdentity {
        server_id: String::from("srv-bridge"),
        subject_type,
        subject: subject.to_owned(),
    };
    let grant = UpstreamTokenGrant {
        access_token: SecretString::from(String::from("upstream-token")),
        token_type: String::from("Bearer"),
        refresh_token: None,
        scope: None,
        expires_in: Some(3600),
    };
    let keys = envelope_keys_from_master_key(&SecretString::from(MASTER_KEY.to_owned())).unwrap();
    mint_envelope(identity, grant, &keys, fixed_now(), &OsNonces)
        .unwrap()
        .token
        .expose_secret()
        .to_owned()
}

pub(crate) fn session_bearer() -> String {
    let principal = SessionPrincipal {
        user_id: String::from("test-user"),
        client_id: String::from("client-1"),
        resource_server_id: Some(String::from("srv-bridge")),
        audience: None,
        team_id: None,
    };
    let keys: SessionSigningKeys = resolve_session_signing_keys(
        &SecretString::from(MASTER_KEY.to_owned()),
        &SigningConfig::Absent,
    )
    .unwrap();
    let minted = mint_session_token(
        &principal,
        SessionTokenKind::Session,
        &keys,
        fixed_now(),
        || Ok([7_u8; 16]),
    )
    .unwrap();
    format!("Bearer {}", minted.token.expose_secret())
}
