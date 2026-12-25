use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::{
    GuardrailInputType, GuardrailMessage, GuardrailToolParam,
};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::{GuardrailFailure, ModifyResponseFailure};
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::third_party_init_b::rubrik::RubrikArgs;
use betterlite_guardrails::unified_dispatch::flags::{
    // ast-grep-ignore: no-long-names
    STREAMING_BUFFER_UNTIL_MODERATED,
    STREAMING_END_OF_STREAM_ONLY,
};
use betterlite_logging::argilla_logging::logger::SeededRandom;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::rubrik::tool_calls::ToolCallSource;
use betterlite_logging::rubrik_delivery::clock::SystemClock;
use betterlite_logging::rubrik_delivery::config::{RubrikEventHook, RubrikInit, RubrikSettings};
use betterlite_logging::rubrik_delivery::logger::RubrikLogger;
use betterlite_logging::rubrik_delivery::transport::HttpTransport;
use betterlite_logging::rubrik_event_logging::callback::RubrikCallback;
use betterlite_logging::rubrik_moderation::apply::apply_guardrail as apply_rubrik;
use betterlite_logging::rubrik_moderation::context::{
    LoggingObjectStash, RequestData as RubrikRequestData,
};
use betterlite_logging::rubrik_moderation::error::ModifyResponseException;
use betterlite_logging::rubrik_moderation::inputs::{GuardrailInputs, ModerationInputType};
use betterlite_models::decisions::Json;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::HookFuture;
use super::{ApplyVendor, VendorApply, convert, duration_from_seconds, mode_names};

struct RubrikHook {
    logger: Arc<RubrikLogger>,
    events: Arc<dyn CallbackLogger>,
}

fn rubrik_failure(exception: ModifyResponseException) -> GuardrailFailure {
    let ModifyResponseException {
        message,
        model,
        request_data,
        guardrail_name,
    } = exception;
    let fields: BTreeMap<String, GuardrailValue> = match convert(&request_data.fields) {
        Ok(fields) => fields,
        Err(failure) => return failure,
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
const fn moderation_type(input_type: GuardrailInputType) -> ModerationInputType {
    match input_type {
        GuardrailInputType::Request => ModerationInputType::Request,
        GuardrailInputType::Response => ModerationInputType::Response,
    }
}
fn rubrik_inputs(inputs: GuardrailApiInputs) -> Result<GuardrailInputs, GuardrailFailure> {
    let sources: Vec<ToolCallSource> = inputs
        .tool_calls
        .iter()
        .flatten()
        .map(|call| convert(call).map(ToolCallSource::Raw))
        .collect::<Result<_, _>>()?;
    let structured_messages: Result<Vec<Json>, _> = inputs
        .structured_messages
        .iter()
        .flatten()
        .map(convert)
        .collect();
    let tools: Option<Json> = inputs.tools.as_ref().map(convert).transpose()?;
    Ok(GuardrailInputs {
        texts: inputs.texts.unwrap_or_default(),
        tool_calls: sources,
        structured_messages: structured_messages?,
        model: inputs.model,
        tools,
    })
}
fn restored_inputs(
    returned: GuardrailInputs,
    original: &GuardrailApiInputs,
) -> Result<GuardrailApiInputs, GuardrailFailure> {
    let texts = if returned.texts.is_empty() && original.texts.is_none() {
        None
    } else {
        Some(returned.texts)
    };
    let structured_messages: Option<Vec<GuardrailMessage>> =
        if returned.structured_messages.is_empty() {
            original.structured_messages.as_ref().map(|_| Vec::new())
        } else {
            let messages: Result<Vec<GuardrailMessage>, _> =
                returned.structured_messages.iter().map(convert).collect();
            Some(messages?)
        };
    let tools: Option<Vec<GuardrailToolParam>> =
        returned.tools.as_ref().map(convert).transpose()?;
    Ok(GuardrailApiInputs {
        texts,
        images: original.images.clone(),
        tools,
        tool_calls: original.tool_calls.clone(),
        structured_messages,
        model: returned.model,
        stream_holdback_chars: original.stream_holdback_chars.clone(),
    })
}
impl ApplyVendor for RubrikHook {
    const CLASS: &'static str = "RubrikLogger";

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        let stream = self.logger.settings.stream;
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(stream.end_of_stream_only),
            ),
            (
                // ast-grep-ignore: no-long-names
                STREAMING_BUFFER_UNTIL_MODERATED.to_owned(),
                GuardrailValue::Boolean(stream.buffer_until_moderated),
            ),
        ])
    }

    fn apply<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move {
            let original = inputs.clone();
            let guard_inputs = rubrik_inputs(inputs)?;
            let fields = convert(&*data)?;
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
            restored_inputs(returned, &original)
        })
    }

    fn callback_logger(&self) -> Option<Arc<dyn CallbackLogger>> {
        Some(Arc::clone(&self.events))
    }
}
pub(in crate::guardrail_dispatch) fn build(
    ports: &ClassPorts,
    args: &RubrikArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let hook = if mode_names(&args.event_hook)
        .iter()
        .any(|name| name == "pre_call")
    {
        RubrikEventHook::PreCall
    } else {
        RubrikEventHook::PostCall
    };
    let init = RubrikInit {
        api_key: args.api_key.clone(),
        api_base: args.api_base.clone(),
        event_hook: Some(hook),
        default_on: Some(args.default_on),
        guardrail_name: Some(args.name.clone()),
        timeout: duration_from_seconds(args.timeout, "timeout")?,
        request_timeout: None,
    };
    let environment = &*ports.environment;
    let settings = RubrikSettings::resolve(&init, environment).map_err(ScanVendorError::from)?;
    let transport =
        HttpTransport::new(&ports.client.policy, &settings).map_err(ScanVendorError::from)?;
    let rubrik = RubrikLogger::new(
        &init,
        environment,
        Arc::new(transport),
        Arc::new(SystemClock),
    )
    .map_err(ScanVendorError::from)?;
    let logger = Arc::new(rubrik);
    let random = StdRng::try_from_rng(&mut SysRng).map_err(ScanVendorError::from)?;
    let generator = Mutex::new(random);
    let events = Arc::new(RubrikCallback {
        logger: Arc::clone(&logger),
        random: Arc::new(SeededRandom { generator }),
    });
    let vendor = RubrikHook { logger, events };
    Ok(LiveGuardrail::Vendor(Box::new(VendorApply(vendor))))
}
