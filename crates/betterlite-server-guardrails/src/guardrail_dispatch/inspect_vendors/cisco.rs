pub(super) mod config;
mod streaming;
use std::collections::BTreeSet;
use std::sync::Arc;

use super::super::vendor_hook::{HookFuture, VendorHook};
use super::super::{live::LiveGuardrail, ports::ClassPorts};
use super::super::{scan_vendors::convert, stream::VendorStream};
use super::hooks::{
    MOD, POST, PRE, STREAM, hook_identity, hook_post_success, hook_pre_call,
    hook_streaming_iterator,
};
use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::cisco_verdict_contracts::InspectionType;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::cisco_configuration::event_hooks::is_mcp_call_type;
use betterlite_guardrails::cisco_conversation::Fields;
use betterlite_guardrails::cisco_inspection::construct::CiscoInspectionGuardrail;
use betterlite_guardrails::cisco_inspection::hooks::{
    HookArgs, PostCallArgs, async_moderation_hook, async_post_call_success_hook,
    async_pre_call_hook,
};
use betterlite_guardrails::cisco_mcp_tool_hook::CiscoMcpToolHook;
use betterlite_guardrails::cisco_verdict_enforcement::api_error::{
    ApiErrorDetail, ApiErrorOutcome,
};
use betterlite_guardrails::cisco_verdict_enforcement::block_payload::BlockPayload;
use betterlite_guardrails::cisco_verdict_enforcement::finalize::FinalizeOutcome;
use betterlite_guardrails::guardrail_base::{GuardrailBase, failure::GuardrailFailure};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::inspect_vendor_error::InspectVendorError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::third_party_init_a::cisco::CiscoArgs;
use betterlite_logging::callback_logger::CallbackLogger;
use indexmap::IndexMap;
pub(crate) fn build(
    ports: &ClassPorts,
    args: &CiscoArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let configured = config::resolve(args, &*ports.environment)?;
    let inspection_type = configured.inspection_type;
    let guard =
        Arc::new(CiscoInspectionGuardrail::new(configured).map_err(InspectVendorError::from)?);
    // CiscoAIDefenseGuardrail mixes in the MCP tool hook, which the logging object's MCP walk reaches
    let tool_hook = Arc::new(CiscoMcpToolHook {
        guardrail: Arc::clone(&guard),
        selection: base.clone(),
    });
    Ok(LiveGuardrail::Vendor(Box::new(CiscoHook {
        guard,
        base: base.clone(),
        inspection_type,
        tool_hook,
    })))
}
struct CiscoHook {
    guard: Arc<CiscoInspectionGuardrail>,
    base: GuardrailBase,
    inspection_type: InspectionType,
    tool_hook: Arc<dyn CallbackLogger>,
}
impl CiscoHook {
    fn should_run(
        &self,
        data: &Object,
        event: GuardrailEventHooks,
    ) -> Result<bool, GuardrailFailure> {
        self.base
            .should_run_guardrail(data, event, &BTreeSet::new())
            .map_err(GuardrailFailure::from)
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
        let mut fields = convert::<Object, Fields>(data)?;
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
        *data = convert::<Fields, Object>(&fields)?;
        outcome_failure(outcome)
    }
}
impl VendorHook for CiscoHook {
    hook_identity!("CiscoAIDefenseGuardrail", PRE | MOD | POST | STREAM);
    hook_pre_call!(this, key, data, call_type, {
        this.inspect_data(Some(key), data, call_type, false).await
    });
    fn moderation<'call>(
        &'call self,
        key: Option<&'call UserAPIKeyAuth>,
        data: &'call mut Object,
        call_type: &'call str,
    ) -> HookFuture<'call, ()> {
        Box::pin(async move { self.inspect_data(key, data, call_type, true).await })
    }
    hook_post_success!(this, key, data, response, {
        let user_id = key.and_then(|credential| credential.request_quota_view().user_id);
        let should_run = this.should_run(data, GuardrailEventHooks::PostCall)?;
        if !should_run || !matches!(&*response, GuardrailValue::Object(_)) {
            return Ok(None);
        }
        let mut response_fields = convert::<GuardrailValue, Fields>(&*response)?;
        let mut request_fields = convert::<Object, Fields>(data)?;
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
        *data = convert::<Fields, Object>(&request_fields)?;
        *response = GuardrailValue::Object(convert::<Fields, Object>(&response_fields)?);
        outcome_failure(outcome)?;
        Ok(Some(response.clone()))
    });
    hook_streaming_iterator!(this, stream, {
        streaming::stream(&this.guard, &this.base, this.inspection_type, stream).await
    });

    fn callback_logger(&self) -> Option<Arc<dyn CallbackLogger>> {
        Some(Arc::clone(&self.tool_hook))
    }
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
            detail: convert::<BlockPayload, IndexMap<String, GuardrailValue>>(&payload)?,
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
