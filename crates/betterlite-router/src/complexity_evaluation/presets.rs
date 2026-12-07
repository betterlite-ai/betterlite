use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::complexity_evaluation::Attribution;
use crate::complexity_evaluation::error::EvaluationError;

const BUNDLED_PRESETS: &str = include_str!("fixtures/autorouter_presets.json");

#[must_use]
pub fn attribution() -> Attribution {
    Attribution {
        source: "litellm/proxy/public_endpoints/autorouter_presets.json".to_owned(),
        version: "1.105.1".to_owned(),
        commit: "d665dc1a6315847fcad6cc2c1264ceb47c06abce".to_owned(),
    }
}

// LiteLLM's AutoRouterPresetTiers: extra="forbid", so exactly the four built-in tiers
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE", deny_unknown_fields)]
pub struct PresetTiers {
    pub simple: Vec<String>,
    pub medium: Vec<String>,
    pub complex: Vec<String>,
    pub reasoning: Vec<String>,
}

impl PresetTiers {
    #[must_use]
    pub fn to_json(&self) -> Json {
        let mut tiers = IndexMap::new();
        tiers.insert("SIMPLE".to_owned(), models(&self.simple));
        tiers.insert("MEDIUM".to_owned(), models(&self.medium));
        tiers.insert("COMPLEX".to_owned(), models(&self.complex));
        tiers.insert("REASONING".to_owned(), models(&self.reasoning));
        Json::Object(tiers)
    }
}

fn models(names: &[String]) -> Json {
    Json::List(names.iter().map(|name| Json::Text(name.clone())).collect())
}

// LiteLLM's AutoRouterPresetConfig: tiers is typed and every other key passes through untouched
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetConfig {
    pub tiers: PresetTiers,
    #[serde(flatten)]
    pub extra: IndexMap<String, Json>,
}

impl PresetConfig {
    #[must_use]
    pub fn to_json(&self) -> Json {
        let mut fields = IndexMap::new();
        fields.insert("tiers".to_owned(), self.tiers.to_json());
        for (key, value) in &self.extra {
            fields.insert(key.clone(), value.clone());
        }
        Json::Object(fields)
    }
}

// LiteLLM's AutoRouterPresetRecord: extra="allow", so a newer catalog still serves its new keys
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRouterPreset {
    pub label: String,
    pub description: String,
    pub complexity_router_config: PresetConfig,
    #[serde(flatten)]
    pub extra: IndexMap<String, Json>,
}

pub type PresetCatalog = IndexMap<String, AutoRouterPreset>;

pub fn bundled_presets() -> Result<PresetCatalog, EvaluationError> {
    serde_json::from_str::<PresetCatalog>(BUNDLED_PRESETS)
        .map_err(|source| EvaluationError::Presets { source })
}
