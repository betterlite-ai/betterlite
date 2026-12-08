use betterlite_config::sections::request_setup::Settings as RequestSetupSettings;
use betterlite_models::decisions::Json;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use indexmap::IndexMap;

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_destination::RequestData;
use crate::api::request_guardrail_policy::{
    GuardrailMetadata, GuardrailPolicyService, GuardrailPolicySettings, GuardrailPrincipal,
    RequestGuardrailPolicyInput,
};
use crate::api::request_intake::input::IntakePrincipal;
use crate::api::request_metadata_safety::metadata::MetadataField;
use crate::api::request_model_overrides::{
    OverridesPrincipal, RequestModelOverridesInput, RequestModelOverridesService,
};
use crate::api::request_principal_metadata::Metadata;

use super::error::RequestSetupError;
use super::input::{ClientAddress, RequestSetupInput, RequestSetupResult};

const MODEL_FIELD: &str = "model";
const POLICIES_FIELD: &str = "policies";
const GUARDRAILS_FIELD: &str = "guardrails";
const GUARDRAIL_CONFIG_FIELD: &str = "guardrail_config";
const INCLUDE_GUARDRAIL_RESPONSE_FIELD: &str = "include_guardrail_response";
const REQUESTER_IP_KEY: &str = "requester_ip_address";
const GUARDRAILS_KEY: &str = "guardrails";
const POLICIES_KEY: &str = "policies";

// add_litellm_data_to_request's tail over the intake result: the forwarded-for address, guardrails from
// key/team/project metadata and policies, then the model aliases, credential overrides and enforced params
pub struct RequestSetup<'service> {
    pub settings: &'service RequestSetupSettings,
    pub overrides: &'service RequestModelOverridesService,
    pub policies: &'service PolicyRegistry,
    pub attachments: &'service AttachmentRegistry,
    pub limits: ApiLimits,
}

impl RequestSetup<'_> {
    pub fn run(
        &self,
        mut input: RequestSetupInput,
    ) -> Result<RequestSetupResult, RequestSetupError> {
        restore_tail(&mut input.data, &input.source, input.metadata_variable_name);
        self.apply_requester_ip(&mut input.data, &input.client, input.metadata_variable_name);
        let excluded_policies = self.apply_guardrails(
            &mut input.data,
            &input.principal,
            input.metadata_variable_name,
        )?;
        self.apply_model_overrides(&mut input.data, &input.principal)?;
        Ok(RequestSetupResult {
            data: input.data,
            excluded_policies,
        })
    }

    // general_settings.use_x_forwarded_for is exactly true for the header; absent, null and false use the client
    fn apply_requester_ip(
        &self,
        data: &mut RequestData,
        client: &ClientAddress,
        slot: MetadataField,
    ) {
        let address = match (
            self.settings.use_x_forwarded_for == Some(true),
            client.forwarded_for.as_deref(),
        ) {
            (true, Some(forwarded)) => forwarded.to_owned(),
            (true, None) | (false, Some(_)) | (false, None) => {
                client.client_host.clone().unwrap_or_default()
            }
        };
        if let Some(Json::Object(bucket)) = data.get_mut(slot.as_str()) {
            bucket.insert(REQUESTER_IP_KEY.to_owned(), Json::Text(address));
        }
    }

    fn apply_guardrails(
        &self,
        data: &mut RequestData,
        principal: &IntakePrincipal,
        slot: MetadataField,
    ) -> Result<Vec<String>, RequestSetupError> {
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
        let resolved = GuardrailPolicyService {
            policies: self.policies,
            attachments: self.attachments,
            settings: GuardrailPolicySettings {
                premium_user: true,
                limits: self.limits,
            },
        }
        .resolve(&input)?;
        *data = resolved.data;
        Ok(resolved.excluded_policies)
    }

    fn apply_model_overrides(
        &self,
        data: &mut RequestData,
        principal: &IntakePrincipal,
    ) -> Result<(), RequestSetupError> {
        // the diagnostic LiteLLM prints after the alias rewrite and before the credential copy
        tracing::debug!("[PROXY] returned data from litellm_pre_call_utils: {data:?}");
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
        *data = self.overrides.apply(&input)?.data;
        Ok(())
    }
}

// the intake tail runs once with empty registries, so the tail fields it consumed come back from the
// caller's body and the guardrails it appended are cut off; the stages below then run exactly once
fn restore_tail(data: &mut RequestData, source: &RequestData, slot: MetadataField) {
    for field in [
        MODEL_FIELD,
        POLICIES_FIELD,
        GUARDRAILS_FIELD,
        GUARDRAIL_CONFIG_FIELD,
        INCLUDE_GUARDRAIL_RESPONSE_FIELD,
    ] {
        match source.get(field) {
            Some(value) => {
                data.insert(field.to_owned(), value.clone());
            }
            None => {
                data.shift_remove(field);
            }
        }
    }
    truncate_appended_guardrails(data, source, slot);
}

fn truncate_appended_guardrails(data: &mut RequestData, source: &RequestData, slot: MetadataField) {
    let Some(Json::List(given)) = source.get(GUARDRAILS_FIELD) else {
        return;
    };
    let Some(Json::Object(bucket)) = data.get_mut(slot.as_str()) else {
        return;
    };
    let Some(Json::List(stored)) = bucket.get_mut(GUARDRAILS_FIELD) else {
        return;
    };
    let keep = stored.len().saturating_sub(given.len());
    stored.truncate(keep);
}

fn guardrail_metadata(metadata: Option<&Metadata>) -> GuardrailMetadata {
    let mut resolved = GuardrailMetadata::default();
    let Some(value) = metadata else {
        return resolved;
    };
    if let Some(Json::List(guardrails)) = value.get(GUARDRAILS_KEY) {
        resolved.guardrails = text_list(guardrails);
    }
    if let Some(Json::List(policies)) = value.get(POLICIES_KEY) {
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

fn text_map(value: Option<&Json>) -> IndexMap<String, String> {
    let Some(Json::Object(fields)) = value else {
        return IndexMap::new();
    };
    fields
        .iter()
        .filter_map(|(name, entry)| match entry {
            Json::Text(text) => Some((name.clone(), text.clone())),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect()
}
