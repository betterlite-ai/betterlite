use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_server_ops::public_endpoints::model_hub::ModelHubState;
use betterlite_server_ops::public_endpoints::model_hub::health::HealthCheck;
use betterlite_server_ops::public_endpoints::model_hub::ports::{
    CatalogError, HealthSnapshots, ModelGroupCatalog, PublicModelGroups, RouterSource,
};
use chrono::{DateTime, Utc};

pub(crate) struct Groups {
    pub(crate) groups: Option<Vec<String>>,
}

impl PublicModelGroups for Groups {
    fn groups(&self) -> Option<Vec<String>> {
        self.groups.clone()
    }
}

pub(crate) struct InstalledRouter(pub(crate) Option<Arc<dyn ModelGroupCatalog>>);

impl RouterSource for InstalledRouter {
    fn current(&self) -> Option<Arc<dyn ModelGroupCatalog>> {
        self.0.clone()
    }
}

pub(crate) struct Catalog {
    pub(crate) groups: BTreeMap<String, Option<ModelGroupInfo>>,
}

impl ModelGroupCatalog for Catalog {
    fn model_group_info(&self, name: &str) -> Result<Option<ModelGroupInfo>, CatalogError> {
        Ok(self.groups.get(name).cloned().flatten())
    }
}

pub(crate) struct Health {
    pub(crate) checks: Vec<HealthCheck>,
    pub(crate) calls: Arc<Mutex<Vec<Vec<String>>>>,
}

#[async_trait]
impl HealthSnapshots for Health {
    async fn latest(&self) -> Vec<HealthCheck> {
        self.calls.lock().expect("the call log").push(Vec::new());
        self.checks.clone()
    }

    async fn latest_for_models(&self, model_names: &[String]) -> Vec<HealthCheck> {
        self.calls
            .lock()
            .expect("the call log")
            .push(model_names.to_vec());
        self.checks
            .iter()
            .filter(|check| model_names.contains(&check.model_name))
            .cloned()
            .collect()
    }
}

pub(crate) fn group(name: &str) -> ModelGroupInfo {
    let model_group = name.to_owned();
    ModelGroupInfo {
        model_group,
        providers: Vec::new(),
        max_input_tokens: None,
        max_output_tokens: None,
        input_cost_per_token: None,
        output_cost_per_token: None,
        input_cost_per_pixel: None,
        mode: Some(String::from("chat")),
        tpm: None,
        rpm: None,
        itpm: None,
        otpm: None,
        capabilities: BTreeSet::new(),
        supports_fast_mode: false,
        supported_reasoning_efforts: None,
        supported_openai_params: Some(Vec::new()),
        clientside_auth: None,
    }
}

pub(crate) fn catalog(entries: &[(&str, Option<ModelGroupInfo>)]) -> Catalog {
    let groups = entries
        .iter()
        .map(|(name, info)| ((*name).to_owned(), info.clone()));
    Catalog {
        groups: groups.collect(),
    }
}

pub(crate) fn check(name: &str, status: &str) -> HealthCheck {
    HealthCheck {
        model_name: name.to_owned(),
        model_id: None,
        status: status.to_owned(),
        response_time_ms: Some(12.5_f64),
        checked_at: Some(
            DateTime::parse_from_rfc3339("2026-01-02T03:04:05+00:00")
                .expect("the timestamp parses")
                .with_timezone(&Utc),
        ),
    }
}

pub(crate) fn health(checks: &[HealthCheck]) -> Health {
    Health {
        checks: checks.to_vec(),
        calls: Arc::new(Mutex::new(Vec::new())),
    }
}

pub(crate) fn state(
    catalog: Option<Catalog>,
    groups: Option<Vec<String>>,
    checks: Option<Health>,
) -> ModelHubState {
    let catalog_port: Option<Arc<dyn ModelGroupCatalog>> =
        catalog.map(|source| -> Arc<dyn ModelGroupCatalog> { Arc::new(source) });
    let health_port: Option<Arc<dyn HealthSnapshots>> =
        checks.map(|source| -> Arc<dyn HealthSnapshots> { Arc::new(source) });
    ModelHubState {
        catalog: Arc::new(InstalledRouter(catalog_port)),
        public_model_groups: Arc::new(Groups { groups }),
        health: health_port,
    }
}

pub(crate) fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}
