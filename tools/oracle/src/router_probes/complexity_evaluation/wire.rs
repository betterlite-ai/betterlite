use betterlite_router::complexity_scoring::tier::ComplexityTier;
use betterlite_router::fuse_presets::FusePresetCatalog;
use betterlite_server_ops::public_endpoints::router_presets::catalog::{
    AutoRouterPresetRecord, PresetCatalog,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Function {
    Classifications,
    Accuracy,
    Report,
    Classify,
    Presets,
    Preset,
    FuseCatalog,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Payload {
    pub(super) function: Function,
    #[serde(default)]
    pub(super) prompt: Option<String>,
    #[serde(default)]
    pub(super) system_prompt: Option<String>,
    #[serde(default)]
    pub(super) preset_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Fields {
    pub(super) cases: Option<Vec<CaseRecord>>,
    pub(super) accuracy: Option<AccuracyRecord>,
    pub(super) report: Option<ReportOutput>,
    pub(super) classification: Option<ClassificationOutput>,
    #[serde(rename = "presets")]
    pub(super) catalogs: Option<PresetCatalog>,
    pub(super) preset: Option<AutoRouterPresetRecord>,
    pub(super) fuse_catalog: Option<FusePresetCatalog>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CaseRecord {
    pub(super) case: usize,
    pub(super) description: String,
    pub(super) prompt: String,
    pub(super) expected: String,
    pub(super) actual: String,
    pub(super) score: String,
    pub(super) signals: Vec<String>,
    pub(super) acceptable: Option<Vec<ComplexityTier>>,
    pub(super) exact: bool,
    pub(super) acceptable_pass: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AccuracyRecord {
    pub(super) exact_matches: usize,
    pub(super) passed: usize,
    pub(super) total: usize,
    pub(super) acceptable_only: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ReportOutput {
    pub(super) passed: usize,
    pub(super) total: usize,
    pub(super) failures: Vec<FailureOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FailureOutput {
    pub(super) case: usize,
    pub(super) description: String,
    pub(super) prompt: String,
    pub(super) expected: String,
    pub(super) actual: String,
    pub(super) score: String,
    pub(super) signals: Vec<String>,
    pub(super) acceptable: Option<Vec<ComplexityTier>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ClassificationOutput {
    pub(super) tier: String,
    pub(super) score: String,
    pub(super) signals: Vec<String>,
}
