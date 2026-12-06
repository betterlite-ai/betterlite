use std::collections::BTreeSet;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_lookup::{PriceLookup as _, PriceRecord};
use betterlite_models::tiered_pricing::Scalar;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_group_lookups::access_groups::AccessGroups;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_server_management::model_info_scope::compose::{ScopeCaller, read_caller_rows};
use betterlite_server_management::model_info_scope::error::ScopeDetail as ManagementScopeDetail;
use betterlite_server_management::model_info_scope::error::ScopeError as ManagementScopeError;
use betterlite_server_management::model_info_scope::postgres::PostgresScopeReads as ManagementScopeReads;
use betterlite_server_management::model_info_v1::error::ModelInfoError;
use betterlite_server_management::model_info_v1::pipeline::{Effects, Loaded};

use super::world::World;
use crate::api::proxy_endpoint_support::{RedactError, redact_deployment};
use crate::model_info_search::enrich::{EnrichContext, ModelInfoCatalog, enrich_model_info};
use crate::model_team_scope::caller_scope::{
    byok_row_outside_caller_teams, get_caller_byok_team_scope,
};
use crate::model_team_scope::error::ScopeDetail as TeamScopeDetail;
use crate::model_team_scope::error::ScopeError as TeamScopeError;
use crate::model_team_scope::filter::filter_models_by_team_id;
use crate::model_team_scope::postgres::PostgresScopeReads as TeamScopeReads;
use crate::team_access::caller::TeamCaller;

const CREDENTIAL_NAME_KEY: &str = "litellm_credential_name";

// The deployment rows a listing call has to hand back; the route always has a config model list and a router row set.
#[must_use]
pub(super) const fn loaded() -> Loaded {
    Loaded {
        model_list: true,
        router: true,
    }
}

// litellm.get_model_info over the bundled cost map: the entry a model name or provider prefix resolves to.
struct CostMapCatalog<'lookup> {
    lookup: &'lookup CatalogLookup,
}

#[async_trait]
impl ModelInfoCatalog for CostMapCatalog<'_> {
    async fn model_info(&self, model: &str, provider: Option<&str>) -> Option<JsonObject> {
        self.lookup
            .effective_priced_model(model, provider)
            .map(|priced| record_to_json(&priced.record))
    }
}

fn record_to_json(record: &PriceRecord) -> JsonObject {
    record
        .iter()
        .filter_map(|(key, value)| scalar_to_json(value).map(|json| (key.clone(), json)))
        .collect()
}

fn scalar_to_json(value: &Scalar) -> Option<Json> {
    match value {
        Scalar::Null => Some(Json::Null),
        Scalar::Bool(flag) => Some(Json::Bool(*flag)),
        Scalar::Number(number) => Some(Json::Number(number.clone())),
        Scalar::Text(text) => Some(Json::Text(text.clone())),
        Scalar::Array(_) | Scalar::Object(_) => None,
    }
}

fn error_detail(status: StatusCode, message: &str) -> ModelInfoError {
    ModelInfoError::error(status, message)
}

fn scope_error(error: ManagementScopeError) -> ModelInfoError {
    let detail = match error.detail() {
        ManagementScopeDetail::Error { error } => error,
        ManagementScopeDetail::Message(message) => {
            return ModelInfoError::message(error.status_code(), message);
        }
    };
    error_detail(error.status_code(), detail)
}

fn team_scope_error(error: TeamScopeError) -> ModelInfoError {
    let detail = match error.detail() {
        TeamScopeDetail::Error { error } => error,
        TeamScopeDetail::Message(message) => {
            return ModelInfoError::message(error.status_code(), message);
        }
    };
    error_detail(error.status_code(), detail)
}

fn no_inferred_provider(_model: &str) -> Option<String> {
    None
}

fn row_model_info(row: &JsonObject) -> Option<&JsonObject> {
    match row.get("model_info") {
        Some(Json::Object(info)) => Some(info),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            None
        }
    }
}

#[async_trait]
impl Effects for World {
    async fn enrich(&self, model: JsonObject) -> Result<JsonObject, ModelInfoError> {
        let Ok(service) = &self.state.cost_service.service else {
            return Ok(model);
        };
        let catalog = CostMapCatalog {
            lookup: &service.lookup,
        };
        let context = EnrichContext {
            registry: &self.registry,
            catalog: &catalog,
            router: None,
        };
        enrich_model_info(&model, false, &context)
            .await
            .map_err(|error| ModelInfoError::internal(&error.to_string()))
    }

    async fn scope(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
        visible_only: bool,
    ) -> Result<Vec<JsonObject>, ModelInfoError> {
        let Some(store) = self.store.as_deref() else {
            return Ok(models);
        };
        let client = PrismaClient {
            writer: store,
            reader: store,
            availability: &self.availability,
        };
        let reads = ManagementScopeReads { client };
        let scope_caller = ScopeCaller::from_auth(caller).map_err(scope_error)?;
        let rows = read_caller_rows(&scope_caller, &reads)
            .await
            .map_err(scope_error)?;
        let (catalog, specs) = self.deployment_set(models)?;
        let groups = RoutingGroupIndex::default();
        let access_groups = AccessGroups::default();
        let lookup = CatalogLookup {
            catalog: &catalog,
            model_group_alias: &self.alias_map,
            routing_groups: &groups,
            inferred_provider: &no_inferred_provider,
        };
        let scoped = scope_caller
            .accessible_models(specs, visible_only, rows, (&lookup, &access_groups))
            .map_err(scope_error)?;
        Ok(scoped.iter().map(DeploymentSpec::to_json).collect())
    }

    async fn without_foreign_byok(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoError> {
        let reads = self.team_reads();
        let team_caller = TeamCaller::try_from(caller).ok();
        let allowed = get_caller_byok_team_scope(team_caller.as_ref(), reads.as_ref()).await;
        Ok(models
            .into_iter()
            .filter(|model| match row_model_info(model) {
                Some(info) => !byok_row_outside_caller_teams(info, allowed.as_ref()),
                None => true,
            })
            .collect())
    }

    async fn filter_by_team(
        &self,
        models: Vec<JsonObject>,
        team_id: &str,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoError> {
        let Some(reads) = self.team_reads() else {
            return Ok(Vec::new());
        };
        let team_caller = TeamCaller::try_from(caller).ok();
        filter_models_by_team_id(&models, team_id, &reads, None, team_caller.as_ref())
            .await
            .map_err(team_scope_error)
    }

    async fn hidden_unhealthy(
        &self,
        _healthy_only: bool,
    ) -> Result<BTreeSet<String>, ModelInfoError> {
        Ok(BTreeSet::new())
    }

    async fn hidden_by_callbacks(
        &self,
        _caller: &UserAPIKeyAuth,
        _names: &[String],
    ) -> Result<BTreeSet<String>, ModelInfoError> {
        Ok(BTreeSet::new())
    }

    async fn row_hidden_by_callbacks(
        &self,
        _caller: &UserAPIKeyAuth,
        _row: &JsonObject,
    ) -> Result<bool, ModelInfoError> {
        Ok(false)
    }

    async fn redact(&self, deployment: JsonObject) -> Result<JsonObject, ModelInfoError> {
        redact_deployment(deployment, &[CREDENTIAL_NAME_KEY.to_owned()])
            .map_err(|error: RedactError| ModelInfoError::internal(&error.to_string()))
    }

    fn database_connected(&self) -> bool {
        self.store.is_some()
    }
}
