pub(super) mod config;
pub(super) mod convert;
pub(super) mod errors;
pub(super) mod masking;
mod streaming;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::inspect_vendor_error::InspectVendorError;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::panw_prisma_airs::audit::{Direction, GuardrailAudit};
use betterlite_guardrails::panw_prisma_airs::construct::PanwPrismaAirs;
use betterlite_guardrails::panw_prisma_airs::hooks::{
    audit_bridge, context::HookContext, gate, post_call::post_call_hook, pre_call::pre_call_hook,
    response::CallResponse,
};
use betterlite_guardrails::prisma_airs::inputs::Inputs;
use betterlite_guardrails::prisma_airs::unified::{self, ScanContext};
use betterlite_guardrails::prisma_airs_masking::Response as MaskingResponse;
use betterlite_guardrails::third_party_init_b::panw::PanwFolderArgs;
use uuid::Uuid;

use self::convert as request_convert;
use self::errors::{object_failure, unified_failure};
use super::super::vendor_hook::{HookFuture, VendorHook};
use super::super::{live::LiveGuardrail, ports::ClassPorts};
use super::super::{scan_vendors::convert, stream::VendorStream};
use super::hooks::{
    APPLY, POST, PRE, STREAM, hook_apply_guardrail, hook_identity, hook_post_success,
    hook_pre_call, hook_streaming_iterator,
};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
pub(crate) fn build(
    ports: &ClassPorts,
    args: &PanwFolderArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let settings = config::resolve(args, &*ports.environment)?;
    let guard = PanwPrismaAirs::new(settings, &ports.tls).map_err(InspectVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(PanwHook {
        guard,
        guardrail_name: args.name.clone(),
        base: base.clone(),
        clock: Arc::clone(&ports.clock),
    })))
}
struct PanwHook {
    guard: PanwPrismaAirs,
    guardrail_name: String,
    base: GuardrailBase,
    clock: Arc<dyn InvocationClock>,
}
impl VendorHook for PanwHook {
    hook_identity!("PanwPrismaAirsHandler", APPLY | PRE | POST | STREAM);
    fn should_run_guardrail(
        &self,
        base: &GuardrailBase,
        data: &Object,
        event: GuardrailEventHooks,
    ) -> Result<bool, GuardrailSelectionError> {
        let suppressed = BTreeSet::new();
        let context = HookContext {
            selection: base,
            suppressed: &suppressed,
            new_id: Uuid::new_v4,
        };
        gate::should_run_guardrail(data, event, &context)
    }
    hook_pre_call!(this, _key, data, _call_type, {
        let suppressed = BTreeSet::new();
        let context = HookContext {
            selection: &this.base,
            suppressed: &suppressed,
            new_id: Uuid::new_v4,
        };
        let mut audit = GuardrailAudit::default();
        let outcome = pre_call_hook(&this.guard, data, &mut audit, &context).await;
        outcome.map_err(|error| object_failure(error.status, &*error.detail))
    });
    hook_post_success!(this, _key, data, response, {
        if !matches!(&*response, GuardrailValue::Object(_)) {
            return Ok(None);
        }
        let mut model = convert::<GuardrailValue, MaskingResponse>(response)?;
        let suppressed = BTreeSet::new();
        let context = HookContext {
            selection: &this.base,
            suppressed: &suppressed,
            new_id: Uuid::new_v4,
        };
        let mut audit = GuardrailAudit::default();
        let call = CallResponse::Model(&mut model);
        let outcome = post_call_hook(&this.guard, data, call, &mut audit, &context).await;
        outcome.map_err(|error| object_failure(error.status, &*error.detail))?;
        masking::merge_response(response, &model)?;
        Ok(Some(response.clone()))
    });
    hook_streaming_iterator!(this, stream, {
        streaming::stream(&this.guard, &this.base, this.clock.as_ref(), stream).await
    });
    hook_apply_guardrail!(this, inputs, data, input_type, log, {
        let mut scanned = convert::<GuardrailApiInputs, Inputs>(&inputs)?;
        let mut request = request_convert::request_data(data);
        let logging = log
            .as_deref()
            .map(|target| request_convert::logging_object(data, Some(target)));
        let direction = match input_type {
            GuardrailInputType::Request => Direction::Request,
            GuardrailInputType::Response => Direction::Response,
        };
        let (servers, names) = (BTreeMap::new(), BTreeMap::new());
        let mut audit = GuardrailAudit::default();
        let mut context = ScanContext {
            request_data: &mut request,
            input_type: direction,
            logging_obj: logging.as_ref(),
            servers_by_id: &servers,
            names_by_tool: &names,
            new_id: Uuid::new_v4,
        };
        let outcome =
            unified::apply_guardrail(&this.guard, &mut scanned, &mut context, &mut audit).await;
        request_convert::write_request_data(data, &request);
        audit_bridge::flush(data, &audit, &this.guardrail_name);
        outcome
            .map(|()| request_convert::merge_inputs(inputs, &scanned))
            .map_err(|error| unified_failure(&error))
    });
}
