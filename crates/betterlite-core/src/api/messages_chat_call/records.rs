use std::sync::Mutex;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;
use serde::Serialize;

use crate::api::messages_chat_output::output::MessageResponse;
use crate::api::messages_chat_tools_schema::tools::ToolNameMapping;
use crate::api::messages_chat_transform::settings::AdapterSettings;
use crate::api::messages_chat_transform::stream::StreamOutput;
use crate::api::messages_reasoning_route::AutoSummary;
use crate::api::messages_reasoning_route::seams::{
    BridgePolicy, ModelMetadata, ProviderResolution,
};
use crate::api::summary_execution::completion::SummaryCompletion;

use super::seams::OutputTranslation;

// CallTypes.anthropic_messages.value, the call type a real logging object is moved to
pub const ANTHROPIC_MESSAGES_CALL_TYPE: &str = "anthropic_messages";

// the kwargs key whose value the handler checks against its own logging class
pub const LOGGING_OBJECT: &str = "litellm_logging_obj";

// The declared arguments of anthropic_messages_handler, in LiteLLM's own order
#[derive(Clone, Copy)]
pub struct MessagesChatArguments<'call> {
    pub max_tokens: i64,
    pub messages: &'call [Json],
    pub model: &'call str,
    pub metadata: Option<&'call Json>,
    pub stop_sequences: Option<&'call [String]>,
    pub stream: Option<bool>,
    pub system: Option<&'call Json>,
    pub temperature: Option<f64>,
    pub thinking: Option<&'call Json>,
    pub tool_choice: Option<&'call Json>,
    pub tools: Option<&'call [Json]>,
    pub top_k: Option<i64>,
    pub top_p: Option<f64>,
    pub output_format: Option<&'call Json>,
}

// Everything _prepare_completion_kwargs reads: the declared arguments, the raw **kwargs and whether one of them is the real logging object
pub struct ArgumentsInput<'call> {
    pub arguments: MessagesChatArguments<'call>,
    pub extras: &'call IndexMap<String, Json>,
    pub logging_object: bool,
}

// B2433's three reasoning lookups, held Send + Sync because the handler's futures cross await points
pub struct ReasoningPolicies<'policies> {
    pub provider: &'policies (dyn ProviderResolution + Send + Sync),
    pub metadata: &'policies (dyn ModelMetadata + Send + Sync),
    pub bridge: &'policies (dyn BridgePolicy + Send + Sync),
}

// The settings, summary flag and reasoning seams the request assembly composes
pub struct MessagesChatPolicies<'policies> {
    pub settings: AdapterSettings<'policies>,
    pub summary: AutoSummary<'policies>,
    pub reasoning: ReasoningPolicies<'policies>,
}

// Everything outside this module that a call composes: policies, the polyfill dispatcher, the proxy's router and the completion port
pub struct MessagesChatDeps<'deps, Completion, Dispatcher> {
    pub policies: MessagesChatPolicies<'deps>,
    pub dispatcher: &'deps Dispatcher,
    pub proxy_router: Option<&'deps dyn SummaryCompletion>,
    pub completion: &'deps Completion,
}

// One anthropic_messages_handler call: its arguments, the litellm kwargs around them and the composition seams
pub struct MessagesChatCall<'call> {
    pub arguments: MessagesChatArguments<'call>,
    pub extras: IndexMap<String, Json>,
    pub context_management: Option<&'call Json>,
    // _is_async: the async entry point may borrow the proxy's router, the sync one never does
    pub is_async: bool,
    pub router: Option<&'call dyn SummaryCompletion>,
    pub principal: Option<&'call UserAPIKeyAuth>,
    // a lock, not a borrow: the inner chat call posts on the same state while the handler runs
    pub logging: Option<&'call Mutex<LoggingState>>,
    pub output: OutputTranslation,
}

// What _prepare_completion_kwargs returns, plus the logging update LiteLLM applies through setattr
pub struct PreparedArguments {
    pub kwargs: Object,
    pub tool_name_mapping: ToolNameMapping,
    pub logging: Option<LoggingUpdate>,
}

// The two attributes _prepare_completion_kwargs sets on a real logging object
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoggingUpdate {
    pub call_type: &'static str,
    pub stream_options: Option<Json>,
}

impl LoggingUpdate {
    // the setattr pair, applied when the loop reaches the caller's real logging object
    pub fn apply(self, state: &mut LoggingState) {
        self.call_type.clone_into(&mut state.call_type);
        state.stream_options = self.stream_options;
    }
}

// The kwargs the completion port runs, as the OpenAI-format fields the adapter composed
pub struct CompletionArguments {
    pub fields: Object,
}

// Either the translated Anthropic message or the wrapper the caller iterates
pub enum ChatCallOutcome<S, I> {
    Response(Box<MessageResponse>),
    Stream(StreamOutput<S, I>),
}
