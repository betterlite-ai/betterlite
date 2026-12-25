use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::api_boundaries::{ApiLimits, JsonBoundary};
use betterlite_core::api::chat_mcp_plans::ChatMcpPlans;
use betterlite_core::api::chat_mcp_plans::metadata::{
    McpMetadata, MetadataTarget, ProviderFields, add_metadata,
};
use betterlite_core::api::chat_mcp_plans::records::{
    CallMode, ChatMcpPlansInput, InitialAction, InitialCall, InitialReply,
};
use betterlite_core::api::responses_mcp_discovery::records::{DiscoverySettings, MetadataBucket};
use betterlite_core::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use betterlite_core::api::responses_mcp_selection::records::{
    SelectionDiagnostic, SelectionSettings,
};
use betterlite_mcp::tools::schemas::{McpTool, OpenAiTool};
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_prompts::arguments::json::{Json, Object};
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;
use uuid::Uuid;

use self::ports::{Catalog, Listing, ListingCall};

mod ports;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Auth {
    user_id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    plan: ChatMcpPlansInput<Auth>,
    fetched_tools: Vec<McpTool>,
}

#[derive(Serialize)]
struct Forwarded<'input> {
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: &'input Option<MetadataBucket<Auth>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    litellm_trace_id: &'input Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    litellm_call_id: &'input Option<String>,
}

#[derive(Serialize)]
struct Answer<'input> {
    mode: CallMode,
    follow_up: bool,
    initial: &'input InitialCall,
    forwarded: Forwarded<'input>,
    provider_fields: Vec<Option<ProviderFields>>,
    listing_calls: Vec<ListingCall>,
    diagnostics: Vec<SelectionDiagnostic>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let service = ChatMcpPlans {
            discovery: ResponsesMcpDiscovery {
                listing: Listing {
                    tools: input.fetched_tools.clone(),
                    calls: Mutex::new(Vec::new()),
                },
                permissions: Catalog,
                registry: Catalog,
                settings: DiscoverySettings {
                    header_name: "x-mcp-auth".to_owned(),
                    tags: SelectionSettings::default(),
                },
                limits: ApiLimits::default(),
            },
            catalog: Catalog,
            timeout: Duration::from_secs(10),
        };
        execute(input, service)
    }
}

fn provider_fields(action: InitialAction, tools: Vec<OpenAiTool>) -> Vec<Option<ProviderFields>> {
    let mut provider_fields = vec![Some(ProviderFields {
        metadata: McpMetadata::default(),
        extra: Object::from([("existing".to_owned(), Json::Text("kept".to_owned()))]),
    })];
    if action != InitialAction::Return {
        let metadata = McpMetadata {
            mcp_list_tools: (!tools.is_empty()).then_some(tools),
            mcp_tool_calls: None,
            mcp_call_results: None,
        };
        add_metadata(MetadataTarget::Messages(&mut provider_fields), &metadata);
    }
    provider_fields
}

fn execute(
    input: &Input,
    service: ChatMcpPlans<Listing, Catalog, Catalog, Catalog>,
) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .or_value_error()?;
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let result = runtime
        .block_on(service.prepare(&input.plan, &context, JsonBoundary { known_bytes: 4096 }))
        .or_value_error()?;
    let provider_fields = provider_fields(
        result.after_initial(InitialReply::Completion),
        result.openai_tools,
    );
    let listing_calls = service
        .discovery
        .listing
        .calls
        .into_inner()
        .or_value_error()?;
    let answer = Answer {
        mode: result.mode,
        follow_up: result.follow_up.is_some(),
        initial: &result.initial,
        forwarded: Forwarded {
            metadata: &result.request.metadata,
            litellm_trace_id: &result.request.litellm_trace_id,
            litellm_call_id: &result.request.litellm_call_id,
        },
        provider_fields,
        listing_calls,
        diagnostics: result.diagnostics,
    };
    serde_json::to_value(answer).or_value_error()
}
