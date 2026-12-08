pub mod handler;
pub mod init_options;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::wire_compat::capabilities::policy::{
    GatewayVersionPolicy, UnsupportedVersion, VersionRejection,
};
use betterlite_mcp::wire_compat::capabilities::versions::HANDSHAKE_VERSIONS;
use rmcp::model::{ErrorCode, ErrorData};
use serde::Serialize;
use serde::de::DeserializeOwned;

use self::init_options::InitOverrides;
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::{GatewayOperation, ProgressSink};
use crate::mcp::ops_gateway::results::GatewayResult;
use crate::mcp::session_auth::SessionAuth;

// The operation execution seam: production passes B8199's GatewayOperations, tests a recorder
#[async_trait]
pub trait OperationsPort: Send + Sync + 'static {
    async fn execute(
        &self,
        operation: GatewayOperation,
        context: &OperationContext,
        host_progress: Option<Arc<dyn ProgressSink>>,
    ) -> Result<GatewayResult, GatewayError>;
}

// LiteLLM's low level Server: one handler per session, answering initialize and the eight methods
pub struct GatewayServer<Operations> {
    operations: Operations,
    auth: SessionAuth,
    overrides: InitOverrides,
    context: McpContext,
    policy: GatewayVersionPolicy,
}

impl<Operations> GatewayServer<Operations> {
    #[must_use]
    pub fn new(
        operations: Operations,
        auth: SessionAuth,
        overrides: InitOverrides,
        context: McpContext,
    ) -> Self {
        Self {
            operations,
            auth,
            overrides,
            context,
            policy: GatewayVersionPolicy {
                versions: HANDSHAKE_VERSIONS.to_vec(),
            },
        }
    }

    // B8190 brings the deployment's mcp_advertised_versions; the default is every handshake revision
    #[must_use]
    pub fn with_version_policy(mut self, policy: GatewayVersionPolicy) -> Self {
        self.policy = policy;
        self
    }
}

// the SDK answers this one message for a handler result that fails its validation
const INVALID_RESULT_MESSAGE: &str = "Handler returned an invalid result";

fn convert<Encoded, Decoded>(value: &Encoded) -> Result<Decoded, ErrorData>
where
    Encoded: Serialize + ?Sized,
    Decoded: DeserializeOwned,
{
    let encoded = match serde_json::to_value(value) {
        Ok(encoded) => encoded,
        Err(error) => return Err(invalid_result(&error)),
    };
    serde_json::from_value(encoded).map_err(|error| invalid_result(&error))
}

// the SDK logs the validation error and answers the fixed message
fn invalid_result(error: &serde_json::Error) -> ErrorData {
    tracing::error!("handler returned an invalid result: {error}");
    ErrorData::internal_error(INVALID_RESULT_MESSAGE, None)
}

// handler_exception_to_error_data's two rungs: the policy's own rejection, and a params validation failure
fn version_error(rejection: VersionRejection) -> ErrorData {
    match rejection {
        VersionRejection::Unsupported(unsupported) => unsupported_error(&unsupported),
        VersionRejection::InvalidParams(_detail) => invalid_request_params(),
    }
}

fn unsupported_error(unsupported: &UnsupportedVersion) -> ErrorData {
    ErrorData::new(
        ErrorCode(unsupported.code),
        "Unsupported MCP protocol version",
        serde_json::to_value(SupportedVersions {
            supported: unsupported.supported.as_slice(),
        })
        .ok(),
    )
}

fn invalid_request_params() -> ErrorData {
    ErrorData::new(
        ErrorCode::INVALID_PARAMS,
        "Invalid request parameters",
        serde_json::to_value("").ok(),
    )
}

// ErrorData's -32022 data is {"supported": [...]}; the typed shape keeps serde_json's Value and Map out
#[derive(Serialize)]
struct SupportedVersions<'versions> {
    supported: &'versions [String],
}
