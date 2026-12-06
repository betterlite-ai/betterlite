use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_config::sections::model_info_v1::Deployment;
use betterlite_config::types::{LiteLlmParams, ModelDeployment};
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::{JsonObject, ModelRegistry};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::alias::{self, AliasMap};
use betterlite_server_management::model_info_v1::error::ModelInfoError;
use betterlite_server_management::model_info_v1::pipeline::rows::{info_text, row_fields};
use indexmap::IndexMap;
use serde_json::Number;

use crate::model_team_scope::postgres::PostgresScopeReads;
use crate::state::ServerState;

// Everything model_info_v1 answers from: the config's deployments and aliases, its infer flag, and the proxy's shared state (cost map, database).
pub(super) struct World {
    pub state: Arc<ServerState>,
    pub rows: Vec<JsonObject>,
    pub aliases: Vec<JsonObject>,
    pub alias_map: AliasMap,
    pub infer_model_from_keys: bool,
    pub registry: ModelRegistry,
    pub store: Option<Arc<PostgresStore>>,
    pub availability: Availability,
}

impl World {
    pub(super) fn new(state: &Arc<ServerState>) -> Self {
        let config = &state.config;
        let settings = &config.sections.model_info_v1;
        let rows: Vec<JsonObject> = config
            .model_list
            .iter()
            .zip(&settings.deployments)
            .filter_map(|(deployment, section)| config_row(deployment, section))
            .collect();
        let configured = &config.sections.deployment_catalog.model_group_alias;
        Self {
            state: Arc::clone(state),
            aliases: alias_rows(&rows, configured),
            alias_map: alias::from_config(configured),
            infer_model_from_keys: settings.infer_model_from_keys,
            registry: ModelRegistry::default(),
            store: crate::app::spend::cli_writer_store(state),
            availability: Availability::default(),
            rows,
        }
    }

    // The B844 indices a scope lookup resolves grants through, beside the specs it annotates.
    pub(super) fn deployment_set(
        &self,
        models: Vec<JsonObject>,
    ) -> Result<(DeploymentCatalog, Vec<DeploymentSpec>), ModelInfoError> {
        let mut catalog = DeploymentCatalog::default();
        let mut specs = Vec::with_capacity(models.len());
        for row in &models {
            let spec = spec_from_row(row)?;
            catalog.index_patterns(&spec).map_err(|error| {
                ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            })?;
            catalog.model_names.insert(spec.model_name.clone());
            catalog.push(spec.clone());
            specs.push(spec);
        }
        Ok((catalog, specs))
    }

    // B1216's reads, present only when a database is configured.
    pub(super) fn team_reads(&self) -> Option<PostgresScopeReads<'_>> {
        let store = self.store.as_deref()?;
        Some(PostgresScopeReads {
            client: Some(PrismaClient {
                writer: store,
                reader: store,
                availability: &self.availability,
            }),
        })
    }
}

// Deployment.__init__ over one config row; the typed section keeps the fields the proxy reads.
fn config_row(deployment: &ModelDeployment, section: &Deployment) -> Option<JsonObject> {
    let params = config_params(
        &deployment.litellm_params,
        section.litellm_credential_name.as_deref(),
    );
    let mut info = JsonObject::new();
    if let Some(id) = &deployment.model_info.id {
        info.insert("id".to_owned(), Json::Text(id.clone()));
    }
    if !deployment.model_info.access_groups.is_empty() {
        info.insert(
            "access_groups".to_owned(),
            Json::List(
                deployment
                    .model_info
                    .access_groups
                    .iter()
                    .cloned()
                    .map(Json::Text)
                    .collect(),
            ),
        );
    }
    let spec = DeploymentSpec::new(
        deployment.model_name.clone(),
        params,
        info,
        JsonObject::new(),
        || uuid::Uuid::new_v4().to_string(),
    )
    .ok()?;
    Some(spec.to_json())
}

fn config_params(params: &LiteLlmParams, credential_name: Option<&str>) -> JsonObject {
    let mut fields = JsonObject::new();
    if let Some(model) = &params.model {
        fields.insert("model".to_owned(), Json::Text(model.clone()));
    }
    if let Some(base) = &params.api_base {
        fields.insert("api_base".to_owned(), Json::Text(base.clone()));
    }
    if let Some(version) = &params.api_version {
        fields.insert("api_version".to_owned(), Json::Text(version.clone()));
    }
    if let Some(verify) = params.ssl_verify {
        fields.insert("ssl_verify".to_owned(), Json::Bool(verify));
    }
    if let Some(timeout) = params.timeout {
        insert_number(&mut fields, "timeout", Number::from_f64(timeout));
    }
    if let Some(timeout) = params.stream_timeout {
        insert_number(&mut fields, "stream_timeout", Number::from_f64(timeout));
    }
    if let Some(retries) = params.max_retries {
        insert_number(&mut fields, "max_retries", Some(Number::from(retries)));
    }
    if let Some(rpm) = params.rpm {
        insert_number(&mut fields, "rpm", Some(Number::from(rpm)));
    }
    if let Some(tpm) = params.tpm {
        insert_number(&mut fields, "tpm", Some(Number::from(tpm)));
    }
    if let Some(weight) = params.weight {
        insert_number(&mut fields, "weight", Some(Number::from(weight)));
    }
    if let Some(name) = credential_name {
        fields.insert(
            "litellm_credential_name".to_owned(),
            Json::Text(name.to_owned()),
        );
    }
    fields
}

fn insert_number(fields: &mut JsonObject, key: &str, number: Option<Number>) {
    if let Some(value) = number {
        fields.insert(key.to_owned(), Json::Number(value));
    }
}

// Router.get_model_list_from_model_alias: each visible alias repeats its target group's rows under the alias name.
fn alias_rows(rows: &[JsonObject], aliases: &IndexMap<String, GroupAlias>) -> Vec<JsonObject> {
    let mut out = Vec::new();
    for (name, entry) in aliases {
        if entry.hidden {
            continue;
        }
        for row in rows {
            if row_fields(row).name == Some(entry.model.as_str()) {
                let mut copy = row.clone();
                copy.insert("model_name".to_owned(), Json::Text(name.clone()));
                out.push(copy);
            }
        }
    }
    out
}

// One router row as a DeploymentSpec: the same constructor the config rows and the reload path use.
fn spec_from_row(row: &JsonObject) -> Result<DeploymentSpec, ModelInfoError> {
    let name = match row.get("model_name") {
        Some(Json::Text(name)) => name.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            String::new()
        }
    };
    let params = match row.get("litellm_params") {
        Some(Json::Object(params)) => params.clone(),
        None | Some(Json::Null) => JsonObject::new(),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(ModelInfoError::message(
                StatusCode::INTERNAL_SERVER_ERROR,
                "litellm_params is not an object".to_owned(),
            ));
        }
    };
    let info = match row.get("model_info") {
        Some(Json::Object(info)) => info.clone(),
        None | Some(Json::Null) => JsonObject::new(),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => JsonObject::new(),
    };
    let mut extra = JsonObject::new();
    for (key, value) in row {
        if !matches!(key.as_str(), "model_name" | "litellm_params" | "model_info") {
            extra.insert(key.clone(), value.clone());
        }
    }
    DeploymentSpec::new(name, params, info, extra, || {
        uuid::Uuid::new_v4().to_string()
    })
    .map_err(|error| ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

// Router.get_deployment: the id index answers the last row registered under the id.
pub(super) fn row_by_id(rows: &[JsonObject], model_id: &str) -> Option<JsonObject> {
    rows.iter()
        .rev()
        .find(|row| row_fields(row).info.and_then(|info| info_text(info, "id")) == Some(model_id))
        .cloned()
}
