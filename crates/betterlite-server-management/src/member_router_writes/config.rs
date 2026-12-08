use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::complexity_config::keys::COMPLEXITY_ROUTER_CONFIG_KEYS;
use betterlite_router::tier_definitions::checks::ClassifierKind;

use super::body::{object, text};
use super::error::MemberRouterError;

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

type ParsedTier = (String, bool, Vec<(String, JsonObject)>);

type IncomingConfigs = Vec<(String, String, JsonObject)>;

fn invalid(location: &str) -> MemberRouterError {
    MemberRouterError::InvalidConfig {
        location: location.to_owned(),
    }
}

// _MemberComplexityRouterConfig is extra=forbid, so a key outside the router config model is a member error
fn reject_unknown_keys(raw: &JsonObject) -> Result<(), MemberRouterError> {
    for key in raw.keys() {
        if !COMPLEXITY_ROUTER_CONFIG_KEYS.contains(&key.as_str()) {
            return Err(invalid(key));
        }
    }
    Ok(())
}

fn reject_plugins(raw: &JsonObject) -> Result<(), MemberRouterError> {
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

fn entry_params(fields: &JsonObject) -> Result<JsonObject, MemberRouterError> {
    match fields.get("litellm_params") {
        None | Some(Json::Null) => Ok(JsonObject::new()),
        Some(Json::Object(params)) => Ok(params.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_)) => {
            Err(invalid("litellm_params"))
        }
    }
}

fn parse_entry(value: &Json, allow_text: bool) -> Result<(String, JsonObject), MemberRouterError> {
    match value {
        Json::Text(name) if allow_text => Ok((name.clone(), JsonObject::new())),
        Json::Object(fields) => {
            let name = text(fields.get("model_name"))
                .ok_or_else(|| invalid("model_name"))?
                .to_owned();
            Ok((name, entry_params(fields)?))
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_) => {
            Err(invalid(TIERS_FIELD))
        }
    }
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
        let (model, params) = parse_entry(item, true)?;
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
    let Some(value) = raw.get(TIERS_FIELD) else {
        return Ok(None);
    };
    let Json::Object(fields) = value else {
        return match value {
            Json::Null => Ok(None),
            Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_) | Json::Object(_) => {
                Err(invalid(TIERS_FIELD))
            }
        };
    };
    let mut tiers = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        let (listed, entries) = parse_tier(value)?;
        tiers.push((name.clone(), listed, entries));
    }
    Ok(Some(tiers))
}

fn parse_configs(raw: &JsonObject) -> Result<Option<IncomingConfigs>, MemberRouterError> {
    let Some(value) = raw.get(CONFIGS_FIELD) else {
        return Ok(None);
    };
    let Json::Object(fields) = value else {
        return match value {
            Json::Null => Ok(None),
            Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_) | Json::Object(_) => {
                Err(invalid(CONFIGS_FIELD))
            }
        };
    };
    let mut entries = Vec::new();
    for (tier, items) in fields {
        let Json::List(items) = items else {
            return Err(invalid(CONFIGS_FIELD));
        };
        for item in items {
            let (model, params) = parse_entry(item, false)?;
            entries.push((tier.clone(), model, params));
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
    match raw.get(CLASSIFIER_FIELD) {
        None | Some(Json::Null) => Ok(ClassifierKind::Heuristic),
        Some(Json::Text(name)) => match name.as_str() {
            "heuristic" => Ok(ClassifierKind::Heuristic),
            "heuristic_v2" => Ok(ClassifierKind::HeuristicV2),
            "llm" => Ok(ClassifierKind::Llm),
            "capability" => Ok(ClassifierKind::Capability),
            "llm_v2" => Ok(ClassifierKind::LlmV2),
            "custom" => Ok(ClassifierKind::Custom),
            "heuristic_first" => Ok(ClassifierKind::HeuristicFirst),
            "hybrid" => Ok(ClassifierKind::Hybrid),
            "jev" => Ok(ClassifierKind::Jev),
            _ => Err(invalid(CLASSIFIER_FIELD)),
        },
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(invalid(CLASSIFIER_FIELD))
        }
    }
}

// the base model's classifier cross-field rules, which a member config still has to pass
fn validate_classifier(raw: &JsonObject, kind: ClassifierKind) -> Result<(), MemberRouterError> {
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
    Ok(())
}

fn semantic_flag(raw: &JsonObject) -> Result<bool, MemberRouterError> {
    match raw.get(SEMANTIC_FIELD) {
        None | Some(Json::Null) => Ok(false),
        Some(Json::Bool(flag)) => Ok(*flag),
        Some(Json::Text(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(invalid(SEMANTIC_FIELD))
        }
    }
}

fn validate_semantic(raw: &JsonObject, semantic: bool) -> Result<(), MemberRouterError> {
    let embedding = matches!(raw.get("embedding_model"), Some(Json::Text(_)));
    let rules =
        matches!(raw.get("keyword_tier_rules"), Some(Json::List(items)) if !items.is_empty());
    if semantic && (!embedding || !rules) {
        return Err(invalid(""));
    }
    Ok(())
}

// the tier entries LiteLLM's normalized config hands the generation-parameter check
fn effective_entries(
    tiers: Option<&[ParsedTier]>,
    configs: Option<&IncomingConfigs>,
) -> Vec<JsonObject> {
    let Some(tiers) = tiers else {
        return configs.map_or_else(Vec::new, |entries| {
            entries
                .iter()
                .map(|(_, _, params)| params.clone())
                .collect()
        });
    };
    let incoming: BTreeMap<(&str, &str), &JsonObject> =
        configs.map_or_else(BTreeMap::new, |entries| {
            entries
                .iter()
                .map(|(tier, model, params)| ((tier.as_str(), model.as_str()), params))
                .collect()
        });
    tiers
        .iter()
        .flat_map(|(tier, _listed, entries)| {
            entries.iter().map(move |(model, params)| {
                incoming
                    .get(&(tier.as_str(), model.as_str()))
                    .map_or_else(|| params.clone(), |merged| (*merged).clone())
            })
        })
        .collect()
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
    let tiers = tiers.map_or_else(
        || {
            JsonObject::from_iter(
                DEFAULT_TIERS.map(|(tier, model)| (tier.to_owned(), Json::Text(model.to_owned()))),
            )
        },
        tiers_json,
    );
    normalized.insert(TIERS_FIELD.to_owned(), Json::Object(tiers));
    normalized.insert(
        CLASSIFIER_FIELD.to_owned(),
        Json::Text(kind.name().to_owned()),
    );
    normalized.insert(SEMANTIC_FIELD.to_owned(), Json::Bool(semantic));
    normalized
}

// validate_member_auto_router_config: the member field set, the tier shapes and the per-tier generation settings
pub fn validate_member_auto_router_config(
    raw: &JsonObject,
) -> Result<JsonObject, MemberRouterError> {
    reject_unknown_keys(raw)?;
    reject_plugins(raw)?;
    let tiers = parse_tiers(raw)?;
    let configs = parse_configs(raw)?;
    for params in effective_entries(tiers.as_deref(), configs.as_ref()) {
        rules::validate_params(&params)?;
    }
    rules::validate_jev(raw)?;
    let kind = classifier_kind(raw)?;
    validate_classifier(raw, kind)?;
    let semantic = semantic_flag(raw)?;
    validate_semantic(raw, semantic)?;
    Ok(build_normalized(raw, tiers.as_deref(), kind, semantic))
}
