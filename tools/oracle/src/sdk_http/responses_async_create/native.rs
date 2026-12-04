use super::fixtures::{
    Configs, Fixture, NoBridge, NoInterception, Nothing, Outbound, ScriptedResolver,
};
use super::scripted::{HookScript, ScriptedPort};
use super::{Call, Outcome, RunOutcome};
use crate::sdk_http::error::SdkHttpError;
use crate::sdk_http::result::Failure;
use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create::deps::ResponsesCreateDeps;
use betterlite_core::api::responses_create_call::aresponses;
use betterlite_core::api::responses_create_call::deps::{
    AsyncCreateDeps, AsyncPromptPort, CreateExecution,
};
use betterlite_core::api::responses_create_call::error::AsyncCreateError;
use betterlite_core::api::responses_create_http::service::CreateHooks;
use betterlite_core::api::responses_handler::streams::AsyncResponsesEventStream;
use betterlite_core::api::responses_hook_policy::callbacks::CallbackLists;
use betterlite_core::api::responses_mcp_stream_round::{
    error::StreamError,
    input::{RoundDeps, RoundInput},
    log::{RoundDiagnostic, RoundLog},
    provider::{InitialAnswer, InitialProvider, ProviderStream},
    round::ResponsesMcpStreamRound,
    step::RoundStep,
};
use betterlite_core::api::responses_provider_selection::ParameterMap;
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{DebugSettings, GlobalFlags, PrePostEnv};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_models::call_helpers::drop_params::drop_params_env_flag;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

type CreateDeps<'deps> = ResponsesCreateDeps<'deps, Outbound, Configs, Nothing, Nothing, ()>;

pub(super) async fn execute(
    call: &Call,
    api_base: &str,
    env: &BTreeMap<String, String>,
) -> Result<Outcome, SdkHttpError> {
    let origin = Outbound::new(env)?;
    let resolver = ScriptedResolver;
    let configs = Configs {
        api_key: env.get("OPENAI_API_KEY").cloned().map(SecretString::from),
    };
    let interception = NoInterception;
    let bridge = NoBridge;
    let nothing = Nothing;
    let (drop_params, auto_summary) = env_flags(env);
    let deps = ResponsesCreateDeps {
        resolver: &resolver,
        lookup: &configs,
        configs: &configs,
        source: &origin,
        supplied: None,
        environment: env,
        prompts: None,
        file_mapping: None,
        hooks: CreateHooks {
            callbacks: CallbackLists {
                global: &[],
                dynamic: &[],
            },
            resolver: &nothing,
            dispatcher: &nothing,
            executor: &nothing,
            logging: None,
        },
        interception: &interception,
        bridge: &bridge,
        drop_params,
        reasoning_auto_summary: auto_summary,
    };
    let mut runs = Vec::with_capacity(call.runs.len());
    for run in &call.runs {
        runs.push(run_once(run, api_base, &deps).await?);
    }
    Ok(Outcome { runs })
}

fn env_flags(env: &BTreeMap<String, String>) -> (bool, bool) {
    let drop_params = drop_params_env_flag(env.get("LITELLM_DROP_PARAMS").map(String::as_str));
    let auto_summary = env
        .get("LITELLM_REASONING_AUTO_SUMMARY")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    (drop_params.enabled, auto_summary)
}

async fn run_once(
    run: &Json,
    api_base: &str,
    deps: &CreateDeps<'_>,
) -> Result<RunOutcome, SdkHttpError> {
    let mut request = create_call(run, api_base)?;
    let streaming = matches!(
        run,
        Json::Object(fields) if fields.get("stream_round") == Some(&Json::Bool(true))
    );
    if streaming {
        request.stream = Some(true);
    }
    let hook = hook_script(run)?;
    let enabled = hook.is_some();
    let scripted = ScriptedPort::new(hook);
    let mut fixture = Fixture::new("responses")?;
    let environment = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &fixture.redactor,
        log: &fixture.sink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: fixture.now,
    };
    let mut log = LogContext {
        state: &mut fixture.state,
        env: &environment,
    };
    let answer = wrapped(deps, &request, enabled.then_some(&scripted), &mut log).await;
    let hooks = scripted.observation();
    match answer {
        Ok(created) => Ok(RunOutcome {
            result: Some(if streaming {
                stream_round_json(created).await?
            } else {
                created_json(created)?
            }),
            failure: None,
            hooks,
        }),
        Err(error) => Ok(RunOutcome {
            result: None,
            failure: Some(failure_outcome(&error, &fixture.redactor)),
            hooks,
        }),
    }
}

// The wrapper aresponses runs: its own provider detection, its optional async prompt port and the sync execution behind it
async fn wrapped(
    deps: &CreateDeps<'_>,
    request: &ResponsesCreateCall,
    prompts: Option<&dyn AsyncPromptPort>,
    log: &mut LogContext<'_, '_>,
) -> Result<Created<()>, AsyncCreateError> {
    let execution = CreateExecution { deps };
    let create = AsyncCreateDeps {
        resolver: deps.resolver,
        lookup: deps.lookup,
        prompts,
    };
    aresponses(&create, &execution, request, (), log).await
}

fn failure_outcome(error: &AsyncCreateError, redactor: &Redactor) -> Failure {
    let mapped = error.sdk_failure(redactor);
    Failure {
        class: mapped.class.to_owned(),
        status: mapped.status,
        kind: Some(mapped.kind),
        param: Some(mapped.param),
        code: Some(mapped.code),
        message: mapped.message,
    }
}

fn create_call(run: &Json, api_base: &str) -> Result<ResponsesCreateCall, SdkHttpError> {
    let mut call: ResponsesCreateCall =
        transcode(run).map_err(|error| SdkHttpError::Invalid(error.to_string()))?;
    call.api_base = Some(api_base.to_owned());
    if let Json::Object(fields) = run {
        call.timeout = match fields.get("timeout_seconds") {
            Some(Json::Number(seconds)) => seconds.as_f64(),
            None
            | Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
                call.timeout
            }
        };
    }
    Ok(call)
}

fn created_json(created: Created<()>) -> Result<Json, SdkHttpError> {
    match created {
        Created::Responses(stamped) => {
            transcode(&stamped.response).map_err(|error| SdkHttpError::Invalid(error.to_string()))
        }
        Created::Raw(raw) => serde_json::from_str(raw.get())
            .map_err(|error| SdkHttpError::Invalid(error.to_string())),
        Created::Chat(_) => Err(SdkHttpError::Invalid(String::from(
            "a chat outcome is not an async create answer",
        ))),
        Created::Live(_) => Err(SdkHttpError::Invalid(String::from(
            "a live stream is not an async create answer",
        ))),
        Created::Synthetic(_) => Err(SdkHttpError::Invalid(String::from(
            "a synthetic stream is not an async create answer",
        ))),
    }
}

// The MCP stream round's initial provider call: the eager send's live source, handed over on the first pull.
async fn stream_round_json(created: Created<()>) -> Result<Json, SdkHttpError> {
    let Created::Live(live) = created else {
        return Err(invalid("the stream round needs a live provider stream"));
    };
    let ready = Arc::new(Ready(Mutex::new(Some(ProviderStream {
        stream: Box::new(Payloads(live.source)),
        model: Some(live.setup.model),
        litellm_metadata: live.setup.litellm_metadata,
        custom_llm_provider: Some(live.setup.custom_llm_provider),
        label: String::from("ResponsesAPIStreamingIterator"),
    }))));
    let input = RoundInput {
        base_iterator: None,
        mcp_events: Vec::new(),
        tool_server_map: BTreeMap::new(),
        mcp_tools_with_litellm_proxy: Vec::new(),
        user_api_key_auth: None,
        original_request_params: ParameterMap::new(),
        client_side_auth_header_name: String::from("x-mcp-auth"),
    };
    let deps = RoundDeps {
        provider: ready,
        log: Arc::new(Silent),
        ids: Arc::new(|| String::from("mcp-call")),
    };
    let mut round =
        ResponsesMcpStreamRound::new(input, deps).map_err(|error| invalid(&error.to_string()))?;
    let mut events: Vec<Json> = Vec::new();
    loop {
        match round
            .next_step()
            .await
            .map_err(|error| invalid(&error.to_string()))?
        {
            RoundStep::Emit(event) => {
                events.push(transcode(&event).map_err(|error| invalid(&error.to_string()))?);
            }
            RoundStep::ExecuteTools(_response) => {
                return Err(invalid("a stream round without tools cannot execute them"));
            }
            RoundStep::Finished => break,
        }
    }
    Ok(Json::Object(IndexMap::from([(
        String::from("events"),
        Json::List(events),
    )])))
}

// The initial provider call already happened; the round's first pull gets its live source.
struct Ready(Mutex<Option<ProviderStream>>);

#[async_trait]
impl InitialProvider for Ready {
    async fn create_initial(&self, _params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .map(InitialAnswer::Stream)
            .ok_or_else(|| failure(String::from("the provider stream was already taken")))
    }
}

// The send's SSE payloads as the typed events the round reads, [DONE] ending the stream.
struct Payloads(Box<dyn PayloadSource>);

#[async_trait]
impl AsyncResponsesEventStream for Payloads {
    type Error = StreamError;

    async fn next_event(&mut self) -> Option<Result<ResponsesAPIStreamingResponse, StreamError>> {
        let payload = match self.0.next_payload().await? {
            Ok(payload) => payload,
            Err(SourceFailure::Transport(error)) => return Some(Err(failure(error.message))),
            Err(SourceFailure::Decode(text)) => return Some(Err(failure(text))),
        };
        if payload.as_slice() == DONE {
            return None;
        }
        Some(serde_json::from_slice(&payload).map_err(|error| failure(error.to_string())))
    }
}

// The oracle compares the round's frames, not its debug log.
struct Silent;

impl RoundLog for Silent {
    fn record(&self, _diagnostic: RoundDiagnostic) {}
}

const DONE: &[u8] = b"[DONE]";

fn failure(message: String) -> StreamError {
    StreamError {
        status_code: None,
        message,
    }
}

fn invalid(message: &str) -> SdkHttpError {
    SdkHttpError::Invalid(message.to_owned())
}

fn hook_script(run: &Json) -> Result<Option<HookScript>, SdkHttpError> {
    let Json::Object(fields) = run else {
        return Ok(None);
    };
    match fields.get("hook") {
        None | Some(Json::Null) => Ok(None),
        Some(hook) => transcode(hook)
            .map(Some)
            .map_err(|error| SdkHttpError::Invalid(error.to_string())),
    }
}
