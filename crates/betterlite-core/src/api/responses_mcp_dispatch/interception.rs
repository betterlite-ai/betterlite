mod answer;
mod arm;
pub mod input;
mod live;

mod tests;

use crate::api::request_principal_metadata::PrincipalFacts;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_redact::error::RedactionError;

use crate::api::api_boundaries::ApiLimits;
use crate::api::response_id_traversal::response_id::ResponseRewriteError;
use crate::api::response_synthetic_events::error::SyntheticEventsError;
use crate::api::responses_create::bridge::Created;
use crate::api::responses_create::error::InterceptionError;
use crate::api::responses_create::error::{InterceptionCause, ListingFailure, RoundError};
use crate::api::responses_create::interception::{
    CreateInterception, DispatchArgs, FileSearchArgs, Interception, InterceptionResult,
};
use crate::api::responses_create_call::error::AsyncCreateError;
use crate::api::responses_file_search_loop::error::FileSearchLoopError as Search;
use crate::api::responses_file_search_loop::ports::{
    FollowUpRequest, ResponsesFollowUp, SearchRequest, VectorStoreSearches,
};
use crate::api::responses_file_search_loop::records::ClockSource;
use crate::api::responses_mcp_discovery::McpToolListing;
use crate::api::responses_mcp_discovery::records::ResponsesMcpDiscoveryInput;
use crate::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use crate::api::responses_mcp_dispatch::error::DispatchError as Failure;
use crate::api::responses_mcp_dispatch::prepare::config_or_other;
use crate::api::responses_mcp_dispatch::records::{
    DispatchSettings, ResponsesMcpAnswer, ResponsesMcpDispatchInput, ResponsesMcpDispatchResult,
};
use crate::api::responses_mcp_followup::records::IdSource;
use crate::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use crate::api::responses_mcp_selection::tools::{
    McpToolConfig, should_use_mcp_gateway, split_mcp_tools,
};
use crate::api::responses_mcp_stream_loop::records::ToolExecutor;
use crate::api::responses_mcp_stream_round::log::RoundLog;
use crate::api::responses_mcp_stream_round::provider::InitialProvider;
use crate::api::responses_routes::interception::FILE_SEARCH_ENTRY;

use self::answer::file_search_answer;

use super::{GatewayCreate, RefetchTools};

// The session adapter owns the native exception type. Keep its causes available to both rounds.
#[derive(Debug, thiserror::Error)]
pub enum SessionFailure {
    #[error("{0}")]
    Create(#[source] AsyncCreateError),
    #[error("the responses payload is not valid JSON")]
    Payload(#[source] serde_json::Error),
    #[error("the responses request is malformed: {0}")]
    Request(String),
    #[error("{0}")]
    Logging(#[source] LoggingStateError),
    #[error("{0}")]
    Rewrite(#[source] ResponseRewriteError),
    #[error("{0}")]
    Redaction(#[source] RedactionError),
    #[error("the responses stream could not be built")]
    Synthetic(#[source] SyntheticEventsError),
    #[error("the responses answer is not valid JSON")]
    Encode(#[source] serde_json::Error),
    #[error("the gateway create call is malformed: {0}")]
    Gateway(String),
    #[error("the call did not return a Responses answer")]
    Answer,
}

pub trait DispatchPolicy<C, F>: McpToolListing {
    const CREATE: fn(C) -> RoundError;
    const FOLLOW: fn(F) -> RoundError;
    fn listing(error: Self::Error) -> ListingFailure;
    fn principal(&self, _: &mut PrincipalFacts) -> Result<(), ResponseRewriteError> {
        Ok(())
    }
}

pub(crate) fn adapt<C, F>(
    error: Failure<C, F, InterceptionError>,
    create: fn(C) -> RoundError,
    follow: fn(F) -> RoundError,
) -> InterceptionCause {
    InterceptionCause::Dispatch(match error {
        Failure::Rewrite(cause) => Failure::Rewrite(cause),
        Failure::Parameters(cause) => Failure::Parameters(cause),
        Failure::Execution(cause) => Failure::Execution(cause),
        Failure::FollowUpInput(cause) => Failure::FollowUpInput(cause),
        Failure::Round(cause) => Failure::Round(cause),
        Failure::InitialStream(cause) => Failure::InitialStream(cause),
        Failure::InitialCall(cause) => Failure::InitialCall(create(cause)),
        Failure::FollowUpCall(cause) => Failure::FollowUpCall(create(cause)),
        Failure::Refetch(cause) => Failure::Refetch(cause),
        Failure::FileSearch(cause) => Failure::FileSearch(match cause {
            Search::Tools(source) => Search::Tools(source),
            Search::Limit(source) => Search::Limit(source),
            Search::FirstCall(source) => Search::FirstCall(follow(source)),
            Search::FollowUp(source) => Search::FollowUp(follow(source)),
            Search::ArgumentsNotObject => Search::ArgumentsNotObject,
            Search::Wire { source } => Search::Wire { source },
        }),
        Failure::MetadataNotMapping => Failure::MetadataNotMapping,
        Failure::CreateCall(cause) => Failure::CreateCall(cause),
    })
}

// B1078's CreateInterception over B955's dispatch, with every port a caller may replace kept generic
pub struct DispatchInterception<Create, FollowUp, Searches, Listing, Permissions, Registry, Catalog>
{
    pub create: Create,
    pub search: Option<(FollowUp, Searches)>,
    pub discovery: ResponsesMcpDiscovery<Listing, Permissions, Registry>,
    pub toolsets: Catalog,
    pub executor: Arc<dyn ToolExecutor>,
    pub provider: Arc<dyn InitialProvider>,
    pub round_log: Arc<dyn RoundLog>,
    pub ids: IdSource,
    pub clock: ClockSource,
    pub limits: ApiLimits,
    pub settings: DispatchSettings,
    pub proxy_logging: bool,
    pub key_header_name: Option<String>,
    pub upstream_header_names: Vec<String>,
    pub timeout: Duration,
}

#[async_trait]
impl<Create, FollowUp, Searches, Listing, Permissions, Registry, Catalog> CreateInterception<()>
    for DispatchInterception<Create, FollowUp, Searches, Listing, Permissions, Registry, Catalog>
where
    Create: GatewayCreate,
    FollowUp: ResponsesFollowUp,
    Searches: VectorStoreSearches,
    Listing: DispatchPolicy<Create::Error, FollowUp::Error, Auth = UserAPIKeyAuth>,
    Permissions: ToolsetPermissionSource,
    Registry: McpServerRegistry,
    Catalog: ToolsetCatalog,
{
    fn mcp_requested(&self, tools: Option<&[JsonValue]>) -> bool {
        should_use_mcp_gateway(&input::tool_configs(tools))
    }

    async fn mcp(&self, args: &DispatchArgs<'_>, _context: ()) -> InterceptionResult<()> {
        let prepared = Box::pin(self.prepare(args)).await?;
        let follow_up = NoFileSearch;
        let searches = NoFileSearch;
        let service = self.service((&follow_up, &searches));
        let result = service
            .run(&prepared)
            .await
            .map_err(|error| InterceptionError {
                message: error.to_string(),
                source: Some(Box::new(adapt(error, Listing::CREATE, RoundError::Search))),
            })?;
        match result {
            ResponsesMcpDispatchResult::Direct => Ok(Interception::Continue(())),
            ResponsesMcpDispatchResult::Handled(handled) => match handled.answer {
                ResponsesMcpAnswer::Created(created) => {
                    Ok(Interception::Handled(Box::new(created)))
                }
                ResponsesMcpAnswer::Streaming(streaming) => {
                    let live = self.live(args, *streaming, &prepared)?;
                    Ok(Interception::Handled(Box::new(Created::Live(Box::new(
                        live,
                    )))))
                }
            },
            ResponsesMcpDispatchResult::FileSearch(found) => {
                Ok(Interception::Handled(Box::new(file_search_answer(*found))))
            }
        }
    }

    async fn file_search(&self, args: &FileSearchArgs<'_>, _context: ()) -> InterceptionResult<()> {
        let Some((follow_up, searches)) = &self.search else {
            return Err(InterceptionError {
                message: FILE_SEARCH_ENTRY.to_owned(),
                source: None,
            });
        };
        let service = self.service((follow_up, searches));
        match service
            .run(&self.search_input(args).await?)
            .await
            .map_err(|error| {
                InterceptionError::caused_by(adapt(error, Listing::CREATE, Listing::FOLLOW))
            })? {
            ResponsesMcpDispatchResult::FileSearch(found) => {
                Ok(Interception::Handled(Box::new(file_search_answer(*found))))
            }
            ResponsesMcpDispatchResult::Direct | ResponsesMcpDispatchResult::Handled(_) => {
                Err(InterceptionError {
                    source: None,
                    message: String::from("the emulated file search dispatch did not run its loop"),
                })
            }
        }
    }
}

#[async_trait]
impl<Create, FollowUp, Searches, Listing, Permissions, Registry, Catalog> RefetchTools
    for DispatchInterception<Create, FollowUp, Searches, Listing, Permissions, Registry, Catalog>
where
    Create: GatewayCreate,
    FollowUp: ResponsesFollowUp,
    Searches: VectorStoreSearches,
    Listing: DispatchPolicy<Create::Error, FollowUp::Error, Auth = UserAPIKeyAuth>,
    Permissions: ToolsetPermissionSource,
    Registry: McpServerRegistry,
    Catalog: ToolsetCatalog,
{
    type Error = InterceptionError;

    // the second listing repeats the first one with the auth L209 read (main.py:404-L421)
    async fn refetch(
        &self,
        dispatch: &ResponsesMcpDispatchInput,
    ) -> Result<Vec<McpTool>, InterceptionError> {
        let configs: Vec<McpToolConfig> = dispatch
            .tools
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(config_or_other)
            .collect();
        let served: BTreeSet<String> = dispatch.served_names.iter().cloned().collect();
        let split = split_mcp_tools(&configs, &served);
        let auth = input::discovery_auth(&dispatch.kwargs)?;
        let request = input::discovery_request(&dispatch.kwargs, auth, &dispatch.request.model)?;
        let discovered = self
            .discovery
            .discover(&ResponsesMcpDiscoveryInput {
                request,
                tools: configs,
                gateway_tools: split.gateway_tools,
                permission_context: None,
            })
            .await
            .map_err(|error| InterceptionError::discovery(error, Listing::listing))?;
        Ok(discovered.tools)
    }
}

// the pair a caller without an emulated loop names; the mcp arm passes has_file_search_tool false, so neither runs
pub struct NoFileSearch;

#[async_trait]
impl ResponsesFollowUp for NoFileSearch {
    type Error = InterceptionError;

    async fn call(&self, _: FollowUpRequest<'_>) -> Result<ResponsesApiResponse, Self::Error> {
        Err(InterceptionError {
            message: FILE_SEARCH_ENTRY.to_owned(),
            source: None,
        })
    }
}

#[async_trait]
impl VectorStoreSearches for NoFileSearch {
    type Error = InterceptionError;

    async fn asearch(
        &self,
        _: SearchRequest<'_>,
    ) -> Result<VectorStoreSearchResponse, Self::Error> {
        Err(InterceptionError {
            message: FILE_SEARCH_ENTRY.to_owned(),
            source: None,
        })
    }
}
