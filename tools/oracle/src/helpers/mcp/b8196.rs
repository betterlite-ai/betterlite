use betterlite_db::mcp_user_credentials::types::CredentialError;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::credential_contracts::byok_cache::{ByokCredentialCache, SystemClock};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::mcp::ops_auth::byok::{ByokChecks, ByokError, CredentialRead};
use betterlite_server::mcp::ops_auth::initialize::{
    InitializeAccess, check_access, merge_instructions,
};
use betterlite_server::mcp::ops_auth::{HeaderInput, ServerAuth, prepare_headers};
use betterlite_server::mcp::upstream_auth::Headers;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;
use tokio::runtime::Builder;

pub(crate) struct Op;
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Headers,
    Byok,
    Initialize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    operation: Operation,
    server: MCPServer,
    servers: Vec<MCPServer>,
    per_server: Option<ServerAuthHeaders>,
    fallback: Option<SecretString>,
    oauth: Option<Headers>,
    raw: Option<Headers>,
    credential: Option<SecretString>,
    user: Option<String>,
}
struct Unavailable;
impl CredentialRead for Unavailable {
    async fn credential(
        &self,
        _user: &str,
        _server: &str,
    ) -> Result<Option<SecretString>, CredentialError> {
        Ok(None)
    }
}
impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        match input.operation {
            Operation::Headers => headers(input),
            Operation::Initialize => {
                let runtime = Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .or_value_error()?;
                let access = InitializeAccess {
                    allowed: &input.servers,
                    has_api_key: input.fallback.is_some(),
                    requested: None,
                };
                match runtime.block_on(check_access(&access, std::future::pending())) {
                    Ok(()) => Ok(
                        json!({"answer": {"instructions": merge_instructions(&input.servers, &BTreeMap::new())}}),
                    ),
                    Err(error) => Ok(json!({"answer": {"status": error.status().as_u16()}})),
                }
            }
            Operation::Byok => {
                let runtime = Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .or_value_error()?;
                runtime.block_on(byok(input))
            }
        }
    }
}
fn headers(input: &Input) -> HelperResult {
    let raw: Vec<_> = input
        .raw
        .as_ref()
        .map(|values| {
            values
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default();
    let request = HeaderInput {
        per_server: input.per_server.as_ref(),
        fallback: input.fallback.as_ref(),
        oauth: input.oauth.as_ref(),
        raw: &raw,
        auth: None,
        scope: None,
    };
    let result =
        prepare_headers(&input.server, &request, &mut McpContext::default()).or_value_error()?;
    let auth = match result.auth {
        None => json!(null),
        Some(ServerAuth::Token(token)) => json!(token.expose_secret()),
        Some(ServerAuth::Headers(values)) => json!(exposed(&values)),
    };
    Ok(json!({"answer": {"auth": auth, "extra": result.extra.as_ref().map(exposed)}}))
}
fn exposed(headers: &Headers) -> BTreeMap<&str, &str> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.expose_secret()))
        .collect()
}
async fn byok(input: &Input) -> HelperResult {
    let cache = ByokCredentialCache {
        max_size: 16,
        ttl: Duration::from_secs(60),
        clock: Box::new(SystemClock),
        entries: Mutex::new(HashMap::new()),
    };
    if let Some(user) = &input.user {
        cache.cache_byok_credential(
            user,
            &input.server.fields.server_id,
            input.credential.clone(),
        );
    }
    let checks = ByokChecks::<Unavailable> {
        database: None,
        cache: &cache,
        proxy_base_url: "",
        root_path: "",
    };
    let status = match checks.check(&input.server, input.user.as_deref()).await {
        // The oracle deliberately denies probe at the next tool permission check after BYOK passes.
        Ok(()) => 403,
        Err(ByokError::Challenge { status, .. }) => status,
        Err(ByokError::Store(error)) => return Err(error).or_value_error(),
    };
    Ok(json!({"answer": {"status": status}}))
}
