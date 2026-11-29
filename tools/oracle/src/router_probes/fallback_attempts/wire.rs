use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_router::router_predicates::JsonMap;
use serde::{Deserialize, Serialize};

// one scripted provider answer: a success or the probe's internal-server failure
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Step {
    Ok,
    Fail,
}

// the Python kwargs value the case names: acompletion, or afile_content for the file bucket
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Function {
    #[default]
    Acompletion,
    AfileContent,
}

impl Function {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Acompletion => "acompletion",
            Self::AfileContent => "afile_content",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Payload {
    pub(super) model: String,
    #[serde(default)]
    pub(super) chains: Vec<FallbackChainEntry>,
    pub(super) steps: Vec<Step>,
    #[serde(default)]
    pub(super) denied: Vec<String>,
    #[serde(default)]
    pub(super) over_budget: Vec<String>,
    #[serde(default)]
    pub(super) body: JsonMap,
    #[serde(default)]
    pub(super) record: Vec<String>,
    #[serde(default)]
    pub(super) original_function: Function,
    // omitted so the Python model's own default answers a case that names none, as the native one does
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) max_fallbacks: Option<i64>,
    #[serde(default)]
    pub(super) include_fallback_errors: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Fields {
    pub(super) calls: Vec<Call>,
    pub(super) access: Vec<String>,
    pub(super) budget: Vec<String>,
    pub(super) attempted: Option<i64>,
    pub(super) errors: Vec<ErrorField>,
    pub(super) error: Option<ErrorField>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Call {
    pub(super) group: String,
    pub(super) depth: Option<i64>,
    pub(super) max_fallbacks: Option<i64>,
    pub(super) original: Option<String>,
    pub(super) attempted: Option<i64>,
    pub(super) body: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ErrorField {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) code: Option<String>,
}
