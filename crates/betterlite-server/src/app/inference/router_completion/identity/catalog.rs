use std::collections::BTreeMap;

use betterlite_auth::auth_model_patterns::pattern::is_model_allowed_by_pattern;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::params::litellm_params;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_sdk::router_completion::types::Deployment;
use fancy_regex::escape;
use subtle::ConstantTimeEq as _;

use crate::proxy_router::handle::restore_chat_params;

pub(in crate::app::inference::router_completion) struct InstalledRow {
    pub(in crate::app::inference::router_completion) index: usize,
    group: String,
    model: String,
    fingerprint: String,
    db_model: bool,
}

// The file router uses the full document, while the typed router and user routers project it.
pub(in crate::app::inference::router_completion) fn installed_rows(
    config: &Config,
    catalog: &DeploymentCatalog,
) -> BTreeMap<String, Vec<InstalledRow>> {
    let mut ids = BTreeMap::<String, Vec<InstalledRow>>::new();
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    restore_chat_params(&mut parts, config);
    let identity = &config.sections.deployment_identity;
    for (index, (entry, generated)) in parts.entries.iter().zip(&parts.generated_ids).enumerate() {
        let Some(id) = text(&entry.model_info, "id").or(generated.as_deref()) else {
            continue;
        };
        let Some(model) = text(&entry.litellm_params, "model") else {
            continue;
        };
        let db_model = entry.model_info.get("db_model") == Some(&Json::Bool(true));
        let original = identity.loaded_params(&config.document, index);
        for raw in original.iter().chain([&entry.litellm_params]) {
            let Ok(params) = litellm_params(raw) else {
                continue;
            };
            let row = InstalledRow {
                index,
                group: entry.model_name.clone(),
                model: model.to_owned(),
                fingerprint: generate_model_id(&entry.model_name, &params),
                db_model,
            };
            if row.accepted(catalog, id) {
                ids.entry(id.to_owned()).or_default().push(row);
                break;
            }
        }
    }
    ids
}

impl InstalledRow {
    fn accepted(&self, catalog: &DeploymentCatalog, id: &str) -> bool {
        catalog
            .name_index
            .get(&self.group)
            .into_iter()
            .flatten()
            .filter_map(|&pos| catalog.models.get(pos))
            .any(|spec| {
                spec.id() == Some(id)
                    && self.matches(&spec.model_name, &spec.model_info, &spec.litellm_params)
            })
    }

    fn matches(&self, group: &str, info: &JsonObject, params: &JsonObject) -> bool {
        let database = info.get("db_model") == Some(&Json::Bool(true));
        let fingerprint = generate_model_id(group, params);
        self.group == group
            && self.db_model == database
            && bool::from(self.fingerprint.as_bytes().ct_eq(fingerprint.as_bytes()))
    }

    pub(in crate::app::inference::router_completion) fn selected(
        &self,
        deployment: &Deployment,
    ) -> Option<usize> {
        let params = &deployment.litellm_params;
        let mut original;
        let selected = if self.model.contains('*') {
            let pattern = escape(&self.model).replace("\\*", "*");
            if !is_model_allowed_by_pattern(text(params, "model")?, &pattern) {
                return None;
            }
            original = params.clone();
            original.insert("model".to_owned(), Json::Text(self.model.clone()));
            &original
        } else {
            params
        };
        self.matches(&deployment.model_name, &deployment.model_info, selected)
            .then_some(self.index)
    }
}
