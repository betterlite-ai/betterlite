use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::{
    GuardrailInputType, GuardrailMessage, GuardrailToolParam,
};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::{GuardrailFailure, ModifyResponseFailure};
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::third_party_init_b::rubrik::RubrikArgs;
use betterlite_logging::rubrik::tool_calls::ToolCallSource;
use betterlite_logging::rubrik_delivery::clock::{Clock, SystemClock};
use betterlite_logging::rubrik_delivery::config::{RubrikEventHook, RubrikInit, RubrikSettings};
use betterlite_logging::rubrik_delivery::logger::RubrikLogger;
use betterlite_logging::rubrik_delivery::transport::HttpTransport;
use betterlite_logging::rubrik_moderation::apply::apply_guardrail as apply_rubrik;
use betterlite_logging::rubrik_moderation::context::{
    LoggingObjectStash, RequestData as RubrikRequestData,
};
use betterlite_logging::rubrik_moderation::error::ModifyResponseException;
use betterlite_logging::rubrik_moderation::inputs::{GuardrailInputs, ModerationInputType};
use betterlite_models::decisions::Json;

use super::super::apply_vendors::APPLY_ONLY;
use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, VendorHook};
use super::{duration_from_seconds, json_failure, mode_names};
use crate::guardrails::callback_caps::traits::HookOverrides;

struct RubrikHook {
    logger: RubrikLogger,
}

fn rubrik_failure(exception: ModifyResponseException) -> GuardrailFailure {
    let ModifyResponseException {
        message,
        model,
        request_data,
        guardrail_name,
    } = exception;
    let encoded = match serde_json::to_value(&request_data.fields) {
        Ok(encoded) => encoded,
        Err(error) => return GuardrailFailure::Other(error.to_string()),
    };
    let fields: BTreeMap<String, GuardrailValue> = match serde_json::from_value(encoded) {
        Ok(fields) => fields,
        Err(error) => return GuardrailFailure::Other(error.to_string()),
    };
    GuardrailFailure::ModifyResponse(Box::new(ModifyResponseFailure {
        message,
        model,
        request_data: fields,
        guardrail_name: Some(guardrail_name),
        detection_info: BTreeMap::new(),
        original_response: None,
    }))
}

fn moderation_type(input_type: GuardrailInputType) -> ModerationInputType {
    match input_type {
        GuardrailInputType::Request => ModerationInputType::Request,
        GuardrailInputType::Response => ModerationInputType::Response,
    }
}

impl RubrikHook {
    async fn apply<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        let had_texts = inputs.texts.is_some();
        let had_messages = inputs.structured_messages.is_some();
        let original_images = inputs.images.clone();
        let original_tool_calls = inputs.tool_calls.clone();
        let original_stream = inputs.stream_holdback_chars.clone();
        let mut sources: Vec<ToolCallSource> = Vec::new();
        if let Some(calls) = &inputs.tool_calls {
            for call in calls {
                let encoded = serde_json::to_value(call).map_err(json_failure)?;
                let json: Json = serde_json::from_value(encoded).map_err(json_failure)?;
                sources.push(ToolCallSource::Raw(json));
            }
        }
        let structured_messages: Vec<Json> = match &inputs.structured_messages {
            None => Vec::new(),
            Some(messages) => {
                let mut converted: Vec<Json> = Vec::with_capacity(messages.len());
                for message in messages {
                    let encoded = serde_json::to_value(message).map_err(json_failure)?;
                    converted.push(serde_json::from_value(encoded).map_err(json_failure)?);
                }
                converted
            }
        };
        let tools: Option<Json> = match &inputs.tools {
            None => None,
            Some(tools) => {
                let encoded = serde_json::to_value(tools).map_err(json_failure)?;
                Some(serde_json::from_value(encoded).map_err(json_failure)?)
            }
        };
        let guard_inputs = GuardrailInputs {
            texts: inputs.texts.unwrap_or_default(),
            tool_calls: sources,
            structured_messages,
            model: inputs.model,
            tools,
        };
        let encoded = serde_json::to_value(&*data).map_err(json_failure)?;
        let fields = serde_json::from_value(encoded).map_err(json_failure)?;
        let mut request_data = RubrikRequestData {
            fields,
            logging_obj: LoggingObjectStash::Missing,
        };
        let returned = apply_rubrik(
            &self.logger,
            guard_inputs,
            &mut request_data,
            moderation_type(input_type),
            None,
        )
        .await
        .map_err(rubrik_failure)?;
        let texts = if returned.texts.is_empty() && !had_texts {
            None
        } else {
            Some(returned.texts)
        };
        let structured_messages: Option<Vec<GuardrailMessage>> =
            if returned.structured_messages.is_empty() {
                if had_messages { Some(Vec::new()) } else { None }
            } else {
                let mut converted: Vec<GuardrailMessage> =
                    Vec::with_capacity(returned.structured_messages.len());
                for message in &returned.structured_messages {
                    let encoded = serde_json::to_value(message).map_err(json_failure)?;
                    converted.push(serde_json::from_value(encoded).map_err(json_failure)?);
                }
                Some(converted)
            };
        let tools: Option<Vec<GuardrailToolParam>> = match returned.tools {
            None => None,
            Some(tools) => {
                let encoded = serde_json::to_value(&tools).map_err(json_failure)?;
                Some(serde_json::from_value(encoded).map_err(json_failure)?)
            }
        };
        Ok(GuardrailApiInputs {
            texts,
            images: original_images,
            tools,
            tool_calls: original_tool_calls,
            structured_messages,
            model: returned.model,
            stream_holdback_chars: original_stream,
        })
    }
}

impl VendorHook for RubrikHook {
    fn class_name(&self) -> &'static str {
        "RubrikLogger"
    }

    fn overrides(&self) -> HookOverrides {
        APPLY_ONLY
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
        _log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(self.apply(inputs, data, input_type))
    }
}

fn event_hook(args: &RubrikArgs) -> RubrikEventHook {
    let names = mode_names(&args.event_hook);
    if names.iter().any(|name| name == "pre_call") {
        RubrikEventHook::PreCall
    } else {
        RubrikEventHook::PostCall
    }
}

pub(super) fn build(
    ports: &ClassPorts,
    args: &RubrikArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let init = RubrikInit {
        api_key: args.api_key.clone(),
        api_base: args.api_base.clone(),
        event_hook: Some(event_hook(args)),
        default_on: Some(args.default_on),
        guardrail_name: Some(args.name.clone()),
        timeout: duration_from_seconds(args.timeout, "timeout")?,
        request_timeout: None,
    };
    let environment = &*ports.environment;
    let settings = RubrikSettings::resolve(&init, environment).map_err(ScanVendorError::from)?;
    let transport =
        HttpTransport::new(&ports.client.policy, &settings).map_err(ScanVendorError::from)?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let logger = RubrikLogger::new(&init, environment, Arc::new(transport), clock)
        .map_err(ScanVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(RubrikHook { logger })))
}
