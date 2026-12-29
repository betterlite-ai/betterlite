use std::collections::BTreeMap;
use std::iter::once;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::router_completion::types::Deployment;
use secrecy::ExposeSecret as _;
use subtle::ConstantTimeEq as _;

use super::StartupRow;

pub(in crate::app::inference::router_completion) struct InstalledRow {
    pub(in crate::app::inference::router_completion) index: usize,
    variants: BTreeMap<usize, Binding>,
}

struct Binding {
    group: String,
    model: String,
    fingerprint: String,
    db_model: bool,
}

// Filtering inactive rows changes catalog positions, but the remaining rows keep their file order.
pub(in crate::app::inference::router_completion) fn installed_rows(
    config: &Config,
    catalog: &DeploymentCatalog,
    startup: &BTreeMap<String, StartupRow>,
) -> BTreeMap<String, InstalledRow> {
    let mut ids = BTreeMap::<String, InstalledRow>::new();
    for spec in &catalog.models {
        let Some(id) = spec.id() else { continue };
        let Some(loaded) = startup.get(id) else {
            continue;
        };
        let Some(model) = text(&spec.litellm_params, "model") else {
            continue;
        };
        let db_model = matches!(spec.model_info.get("db_model"), Some(Json::Bool(true)));
        let matched = once(loaded.index)
            .chain(loaded.others.iter().copied())
            .find(|index| {
                ids.get(id)
                    .is_none_or(|prior| !prior.variants.contains_key(index))
                    && configured(config, *index, spec, db_model)
            });
        let Some(index) = matched else { continue };
        let row = Binding {
            group: spec.model_name.clone(),
            model: model.to_owned(),
            fingerprint: generate_model_id(&spec.model_name, &spec.litellm_params),
            db_model,
        };
        let installed = ids.entry(id.to_owned()).or_insert_with(|| InstalledRow {
            index,
            variants: BTreeMap::new(),
        });
        installed.variants.insert(index, row);
    }
    ids
}

fn configured(config: &Config, index: usize, spec: &DeploymentSpec, database: bool) -> bool {
    let Some(row) = config.model_list.get(index) else {
        return false;
    };
    let declared = config
        .sections
        .deployment_construction
        .deployments
        .get(index);
    let params = &spec.litellm_params;
    let key = row
        .litellm_params
        .api_key
        .as_ref()
        .map(ExposeSecret::expose_secret);
    let same_key = match (key, text(params, "api_key")) {
        (Some(file), Some(value)) => bool::from(file.as_bytes().ct_eq(value.as_bytes())),
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
    };
    same_key
        && row.model_name == spec.model_name
        && row.litellm_params.model.as_deref() == text(params, "model")
        && row.litellm_params.api_base.as_deref() == text(params, "api_base")
        && (!database || declared.is_some_and(|entry| entry.db_model == Some(true)))
}

impl InstalledRow {
    pub(in crate::app::inference::router_completion) fn selected(
        &self,
        deployment: &Deployment,
    ) -> Option<usize> {
        let database = matches!(
            deployment.model_info.get("db_model"),
            Some(Json::Bool(true))
        );
        let sparse = self.variants.len() == 1 && deployment.litellm_params.len() == 1;
        self.variants.iter().find_map(|(&index, row)| {
            if row.group != deployment.model_name || row.db_model != database {
                return None;
            }
            // A file lookup can omit the router defaults and provide just the provider model.
            if sparse {
                return (text(&deployment.litellm_params, "model") == Some(row.model.as_str()))
                    .then_some(self.index);
            }
            row.matches(deployment).then_some(index)
        })
    }
}

impl Binding {
    fn matches(&self, deployment: &Deployment) -> bool {
        let params = &deployment.litellm_params;
        let adjusted;
        let original = if self.model.contains('*') {
            adjusted = restore_model(params, &self.model);
            &adjusted
        } else {
            params
        };
        let selected = generate_model_id(&self.group, original);
        bool::from(self.fingerprint.as_bytes().ct_eq(selected.as_bytes()))
    }
}

fn restore_model(params: &JsonObject, model: &str) -> JsonObject {
    let mut original = params.clone();
    original.insert("model".to_owned(), Json::Text(model.to_owned()));
    original
}
