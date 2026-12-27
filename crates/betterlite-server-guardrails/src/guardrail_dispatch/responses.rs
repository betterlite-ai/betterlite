use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::presidio_response::wire::ResponseBody;
use betterlite_guardrails::presidio_runtime::PresidioGuard;
use betterlite_guardrails::presidio_runtime::data::{store_request_data, to_request_data};
use betterlite_guardrails::xecguard_runtime::XecGuardGuard;
use serde_json::value::{RawValue, to_raw_value};

use super::scan_vendors::convert;

// the two Presidio hooks that read the response body and may rewrite it
#[derive(Clone, Copy)]
pub(super) enum PresidioStep<'call> {
    PostCall,
    Logging { call_type: &'call str },
}

pub(super) async fn presidio_response(
    guard: &PresidioGuard,
    data: &mut Object,
    body: &mut GuardrailValue,
    step: PresidioStep<'_>,
) -> Result<(), GuardrailFailure> {
    let mut parsed = ResponseBody::from_raw(raw_body(body)?)?;
    match step {
        PresidioStep::PostCall => guard.post_call_success(data, &mut parsed).await?,
        PresidioStep::Logging { call_type } => {
            guard
                .async_logging_hook(data, &mut parsed, call_type)
                .await?;
        }
    }
    // convert goes through serde_json's value, since arbitrary_precision makes GuardrailValue misread a float straight from text
    *body = convert(&*parsed.into_raw()?)?;
    Ok(())
}

// XecGuard's logging_only scan reads the logged kwargs and appends its entry to them
pub(super) async fn xecguard_logging(
    guard: &XecGuardGuard,
    kwargs: &mut Object,
    result: &GuardrailValue,
) -> Result<(), GuardrailFailure> {
    let mut request = to_request_data(kwargs)?;
    let parsed = ResponseBody::from_raw(raw_body(result)?)?;
    guard.async_logging_hook(&mut request, &parsed).await;
    store_request_data(kwargs, &request)?;
    Ok(())
}

fn raw_body(body: &GuardrailValue) -> Result<Box<RawValue>, GuardrailFailure> {
    to_raw_value(body).map_err(|error| GuardrailFailure::Http {
        status: 500,
        detail: error.to_string(),
    })
}
