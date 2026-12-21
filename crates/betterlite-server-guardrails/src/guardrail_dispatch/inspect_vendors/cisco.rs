pub(super) mod config;
mod streaming;
use super::common::{
    BTreeSet, ClassBuildError, ClassPorts, GuardrailBase, GuardrailEventHooks, GuardrailFailure,
    GuardrailValue, HookFuture, IndexMap, InspectVendorError, LiveGuardrail, MOD, Object, POST,
    PRE, PreCallOutcome, STREAM, UserAPIKeyAuth, VendorHook, VendorStream, convert_json,
    detail_map, hook_identity, hook_moderation, hook_post_success, hook_pre_call,
    hook_streaming_iterator,
};
use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_guardrails::cisco_configuration::event_hooks::is_mcp_call_type;
use betterlite_guardrails::cisco_conversation::Fields;
use betterlite_guardrails::cisco_inspection::construct::CiscoInspectionGuardrail;
use betterlite_guardrails::cisco_inspection::hooks::{
    HookArgs, PostCallArgs, async_moderation_hook, async_post_call_success_hook,
    async_pre_call_hook,
};
use betterlite_guardrails::cisco_verdict_enforcement::api_error::{
    ApiErrorDetail, ApiErrorOutcome,
};
use betterlite_guardrails::cisco_verdict_enforcement::block_payload::BlockPayload;
use betterlite_guardrails::cisco_verdict_enforcement::finalize::FinalizeOutcome;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::third_party_init_a::cisco::CiscoArgs;
pub(crate) fn build(
    ports: &ClassPorts,
    args: &CiscoArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let guard = CiscoInspectionGuardrail::new(config::resolve(args, &*ports.environment)?)
        .map_err(InspectVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(CiscoHook {
        guard,
        base: base.clone(),
    })))
}
struct CiscoHook {
    guard: CiscoInspectionGuardrail,
    base: GuardrailBase,
}
impl CiscoHook {
    fn should_run(
        &self,
        data: &Object,
        event: GuardrailEventHooks,
    ) -> Result<bool, GuardrailFailure> {
        let result = self
            .base
            .should_run_guardrail(data, event, &BTreeSet::new());
        result.map_err(GuardrailFailure::from)
    }
    async fn inspect_data(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &mut Object,
        call_type: &str,
        during: bool,
    ) -> Result<(), GuardrailFailure> {
        let user_id = key.and_then(|credential| credential.request_quota_view().user_id);
        let mcp = is_mcp_call_type(Some(call_type));
        let event = match (during, mcp) {
            (true, true) => GuardrailEventHooks::DuringMcpCall,
            (true, false) => GuardrailEventHooks::DuringCall,
            (false, true) => GuardrailEventHooks::PreMcpCall,
            (false, false) => GuardrailEventHooks::PreCall,
        };
        let should_run = self.should_run(data, event)?;
        let mut fields = convert_json::<Fields, _>(data)?;
        let hook_args = HookArgs {
            call_type: Some(call_type),
            should_run,
            key_user_id: user_id,
        };
        let outcome = if during {
            async_moderation_hook(&self.guard, &mut fields, hook_args).await
        } else {
            async_pre_call_hook(&self.guard, &mut fields, hook_args).await
        };
        let result = outcome_failure(outcome);
        *data = convert_json(&fields)?;
        result
    }
}
impl VendorHook for CiscoHook {
    hook_identity!("CiscoAIDefenseGuardrail", PRE | MOD | POST | STREAM);
    hook_pre_call!(this, key, data, call_type, {
        this.inspect_data(Some(key), data, call_type, false).await
    });
    hook_moderation!(this, key, data, call_type, {
        this.inspect_data(key, data, call_type, true).await
    });
    hook_post_success!(this, key, data, response, {
        let user_id = key.and_then(|credential| credential.request_quota_view().user_id);
        let should_run = this.should_run(data, GuardrailEventHooks::PostCall)?;
        if !should_run || !matches!(&*response, GuardrailValue::Object(_)) {
            return Ok(None);
        }
        let mut response_fields = convert_json::<Fields, _>(&*response)?;
        let mut request_fields = convert_json::<Fields, _>(data)?;
        let hook_args = PostCallArgs {
            should_run,
            key_user_id: user_id,
        };
        let outcome = async_post_call_success_hook(
            &this.guard,
            &mut request_fields,
            &mut response_fields,
            hook_args,
        )
        .await;
        let result = outcome_failure(outcome);
        *data = convert_json(&request_fields)?;
        *response = GuardrailValue::Object(convert_json(&response_fields)?);
        result?;
        Ok(Some(response.clone()))
    });
    hook_streaming_iterator!(this, stream, {
        streaming::stream(&this.guard, &this.base, stream)
    });
}
fn outcome_failure(outcome: Option<FinalizeOutcome>) -> Result<(), GuardrailFailure> {
    match outcome {
        None
        | Some(
            FinalizeOutcome::Allow
            | FinalizeOutcome::Redacted(_)
            | FinalizeOutcome::Monitored
            | FinalizeOutcome::ApiError(ApiErrorOutcome::Unscanned),
        ) => Ok(()),
        Some(FinalizeOutcome::Blocked(payload)) => Err(GuardrailFailure::HttpObject {
            status: BlockPayload::STATUS_CODE,
            detail: detail_map(&payload)?,
        }),
        Some(FinalizeOutcome::ApiError(ApiErrorOutcome::Blocked(ApiErrorDetail {
            error,
            message,
            error_type,
        }))) => Err(GuardrailFailure::HttpObject {
            status: ApiErrorDetail::STATUS_CODE,
            detail: IndexMap::from([
                ("error".to_owned(), GuardrailValue::Text(error.to_owned())),
                ("message".to_owned(), GuardrailValue::Text(message)),
                ("error_type".to_owned(), GuardrailValue::Text(error_type)),
            ]),
        }),
    }
}
