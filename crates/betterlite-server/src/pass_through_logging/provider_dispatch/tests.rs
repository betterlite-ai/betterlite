use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::relay::comprehend_medical::ComprehendMedicalInput;
use betterlite_core::relay::cursor::CursorPassthroughInput;
use betterlite_core::relay::typesafe::TypesafePassthroughInput;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::response::{
    PassThroughResponse, UpstreamBodyText,
};
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use http::{HeaderMap, HeaderValue, StatusCode};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use url::Url;

use super::adapters::Leaves;
use super::adapters::chat::{CohereAdapter, OpenAiAdapter};
use super::adapters::llm::{AnthropicAdapter, CursorAdapter, GeminiAdapter, VertexAdapter};
use super::adapters::media::{DeepgramAdapter, FalAiAdapter, VertexAiLiveAdapter};
use super::adapters::relay::{
    AzureSpeechAdapter, ComprehendMedicalAdapter, TinyfishAdapter, TranscribeAdapter,
    TypesafeAdapter,
};
use super::branch::{ProviderBranch, branch_name, select_provider_branch};
use super::dispatcher::{NormalizedPassthroughPayload, ProviderLogDispatcher};
use super::error::ProviderLogError;
use super::handler::{ProviderLogHandler, ProviderLogOutcome};
use super::handlers::ProviderLogHandlers;
use super::input::{PassThroughResponseBody, ProviderLogInput, UpstreamResponseView};
use super::predicates::{
    is_gemini_route, is_openai_route, is_supported_openai_endpoint, is_tinyfish_route,
    is_vertex_route,
};
use crate::pass_through_logging::anthropic_passthrough_logging::AnthropicPassthroughInput;
use crate::pass_through_logging::base_passthrough_logging::{
    PassthroughChatInput, PassthroughOutcome,
};
use crate::pass_through_logging::gemini_passthrough_logging::GeminiPassthroughInput;
use crate::pass_through_logging::response_payload::ResponseLoggingKwargs;
use crate::pass_through_logging::tinyfish::billing::BlockingRun;
use crate::pass_through_logging::tinyfish::resolve_tinyfish_api_base;
use crate::pass_through_logging::vertex_passthrough_handler::VertexPassthroughInput;

include!("tests/support.rs");
include!("tests/predicates.rs");
include!("tests/select.rs");
include!("tests/normalize.rs");
include!("tests/adapters.rs");
