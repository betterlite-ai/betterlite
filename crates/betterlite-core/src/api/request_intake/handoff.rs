use betterlite_models::decisions::Json;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_destination::RequestData;
use crate::api::request_guardrail_policy::error::RequestGuardrailPolicyError;
use crate::api::request_guardrail_policy::{
    GuardrailMetadata, GuardrailPolicyService, GuardrailPolicySettings, GuardrailPrincipal,
    RequestGuardrailPolicyInput,
};
use crate::api::request_metadata_safety::metadata::MetadataField;
use crate::api::request_model_overrides::{
    OverridesPrincipal, RequestModelOverridesInput, RequestModelOverridesService,
};
use crate::api::request_principal_metadata::Metadata;
use crate::api::request_setup_options::SetupDiagnostic;

use super::error::RequestIntakeError;
use super::input::{IntakePrincipal, text_map};
use super::settings::{IntakeClock, IntakeEvent, IntakeSetup};

const SUCCESS_CALLBACK_KEY: &str = "success_callback";
const FAILURE_CALLBACK_KEY: &str = "failure_callback";
const TRUSTED_CALLBACK_VARS_FIELD: &str = "litellm_trusted_callback_vars";
const DISABLED_CALLBACKS_KEY: &str = "litellm_disabled_callbacks";
const GUARDRAILS_KEY: &str = "guardrails";
const POLICIES_KEY: &str = "policies";
const PROXY_PRE_CALL_SERVICE: &str = "proxy_pre_call";
const ADD_DATA_CALL_TYPE: &str = "add_litellm_data_to_request";

pub(super) struct Handoff<'input> {
    pub data: &'input mut RequestData,
    pub slot: MetadataField,
    pub principal: &'input IntakePrincipal,
    pub setup: &'input IntakeSetup,
    pub overrides: &'input RequestModelOverridesService,
    pub policies: &'input PolicyRegistry,
    pub attachments: &'input AttachmentRegistry,
    pub limits: ApiLimits,
    pub clock: &'input dyn IntakeClock,
    pub diagnostics: &'input mut Vec<SetupDiagnostic>,
    pub start_time: f64,
}

#[derive(Debug)]
pub(super) struct HandoffOutcome {
    pub excluded_policies: Vec<String>,
    pub event: IntakeEvent,
}

#[derive(Clone, Copy)]
struct GuardrailServices<'registry> {
    policies: &'registry PolicyRegistry,
    attachments: &'registry AttachmentRegistry,
    limits: ApiLimits,
}

pub(super) fn finish_handoff(input: Handoff<'_>) -> Result<HandoffOutcome, RequestIntakeError> {
    let Handoff {
        data,
        slot,
        principal,
        setup,
        overrides,
        policies,
        attachments,
        limits,
        clock,
        diagnostics,
        start_time,
    } = input;
    apply_callback_settings(data, principal, setup, diagnostics)?;
    apply_disabled_callbacks(data, &principal.facts.metadata);
    let excluded_policies = move_guardrails(
        data,
        slot,
        principal,
        GuardrailServices {
            policies,
            attachments,
            limits,
        },
    )?;
    apply_model_overrides(data, principal, overrides)?;
    tracing::debug!(
        model = ?data.get("model"),
        "[PROXY] returned data from litellm_pre_call_utils"
    );
    let end_time = clock.now_seconds();
    Ok(HandoffOutcome {
        excluded_policies,
        event: intake_event(start_time, end_time, principal.parent_otel_span.clone()),
    })
}

fn intake_event(start_time: f64, end_time: f64, parent_otel_span: Option<Json>) -> IntakeEvent {
    IntakeEvent {
        service: PROXY_PRE_CALL_SERVICE,
        call_type: ADD_DATA_CALL_TYPE,
        // float operators are denied; mul_add computes the same bits as end_time - start_time
        duration_seconds: start_time.mul_add(-1.0, end_time),
        start_time,
        end_time,
        parent_otel_span,
    }
}

fn apply_callback_settings(
    data: &mut RequestData,
    principal: &IntakePrincipal,
    setup: &IntakeSetup,
    diagnostics: &mut Vec<SetupDiagnostic>,
) -> Result<(), RequestIntakeError> {
    let Some(callbacks) = setup.dynamic_logging_settings(&principal.facts, diagnostics)? else {
        return Ok(());
    };
    data.insert(
        SUCCESS_CALLBACK_KEY.to_owned(),
        Json::List(
            callbacks
                .success_callback
                .iter()
                .cloned()
                .map(Json::Text)
                .collect(),
        ),
    );
    data.insert(
        FAILURE_CALLBACK_KEY.to_owned(),
        Json::List(
            callbacks
                .failure_callback
                .iter()
                .cloned()
                .map(Json::Text)
                .collect(),
        ),
    );
    let mut trusted = IndexMap::new();
    for (key, value) in &callbacks.callback_vars {
        data.insert(key.clone(), Json::Text(value.expose_secret().to_owned()));
        trusted.insert(key.clone(), Json::Text(value.expose_secret().to_owned()));
    }
    data.insert(
        TRUSTED_CALLBACK_VARS_FIELD.to_owned(),
        Json::Object(trusted),
    );
    Ok(())
}

fn apply_disabled_callbacks(data: &mut RequestData, metadata: &Metadata) {
    let Some(Json::List(disabled)) = metadata.get(DISABLED_CALLBACKS_KEY) else {
        return;
    };
    if disabled.is_empty() {
        return;
    }
    data.insert(
        DISABLED_CALLBACKS_KEY.to_owned(),
        Json::List(disabled.clone()),
    );
}

fn move_guardrails(
    data: &mut RequestData,
    slot: MetadataField,
    principal: &IntakePrincipal,
    services: GuardrailServices<'_>,
) -> Result<Vec<String>, RequestGuardrailPolicyError> {
    let facts = &principal.facts;
    let input = RequestGuardrailPolicyInput {
        data: data.clone(),
        principal: GuardrailPrincipal {
            team_alias: facts.team_alias.clone(),
            key_alias: facts.key_alias.clone(),
        },
        key_metadata: guardrail_metadata(Some(&facts.metadata)),
        team_metadata: guardrail_metadata(facts.team_metadata.as_ref()),
        project_metadata: guardrail_metadata(facts.project_metadata.as_ref()),
        metadata_variable_name: slot.as_str().to_owned(),
    };
    let service = GuardrailPolicyService {
        policies: services.policies,
        attachments: services.attachments,
        settings: GuardrailPolicySettings {
            premium_user: true,
            limits: services.limits,
        },
    };
    let resolved = service.resolve(&input)?;
    *data = resolved.data;
    Ok(resolved.excluded_policies)
}

fn apply_model_overrides(
    data: &mut RequestData,
    principal: &IntakePrincipal,
    overrides: &RequestModelOverridesService,
) -> Result<(), RequestIntakeError> {
    let facts = &principal.facts;
    let input = RequestModelOverridesInput {
        data: data.clone(),
        principal: OverridesPrincipal {
            team_id: facts.team_id.clone(),
            team_model_aliases: text_map(principal.team_model_aliases.as_ref()),
            aliases: text_map(principal.aliases.as_ref()),
            metadata: Some(facts.metadata.clone()),
            team_metadata: facts.team_metadata.clone(),
            project_metadata: facts.project_metadata.clone(),
        },
        premium_user: true,
    };
    let resolved = overrides.apply(&input)?;
    *data = resolved.data;
    Ok(())
}

fn guardrail_metadata(metadata: Option<&Metadata>) -> GuardrailMetadata {
    let mut resolved = GuardrailMetadata::default();
    let Some(metadata_value) = metadata else {
        return resolved;
    };
    if let Some(Json::List(guardrails)) = metadata_value.get(GUARDRAILS_KEY) {
        resolved.guardrails = text_list(guardrails);
    }
    if let Some(Json::List(policies)) = metadata_value.get(POLICIES_KEY) {
        resolved.policies = text_list(policies);
    }
    resolved
}

fn text_list(items: &[Json]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect()
}
