use std::collections::BTreeMap;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::cooldown_decisions::Raw as CooldownView;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::retry_policy::policy::RetryPolicy;
use betterlite_router::static_eligibility::environment::active_in_environment;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_sdk::router_completion::RouterSettings;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;

use super::convert::{
    BooleanValue, ConvertError, FieldValue, ListValue, NumberValue, OBJECT, ObjectValue, field,
    object_text,
};

pub(super) mod entries;
pub(super) mod parse;
mod retry;

const TIMEOUT: &str = "timeout";

struct TimeoutValue;

impl FieldValue for TimeoutValue {
    type Output = Json;
    const EXPECTED: &'static str = "a number or a string";

    fn parse(value: &Json) -> Option<Self::Output> {
        // The SDK defaults retain the caller's representation even when config resolves a string.
        (matches!(value, Json::Text(_)) || NumberValue::parse(value).is_some())
            .then(|| value.clone())
    }
}

pub(crate) struct RouterConfig {
    pub(crate) config: Config,
    pub(crate) parts: RouterParts,
    pub(crate) settings: RouterSettings,
    pub(crate) routing_strategy: RoutingStrategy,
    pub(crate) retry_policy: Option<RetryPolicy>,
    pub(crate) environment: BTreeMap<String, String>,
}

pub(crate) fn parse_with_environment(
    text: &str,
    environment: BTreeMap<String, String>,
) -> Result<RouterConfig, ConvertError> {
    let (fields, cooldowns) = read_settings(text)?;
    let entries = entries::model_entries(&fields)?;
    let strategy = parse::routing_strategy(&fields)?;
    let lists = parse::fallback_lists(&fields)?;
    let timeout = field::<TimeoutValue>(&fields, TIMEOUT)?.unwrap_or(Json::Null);
    let mut config = parse::load_config(&fields, &entries, strategy, &environment)?;
    if let Some(view) = cooldowns {
        let policy = view
            .convert(&environment)
            .map_err(|error| ConvertError::Config(Box::new(error)))?;
        let section = &mut config.sections.cooldown_decisions;
        section.disable_cooldowns = policy.disable_cooldowns;
        section.allowed_fails_policy = policy.allowed_fails_policy;
        section.default_allowed_fails = policy.default_allowed_fails;
        section.allowed_fails = policy.allowed_fails;
    }
    let settings = parse::sdk_settings(&fields, &config, timeout, lists)?;
    let retry_policy = retry::retry_policy(&fields)?;
    let mut parts = router_parts(entries, &config, &settings, &environment);
    resolve_entries(&mut parts, &fields)?;
    Ok(RouterConfig {
        config,
        parts,
        settings,
        routing_strategy: strategy,
        retry_policy,
        environment,
    })
}

fn router_parts(
    entries: Vec<ModelEntry>,
    config: &Config,
    settings: &RouterSettings,
    environment: &BTreeMap<String, String>,
) -> RouterParts {
    RouterParts {
        entries,
        generated_ids: Vec::new(),
        settings: config.router_settings.as_ref().clone(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: Vec::new(),
        cache_responses: settings.cache_responses,
        environment: environment.clone(),
        construction: RouterConstruction::read(&SecretLookup::environment_only(), environment),
        timezones: TimeZoneDatabase::from_env(),
    }
}

fn resolve_entries(parts: &mut RouterParts, fields: &JsonObject) -> Result<(), ConvertError> {
    let current = parts.construction.environment.as_deref();
    // SDK requests have no environment. Only consume selectors already matched on the native copy.
    for entry in &mut parts.entries {
        if matches!(active_in_environment(&entry.model_info, current), Ok(true)) {
            entry.model_info.shift_remove("supported_environments");
        }
    }
    let Some(keys) = field::<ListValue>(fields, "generated_ids")? else {
        return Ok(());
    };
    let invalid = ConvertError::Field {
        field: "generated_ids",
        expected: "one string or null per native model_list entry",
    };
    if keys.len() != parts.entries.len() {
        return Err(invalid);
    }
    for key in keys {
        parts.generated_ids.push(match key {
            Json::Null => None,
            Json::Text(id) => Some(id),
            Json::Number(_) | Json::Bool(_) | Json::Object(_) | Json::List(_) => {
                return Err(invalid);
            }
        });
    }
    Ok(())
}

const DISABLE: &str = "disable_cooldowns";
const POLICY: &str = "allowed_fails_policy";
const GLOBAL: &str = "litellm_allowed_fails";
const ALLOWED: &str = "allowed_fails";

fn read_settings(text: &str) -> Result<(JsonObject, Option<CooldownView>), ConvertError> {
    match parse::read_settings(text) {
        Err(ConvertError::UnknownSetting(key))
            if matches!(key.as_str(), DISABLE | POLICY | GLOBAL) => {}
        other => return other.map(|fields| (fields, None)),
    }
    let mut fields = object_text(text, "the settings", OBJECT)?;
    let disabled = field::<BooleanValue>(&fields, DISABLE)?;
    let policy = field::<ObjectValue>(&fields, POLICY)?;
    let _global = field::<NumberValue>(&fields, GLOBAL)?;
    fields.shift_remove(DISABLE);
    fields.shift_remove(POLICY);
    let global = fields.shift_remove(GLOBAL);
    let base = serde_json::to_string(&fields).map_err(|source| ConvertError::Encode { source })?;
    let validated = parse::read_settings(&base)?;
    let mut router = JsonObject::new();
    if let Some(flag) = disabled {
        router.insert(DISABLE.to_owned(), Json::Bool(flag));
    }
    if let Some(limits) = policy {
        router.insert(POLICY.to_owned(), Json::Object(limits));
    }
    if let Some(allowed) = parse::present(&validated, ALLOWED) {
        router.insert(ALLOWED.to_owned(), allowed.clone());
    }
    let view = cooldown_view(router, global)?;
    Ok((validated, Some(view)))
}

fn cooldown_view(router: JsonObject, global: Option<Json>) -> Result<CooldownView, ConvertError> {
    let mut document = JsonObject::new();
    document.insert("router_settings".to_owned(), Json::Object(router));
    if let Some(value) = global {
        let settings = JsonObject::from([(ALLOWED.to_owned(), value)]);
        document.insert("litellm_settings".to_owned(), Json::Object(settings));
    }
    let text =
        serde_json::to_string(&document).map_err(|source| ConvertError::Encode { source })?;
    let (view, ignored) =
        CooldownView::parse(&text).map_err(|error| ConvertError::Config(Box::new(error)))?;
    if let Some(key) = ignored.into_iter().next() {
        return Err(ConvertError::UnknownSetting(key));
    }
    Ok(view)
}
