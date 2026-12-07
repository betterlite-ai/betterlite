pub mod adapter;
pub mod error;
mod execute;
mod file_search;
mod flow;
mod params;
mod prepare;
pub mod records;
mod streaming;

mod tests;

use std::error::Error as StdError;
use std::sync::Arc;

use async_trait::async_trait;

use crate::api::api_boundaries::ApiLimits;
use crate::api::responses_create::bridge::Created;
use crate::api::responses_file_search_loop::records::ClockSource;
use crate::api::responses_mcp_followup::records::IdSource;
use crate::api::responses_mcp_stream_round::log::RoundLog;
use crate::api::responses_mcp_stream_round::provider::InitialProvider;

use self::records::{DispatchCall, DispatchSettings};

// the base create every gateway round goes through; the route implements it over B1078's service
#[async_trait]
pub trait GatewayCreate: Send + Sync {
    type Error: StdError + Send + Sync + 'static;

    async fn create(&self, call: &DispatchCall) -> Result<Created<()>, Self::Error>;
}

// the two dispatch arms in front of the base create call, with the ports their rounds read
pub struct ResponsesMcpDispatch<'deps, Create, Executor, FollowUp, Searches> {
    pub create: &'deps Create,
    pub executor: &'deps Executor,
    pub follow_up: &'deps FollowUp,
    pub searches: &'deps Searches,
    pub provider: Arc<dyn InitialProvider>,
    pub round_log: Arc<dyn RoundLog>,
    pub ids: IdSource,
    pub clock: ClockSource,
    pub limits: ApiLimits,
    pub settings: DispatchSettings,
}
