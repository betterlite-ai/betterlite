pub(super) mod config;
pub(super) mod convert;
pub(super) mod errors;
pub(super) mod masking;
mod streaming;
use super::common::{
    APPLY, BTreeMap, BTreeSet, ClassBuildError, ClassPorts, GuardrailApiInputs, GuardrailBase,
    GuardrailEventHooks, GuardrailInputType, GuardrailLogTarget, GuardrailValue, HookFuture,
    InspectVendorError, LiveGuardrail, Object, POST, PRE, PreCallOutcome, STREAM, UserAPIKeyAuth,
    VendorHook, VendorStream, convert_json, hook_apply_guardrail, hook_identity, hook_post_success,
    hook_pre_call, hook_streaming_iterator,
};
use super::errors::{object_failure, unified_failure};
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::panw_prisma_airs::audit::{Direction, GuardrailAudit};
use betterlite_guardrails::panw_prisma_airs::construct::PanwPrismaAirs;
use betterlite_guardrails::panw_prisma_airs::hooks::context::HookContext;
use betterlite_guardrails::panw_prisma_airs::hooks::response::CallResponse;
use betterlite_guardrails::panw_prisma_airs::hooks::{
    audit_bridge, gate, post_call::post_call_hook, pre_call::pre_call_hook,
};
use betterlite_guardrails::prisma_airs::inputs::Inputs;
use betterlite_guardrails::prisma_airs::unified::{self, ScanContext};
use betterlite_guardrails::prisma_airs_masking::Response as MaskingResponse;
use betterlite_guardrails::third_party_init_b::panw::PanwFolderArgs;
use uuid::Uuid;
fn hook_context<'context>(
    base: &'context GuardrailBase,
    suppressed: &'context BTreeSet<String>,
) -> HookContext<'context> {
    HookContext {
        selection: base,
        suppressed,
        new_id: Uuid::new_v4,
    }
}
pub(crate) fn build(
    ports: &ClassPorts,
    args: &PanwFolderArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let settings = config::resolve(args, &*ports.environment)?;
    let guard = PanwPrismaAirs::new(settings, &ports.tls).map_err(InspectVendorError::from)?;
    let hook = PanwHook {
        guard,
        guardrail_name: args.name.clone(),
        base: base.clone(),
    };
    Ok(LiveGuardrail::Vendor(Box::new(hook)))
}
struct PanwHook {
    guard: PanwPrismaAirs,
    guardrail_name: String,
    base: GuardrailBase,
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
        let context = hook_context(base, &suppressed);
        gate::should_run_guardrail(data, event, &context)
    }
    hook_pre_call!(this, _key, data, _call_type, {
        let suppressed = BTreeSet::new();
        let context = hook_context(&this.base, &suppressed);
        let mut audit = GuardrailAudit::default();
        let outcome = pre_call_hook(&this.guard, data, &mut audit, &context).await;
        outcome.map_err(|error| object_failure(error.status, &*error.detail))
    });
    hook_post_success!(this, _key, data, response, {
        if !matches!(&*response, GuardrailValue::Object(_)) {
            return Ok(None);
        }
        let mut model = convert_json::<MaskingResponse, _>(response)?;
        let suppressed = BTreeSet::new();
        let context = hook_context(&this.base, &suppressed);
        let mut audit = GuardrailAudit::default();
        let call = CallResponse::Model(&mut model);
        let outcome = post_call_hook(&this.guard, data, call, &mut audit, &context).await;
        outcome.map_err(|error| object_failure(error.status, &*error.detail))?;
        masking::merge_response(response, &model)?;
        Ok(Some(response.clone()))
    });
    hook_streaming_iterator!(this, stream, {
        streaming::stream(&this.guard, &this.base, stream)
    });
    hook_apply_guardrail!(this, inputs, data, input_type, log, {
        let mut scanned = convert_json::<Inputs, _>(&inputs)?;
        let mut request = convert::request_data(data);
        let logging = log
            .as_deref()
            .map(|target| convert::logging_object(data, Some(target)));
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
        convert::write_request_data(data, &request);
        audit_bridge::flush(data, &audit, &this.guardrail_name);
        match outcome {
            Ok(()) => Ok(convert::merge_inputs(inputs, &scanned)),
            Err(error) => Err(unified_failure(&error)),
        }
    });
}
