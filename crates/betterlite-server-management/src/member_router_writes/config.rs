use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::complexity_config::keys::COMPLEXITY_ROUTER_CONFIG_KEYS;
use betterlite_router::tier_definitions::checks::ClassifierKind;

use super::body::text;
use super::error::MemberRouterError;

mod member_fields;
mod rules;

const TIERS_FIELD: &str = "tiers";
const CONFIGS_FIELD: &str = "tier_model_configs";
const CLASSIFIER_FIELD: &str = "classifier_type";
const SEMANTIC_FIELD: &str = "semantic_keyword_matching";
const LLM_CONFIG_FIELD: &str = "classifier_llm_config";
const JEV_FIELD: &str = "jev_classifier_config";
const PLUGINS_FIELD: &str = "plugins";
const CLASSIFIER_PLUGIN_FIELD: &str = "classifier_plugin";

const DEFAULT_TIERS: [(&str, &str); 4] = [
    ("SIMPLE", "gpt-4o-mini"),
    ("MEDIUM", "gpt-4o"),
    ("COMPLEX", "claude-sonnet-4-20250514"),
    ("REASONING", "claude-sonnet-4-20250514"),
];

const CLASSIFIER_KINDS: [(&str, ClassifierKind); 9] = [
    ("heuristic", ClassifierKind::Heuristic),
    ("heuristic_v2", ClassifierKind::HeuristicV2),
    ("llm", ClassifierKind::Llm),
    ("capability", ClassifierKind::Capability),
    ("llm_v2", ClassifierKind::LlmV2),
    ("custom", ClassifierKind::Custom),
    ("heuristic_first", ClassifierKind::HeuristicFirst),
    ("hybrid", ClassifierKind::Hybrid),
    ("jev", ClassifierKind::Jev),
];

type ParsedTier = (String, bool, Vec<(String, JsonObject)>);

type IncomingConfigs = Vec<(String, String, JsonObject)>;

fn invalid(location: &str) -> MemberRouterError {
    MemberRouterError::InvalidConfig {
        location: location.to_owned(),
    }
}

fn entry_params(fields: &JsonObject) -> Option<JsonObject> {
    match fields.get("litellm_params") {
        None | Some(Json::Null) => Some(JsonObject::new()),
        Some(Json::Object(params)) => Some(params.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_)) => None,
    }
}

fn parse_entry(value: &Json) -> Result<(String, JsonObject), MemberRouterError> {
    match value {
        Json::Text(name) => Ok((name.clone(), JsonObject::new())),
        Json::Object(_) => parse_object_entry(value),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => Err(invalid(TIERS_FIELD)),
    }
}

// tier_model_configs lists objects, where a tier also takes a bare model name
fn parse_object_entry(value: &Json) -> Result<(String, JsonObject), MemberRouterError> {
    let Json::Object(fields) = value else {
        return Err(invalid(CONFIGS_FIELD));
    };
    let name = text(fields.get("model_name"))
        .ok_or_else(|| invalid("model_name"))?
        .to_owned();
    let params = entry_params(fields).ok_or_else(|| invalid("litellm_params"))?;
    Ok((name, params))
}

fn parse_tier(value: &Json) -> Result<(bool, Vec<(String, JsonObject)>), MemberRouterError> {
    let items: Vec<&Json> = match value {
        Json::List(items) => items.iter().collect(),
        Json::Text(_) | Json::Object(_) => vec![value],
        Json::Null | Json::Bool(_) | Json::Number(_) => return Err(invalid(TIERS_FIELD)),
    };
    let listed = matches!(value, Json::List(_));
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let (model, params) = parse_entry(item)?;
        if entries
            .iter()
            .any(|(seen, _params): &(String, JsonObject)| seen == &model)
        {
            return Err(invalid(TIERS_FIELD));
        }
        entries.push((model, params));
    }
    Ok((listed, entries))
}

fn parse_tiers(raw: &JsonObject) -> Result<Option<Vec<ParsedTier>>, MemberRouterError> {
    let value = match raw.get(TIERS_FIELD) {
        None | Some(Json::Null) => return Ok(None),
        Some(value) => value,
    };
    let Json::Object(fields) = value else {
        return Err(invalid(TIERS_FIELD));
    };
    fields
        .iter()
        .map(|(name, tier)| {
            let (listed, entries) = parse_tier(tier)?;
            Ok((name.clone(), listed, entries))
        })
        .collect::<Result<Vec<ParsedTier>, MemberRouterError>>()
        .map(Some)
}

fn parse_configs(raw: &JsonObject) -> Result<Option<IncomingConfigs>, MemberRouterError> {
    let Some(value) = raw.get(CONFIGS_FIELD) else {
        return Ok(None);
    };
    let Json::Object(fields) = value else {
        if matches!(value, Json::Null) {
            return Ok(None);
        }
        return Err(invalid(CONFIGS_FIELD));
    };
    let mut entries = IncomingConfigs::new();
    for (tier, items) in fields {
        let Json::List(listed) = items else {
            return Err(invalid(CONFIGS_FIELD));
        };
        for item in listed {
            let (name, params) = parse_object_entry(item)?;
            entries.push((tier.clone(), name, params));
        }
    }
    Ok(Some(entries))
}

fn tiers_json(tiers: &[ParsedTier]) -> JsonObject {
    let mut values = JsonObject::new();
    for (name, listed, entries) in tiers {
        let names = entries.iter().map(|(model, _params)| model.clone());
        let value = if *listed {
            Json::List(names.map(Json::Text).collect())
        } else {
            Json::Text(names.into_iter().next().unwrap_or_default())
        };
        values.insert(name.clone(), value);
    }
    values
}

fn classifier_kind(raw: &JsonObject) -> Result<ClassifierKind, MemberRouterError> {
    let Some(value) = raw.get(CLASSIFIER_FIELD) else {
        return Ok(ClassifierKind::Heuristic);
    };
    let Json::Text(name) = value else {
        if matches!(value, Json::Null) {
            return Ok(ClassifierKind::Heuristic);
        }
        return Err(invalid(CLASSIFIER_FIELD));
    };
    CLASSIFIER_KINDS
        .iter()
        .find_map(|(spelling, kind)| (*spelling == name.as_str()).then_some(*kind))
        .ok_or_else(|| invalid(CLASSIFIER_FIELD))
}

// the tier entries LiteLLM's normalized config hands the generation-parameter check
fn effective_entries(
    tiers: Option<&[ParsedTier]>,
    configs: Option<&IncomingConfigs>,
) -> Vec<JsonObject> {
    let Some(present) = tiers else {
        return configs.map_or_else(Vec::new, |entries| {
            entries
                .iter()
                .map(|(_, _, params)| params.clone())
                .collect()
        });
    };
    let mut incoming: BTreeMap<(&str, &str), &JsonObject> = BTreeMap::new();
    if let Some(entries) = configs {
        for (tier, model, params) in entries {
            incoming.insert((tier.as_str(), model.as_str()), params);
        }
    }
    let mut effective = Vec::new();
    for (tier, _listed, entries) in present {
        for (model, params) in entries {
            let configured = incoming
                .get(&(tier.as_str(), model.as_str()))
                .copied()
                .unwrap_or(params);
            effective.push(configured.clone());
        }
    }
    effective
}

fn build_normalized(
    raw: &JsonObject,
    tiers: Option<&[ParsedTier]>,
    kind: ClassifierKind,
    semantic: bool,
) -> JsonObject {
    let mut normalized = JsonObject::new();
    for (key, value) in raw {
        if !matches!(value, Json::Null) {
            normalized.insert(key.clone(), value.clone());
        }
    }
    let resolved = tiers.map_or_else(
        || {
            JsonObject::from_iter(
                DEFAULT_TIERS.map(|(tier, model)| (tier.to_owned(), Json::Text(model.to_owned()))),
            )
        },
        tiers_json,
    );
    normalized.insert(TIERS_FIELD.to_owned(), Json::Object(resolved));
    normalized.insert(
        CLASSIFIER_FIELD.to_owned(),
        Json::Text(kind.name().to_owned()),
    );
    normalized.insert(SEMANTIC_FIELD.to_owned(), Json::Bool(semantic));
    normalized
}

// _MemberComplexityRouterConfig's member key set and its closed plugins
fn check_config_keys(raw: &JsonObject) -> Result<(), MemberRouterError> {
    for key in raw.keys() {
        if !COMPLEXITY_ROUTER_CONFIG_KEYS.contains(&key.as_str()) {
            return Err(invalid(key));
        }
    }
    for field in [PLUGINS_FIELD, CLASSIFIER_PLUGIN_FIELD] {
        if raw
            .get(field)
            .is_some_and(|value| !matches!(value, Json::Null))
        {
            return Err(invalid(field));
        }
    }
    Ok(())
}

// the classifier fields must agree with their kind, as the member config model demands
fn classifier_flags(raw: &JsonObject) -> Result<ClassifierKind, MemberRouterError> {
    let kind = classifier_kind(raw)?;
    let llm_config = matches!(raw.get(LLM_CONFIG_FIELD), Some(Json::Object(_)));
    let jev_config = raw
        .get(JEV_FIELD)
        .is_some_and(|value| !matches!(value, Json::Null));
    if (kind.uses_llm() && !llm_config)
        || kind == ClassifierKind::Custom
        || (kind == ClassifierKind::Jev) != jev_config
    {
        return Err(invalid(""));
    }
    Ok(kind)
}

// semantic_keyword_matching, which needs an embedding model and keyword rules when it is on
fn semantic_flag(raw: &JsonObject) -> Result<bool, MemberRouterError> {
    let semantic = match raw.get(SEMANTIC_FIELD) {
        None | Some(Json::Null) => false,
        Some(Json::Bool(flag)) => *flag,
        Some(Json::Text(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(invalid(SEMANTIC_FIELD));
        }
    };
    let embedding = matches!(raw.get("embedding_model"), Some(Json::Text(_)));
    let keyword_rules =
        matches!(raw.get("keyword_tier_rules"), Some(Json::List(items)) if !items.is_empty());
    if semantic && (!embedding || !keyword_rules) {
        return Err(invalid(""));
    }
    Ok(semantic)
}

// validate_member_auto_router_config: the member field set, the tier shapes and the per-tier generation settings
pub fn validate_member_config(raw: &JsonObject) -> Result<JsonObject, MemberRouterError> {
    check_config_keys(raw)?;
    let (tiers, configs) = (parse_tiers(raw)?, parse_configs(raw)?);
    member_fields::validate(raw)?;
    for params in effective_entries(tiers.as_deref(), configs.as_ref()) {
        rules::validate_params(&params)?;
    }
    rules::validate_jev(raw)?;
    let kind = classifier_flags(raw)?;
    let semantic = semantic_flag(raw)?;
    Ok(build_normalized(raw, tiers.as_deref(), kind, semantic))
}
