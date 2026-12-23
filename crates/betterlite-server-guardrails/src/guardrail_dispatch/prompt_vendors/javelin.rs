use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup;
use betterlite_guardrails::javelin::error::JavelinError;
use betterlite_guardrails::javelin::{
    AppliedGuardrailsHeader, JavelinGuardrail, JavelinGuardrailParams, initialize_guardrail,
};
use betterlite_prompts::message_content::Message;
use indexmap::IndexMap;

use super::super::collected::Collected;
use super::{
    ClassBuildError, ClassPorts, DEFAULT_TIMEOUT, GuardrailBase, GuardrailFailure, GuardrailValue,
    HookFuture, LiveGuardrail, Object, PRE, PreCall, PreCallOutcome, PromptVendorError,
    UserAPIKeyAuth, VendorHook, convert, hook_identity, hook_pre_call, optional_duration,
    record_applied_guardrail as record_applied, should_run,
};

struct JavelinVendorHook {
    guard: Arc<JavelinGuardrail>,
    base: GuardrailBase,
}

impl VendorHook for JavelinVendorHook {
    hook_identity!("JavelinGuardrail", PRE);
    hook_pre_call!(this, _key, data, _call_type, {
        if should_run(&this.base, &*data, PreCall)? {
            let parsed = match data.get("messages") {
                None | Some(GuardrailValue::Null) => None,
                Some(value) => Some(convert::<GuardrailValue, Vec<Message>>(value)?),
            };
            if let Some(messages) = parsed {
                let mut applied = JavelinApplied(&mut *data);
                this.guard
                    .async_pre_call_hook(Some(messages.as_slice()), &mut applied)
                    .await
                    .map_err(javelin_failure)?;
            }
        }
        Ok(())
    });
}

struct JavelinApplied<'data>(&'data mut Object);

impl AppliedGuardrailsHeader for JavelinApplied<'_> {
    fn record_applied_guardrail(&mut self, guardrail_name: &str) {
        record_applied(&mut *self.0, guardrail_name);
    }
}

fn javelin_failure(error: JavelinError) -> GuardrailFailure {
    match error {
        JavelinError::Rejected {
            reject_prompt,
            javelin_guardrail_response,
        } => {
            let converted: GuardrailValue = match convert(&javelin_guardrail_response) {
                Ok(value) => value,
                Err(failure) => return failure,
            };
            let detail = IndexMap::from([
                (
                    "error".to_owned(),
                    GuardrailValue::Text("Violated guardrail policy".to_owned()),
                ),
                ("javelin_guardrail_response".to_owned(), converted),
                (
                    "reject_prompt".to_owned(),
                    GuardrailValue::Text(reject_prompt),
                ),
            ]);
            GuardrailFailure::HttpObject {
                status: 500_u16,
                detail,
            }
        }
        other @ (JavelinError::InvalidApiKeyHeader { .. }
        | JavelinError::InvalidApplicationHeader { .. }
        | JavelinError::Timeout { .. }
        | JavelinError::Request { .. }
        | JavelinError::HttpStatus { .. }
        | JavelinError::ResponseTooLarge { .. }
        | JavelinError::ResponseJson { .. }) => GuardrailFailure::Http {
            status: 500_u16,
            detail: other.to_string(),
        },
    }
}

fn extra_text(
    extra: &BTreeMap<String, GuardrailValue>,
    field: &'static str,
) -> Result<Option<String>, PromptVendorError> {
    let Some(value) = extra.get(field) else {
        return Ok(None);
    };
    convert::<GuardrailValue, Option<String>>(value)
        .map_err(|_| PromptVendorError::InvalidParam(field, "expected a string".to_owned()))
}

fn extra_object(
    extra: &BTreeMap<String, GuardrailValue>,
    field: &'static str,
) -> Result<Option<BTreeMap<String, GuardrailValue>>, PromptVendorError> {
    let Some(value) = extra.get(field) else {
        return Ok(None);
    };
    convert::<GuardrailValue, Option<BTreeMap<String, GuardrailValue>>>(value)
        .map_err(|_| PromptVendorError::InvalidParam(field, "expected an object".to_owned()))
}

pub(crate) fn build(
    ports: &ClassPorts,
    args: &LitellmParams,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let fields = &args.base.fields;
    let extra = &args.base.extra.0;
    let timeout = optional_duration(fields.timeout, "timeout")?.unwrap_or(DEFAULT_TIMEOUT);
    let params = JavelinGuardrailParams {
        api_key: fields.api_key.clone(),
        api_base: fields.api_base.clone(),
        api_version: extra_text(extra, "api_version")?,
        default_on: fields.default_on,
        guardrail_name: Some(base.settings.guardrail_name.clone().unwrap_or_default()),
        javelin_guard_name: fields.guard_name.clone(),
        metadata: extra_object(extra, "metadata")?,
        config: extra_object(extra, "config")?,
        application: extra_text(extra, "application")?,
    };
    let secrets: &dyn SecretLookup = ports.secrets.as_ref();
    let mut collected = Collected::<JavelinGuardrail>(None);
    let guard = initialize_guardrail(
        params,
        secrets,
        ports.client.client.clone(),
        timeout,
        &mut collected,
    )
    .map_err(PromptVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(JavelinVendorHook {
        guard,
        base: base.clone(),
    })))
}
