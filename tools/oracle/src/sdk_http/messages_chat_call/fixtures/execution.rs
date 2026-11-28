use std::sync::{Arc, Mutex};

use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_config::sections::summary_model_access::Settings;
use betterlite_core::api::messages_chat_call::ANTHROPIC_ADAPTER;
use betterlite_core::api::messages_chat_call::handler::messages_handler;
use betterlite_core::api::messages_chat_call::records::{
    ChatCallOutcome, MessagesChatArguments, MessagesChatCall, MessagesChatDeps,
    MessagesChatPolicies,
};
use betterlite_core::api::messages_chat_call::seams::OutputTranslation;
use betterlite_core::api::messages_chat_transform::settings::AdapterSettings;
use betterlite_core::api::messages_compaction::editor::RegisteredEditors;
use betterlite_core::api::messages_context_clear::constants::COMPACT_SUMMARY_MAX_TOKENS;
use betterlite_core::api::messages_reasoning_route::AutoSummary;
use betterlite_core::api::messages_reasoning_route::seams::ReasoningSeams;
use betterlite_core::api::summary_execution::completion::{ExecutorCompletion, SummaryCompletion};
use betterlite_core::shadow_requests::surfaces::environment::{NoCapabilities, NoParameters};
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use indexmap::IndexMap;
use serde::Deserialize;

use crate::sdk_http::error::SdkHttpError;
use crate::sdk_http::messages_context_preparation::{
    FixedCounter, NoBudgets, NoChecks, NoHooks, NoRows, deployment, executor,
};
use crate::sdk_http::result::kinds::SdkResult;

use super::frames::streamed;
use super::port::Port;
use super::refusal::refused;
use super::support::Quiet;
use super::{Call, Outcome, RunOutcome};

// the registered editors with the policy seams present in name only, as the call runs without a proxy
type Editors<'services> =
    RegisteredEditors<'services, NoChecks, NoRows, NoBudgets, NoHooks, FixedCounter>;

// The declared arguments a case sends, in the handler's own shape
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    max_tokens: i64,
    messages: Vec<Json>,
    model: String,
    #[serde(default)]
    system: Option<Json>,
    #[serde(default)]
    temperature: Option<f64>,
    #[serde(default)]
    tools: Option<Vec<Json>>,
    #[serde(default)]
    stream: Option<bool>,
}

impl Request {
    fn arguments(&self) -> MessagesChatArguments<'_> {
        MessagesChatArguments {
            max_tokens: self.max_tokens,
            messages: &self.messages,
            model: &self.model,
            metadata: None,
            stop_sequences: None,
            stream: self.stream,
            system: self.system.as_ref(),
            temperature: self.temperature,
            thinking: None,
            tool_choice: None,
            tools: self.tools.as_deref(),
            top_k: None,
            top_p: None,
            output_format: None,
        }
    }
}

// One handler call: the declared arguments, the raw kwargs beside them and the context spec they carry
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Run {
    #[serde(default)]
    is_async: bool,
    #[serde(default)]
    summary_model: Option<String>,
    #[serde(default)]
    extras: IndexMap<String, Json>,
    #[serde(default)]
    context_management: Option<Json>,
    #[serde(default = "default_counter")]
    counter: usize,
    request: Request,
}

const fn default_counter() -> usize {
    50_001
}

pub(super) async fn execute(call: &Call, api_base: &str) -> Result<SdkResult, SdkHttpError> {
    let mut runs = Vec::with_capacity(call.runs.len());
    for run in &call.runs {
        runs.push(run_once(run, api_base).await?);
    }
    Ok(SdkResult::MessagesChatCall {
        value: Box::new(Outcome { runs }),
    })
}

async fn run_once(run: &Run, api_base: &str) -> Result<RunOutcome, SdkHttpError> {
    let runtime = executor()?;
    let target = deployment(api_base)?;
    let completion = ExecutorCompletion {
        executor: &runtime,
        deployment: &target,
    };
    let counter = FixedCounter { count: run.counter };
    let settings = Settings {
        // ast-grep-ignore: no-long-names
        context_management_summary_model: run.summary_model.clone(),
        // ast-grep-ignore: no-long-names
        context_management_summary_max_tokens: COMPACT_SUMMARY_MAX_TOKENS,
    };
    let editors: Editors<'_> = RegisteredEditors {
        settings: Some(&settings),
        proxy: None,
        budgets: None,
        hooks: None,
        history_counter: &counter,
        clear_counter: Arc::new(FixedCounter { count: run.counter }),
        direct: &completion,
    };
    let quiet = Quiet {
        cost: ModelCostMap::parse(b"{}")
            .map_err(|source| SdkHttpError::Invalid(source.to_string()))?,
    };
    let parameters = NoParameters;
    let policies = MessagesChatPolicies {
        settings: AdapterSettings::new(&parameters),
        summary: AutoSummary {
            global: false,
            environment: None,
        },
        reasoning: ReasoningSeams {
            provider: &quiet,
            metadata: &quiet,
            bridge: &quiet,
        },
    };
    let router: &dyn SummaryCompletion = &completion;
    let port = Port {
        executor: &runtime,
        deployment: &target,
        failure: Mutex::new(None),
    };
    let mut call = MessagesChatCall {
        arguments: run.request.arguments(),
        extras: run.extras.clone(),
        context_management: run.context_management.as_ref(),
        is_async: run.is_async,
        router: run.summary_model.is_some().then_some(router),
        principal: None,
        logging: None,
        output: OutputTranslation::Adapter,
    };
    let deps = MessagesChatDeps {
        policies,
        dispatcher: &editors,
        proxy_router: None,
        completion: &port,
    };
    let mut predicates = NoCapabilities;
    let outcome = messages_handler(
        &mut call,
        &deps,
        &ANTHROPIC_ADAPTER,
        &mut predicates,
        UuidV4,
    )
    .await;
    match outcome {
        Ok(ChatCallOutcome::Response(response)) => {
            let value = serde_json::to_value(&*response).map_err(SdkHttpError::Serialize)?;
            let response = serde_json::from_value(value).map_err(|source| {
                SdkHttpError::Invalid(format!("the translated message is not JSON: {source}"))
            })?;
            Ok(RunOutcome {
                is_async: run.is_async,
                response: Some(response),
                stream: None,
                failure: None,
            })
        }
        Ok(ChatCallOutcome::Stream(output)) => streamed(run, output).await,
        Err(error) => refused(run, error, &port),
    }
}
