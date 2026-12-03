pub mod bridge_arms;
pub mod derived_keys;
pub mod entry;
pub mod gateway_session;
mod tests;

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use self::derived_keys::DerivedKeys;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::{
    AdmittedUserError, AdmittedUserReload, TeamLimits, UserReads,
};
use betterlite_auth::bearer_credentials::get_bearer_token;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::credential_scrub::{
    EgressHeaders,
    scrub_gateway_admission_credentials as scrub_credentials, // ast-grep-ignore: no-long-names
};
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::request_headers::client_headers::{
    get_litellm_api_key, mcp_auth_header, oauth2_headers, server_auth_headers,
};
use betterlite_mcp::request_headers::raw_headers::{DuplicateAuthorization, RawHeaders};
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret as _, SecretString};

use crate::mcp::admission_fallback::challenge::{ChallengeContext, ChallengeResponse};
use crate::mcp::live_admission::envelope_match::{
    is_auth_admission_code, is_auth_admission_status,
};
use crate::mcp::live_admission::{
    AdmissionGates, AdmissionRejection, AdmissionRequest, AdmittedKeyStore, LiveAdmission,
};

const MASTER_KEY_MISSING: &str = "Server misconfigured: master_key is not set";
const SIGNING_INVALID: &str = "Server misconfigured: mcp_session_token_signing is invalid";
const NO_ROUTABLE_NAME: &str = "Server misconfigured: MCP server has no routable name";

// LiteLLM's user_api_key_auth(api_key=..., request=...), with the failures it raises next to it
pub trait KeyAuthenticator: Sync {
    fn authenticate(
        &self,
        api_key: &str,
        request: &AdmissionRequest,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AuthFailure>> + Send;
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AuthFailure {
    #[error("{status}: {detail}")]
    Http {
        status: u16,
        detail: JsonValue,
        headers: Vec<(String, String)>,
    },
    #[error("{message}")]
    Proxy {
        code: Option<String>,
        message: String,
    },
    #[error("{0}")]
    Unclassified(String),
}

pub struct RequestAdmissionSettings {
    pub master_key: Option<SecretString>,
    pub signing: SigningConfig,
    // general_settings.mcp_client_side_auth_header_name, B4654's fallback for x-mcp-auth
    pub client_side_auth_header_name: String,
}

pub struct RequestAdmission<A, K, G, U, T>
where
    A: KeyAuthenticator,
    K: AdmittedKeyStore,
    G: AdmissionGates,
    U: UserReads,
    T: TeamLimits,
{
    pub settings: RequestAdmissionSettings,
    pub authenticator: A,
    pub live: LiveAdmission<K, G>,
    pub users: AdmittedUserReload<U, T>,
    // shared across the requests this admission serves, so a master-key KDF runs once per generation
    pub derived_keys: Arc<DerivedKeys>,
}

pub struct McpRequest<'request> {
    pub headers: &'request [(&'request [u8], &'request [u8])],
    pub route: &'request str,
    pub client_ip: Option<&'request str>,
    pub challenge: ChallengeContext<'request>,
    pub admission: AdmissionRequest,
    pub registry: &'request SharedRegistry,
}

pub struct Admitted {
    pub auth: UserAPIKeyAuth,
    pub mcp_auth_header: Option<String>,
    pub mcp_servers: Option<Vec<String>>,
    pub mcp_server_auth_headers: PerServerHeaders,
    pub oauth2_headers: BTreeMap<String, String>,
    pub raw_headers: Vec<(String, String)>,
}

// Every field is named, and each credential-bearing value prints redacted instead of its text
impl fmt::Debug for Admitted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Admitted")
            .field("auth", &self.auth)
            .field(
                "mcp_auth_header",
                &self.mcp_auth_header.as_ref().map(|_value| "[REDACTED]"),
            )
            .field("mcp_servers", &self.mcp_servers)
            .field(
                "mcp_server_auth_headers",
                &self.mcp_server_auth_headers.keys().collect::<Vec<_>>(),
            )
            .field(
                "oauth2_headers",
                &self.oauth2_headers.keys().collect::<Vec<_>>(),
            )
            .field(
                "raw_headers",
                &self
                    .raw_headers
                    .iter()
                    .map(|(name, _value)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

pub type PerServerHeaders = BTreeMap<String, BTreeMap<String, String>>;

#[derive(Debug, thiserror::Error)]
pub enum RequestAdmissionError<K, G>
where
    K: Error + 'static,
    G: Error + 'static,
{
    #[error(transparent)]
    Headers(#[from] DuplicateAuthorization),
    #[error(transparent)]
    Auth(#[from] AuthFailure),
    #[error(transparent)]
    Live(#[from] AdmissionRejection<K, G>),
    #[error(transparent)]
    Reload(#[from] AdmittedUserError),
    #[error("{detail}")]
    Http { status: u16, detail: JsonValue },
    #[error("the MCP admission error became a gateway sign-in challenge")]
    Challenge(ChallengeResponse),
    #[error("the anonymous MCP principal could not be built")]
    Anonymous(#[source] AuthError),
}

// What the arms after the well-known route branch on, parsed once like process_mcp_request parses it
pub struct ArmContext<'request> {
    pub admission: AdmissionRequest,
    pub challenge: ChallengeContext<'request>,
    pub route: &'request str,
    pub client_ip: Option<&'request str>,
    pub registry: &'request SharedRegistry,
    pub mcp_servers: Option<Vec<String>>,
    pub litellm_api_key: SecretString,
    pub explicit_key: bool,
    pub mcp_auth_header: Option<String>,
    pub server_headers: PerServerHeaders,
    pub oauth2_headers: BTreeMap<String, String>,
    pub raw_headers: Vec<(String, String)>,
}

// The one resolved bridge server an arm may open, owned so no registry read is held across awaits
pub struct BridgeSelection {
    pub requested_name: String,
    pub server: MCPServer,
}

// The explicit key's admission, waiting to be matched against the envelope it travels with
pub struct ExplicitCredential {
    pub auth: UserAPIKeyAuth,
    pub token: String,
}

// The bridge and session arms both answer a missing master_key before any crypto
fn required_master_key<K, G>(
    settings: &RequestAdmissionSettings,
) -> Result<&SecretString, RequestAdmissionError<K, G>>
where
    K: Error + 'static,
    G: Error + 'static,
{
    settings
        .master_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty())
        .ok_or_else(|| RequestAdmissionError::Http {
            status: 500,
            detail: JsonValue::String(MASTER_KEY_MISSING.to_owned()),
        })
}

// _get_bearer_token_or_received_api_key: an unrecognized scheme keeps the received text
fn presented_token(api_key: &str) -> String {
    get_bearer_token(api_key).map_or_else(
        || api_key.to_owned(),
        |token| token.expose_secret().to_owned(),
    )
}

// _is_litellm_auth_admission_error, the test the fallback arms answer with a challenge
fn auth_failure_is_401(failure: &AuthFailure) -> bool {
    match failure {
        AuthFailure::Http { status, .. } => is_auth_admission_status(*status),
        AuthFailure::Proxy { code, .. } => is_auth_admission_code(code.as_deref()),
        AuthFailure::Unclassified(_) => false,
    }
}

fn parse_headers(raw: &RawHeaders, header_name: &str) -> ParsedHeaders {
    let key = get_litellm_api_key(raw);
    ParsedHeaders {
        litellm_api_key: key
            .value
            .unwrap_or_else(|| SecretString::from(String::new())),
        explicit_key: key.explicit_header_present,
        mcp_auth_header: mcp_auth_header(raw, header_name)
            .map(|value| value.expose_secret().to_owned()),
        server_headers: expose_server_headers(server_auth_headers(raw)),
        oauth2_headers: expose_headers(oauth2_headers(raw)),
        raw_headers: raw
            .items()
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
    }
}

fn expose_headers(headers: BTreeMap<String, SecretString>) -> BTreeMap<String, String> {
    headers
        .into_iter()
        .map(|(name, value)| (name, value.expose_secret().to_owned()))
        .collect()
}

fn expose_server_headers(
    headers: BTreeMap<String, BTreeMap<String, SecretString>>,
) -> PerServerHeaders {
    headers
        .into_iter()
        .map(|(alias, values)| (alias, expose_headers(values)))
        .collect()
}

struct ParsedHeaders {
    litellm_api_key: SecretString,
    explicit_key: bool,
    mcp_auth_header: Option<String>,
    server_headers: PerServerHeaders,
    oauth2_headers: BTreeMap<String, String>,
    raw_headers: Vec<(String, String)>,
}

// _scrub_gateway_admission_credentials on every arm's egress context
fn scrub(ctx: ArmContext<'_>, auth: UserAPIKeyAuth, server_headers: PerServerHeaders) -> Admitted {
    let admitted = key_identity(&auth).mcp_admitted_user_subject;
    let egress = scrub_credentials(
        admitted,
        EgressHeaders {
            oauth2_headers: ctx.oauth2_headers,
            raw_headers: ctx.raw_headers,
            mcp_auth_header: ctx.mcp_auth_header,
            mcp_server_auth_headers: server_headers,
        },
    );
    Admitted {
        auth,
        mcp_auth_header: egress.mcp_auth_header,
        mcp_servers: ctx.mcp_servers,
        mcp_server_auth_headers: egress.mcp_server_auth_headers,
        oauth2_headers: egress.oauth2_headers,
        raw_headers: egress.raw_headers,
    }
}
