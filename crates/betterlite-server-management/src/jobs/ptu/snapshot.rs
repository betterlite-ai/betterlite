use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::ptu::charges::deployment::RouterEntry;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;

// The config side of a rollup scan: B844's deployments cloned once per run, so a catalog reload mid-run never changes that run's inputs.
#[derive(Clone, Default)]
pub struct CatalogSnapshot {
    pub entries: Vec<RouterEntry>,
}

// run_scheduled_ptu_rollup reads llm_router on every run, so a deployment added later accrues PTU cost from the next run on.
pub trait PtuDeployments: Send + Sync {
    fn snapshot(&self) -> CatalogSnapshot;
}

impl CatalogSnapshot {
    #[must_use]
    pub fn from_specs(specs: &[DeploymentSpec]) -> Self {
        Self {
            entries: specs.iter().map(entry_of).collect(),
        }
    }
}

// a fixed catalog answers the same deployments on every run
impl PtuDeployments for CatalogSnapshot {
    fn snapshot(&self) -> CatalogSnapshot {
        self.clone()
    }
}

fn entry_of(spec: &DeploymentSpec) -> RouterEntry {
    RouterEntry {
        model_name: spec.model_name.clone(),
        model_info: json_data(&Json::Object(spec.model_info.clone())),
    }
}

// DeploymentSpec carries the model_info object; the scan reads it as the column's JsonData, whose object shapes differ only in key order.
fn json_data(value: &Json) -> JsonData {
    match value {
        Json::Null => JsonData::Null,
        Json::Bool(flag) => JsonData::Bool(*flag),
        Json::Number(number) => JsonData::Number(number.clone()),
        Json::Text(text) => JsonData::String(text.clone()),
        Json::List(items) => JsonData::Array(items.iter().map(json_data).collect()),
        Json::Object(fields) => JsonData::Object(
            fields
                .iter()
                .map(|(name, field)| (name.clone(), json_data(field)))
                .collect(),
        ),
    }
}
