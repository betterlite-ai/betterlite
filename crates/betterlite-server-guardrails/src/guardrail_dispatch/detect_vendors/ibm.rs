use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::ibm_guardrails::Configured;
use betterlite_config::tls::Verification;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::detect_vendor_error::DetectVendorError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::hook_initializers::ibm::IbmArgs;
use betterlite_guardrails::ibm_detector_client::client::error::IbmClientError;
use betterlite_guardrails::ibm_detector_client::client::{DEFAULT_TIMEOUT, IbmDetectorClient};
use betterlite_guardrails::ibm_detector_client::config::IbmDetectorConfig;
use betterlite_guardrails::ibm_hooks::config::EventHook;
use betterlite_guardrails::ibm_hooks::data::PromptData;
use betterlite_guardrails::ibm_hooks::error::IbmHookError;
use betterlite_guardrails::ibm_hooks::response::ModelResponse;
use betterlite_guardrails::ibm_hooks::{IbmGuardrail, during_call, post_call, pre_call, streaming};
use indexmap::IndexMap;

use super::super::scan_vendors::{convert, mode_names};
use super::super::stream::VendorStream;
use super::super::vendor_hook::{HookFuture, VendorHook};
use super::super::{live::LiveGuardrail, ports::ClassPorts};
use super::{
    MOD, POST, PRE, STREAM, hook_identity, hook_moderation, hook_post_success, hook_pre_call,
    hook_streaming_iterator,
};

type BuildResult = Result<LiveGuardrail, ClassBuildError>;

struct IbmHook {
    guard: IbmGuardrail,
    base: GuardrailBase,
}

impl VendorHook for IbmHook {
    hook_identity!("IBMGuardrailDetector", PRE | MOD | POST | STREAM);
    hook_pre_call!(this, _key, data, _call_type, {
        let base = &this.base;
        if base.should_run_guardrail(data, GuardrailEventHooks::PreCall, &BTreeSet::new())? {
            let mut prompt: PromptData = convert(data)?;
            let result = pre_call::async_pre_call_hook(&this.guard, &mut prompt).await;
            result.map_err(|error| ibm_failure(&error))?;
            let (source_litellm, names) = applied_from(&prompt);
            merge_applied(data, source_litellm, names);
        }
        Ok(())
    });
    hook_moderation!(this, _key, data, _call_type, {
        let base = &this.base;
        if base.should_run_guardrail(data, GuardrailEventHooks::DuringCall, &BTreeSet::new())? {
            let mut prompt: PromptData = convert(data)?;
            during_call::async_moderation_hook(&this.guard, &mut prompt)
                .await
                .map_err(|error| ibm_failure(&error))?;
            let (source_litellm, names) = applied_from(&prompt);
            merge_applied(data, source_litellm, names);
        }
        Ok(())
    });
    hook_post_success!(this, _key, data, response, {
        let base = &this.base;
        if !base.should_run_guardrail(data, GuardrailEventHooks::PostCall, &BTreeSet::new())? {
            return Ok(None);
        }
        let mut prompt: PromptData = convert(data)?;
        let model: ModelResponse = convert(response)?;
        post_call::async_post_call_success_hook(&this.guard, &mut prompt, &model)
            .await
            .map_err(|error| ibm_failure(&error))?;
        let (source_litellm, names) = applied_from(&prompt);
        merge_applied(data, source_litellm, names);
        Ok(None)
    });
    hook_streaming_iterator!(_this, stream, {
        streaming::async_streaming_iterator_hook(stream.input, stream.output).await;
        Ok(None)
    });
}

pub(crate) fn build(ports: &ClassPorts, args: &IbmArgs, base: &GuardrailBase) -> BuildResult {
    let configured = Configured {
        guardrail_name: args.guardrail_name.clone(),
        auth_token: Some(args.auth_token.clone()),
        base_url: Some(args.base_url.clone()),
        detector_id: Some(args.detector_id.clone()),
        is_detector_server: args.is_detector_server,
        detector_params: args.detector_params.clone(),
        extra_headers: extra_headers(&args.extra_headers)?,
        score_threshold: args.score_threshold,
        block_on_detection: args.block_on_detection,
        ssl_verification: ssl_verification(args.verify_ssl),
        timeout: args.timeout.map(timeout_duration).transpose()?,
    };
    let config = IbmDetectorConfig::try_from(configured).map_err(DetectVendorError::from)?;
    let timeout = config.timeout.unwrap_or(DEFAULT_TIMEOUT);
    let guard = IbmGuardrail {
        client: IbmDetectorClient {
            config,
            http: ports.client.client.clone(),
            timeout,
        },
        event_hooks: Some(event_hooks(&args.event_hook)?),
    };
    Ok(LiveGuardrail::Vendor(Box::new(IbmHook {
        guard,
        base: base.clone(),
    })))
}
fn extra_headers(
    raw: &BTreeMap<String, GuardrailValue>,
) -> Result<BTreeMap<String, String>, DetectVendorError> {
    let mut headers = BTreeMap::new();
    for (name, value) in raw {
        let GuardrailValue::Text(text) = value else {
            let reason = format!("{name} is not a string");
            return Err(DetectVendorError::InvalidParam("extra_headers", reason));
        };
        headers.insert(name.clone(), text.clone());
    }
    Ok(headers)
}
const fn ssl_verification(verify_ssl: bool) -> Verification {
    if verify_ssl {
        Verification::Enabled
    } else {
        Verification::Disabled
    }
}
fn event_hooks(mode: &LitellmParamsMode) -> Result<Vec<EventHook>, DetectVendorError> {
    let mut hooks = Vec::new();
    for name in mode_names(mode) {
        hooks.push(event_hook_from_name(&name)?);
    }
    Ok(hooks)
}
fn timeout_duration(seconds: f64) -> Result<Duration, DetectVendorError> {
    Duration::try_from_secs_f64(seconds)
        .map_err(|source| DetectVendorError::Timeout("timeout", source))
}
fn event_hook_from_name(name: &str) -> Result<EventHook, DetectVendorError> {
    match name {
        "pre_call" => Ok(EventHook::PreCall),
        "post_call" => Ok(EventHook::PostCall),
        "during_call" => Ok(EventHook::DuringCall),
        "logging_only" => Ok(EventHook::LoggingOnly),
        "pre_mcp_call" => Ok(EventHook::PreMcpCall),
        "during_mcp_call" => Ok(EventHook::DuringMcpCall),
        "post_mcp_call" => Ok(EventHook::PostMcpCall),
        "realtime_input_transcription" => Ok(EventHook::RealtimeInputTranscription),
        _ => Err(DetectVendorError::InvalidParam(
            "event_hook",
            name.to_owned(),
        )),
    }
}
fn applied_from(prompt: &PromptData) -> (bool, Option<&[String]>) {
    if let Some(metadata) = &prompt.litellm_metadata {
        return (true, metadata.applied_guardrails.as_deref());
    }
    let names = prompt
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.applied_guardrails.as_deref());
    (false, names)
}
fn merge_applied(data: &mut Object, source_litellm: bool, names: Option<&[String]>) {
    let Some(selected) = names.filter(|entries| !entries.is_empty()) else {
        return;
    };
    let bucket_name = if source_litellm {
        "litellm_metadata"
    } else {
        "metadata"
    };
    let mut bucket = match data.get(bucket_name) {
        Some(GuardrailValue::Object(fields)) => fields.clone(),
        _ => Object::new(),
    };
    let mut applied = match bucket.get("applied_guardrails") {
        Some(GuardrailValue::Array(values)) => values.clone(),
        _ => Vec::new(),
    };
    for name in selected {
        let entry = GuardrailValue::Text(name.clone());
        if !applied.contains(&entry) {
            applied.push(entry);
        }
    }
    bucket.insert(
        "applied_guardrails".to_owned(),
        GuardrailValue::Array(applied),
    );
    data.insert(bucket_name.to_owned(), GuardrailValue::Object(bucket));
}
fn ibm_failure(error: &IbmHookError) -> GuardrailFailure {
    match error {
        IbmHookError::Violation { message } => GuardrailFailure::Other(message.clone()),
        IbmHookError::Detector(IbmClientError::Status { status }) => GuardrailFailure::HttpObject {
            status: status.as_u16(),
            detail: IndexMap::from([("error".to_owned(), GuardrailValue::Text(error.to_string()))]),
        },
        IbmHookError::Detector(_) => GuardrailFailure::Other(error.to_string()),
    }
}
