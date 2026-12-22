use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailMessage;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::detect_vendor_error::DetectVendorError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::javelin::AppliedGuardrailsHeader;
use betterlite_guardrails::pangea::config::PangeaGuardrailParams;
use betterlite_guardrails::pangea::error::PangeaGuardrailError;
use betterlite_guardrails::pangea::hooks::{GuardrailResponse, PangeaGuardrail, RequestData};
use betterlite_guardrails::tool_permission_requests::header_mutation::record_applied_guardrail as record_applied;
use indexmap::IndexMap;

use super::super::scan_vendors::convert;
use super::super::vendor_hook::{HookFuture, SharedEnvironment, VendorHook};
use super::super::{live::LiveGuardrail, ports::ClassPorts};
use super::{POST, PRE, hook_identity, hook_post_success, hook_pre_call, response_object};

type BuildResult = Result<LiveGuardrail, ClassBuildError>;
type GuardResult = Result<(), GuardrailFailure>;

const COMPLETION_CALL_TYPES: [&str; 2] = ["text_completion", "atext_completion"];

struct PangeaHook {
    guard: PangeaGuardrail,
    base: GuardrailBase,
}

impl VendorHook for PangeaHook {
    hook_identity!("PangeaHandler", PRE | POST);
    hook_pre_call!(this, _key, data, call_type, {
        let base = &this.base;
        if base.should_run_guardrail(data, GuardrailEventHooks::PreCall, &BTreeSet::new())? {
            pangea_pre(&this.guard, data, call_type).await?;
        }
        Ok(())
    });
    hook_post_success!(this, _key, data, response, {
        let base = &this.base;
        if !base.should_run_guardrail(data, GuardrailEventHooks::PostCall, &BTreeSet::new())? {
            return Ok(None);
        }
        let Some(kind) = response_object(response) else {
            return Ok(None);
        };
        let choices = response_choices(response);
        let mut guard_response = match kind {
            "chat.completion" => GuardrailResponse::Model { choices },
            "text_completion" => GuardrailResponse::TextCompletion { choices },
            _ => return Ok(None),
        };
        let mut request = pangea_request(data)?;
        let transformed = {
            let mut applied = PangeaApplied(&mut *data);
            this.guard
                .async_post_call_success_hook(&mut request, &mut guard_response, &mut applied)
                .await
                .map_err(|error| pangea_failure(&error, &this.guard.guardrail_name))?
        };
        if !transformed {
            return Ok(None);
        }
        let replacement = match guard_response {
            GuardrailResponse::Model { choices: picked }
            | GuardrailResponse::TextCompletion { choices: picked } => picked,
        };
        set_response_choices(response, replacement)?;
        Ok(Some(response.clone()))
    });
}
pub(crate) fn build(ports: &ClassPorts, args: &LitellmParams, base: &GuardrailBase) -> BuildResult {
    let fields = &args.base.fields;
    let params = PangeaGuardrailParams {
        api_key: fields.api_key.clone(),
        api_base: fields.api_base.clone(),
        pangea_input_recipe: fields.pangea_input_recipe.clone(),
        pangea_output_recipe: fields.pangea_output_recipe.clone(),
    };
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let guard = PangeaGuardrail::new(
        base.settings.guardrail_name.clone(),
        params,
        &environment,
        ports.client.client.clone(),
    )
    .map_err(DetectVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(PangeaHook {
        guard,
        base: base.clone(),
    })))
}

struct PangeaApplied<'data>(&'data mut Object);

impl AppliedGuardrailsHeader for PangeaApplied<'_> {
    fn record_applied_guardrail(&mut self, guardrail_name: &str) {
        record_applied(self.0, guardrail_name);
    }
}
async fn pangea_pre(guard: &PangeaGuardrail, data: &mut Object, call_type: &str) -> GuardResult {
    let mut request = pangea_request(data)?;
    let transformed = {
        let mut applied = PangeaApplied(&mut *data);
        guard
            .async_pre_call_hook(&mut request, call_type, &mut applied)
            .await
            .map_err(|error| pangea_failure(&error, &guard.guardrail_name))?
    };
    if transformed {
        write_pangea_pre(data, &request, call_type)?;
    }
    Ok(())
}
fn pangea_request(data: &Object) -> Result<RequestData, GuardrailFailure> {
    let messages = match data.get("messages") {
        None | Some(GuardrailValue::Null) => None,
        Some(value) => Some(convert::<GuardrailValue, Vec<GuardrailMessage>>(value)?),
    };
    let prompt = match data.get("prompt") {
        None | Some(GuardrailValue::Null) => None,
        Some(value) => Some(value.clone()),
    };
    let tools = match data.get("tools") {
        None | Some(GuardrailValue::Null) => None,
        Some(value) => Some(value.clone()),
    };
    Ok(RequestData {
        messages,
        prompt,
        tools,
    })
}
fn write_pangea_pre(data: &mut Object, request: &RequestData, call_type: &str) -> GuardResult {
    if COMPLETION_CALL_TYPES.contains(&call_type) {
        if let Some(prompt) = &request.prompt {
            data.insert("prompt".to_owned(), prompt.clone());
        }
        return Ok(());
    }
    if let Some(messages) = &request.messages {
        let encoded = convert::<Vec<GuardrailMessage>, GuardrailValue>(messages)?;
        data.insert("messages".to_owned(), encoded);
    }
    Ok(())
}
fn response_choices(response: &GuardrailValue) -> Vec<GuardrailValue> {
    let GuardrailValue::Object(fields) = response else {
        return Vec::new();
    };
    match fields.get("choices") {
        Some(GuardrailValue::Array(choices)) => choices.clone(),
        _ => Vec::new(),
    }
}
fn set_response_choices(
    response: &mut GuardrailValue,
    choices: Vec<GuardrailValue>,
) -> GuardResult {
    let GuardrailValue::Object(fields) = response else {
        return Err(GuardrailFailure::Other(
            "the Pangea response is not an object".to_owned(),
        ));
    };
    fields.insert("choices".to_owned(), GuardrailValue::Array(choices));
    Ok(())
}
fn pangea_failure(error: &PangeaGuardrailError, guardrail_name: &str) -> GuardrailFailure {
    let detail = error.detail(guardrail_name);
    let mut fields = IndexMap::new();
    fields.insert(
        "error".to_owned(),
        GuardrailValue::Text(detail.error.to_owned()),
    );
    fields.insert(
        "guardrail_name".to_owned(),
        GuardrailValue::Text(detail.guardrail_name),
    );
    if let Some(exceptions) = detail.exceptions {
        fields.insert("exceptions".to_owned(), GuardrailValue::Text(exceptions));
    }
    GuardrailFailure::HttpObject {
        status: error.status_code().as_u16(),
        detail: fields,
    }
}
