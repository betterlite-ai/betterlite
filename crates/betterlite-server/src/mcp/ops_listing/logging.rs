use super::Request;
use super::error::OperationsError;
use crate::mcp::catalog_guard::headers::{HeaderSanitizeContext, logging_safe_mcp_headers};
use crate::mcp::catalog_guard::types::MCPTool;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData as MetadataRequest;
use betterlite_core::api::request_metadata_safety::identity::get_chain_id_from_headers;
use betterlite_core::api::request_metadata_safety::metadata::MetadataField;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::request_principal_metadata::error::RequestPrincipalMetadataError;
use betterlite_core::api::request_principal_metadata::principal::add_principal_metadata;
use betterlite_mcp::faults::list_outcomes::{
    AggregateToolListing, OutcomeWireValue, ServerOutcome, outcome_wire_value,
};
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::future::Future;
use uuid::Uuid;

pub trait ListingLog: Sync {
    type State: Send;
    fn begin(&self, request: &Request<'_>) -> impl Future<Output = Self::State> + Send;
    fn finish<Policy>(
        &self,
        state: Self::State,
        request: &Request<'_>,
        result: &Result<AggregateToolListing<MCPTool>, OperationsError<Policy>>,
        allowed_server_count: usize,
    ) -> impl Future<Output = ()> + Send
    where
        Policy: StdError + Send + Sync + 'static;
}

pub struct Disabled;
impl ListingLog for Disabled {
    type State = ();
    async fn begin(&self, _request: &Request<'_>) {}
    async fn finish<Policy>(
        &self,
        _state: (),
        _request: &Request<'_>,
        _result: &Result<AggregateToolListing<MCPTool>, OperationsError<Policy>>,
        _allowed_server_count: usize,
    ) where
        Policy: StdError + Send + Sync + 'static,
    {
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DataError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Principal(#[from] RequestPrincipalMetadataError),
}

pub struct Input<'call> {
    pub role: &'static str,
    pub operation: &'static str,
    pub requested_servers: Option<&'call [String]>,
}

pub struct RequestData<'call> {
    pub call_id: Uuid,
    pub started_at: DateTime<Utc>,
    pub input: Input<'call>,
    pub principal_metadata: MetadataRequest,
    pub user: Option<String>,
    pub model: &'static str,
    pub call_type: &'static str,
    pub operation: &'static str,
    pub source: Option<&'call str>,
    pub trace_id: Option<String>,
    pub requested_servers: Option<&'call [String]>,
    pub tags: Option<&'call [String]>,
    pub headers: BTreeMap<String, String>,
    pub auth: Option<&'call UserAPIKeyAuth>,
}

pub struct Counts<'result> {
    pub allowed_server_count: usize,
    pub tool_count_total: usize,
    pub ended_at: DateTime<Utc>,
    pub tools: &'result [MCPTool],
    pub per_server_tool_counts: BTreeMap<&'result str, usize>,
    pub per_server_list_outcomes: BTreeMap<&'result str, OutcomeWireValue>,
}

pub trait Sink: Sync {
    type State: Send;
    type Error: StdError;
    fn start(
        &self,
        data: RequestData<'_>,
    ) -> impl Future<Output = Result<Self::State, Self::Error>> + Send;
    fn success(
        &self,
        state: Self::State,
        counts: Counts<'_>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn failure<Policy>(
        &self,
        data: RequestData<'_>,
        error: &OperationsError<Policy>,
        route: &'static str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send
    where
        Policy: StdError + Send + Sync + 'static;
}

pub struct LogState<State> {
    call_id: Uuid,
    started_at: DateTime<Utc>,
    active: Option<State>,
}

pub struct SpendLog<'call, Receiver> {
    pub sink: Receiver,
    pub source: Option<&'call str>,
    pub trace_id: Option<&'call str>,
    pub tags: Option<&'call [String]>,
    pub header_policy: HeaderSanitizeContext<'call>,
}

impl<Receiver: Sink> SpendLog<'_, Receiver> {
    fn data<'call>(
        &'call self,
        request: &'call Request<'call>,
        state: &LogState<Receiver::State>,
    ) -> Result<RequestData<'call>, DataError> {
        let raw: IndexMap<String, String> = request
            .headers
            .raw
            .iter()
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
            .collect();
        let trace_id = self
            .trace_id
            .map(str::to_owned)
            .or_else(|| get_chain_id_from_headers(&raw));
        let (metadata, user) = principal_data(request.headers.auth)?;
        Ok(RequestData {
            call_id: state.call_id,
            started_at: state.started_at,
            input: Input {
                role: "system",
                operation: "list_tools",
                requested_servers: request.names,
            },
            principal_metadata: metadata,
            user,
            model: "MCP: list_tools",
            call_type: "list_mcp_tools",
            operation: "list_tools",
            source: self.source,
            trace_id,
            requested_servers: request.names,
            tags: self.tags,
            headers: logging_safe_mcp_headers(&raw.into_iter().collect(), &self.header_policy),
            auth: request.headers.auth,
        })
    }
}

impl<Receiver: Sink> ListingLog for SpendLog<'_, Receiver> {
    type State = LogState<Receiver::State>;
    async fn begin(&self, request: &Request<'_>) -> Self::State {
        let mut state = LogState {
            call_id: Uuid::new_v4(),
            started_at: Utc::now(),
            active: None,
        };
        let data = match self.data(request, &state) {
            Ok(data) => data,
            Err(error) => {
                tracing::warn!(%error, "MCP logging metadata failed");
                return state;
            }
        };
        match self.sink.start(data).await {
            Ok(active) => state.active = Some(active),
            Err(error) => tracing::debug!(%error, "MCP listing logging initialization failed"),
        }
        state
    }
    async fn finish<Policy>(
        &self,
        state: Self::State,
        request: &Request<'_>,
        result: &Result<AggregateToolListing<MCPTool>, OperationsError<Policy>>,
        allowed_server_count: usize,
    ) where
        Policy: StdError + Send + Sync + 'static,
    {
        let logged = match result {
            Ok(listing) => {
                let Some(active) = state.active else {
                    return;
                };
                self.sink
                    .success(active, counts(listing, allowed_server_count))
                    .await
            }
            Err(error) => {
                if request.headers.auth.is_none() {
                    return;
                }
                let data = match self.data(request, &state) {
                    Ok(data) => data,
                    Err(cause) => {
                        tracing::warn!(%cause, "MCP logging metadata failed");
                        return;
                    }
                };
                self.sink.failure(data, error, "/mcp/list_tools").await
            }
        };
        if let Err(error) = logged {
            tracing::warn!(%error, "MCP listing logging failed");
        }
    }
}

fn counts(listing: &AggregateToolListing<MCPTool>, allowed_server_count: usize) -> Counts<'_> {
    let per_server_tool_counts = listing
        .outcomes
        .iter()
        .map(|(key, outcome)| {
            let count = match outcome {
                ServerOutcome::Ok(success) => success.tool_count,
                ServerOutcome::Fault(_) => 0,
            };
            (key.as_str(), count)
        })
        .collect();
    let per_server_list_outcomes = listing
        .outcomes
        .iter()
        .map(|(key, outcome)| (key.as_str(), outcome_wire_value(outcome)))
        .collect();
    Counts {
        tools: &listing.tools,
        allowed_server_count,
        tool_count_total: listing.tools.len(),
        ended_at: Utc::now(),
        per_server_tool_counts,
        per_server_list_outcomes,
    }
}

fn principal_data(
    auth: Option<&UserAPIKeyAuth>,
) -> Result<(MetadataRequest, Option<String>), DataError> {
    let mut metadata = MetadataRequest::new();
    let user = if let Some(caller) = auth {
        let principal: PrincipalFacts = serde_json::from_str(&serde_json::to_string(caller)?)?;
        add_principal_metadata(&mut metadata, MetadataField::Metadata, &principal)?;
        principal.end_user_id.or(principal.user_id)
    } else {
        None
    };
    Ok((metadata, user))
}
