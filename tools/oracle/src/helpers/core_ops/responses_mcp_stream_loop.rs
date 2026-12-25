use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::responses_mcp_execute::records::CallContext;
use betterlite_core::api::responses_mcp_stream_loop::ResponsesMcpStreamLoop;
use betterlite_core::api::responses_mcp_stream_loop::error::LoopError;
use betterlite_core::api::responses_mcp_stream_loop::records::{
    ResponsesMcpStreamLoopInput, ToolExecutor,
};
use betterlite_core::api::responses_mcp_stream_round::input::{
    BaseIterator, RoundDeps, RoundInput,
};
use betterlite_core::api::responses_mcp_stream_round::log::RoundLog;
use betterlite_core::api::responses_mcp_stream_round::provider::InitialProvider;
use betterlite_core::api::responses_mcp_stream_round::round::ResponsesMcpStreamRound;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const EVENT_FIELDS: [&str; 6] = [
    "type",
    "sequence_number",
    "output_index",
    "error",
    "delta",
    "arguments",
];

mod script;
use script::{Events, Input, Script};

pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        runtime.block_on(run(input))
    }
}

async fn run(input: &Input) -> HelperResult {
    let script = Arc::new(Script {
        spec: input.clone(),
        requests: Mutex::new(Vec::new()),
        effects: Mutex::new(Vec::new()),
        logs: Mutex::new(Vec::new()),
        following: Mutex::new(VecDeque::from(input.followups.clone())),
        active: AtomicUsize::new(0),
        started: Notify::new(),
    });
    let cancellation = CancellationToken::new();
    let context = CallContext {
        auth: None,
        principal: PrincipalFacts::default(),
        call_id: None,
        trace_id: None,
        tags: Vec::new(),
        guardrail_context: BTreeMap::new(),
        proxy_logging: false,
        key_header_name: None,
        upstream_header_names: Vec::new(),
    };
    let mut service = build(Arc::clone(&script), cancellation.clone(), context)?;
    let events = collect(&mut service, &script, cancellation).await?;

    Ok(
        json!({"events": events, "requests": *script.requests.lock().unwrap_or_else(PoisonError::into_inner),
        "effects": *script.effects.lock().unwrap_or_else(PoisonError::into_inner),
        "diagnostics": *script.logs.lock().unwrap_or_else(PoisonError::into_inner), "active": script.active.load(Ordering::SeqCst)}),
    )
}

fn build(
    script: Arc<Script>,
    cancellation: CancellationToken,
    context: CallContext,
) -> Result<ResponsesMcpStreamLoop<'static>, Box<HelperError>> {
    let provider: Arc<dyn InitialProvider> = Arc::<Script>::clone(&script);
    let log: Arc<dyn RoundLog> = Arc::<Script>::clone(&script);
    let round = ResponsesMcpStreamRound::new(
        RoundInput {
            base_iterator: Some(BaseIterator::Stream(Box::new(Events(VecDeque::from([
                script.spec.initial.clone(),
            ]))))),
            mcp_events: Vec::new(),
            tool_server_map: BTreeMap::from([(String::from("weather"), String::from("server"))]),
            mcp_tools_with_litellm_proxy: serde_json::from_str(r#"[{"require_approval":"never"}]"#)
                .or_value_error()?,
            user_api_key_auth: None,
            original_request_params: script.spec.params.clone(),
            client_side_auth_header_name: String::from("x-mcp-auth"),
        },
        RoundDeps {
            provider,
            log,
            ids: Arc::new(|| String::from("1234567890")),
        },
    )
    .or_value_error()?;
    let executor: Arc<dyn ToolExecutor> = script;
    ResponsesMcpStreamLoop::new(ResponsesMcpStreamLoopInput {
        round,
        executor,
        context,
        limits: ApiLimits::default(),
        timeout: Duration::from_secs(30),
        cancellation,
    })
    .or_value_error()
}

async fn collect(
    service: &mut ResponsesMcpStreamLoop<'_>,
    script: &Script,
    cancellation: CancellationToken,
) -> Result<Vec<Value>, Box<HelperError>> {
    if script.spec.cancel {
        let cancel = async {
            script.started.notified().await;
            cancellation.cancel();
        };
        let (result, ()) = tokio::join!(service.next(), cancel);
        if matches!(result, Err(LoopError::Cancelled)) {
            return Ok(Vec::new());
        }
        return Err(String::from("the tool was not cancelled")).or_value_error();
    }
    let mut events = Vec::new();
    while let Some(result) = service.next().await.or_value_error()? {
        let wire = serde_json::to_value(result.event).or_value_error()?;
        let mut event = project(&wire, &EVENT_FIELDS);
        if let Some(item) = wire.get("item") {
            event.insert(String::from("item"), item_view(item));
        }
        if let Some(response) = wire.get("response") {
            let output: Vec<Value> = response
                .get("output")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(item_view)
                .collect();
            event.insert(String::from("response"), json!({"output": output}));
        }
        if let Some(error) = wire.get("error") {
            event.insert(
                String::from("error"),
                json!(project(error, &["type", "code", "param"])),
            );
        }
        events.push(json!(event));
    }
    Ok(events)
}

fn item_view(value: &Value) -> Value {
    json!(project(
        value,
        &["type", "name", "arguments", "status", "output", "error"],
    ))
}

fn project(value: &Value, fields: &[&str]) -> BTreeMap<String, Value> {
    fields
        .iter()
        .filter_map(|name| {
            value
                .get(name)
                .map(|field| ((*name).to_owned(), field.clone()))
        })
        .collect()
}
