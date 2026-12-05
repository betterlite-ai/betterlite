use super::Request;
use super::error::Error;
use crate::mcp::catalog_guard::headers::{HeaderSanitizeContext, logging_safe_mcp_headers};
use crate::mcp::catalog_guard::types::MCPTool;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_metadata_safety::identity::get_chain_id_from_headers;
use betterlite_mcp::faults::list_outcomes::{
    AggregateToolListing, OutcomeWireValue, ServerOutcome, outcome_wire_value,
};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::future::Future;

pub trait ListingLog {
    type State;
    fn begin(&self, request: &Request<'_>) -> impl Future<Output = Self::State>;
    fn finish<Policy: StdError + 'static>(
        &self,
        state: Self::State,
        request: &Request<'_>,
        result: &Result<AggregateToolListing<MCPTool>, Error<Policy>>,
    ) -> impl Future<Output = ()>;
}

pub struct Disabled;
impl ListingLog for Disabled {
    type State = ();
    async fn begin(&self, _request: &Request<'_>) {}
    async fn finish<Policy: StdError + 'static>(
        &self,
        _state: (),
        _request: &Request<'_>,
        _result: &Result<AggregateToolListing<MCPTool>, Error<Policy>>,
    ) {
    }
}

pub struct RequestData<'call> {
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
    pub tools: &'result [MCPTool],
    pub per_server_tool_counts: BTreeMap<&'result str, usize>,
    pub per_server_list_outcomes: BTreeMap<&'result str, OutcomeWireValue>,
}

pub trait Sink {
    type State;
    type Error: StdError;
    fn start(
        &self,
        data: RequestData<'_>,
    ) -> impl Future<Output = Result<Self::State, Self::Error>>;
    fn success(
        &self,
        state: Self::State,
        counts: Counts<'_>,
    ) -> impl Future<Output = Result<(), Self::Error>>;
    fn failure<Policy: StdError + 'static>(
        &self,
        data: RequestData<'_>,
        error: &Error<Policy>,
        route: &'static str,
    ) -> impl Future<Output = Result<(), Self::Error>>;
}

pub struct SpendLog<'call, Receiver> {
    pub sink: Receiver,
    pub source: Option<&'call str>,
    pub trace_id: Option<&'call str>,
    pub tags: Option<&'call [String]>,
    pub header_policy: HeaderSanitizeContext<'call>,
}

impl<Receiver: Sink> SpendLog<'_, Receiver> {
    fn data<'call>(&'call self, request: &'call Request<'call>) -> RequestData<'call> {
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
        RequestData {
            model: "MCP: list_tools",
            call_type: "list_mcp_tools",
            operation: "list_tools",
            source: self.source,
            trace_id,
            requested_servers: request.names,
            tags: self.tags,
            headers: logging_safe_mcp_headers(&raw.into_iter().collect(), &self.header_policy),
            auth: request.headers.auth,
        }
    }
}

impl<Receiver: Sink> ListingLog for SpendLog<'_, Receiver> {
    type State = Option<Receiver::State>;
    async fn begin(&self, request: &Request<'_>) -> Self::State {
        match self.sink.start(self.data(request)).await {
            Ok(state) => Some(state),
            Err(error) => {
                tracing::debug!(%error, "MCP listing logging initialization failed");
                None
            }
        }
    }
    async fn finish<Policy: StdError + 'static>(
        &self,
        state: Self::State,
        request: &Request<'_>,
        result: &Result<AggregateToolListing<MCPTool>, Error<Policy>>,
    ) {
        let logged = match result {
            Ok(listing) => {
                let Some(active) = state else {
                    return;
                };
                let counts = listing
                    .outcomes
                    .iter()
                    .map(|(key, outcome)| {
                        (
                            key.as_str(),
                            match outcome {
                                ServerOutcome::Ok(success) => success.tool_count,
                                ServerOutcome::Fault(_) => 0,
                            },
                        )
                    })
                    .collect();
                let outcomes = listing
                    .outcomes
                    .iter()
                    .map(|(key, outcome)| (key.as_str(), outcome_wire_value(outcome)))
                    .collect();
                self.sink
                    .success(
                        active,
                        Counts {
                            tools: &listing.tools,
                            per_server_tool_counts: counts,
                            per_server_list_outcomes: outcomes,
                        },
                    )
                    .await
            }
            Err(error) => {
                if request.headers.auth.is_none() {
                    return;
                }
                self.sink
                    .failure(self.data(request), error, "/mcp/list_tools")
                    .await
            }
        };
        if let Err(error) = logged {
            tracing::warn!(%error, "MCP listing logging failed");
        }
    }
}
