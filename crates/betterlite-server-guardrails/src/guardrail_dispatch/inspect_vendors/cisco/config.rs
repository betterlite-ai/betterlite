use super::super::common::{DeserializeOwned, EnvironmentLookup, InspectVendorError, setting};
use crate::guardrail_dispatch::scan_vendors::mode_names;
use betterlite_config::sections::cisco_verdict_contracts::{
    Configured, FallbackAction, FlaggedAction, InspectionType, Rule,
};
use betterlite_guardrails::cisco_configuration::choice::{
    DEFAULT_TIMEOUT_SECONDS, TimeoutValue, coerce_timeout,
};
use betterlite_guardrails::cisco_configuration::event_hooks::{
    EventHookInput, infer_inspection_from_mode, normalize_event_hooks,
    warn_if_mode_surface_mismatch,
};
use betterlite_guardrails::third_party_init_a::cisco::{CiscoArgs, CiscoRule};
use secrecy::{ExposeSecret as _, SecretString};
const DEFAULT_API_BASE: &str = "https://us.api.inspect.aidefense.security.cisco.com";
const CHAT_PATH: &str = "/api/v1/inspect/chat";
const MCP_PATH: &str = "/api/v1/inspect/mcp";
const API_KEY_VAR: &str = "CISCO_AI_DEFENSE_API_KEY";
const API_BASE_VAR: &str = "CISCO_AI_DEFENSE_API_BASE";
const TYPE_VAR: &str = "CISCO_AI_DEFENSE_INSPECTION_TYPE";
const FLAGGED_VAR: &str = "CISCO_AI_DEFENSE_ON_FLAGGED_ACTION";
const FALLBACK_VAR: &str = "CISCO_AI_DEFENSE_FALLBACK_ON_ERROR";
const TIMEOUT_VAR: &str = "CISCO_AI_DEFENSE_TIMEOUT";
pub(crate) fn resolve(
    args: &CiscoArgs,
    environment: &dyn EnvironmentLookup,
) -> Result<Configured, InspectVendorError> {
    let configured = args
        .api_key
        .as_ref()
        .map(|secret| secret.expose_secret().as_str());
    let api_key = setting(configured, environment, API_KEY_VAR)
        .map(SecretString::from)
        .ok_or(InspectVendorError::CiscoMissingSecrets)?;
    let api_base = setting(args.api_base.as_deref(), environment, API_BASE_VAR)
        .unwrap_or_else(|| DEFAULT_API_BASE.to_owned());
    let inspection_type = resolve_inspection_type(args, environment);
    let inspect_path = resolve_path(args.inspect_path.as_deref(), inspection_type);
    let flagged_source = args
        .on_flagged_action
        .clone()
        .or_else(|| environment.lookup(FLAGGED_VAR));
    let flagged = choice(flagged_source, "on_flagged_action", FlaggedAction::Block);
    let fallback_on_error = args.fallback_on_error.unwrap_or_else(|| {
        let fallback_source = environment.lookup(FALLBACK_VAR);
        choice(fallback_source, "fallback_on_error", FallbackAction::Block)
    });
    let timeout = resolve_timeout(args.timeout, environment);
    Ok(Configured {
        guardrail_name: args.name.clone(),
        api_key,
        api_base: api_base.trim_end_matches('/').to_owned(),
        inspection_type,
        inspect_path,
        enabled_rules: resolve_rules(args),
        on_flagged_action: flagged,
        fallback_on_error,
        timeout,
        integration_profile_id: args.integration_profile_id.clone(),
        integration_profile_version: args.integration_profile_version.clone(),
        integration_tenant_id: args.integration_tenant_id.clone(),
        integration_type: args.integration_type.clone(),
    })
}
fn resolve_inspection_type(
    args: &CiscoArgs,
    environment: &dyn EnvironmentLookup,
) -> InspectionType {
    let type_source = environment.lookup(TYPE_VAR);
    let initial = args
        .inspection_type
        .unwrap_or_else(|| choice(type_source, "inspection_type", InspectionType::Chat));
    let hooks = normalize_event_hooks(Some(&EventHookInput::Many(mode_names(&args.event_hook))));
    let inferred = infer_inspection_from_mode(&hooks, initial);
    if inferred != initial {
        tracing::info!(
            guardrail = %args.name,
            inferred = ?inferred,
            configured = ?initial,
            "Cisco AI Defense: inferred inspection_type from MCP-only event_hook configuration"
        );
    }
    warn_if_mode_surface_mismatch(&args.name, inferred, &hooks);
    inferred
}
fn resolve_path(inspect_path: Option<&str>, inspection_type: InspectionType) -> String {
    match inspect_path.filter(|path| !path.is_empty()) {
        Some(path) if path.starts_with('/') => path.to_owned(),
        Some(path) => format!("/{path}"),
        None => match inspection_type {
            InspectionType::Chat => CHAT_PATH,
            InspectionType::Mcp => MCP_PATH,
        }
        .to_owned(),
    }
}
fn resolve_timeout(timeout: Option<f64>, environment: &dyn EnvironmentLookup) -> f64 {
    let coerced = match timeout {
        Some(seconds) => coerce_timeout(TimeoutValue::Number(seconds)),
        None => environment
            .lookup(TIMEOUT_VAR)
            .and_then(|text| coerce_timeout(TimeoutValue::Text(&text))),
    };
    coerced.unwrap_or(DEFAULT_TIMEOUT_SECONDS)
}
fn resolve_rules(args: &CiscoArgs) -> Vec<Rule> {
    args.enabled_rules
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|rule| match rule {
            CiscoRule::Name(name) => Rule {
                rule_name: Some(name.clone()),
                entity_types: Vec::new(),
                rule_id: None,
                classification: None,
            },
            CiscoRule::Entry(entry) => Rule {
                rule_name: entry.rule_name.clone(),
                entity_types: entry.entity_types.clone().unwrap_or_default(),
                rule_id: entry.rule_id.clone(),
                classification: entry.classification.clone(),
            },
        })
        .collect()
}
fn choice<T: DeserializeOwned>(value: Option<String>, key: &'static str, default: T) -> T {
    let Some(text) = value else {
        return default;
    };
    serde_json::to_string(&text)
        .ok()
        .and_then(|encoded| serde_json::from_str::<T>(&encoded).ok())
        .unwrap_or_else(|| {
            tracing::warn!(setting = key, value = %text, "Cisco AI Defense guardrail: invalid config value");
            default
        })
}
