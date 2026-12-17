mod call_response;
mod hook;
mod stream_flow;
mod stream_wire;
mod tests;
pub(crate) mod tokens;

use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::model_armor_error::ModelArmorBuildError;
use betterlite_guardrails::hook_initializers::model_armor::ModelArmorArgs;
use betterlite_guardrails::model_armor::config::{ModelArmorGuardrail, ModelArmorParams};
use betterlite_guardrails::model_armor::transport::ModelArmorTransport;
use betterlite_guardrails::model_armor::transport::project::ResolvedProject;

use self::hook::ModelArmorVendor;
use self::tokens::VertexArmorTokens;
use super::live::LiveGuardrail;
use super::ports::ClassPorts;

fn parse_project_id(
    value: Option<&GuardrailValue>,
) -> Result<Option<String>, ModelArmorBuildError> {
    match value {
        None | Some(GuardrailValue::Null) => Ok(None),
        Some(GuardrailValue::Text(text)) => Ok(Some(text.clone())),
        Some(
            GuardrailValue::Boolean(_)
            | GuardrailValue::SignedInteger(_)
            | GuardrailValue::UnsignedInteger(_)
            | GuardrailValue::Decimal(_)
            | GuardrailValue::Array(_)
            | GuardrailValue::Object(_),
        ) => Err(ModelArmorBuildError::ProjectId),
    }
}

fn parse_timeout(configured: Option<f64>) -> Result<Option<Duration>, ModelArmorBuildError> {
    let Some(seconds) = configured else {
        return Ok(None);
    };
    match Duration::try_from_secs_f64(seconds) {
        Ok(duration) => Ok(Some(duration)),
        Err(_invalid) => Err(ModelArmorBuildError::Timeout),
    }
}

fn build_guardrail(
    ports: &ClassPorts,
    args: &ModelArmorArgs,
    base: &GuardrailBase,
    project: Option<String>,
) -> Result<ModelArmorGuardrail, ClassBuildError> {
    let mut settings = base.settings.clone();
    settings.mask_request_content = args.mask_request_content.unwrap_or(false);
    settings.mask_response_content = args.mask_response_content.unwrap_or(false);
    settings.timeout = args.timeout;
    let guardrail = ModelArmorGuardrail::new(ModelArmorParams {
        template_id: args.template_id.clone(),
        project_id: project,
        location: args.location.clone(),
        credentials: args.credentials.clone(),
        api_endpoint: args.api_endpoint.clone(),
        sanitize_error_detail: Some(args.sanitize_error_detail),
        async_handler: Some(ports.client.client.clone()),
        build_client: Default::default,
        settings,
        strict_modes: ports.strict_modes,
    })
    .map_err(ModelArmorBuildError::from)?;
    Ok(guardrail)
}

fn build_transport(
    ports: &ClassPorts,
    args: &ModelArmorArgs,
    guardrail: &ModelArmorGuardrail,
    project: Option<String>,
    timeout: Option<Duration>,
) -> ModelArmorTransport<VertexArmorTokens> {
    let tokens = Arc::new(VertexArmorTokens::new(
        args.credentials.clone(),
        project.clone(),
        Arc::clone(&ports.vertex.clock),
        Arc::clone(&ports.vertex.executor),
        ports.client.tracker.clone(),
    ));
    ModelArmorTransport {
        template_id: args.template_id.clone(),
        project_id: project,
        location: guardrail.location.clone(),
        api_endpoint: args.api_endpoint.clone(),
        sanitize_error_detail: guardrail.sanitize_error_detail,
        timeout,
        client: ports.client.client.clone(),
        tokens,
        resolved_project: ResolvedProject::default(),
    }
}

pub(super) fn build(
    ports: &ClassPorts,
    args: &ModelArmorArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let project = parse_project_id(args.project_id.as_ref())?;
    let timeout = parse_timeout(args.timeout)?;
    let guardrail = build_guardrail(ports, args, base, project.clone())?;
    let transport = build_transport(ports, args, &guardrail, project, timeout);
    Ok(LiveGuardrail::Vendor(Box::new(ModelArmorVendor {
        guardrail,
        transport,
        fail_on_error: args.fail_on_error,
        skip_unscannable_attachments: args.skip_unscannable_attachments,
        sink: Arc::clone(&ports.sink),
        clock: Arc::clone(&ports.clock),
    })))
}
