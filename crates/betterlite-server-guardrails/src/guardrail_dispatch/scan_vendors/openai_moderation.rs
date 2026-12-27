use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::hook_initializers::openai::OpenAiArgs;
use betterlite_guardrails::openai_moderation::error::ModerationError;
use betterlite_guardrails::openai_moderation::{
    Inputs as ModerationInputs, KeySources, ModerationModel, ModerationParams,
    OpenAiModerationGuardrail, RequestData as ModerationRequestData,
};
use betterlite_guardrails::unified_dispatch::flags::{
    STREAMING_END_OF_STREAM_ONLY, STREAMING_SAMPLING_RATE,
};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{base_builder, policy_builder};
use indexmap::IndexMap;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, SharedEnvironment};
use super::{ApplyVendor, VendorApply, convert, restore_inputs, timeout_param};

struct ModerationHook(OpenAiModerationGuardrail);

impl ApplyVendor for ModerationHook {
    const CLASS: &'static str = "OpenAIModerationGuardrail";

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(self.0.streaming_end_of_stream_only),
            ),
            (
                STREAMING_SAMPLING_RATE.to_owned(),
                GuardrailValue::UnsignedInteger(u64::from(self.0.streaming_sampling_rate)),
            ),
        ])
    }

    fn apply<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        _input_type: GuardrailInputType,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move {
            let guard_inputs: ModerationInputs = convert(&inputs)?;
            let mut request_data: ModerationRequestData = convert(&*data)?;
            let outcome = self
                .0
                .apply_guardrail(guard_inputs, &mut request_data)
                .await;
            let updated: Object = convert(&request_data)?;
            *data = updated;
            let returned = outcome.map_err(|error| moderation_failure(&error))?;
            let restored: GuardrailApiInputs = convert(&returned)?;
            Ok(restore_inputs(restored, &inputs))
        })
    }
}
fn moderation_failure(error: &ModerationError) -> GuardrailFailure {
    let status = error.status_code().as_u16();
    let text = error.to_string();
    let Some(detail) = error.detail() else {
        return GuardrailFailure::Http {
            status,
            detail: text,
        };
    };
    let mut object = IndexMap::new();
    object.insert(
        "error".to_owned(),
        GuardrailValue::Text(detail.error.to_owned()),
    );
    if let Some(details) = detail.details {
        object.insert(
            "details".to_owned(),
            GuardrailValue::Text(details.to_owned()),
        );
    }
    if let Some(result) = detail.moderation_result {
        let value = match convert(result) {
            Ok(value) => value,
            Err(failure) => return failure,
        };
        object.insert("moderation_result".to_owned(), value);
    }
    GuardrailFailure::HttpObject {
        status,
        detail: object,
    }
}
pub(super) fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}
pub(super) fn moderation_model(
    value: Option<&str>,
) -> Result<Option<ModerationModel>, ScanVendorError> {
    match value {
        None => Ok(None),
        Some("omni-moderation-latest") => Ok(Some(ModerationModel::OmniModerationLatest)),
        Some("text-moderation-latest") => Ok(Some(ModerationModel::TextModerationLatest)),
        Some(other) => Err(ScanVendorError::InvalidParam {
            field: "model",
            detail: other.to_owned(),
        }),
    }
}
pub(super) fn sampling_rate(value: Option<i64>) -> Result<Option<u32>, ScanVendorError> {
    let Some(rate) = value else {
        return Ok(None);
    };
    u32::try_from(rate)
        .map(Some)
        .map_err(|source| ScanVendorError::OutOfRange {
            field: "streaming_sampling_rate",
            value: rate,
            source,
        })
}

pub(in crate::guardrail_dispatch) async fn build(
    ports: &ClassPorts,
    args: &OpenAiArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let params = ModerationParams {
        guardrail_name: args.guardrail_name.clone(),
        api_key: args.api_key.clone(),
        api_base: args.api_base.clone(),
        model: moderation_model(args.model.as_deref())?,
        streaming_end_of_stream_only: args.streaming_end_of_stream_only,
        streaming_sampling_rate: sampling_rate(args.streaming_sampling_rate)?,
        timeout: timeout_param(args.extras.0.get("timeout"), "timeout")?,
    };
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let builder = policy_builder(
        base_builder(),
        &ports.client.policy,
        TransportLimits::DEFAULT,
    );
    let keys = KeySources {
        environment: &environment,
        global_keys: ports.global_keys.clone(),
        secrets: &ports.secrets,
    };
    let guard = OpenAiModerationGuardrail::new(params, keys, builder, unix_now)
        .await
        .map_err(ScanVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(VendorApply(
        ModerationHook(guard),
    ))))
}
