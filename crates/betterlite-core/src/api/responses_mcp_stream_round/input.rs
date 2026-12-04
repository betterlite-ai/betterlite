use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;

use crate::api::responses_handler::streams::AsyncResponsesEventStream;
use crate::api::responses_mcp_events::event::StreamEvent;
use crate::api::responses_mcp_followup::records::IdSource;
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_tool_namespaces::values::Fields;

use super::error::StreamError;
use super::log::RoundLog;
use super::provider::InitialProvider;

pub enum BaseIterator {
    Stream(Box<dyn AsyncResponsesEventStream<Error = StreamError>>),
    Complete(Box<ResponsesApiResponse>),
}

pub struct RoundInput {
    pub base_iterator: Option<BaseIterator>,
    pub mcp_events: Vec<StreamEvent>,
    pub tool_server_map: BTreeMap<String, String>,
    pub mcp_tools_with_litellm_proxy: Vec<Fields>,
    pub user_api_key_auth: Option<UserAPIKeyAuth>,
    pub original_request_params: ParameterMap,
    pub client_side_auth_header_name: String,
}

pub struct RoundDeps {
    pub provider: Arc<dyn InitialProvider>,
    pub log: Arc<dyn RoundLog>,
    pub ids: IdSource,
}
