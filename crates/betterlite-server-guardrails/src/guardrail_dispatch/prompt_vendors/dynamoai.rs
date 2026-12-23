use std::sync::Arc;

use betterlite_config::loader::EnvironmentLookup as _;
use betterlite_config::sections::dynamoai_moderation::{
    API_BASE_VARIABLE, API_KEY_VARIABLE, Configured, DEFAULT_API_BASE, MODEL_ID_VARIABLE,
    POLICY_IDS_VARIABLE,
};
use betterlite_guardrails::dynamoai::error::DynamoAiError;
use betterlite_guardrails::dynamoai::guardrail::DynamoAiGuardrail;
use betterlite_guardrails::dynamoai::hooks::{
    PostCallOutcome, RequestData, ResponseChoice, ResponseMessage,
};
use betterlite_guardrails::hook_registry::kinds::DynamoAiArgs;
use betterlite_streaming::stream_content_assembly::wire::Chunk;
use betterlite_streaming::stream_content_assembly::{ContentField, get_combined_content};

use super::{
    ClassBuildError, ClassPorts, DEFAULT_TIMEOUT, DuringCall, GuardrailBase, GuardrailFailure,
    GuardrailValue, HookFuture, LiveGuardrail, MOD, Object, POST, PRE, PostCall, PreCall,
    PreCallOutcome, PromptVendorError, STREAM, SharedEnvironment, StreamItem, UserAPIKeyAuth,
    VendorHook, VendorStream, api_base_or_default, convert, forward_items, forward_raw,
    hook_identity, hook_moderation, hook_post_success, hook_pre_call, hook_streaming_iterator,
    optional_duration, qualified_api_key, record_applied_guardrail, response_object, should_run,
};

struct DynamoAiVendorHook {
    guard: DynamoAiGuardrail,
    base: GuardrailBase,
}

fn request_messages(data: &Object) -> Result<Vec<GuardrailValue>, GuardrailFailure> {
    match data.get("messages") {
        None | Some(GuardrailValue::Null) => Ok(Vec::new()),
        Some(GuardrailValue::Array(messages)) => Ok(messages.clone()),
        Some(_) => Err(GuardrailFailure::Other(
            "messages must be an array".to_owned(),
        )),
    }
}

fn response_choices(response: &GuardrailValue) -> Result<Vec<ResponseChoice>, GuardrailFailure> {
    let GuardrailValue::Object(fields) = response else {
        return Ok(Vec::new());
    };
    match fields.get("choices") {
        None | Some(GuardrailValue::Null) => Ok(Vec::new()),
        Some(choices) => convert::<GuardrailValue, Vec<ResponseChoice>>(choices),
    }
}

fn stream_choices(items: &[StreamItem]) -> Vec<ResponseChoice> {
    let parsed: Vec<Chunk> = items
        .iter()
        .filter_map(|item| match item {
            StreamItem::Json(value) => convert::<GuardrailValue, Chunk>(value).ok(),
            StreamItem::Bytes(bytes) => serde_json::from_slice::<Chunk>(bytes).ok(),
        })
        .collect();
    let text = get_combined_content(&parsed, ContentField::Content).unwrap_or_default();
    if text.is_empty() {
        return Vec::new();
    }
    vec![ResponseChoice {
        message: ResponseMessage {
            role: Some("assistant".to_owned()),
            content: Some(GuardrailValue::Text(text)),
        },
    }]
}

impl VendorHook for DynamoAiVendorHook {
    hook_identity!("DynamoAIGuardrails", PRE | MOD | POST | STREAM);
    hook_pre_call!(this, _key, data, _call_type, {
        if should_run(&this.base, &*data, PreCall)? {
            let name = &this.guard.settings.guardrail_name;
            let request = RequestData {
                messages: request_messages(&*data)?,
            };
            this.guard
                .async_pre_call_hook(&request)
                .await
                .map_err(|error| dynamoai_failure(error, name))?;
            record_applied_guardrail(&mut *data, name);
        }
        Ok(())
    });
    hook_moderation!(this, _key, data, _call_type, {
        if should_run(&this.base, &*data, DuringCall)? {
            let name = &this.guard.settings.guardrail_name;
            let messages = request_messages(&*data)?;
            this.guard
                .async_moderation_hook(&messages)
                .await
                .map_err(|error| dynamoai_failure(error, name))?;
            record_applied_guardrail(&mut *data, name);
        }
        Ok(())
    });
    hook_post_success!(this, _key, data, response, {
        if !should_run(&this.base, &*data, PostCall)? {
            return Ok(None);
        }
        let name = &this.guard.settings.guardrail_name;
        if response_object(response) == Some("chat.completion") {
            let choices = response_choices(response)?;
            let outcome = this
                .guard
                .async_post_call_success_hook(&choices)
                .await
                .map_err(|error| dynamoai_failure(error, name))?;
            match outcome {
                PostCallOutcome::NoText => {
                    tracing::warn!("DynamoAI: not running guardrail. No output text in response");
                }
                PostCallOutcome::Inspected(_) => record_applied_guardrail(&mut *data, name),
            }
        } else {
            record_applied_guardrail(&mut *data, name);
        }
        Ok(None)
    });
    hook_streaming_iterator!(this, stream, {
        let VendorStream {
            key: _key,
            data,
            mut input,
            output,
        } = stream;
        if !should_run(&this.base, &*data, PostCall)? {
            forward_raw(input, output).await;
            return Ok(None);
        }
        let mut items = Vec::new();
        while let Some(item) = input.recv().await {
            items.push(item);
        }
        let name = &this.guard.settings.guardrail_name;
        let outcome = this
            .guard
            .async_post_call_success_hook(&stream_choices(&items))
            .await
            .map_err(|error| dynamoai_failure(error, name))?;
        match outcome {
            PostCallOutcome::NoText => {
                tracing::warn!("DynamoAI: not running guardrail. No output text in stream");
            }
            PostCallOutcome::Inspected(_) => record_applied_guardrail(&mut *data, name),
        }
        forward_items(&output, items).await;
        Ok(None)
    });
}

fn dynamoai_failure(error: DynamoAiError, guardrail_name: &str) -> GuardrailFailure {
    let status = match &error {
        DynamoAiError::HttpStatus { status } => status.as_u16(),
        DynamoAiError::Blocked { .. } => 400_u16,
        DynamoAiError::Timeout { .. }
        | DynamoAiError::Request { .. }
        | DynamoAiError::InvalidHeader { .. }
        | DynamoAiError::ResponseTooLarge { .. }
        | DynamoAiError::ResponseJson { .. } => 500_u16,
    };
    match error {
        DynamoAiError::Blocked { message } => GuardrailFailure::GuardrailRaised {
            guardrail_name: Some(guardrail_name.to_owned()),
            message,
            wrap_default_message: false,
            status_code: status,
            blocked_content: true,
        },
        other @ (DynamoAiError::Timeout { .. }
        | DynamoAiError::Request { .. }
        | DynamoAiError::HttpStatus { .. }
        | DynamoAiError::InvalidHeader { .. }
        | DynamoAiError::ResponseTooLarge { .. }
        | DynamoAiError::ResponseJson { .. }) => GuardrailFailure::Http {
            status,
            detail: other.to_string(),
        },
    }
}

pub(crate) fn build(
    ports: &ClassPorts,
    args: &DynamoAiArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let timeout = optional_duration(args.base.timeout, "timeout")?.unwrap_or(DEFAULT_TIMEOUT);
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let explicit_key = args.base.api_key.as_ref();
    let api_key = qualified_api_key(&environment, explicit_key, "DynamoAI", API_KEY_VARIABLE)?;
    let api_base = api_base_or_default(
        &environment,
        args.base.api_base.as_deref(),
        API_BASE_VARIABLE,
        DEFAULT_API_BASE,
    );
    let policy_ids: Vec<String> = match environment.lookup(POLICY_IDS_VARIABLE) {
        Some(text) if !text.is_empty() => text.split(',').map(str::to_owned).collect(),
        Some(_) | None => Vec::new(),
    };
    let model_id = environment.lookup(MODEL_ID_VARIABLE).unwrap_or_default();
    let guard = DynamoAiGuardrail {
        settings: Configured {
            guardrail_name: args.base.guardrail_name.clone(),
            api_key,
            api_base,
            policy_ids,
            model_id,
            timeout,
        },
        client: ports.client.client.clone(),
    };
    Ok(LiveGuardrail::Vendor(Box::new(DynamoAiVendorHook {
        guard,
        base: base.clone(),
    })))
}
