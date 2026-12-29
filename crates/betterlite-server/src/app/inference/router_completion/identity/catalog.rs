use std::collections::BTreeMap;

use betterlite_auth::auth_model_patterns::pattern::is_model_allowed_by_pattern;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::router_completion::types::Deployment;
use fancy_regex::escape;
use subtle::ConstantTimeEq as _;

use super::{StartupRow, startup_ids};

// Filtering inactive rows changes catalog positions, but leaves deployment identities intact.
pub(in crate::app::inference::router_completion) fn installed_rows(
    config: &Config,
    catalog: &DeploymentCatalog,
) -> BTreeMap<String, Vec<StartupRow>> {
    let startup = startup_ids(config);
    let mut ids = BTreeMap::<String, Vec<StartupRow>>::new();
    for spec in &catalog.models {
        let Some(Json::Text(model)) = spec.litellm_params.get("model") else {
            continue;
        };
        let Some(id) = spec.id() else {
            continue;
        };
        let Some(rows) = startup.get(id) else {
            continue;
        };
        if let Some(row) = rows.iter().find(|row| {
            row.model == *model
                && row.matches(&spec.model_name, &spec.model_info, &spec.litellm_params)
        }) {
            ids.entry(id.to_owned()).or_default().push(row.clone());
        }
    }
    ids
}

impl StartupRow {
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
