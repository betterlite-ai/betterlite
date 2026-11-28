use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
use http::{HeaderMap, Method};

use crate::pass_through_logging::provider_dispatch::predicates::is_tinyfish_route;
use crate::pass_through_logging::tinyfish::{is_tinyfish_async_route, should_log_tinyfish_request};
use crate::pass_through_logging::transcribe_logging::is_priced_job_start;

pub struct CompletionRoute<'route> {
    pub url_route: &'route str,
    pub custom_llm_provider: Option<&'route str>,
    pub request_method: &'route Method,
    pub request_headers: &'route HeaderMap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionPath {
    TinyfishSkip,
    TinyfishAsyncRun,
    AssemblyAiSkip,
    AssemblyAiLog,
    LangfuseSkip,
    TranscribeSchedule,
    Normalize,
}

// success_handler.py L428-L495: a plain TinyFish if that falls through, then one if/elif/elif/else.
#[must_use]
pub fn select_completion_path(route: &CompletionRoute<'_>) -> CompletionPath {
    if is_tinyfish_route(route.url_route, route.custom_llm_provider) {
        if !should_log_tinyfish_request(route.request_method.as_str(), route.url_route) {
            return CompletionPath::TinyfishSkip;
        }
        if is_tinyfish_async_route(route.url_route) {
            return CompletionPath::TinyfishAsyncRun;
        }
    }
    if is_assembly_ai(route) {
        if *route.request_method == Method::POST {
            return CompletionPath::AssemblyAiLog;
        }
        return CompletionPath::AssemblyAiSkip;
    } else if PassThroughEndpointLogging::is_langfuse_route(route.url_route) {
        return CompletionPath::LangfuseSkip;
    } else if PassThroughEndpointLogging::is_transcribe_route(route.custom_llm_provider)
        && is_priced_job_start(route.request_headers)
    {
        return CompletionPath::TranscribeSchedule;
    }
    CompletionPath::Normalize
}

fn is_assembly_ai(route: &CompletionRoute<'_>) -> bool {
    PassThroughEndpointLogging::is_assemblyai_route(route.url_route)
        && !PassThroughEndpointLogging::is_azure_speech_route(route.custom_llm_provider)
}
