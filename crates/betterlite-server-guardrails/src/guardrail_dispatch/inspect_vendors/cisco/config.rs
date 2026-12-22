use crate::guardrail_dispatch::scan_vendors::mode_names;
use betterlite_config::loader::EnvironmentLookup;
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
use betterlite_guardrails::guardrail_registry::classes::inspect_vendor_error::InspectVendorError;
use betterlite_guardrails::third_party_init_a::cisco::{CiscoArgs, CiscoRule};
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::DeserializeOwned;
const DEFAULT_API_BASE: &str = "https://us.api.inspect.aidefense.security.cisco.com";
const API_KEY_VAR: &str = "CISCO_AI_DEFENSE_API_KEY";
const API_BASE_VAR: &str = "CISCO_AI_DEFENSE_API_BASE";
pub(crate) fn resolve(
    args: &CiscoArgs,
    env: &dyn EnvironmentLookup,
) -> Result<Configured, InspectVendorError> {
    let configured_key = args
        .api_key
        .as_ref()
        .map(secrecy::ExposeSecret::expose_secret);
    let env_key = env.lookup(API_KEY_VAR).filter(|entry| !entry.is_empty());
    let key = configured_key
        .filter(|secret| !secret.is_empty())
        .map(str::to_owned)
        .or(env_key);
    let api_key = key
        .map(SecretString::from)
        .ok_or(InspectVendorError::CiscoMissingSecrets)?;
    let configured_base = args.api_base.as_deref().filter(|text| !text.is_empty());
    let env_base = env.lookup(API_BASE_VAR).filter(|base| !base.is_empty());
    let base = configured_base.map(str::to_owned).or(env_base);
    let api_base = base.unwrap_or_else(|| DEFAULT_API_BASE.to_owned());
    let inspection_type = resolve_inspection_type(args, env);
    let mut source = args.on_flagged_action.clone();
    source = source.or_else(|| env.lookup("CISCO_AI_DEFENSE_ON_FLAGGED_ACTION"));
    Ok(Configured {
        guardrail_name: args.name.clone(),
        api_key,
        api_base: api_base.trim_end_matches('/').to_owned(),
        inspection_type,
        inspect_path: resolve_path(args.inspect_path.as_deref(), inspection_type),
        enabled_rules: resolve_rules(args),
        on_flagged_action: choice(source, "on_flagged_action", FlaggedAction::Block),
        fallback_on_error: args.fallback_on_error.unwrap_or_else(|| {
            let fallback_source = env.lookup("CISCO_AI_DEFENSE_FALLBACK_ON_ERROR");
            choice(fallback_source, "fallback_on_error", FallbackAction::Block)
        }),
        timeout: resolve_timeout(args.timeout, env),
        integration_profile_id: args.integration_profile_id.clone(),
        integration_profile_version: args.integration_profile_version.clone(),
        integration_tenant_id: args.integration_tenant_id.clone(),
        integration_type: args.integration_type.clone(),
    })
}
fn resolve_inspection_type(args: &CiscoArgs, env: &dyn EnvironmentLookup) -> InspectionType {
    let type_source = env.lookup("CISCO_AI_DEFENSE_INSPECTION_TYPE");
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
    match inspect_path.filter(|candidate| !candidate.is_empty()) {
        Some(path) if path.starts_with('/') => path.to_owned(),
        Some(relative) => format!("/{relative}"),
        None => match inspection_type {
            InspectionType::Chat => "/api/v1/inspect/chat",
            InspectionType::Mcp => "/api/v1/inspect/mcp",
        }
        .to_owned(),
    }
}
fn resolve_timeout(timeout: Option<f64>, env: &dyn EnvironmentLookup) -> f64 {
    timeout
        .map_or_else(
            || {
                env.lookup("CISCO_AI_DEFENSE_TIMEOUT")
                    .and_then(|text| coerce_timeout(TimeoutValue::Text(&text)))
            },
            |seconds| coerce_timeout(TimeoutValue::Number(seconds)),
        )
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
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
fn choice<T>(value: Option<String>, key: &'static str, default: T) -> T
where
    T: DeserializeOwned,
{
    let Some(text) = value else {
        return default;
    };
    let serialized = serde_json::to_string(&text).ok();
    let parsed = serialized.and_then(|encoded| serde_json::from_str::<T>(&encoded).ok());
    parsed.unwrap_or_else(|| {
        tracing::warn!(setting = key, value = %text, "Cisco AI Defense guardrail: invalid config value");
        default
    })
}
