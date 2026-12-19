use std::collections::{BTreeSet, HashMap};
use std::future::{Future, ready};
use std::io;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_env_values::StdioPolicy;
use betterlite_db::mcp_user_credentials::types::CredentialError;
use betterlite_mcp::client::tools::result::{
    CallToolResult, ContentBlock, TextContent, ToolCallResult,
};
use betterlite_mcp::credential_contracts::byok_cache::{ByokCredentialCache, SystemClock};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_mcp::wire_compat::tool_outcome::{TextResult, ToolOutcome};
use betterlite_prompts::arguments::json::Object;
use betterlite_server_mcp::mcp::catalog_guard::headers::HeaderSanitizeContext;
use betterlite_server_mcp::mcp::ops_auth::byok::{ByokChecks, CredentialRead};
use betterlite_server_mcp::mcp::ops_execution::execute::Operations;
use betterlite_server_mcp::mcp::ops_execution::guardrails::AllowAll;
use betterlite_server_mcp::mcp::ops_execution::local::{LocalCall, LocalToolError, LocalTools};
use betterlite_server_mcp::mcp::ops_execution::logging::ToolCallLog;
use betterlite_server_mcp::mcp::ops_execution::managed::{ManagedCall, ManagedError, ManagedTools};
use betterlite_server_mcp::mcp::ops_execution::route::RegistryRouting;
use betterlite_server_mcp::mcp::ops_execution::warm_up::NoWarmUp;
use betterlite_server_mcp::mcp::tool_precheck::checks::KeyTeamToolAccess;
use secrecy::SecretString;

use super::{Input, LocalReply, UpstreamAuthReply};

const NO_NAMES: &[String] = &[];

// The real registry and routing around stand-ins for the manager and the credential store
pub(super) struct Harness {
    policy: PrefixPolicy,
    stdio: StdioPolicy,
    registry: ServerRegistry,
    owners: ToolOwners,
    cache: ByokCredentialCache,
    access: NoAccess,
    header_context: HeaderSanitizeContext<'static>,
}

impl Harness {
    pub(super) fn new(input: &Input) -> Self {
        Self {
            policy: PrefixPolicy::default(),
            stdio: StdioPolicy {
                enabled: false,
                allowed_commands: BTreeSet::new(),
            },
            registry: ServerRegistry::new(
                RegistrySettings {
                    public_mcp_servers: Vec::new(),
                    public_hub_strict: false,
                    internal_ip_ranges: None,
                },
                input.servers.clone(),
                Vec::new(),
            ),
            owners: ToolOwners {
                mapping: input.owners.clone(),
            },
            cache: ByokCredentialCache {
                max_size: 16,
                ttl: Duration::from_secs(60),
                clock: Box::new(SystemClock),
                entries: Mutex::new(HashMap::new()),
            },
            access: NoAccess,
            header_context: HeaderSanitizeContext {
                upstream_credential_names: NO_NAMES,
                identity_header_names: NO_NAMES,
                custom_key_header_name: None,
                client_side_auth_header_name: "",
            },
        }
    }

    pub(super) fn operations<'harness>(
        &'harness self,
        input: &Input,
    ) -> Operations<
        'harness,
        RegistryRouting<'harness>,
        FakeManaged,
        FakeLocal,
        AllowAll,
        NoLog,
        NoWarmUp,
        NoCredential,
        io::Error,
    > {
        Operations {
            routing: RegistryRouting {
                registry: &self.registry,
                owners: &self.owners,
                prefixes: &self.policy,
                stdio: &self.stdio,
            },
            managed: FakeManaged {
                behavior: managed_behavior(input),
            },
            local: FakeLocal {
                exposed: input.local.as_ref().map(|_reply| input.name.clone()),
                behavior: local_behavior(input),
            },
            post: AllowAll,
            log: NoLog,
            warm_up: NoWarmUp,
            byok: ByokChecks::<NoCredential> {
                database: None,
                cache: &self.cache,
                proxy_base_url: "",
                root_path: "",
            },
            access: &self.access,
            hooks: None,
            request_logger: None,
            header_context: &self.header_context,
        }
    }
}

pub(super) struct NoCredential;

impl CredentialRead for NoCredential {
    fn credential(
        &self,
        _user: &str,
        _server: &str,
    ) -> impl Future<Output = Result<Option<SecretString>, CredentialError>> + Send {
        ready(Ok(None))
    }
}

pub(super) struct NoAccess;

#[async_trait]
impl KeyTeamToolAccess for NoAccess {
    type Error = io::Error;

    async fn is_tool_allowed_for_server(
        &self,
        _tool_name: &str,
        _server_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

pub(super) struct NoLog;

impl ToolCallLog for NoLog {}

enum ManagedBehavior {
    Text,
    UpstreamAuth(UpstreamAuthError),
}

pub(super) struct FakeManaged {
    behavior: ManagedBehavior,
}

#[async_trait]
impl ManagedTools for FakeManaged {
    async fn call(&self, request: ManagedCall<'_>) -> Result<ToolCallResult, ManagedError> {
        match &self.behavior {
            ManagedBehavior::UpstreamAuth(error) => Err(ManagedError::UpstreamAuth(error.clone())),
            ManagedBehavior::Text => Ok(managed_reply(&request)),
        }
    }
}

enum LocalBehavior {
    Missing,
    Text,
    UpstreamAuth(UpstreamAuthError),
}

pub(super) struct FakeLocal {
    exposed: Option<String>,
    behavior: LocalBehavior,
}

#[async_trait]
impl LocalTools for FakeLocal {
    fn exposes(&self, name: &str) -> bool {
        self.exposed.as_deref() == Some(name)
    }

    async fn call(&self, request: LocalCall<'_>) -> Result<ToolOutcome, LocalToolError> {
        match &self.behavior {
            LocalBehavior::Missing => Err(LocalToolError::NotFound(request.name.to_owned())),
            LocalBehavior::Text => Ok(ToolOutcome::Text(TextResult {
                text: "managed".to_owned(),
            })),
            LocalBehavior::UpstreamAuth(error) => Err(LocalToolError::UpstreamAuth(error.clone())),
        }
    }
}

fn managed_reply(request: &ManagedCall<'_>) -> ToolCallResult {
    let text = format!(
        "managed/{}/{}/{}",
        request.server_name,
        request.name,
        request.arguments.len(),
    );
    ToolCallResult::Complete(CallToolResult {
        content: vec![ContentBlock::Text(TextContent {
            text,
            extra: Object::new(),
        })],
        is_error: false,
        structured_content: None,
        meta: None,
    })
}

fn managed_behavior(input: &Input) -> ManagedBehavior {
    input.upstream_auth.as_ref().map_or_else(
        || ManagedBehavior::Text,
        |auth| ManagedBehavior::UpstreamAuth(upstream_error(auth)),
    )
}

fn local_behavior(input: &Input) -> LocalBehavior {
    match &input.local {
        None => LocalBehavior::Missing,
        Some(LocalReply::Text) => LocalBehavior::Text,
        Some(LocalReply::UpstreamAuth) => input.upstream_auth.as_ref().map_or_else(
            || LocalBehavior::Missing,
            |auth| LocalBehavior::UpstreamAuth(upstream_error(auth)),
        ),
    }
}

fn upstream_error(reply: &UpstreamAuthReply) -> UpstreamAuthError {
    UpstreamAuthError {
        status_code: reply.status,
        www_authenticate: reply.www_authenticate.clone(),
        server_name: reply.server_name.clone(),
    }
}
