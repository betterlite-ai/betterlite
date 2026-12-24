use std::collections::BTreeSet;
use std::slice::from_ref;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::cooldown_state::filter::fully_unhealthy_model_names;
use betterlite_router::cooldown_state::health::DeploymentHealthCache;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_info_scope::compose::{ScopeCaller, read_caller_rows};
use betterlite_server_management::model_info_scope::error::ScopeDetail as ManagementScopeDetail;
use betterlite_server_management::model_info_scope::error::ScopeError as ManagementScopeError;
use betterlite_server_management::model_info_scope::postgres::PostgresScopeReads as ManagementScopeReads;
use betterlite_server_management::model_info_v1::error::{ModelInfoError, ROUTER_MISSING};
use betterlite_server_management::model_info_v1::pipeline::Effects;
use betterlite_server_management::model_info_v1::pipeline::rows::row_fields;
use betterlite_server_management::model_info_v1::public_name::translate_for_response;
use betterlite_server_management::model_visibility::healthy::{
    RouterHealth, hidden_unhealthy_model_names,
};
use futures_util::FutureExt as _;

use super::ports::RouterPorts;
use super::world::World;
use crate::api::proxy_endpoint_support::redact_deployment;
use crate::model_info_search::enrich::{EnrichContext, enrich_model_info};
use crate::model_team_scope::caller_scope::{
    byok_row_outside_caller_teams, get_caller_byok_team_scope,
};
use crate::model_team_scope::error::ScopeDetail as TeamScopeDetail;
use crate::model_team_scope::filter::filter_models_by_team_id;
use crate::routes::model_info_shared::spec_of_row;
use crate::team_access::caller::TeamCaller;

const CREDENTIAL_NAME_KEY: &str = "litellm_credential_name";

// async_get_fully_unhealthy_model_names: the routing Runtime's health cache over the listed router's deployments
struct RouterHealthCache<'world> {
    cache: &'world DeploymentHealthCache,
    router: &'world ProxyRouter,
    allowed_fails_policy: bool,
}

#[async_trait]
impl RouterHealth for RouterHealthCache<'_> {
    type Error = ModelInfoError;

    async fn fully_unhealthy_model_names(&self) -> Result<BTreeSet<String>, ModelInfoError> {
        let unhealthy = self.cache.unhealthy().await;
        let snapshot = self.router.catalog_snapshot();
        Ok(fully_unhealthy_model_names(
            &snapshot.models,
            &unhealthy,
            self.allowed_fails_policy,
        ))
    }
}

// The teams the caller's BYOK rows may name; a caller without a database or a key resolves none.
async fn caller_team_scope(world: &World, caller: &UserAPIKeyAuth) -> Option<BTreeSet<String>> {
    let reads = world.team_reads();
    let team_caller = TeamCaller::try_from(caller).ok();
    get_caller_byok_team_scope(team_caller.as_ref(), reads.as_ref()).await
}

// LiteLLM drops a BYOK row owned by a team outside the caller's scope; a row without a team stays.
fn keep_byok_rows(models: Vec<JsonObject>, allowed: Option<&BTreeSet<String>>) -> Vec<JsonObject> {
    models
        .into_iter()
        .filter(|model| {
            row_fields(model)
                .info
                .is_none_or(|info| !byok_row_outside_caller_teams(info, allowed))
        })
        .collect()
}

fn scope_error(error: &ManagementScopeError) -> ModelInfoError {
    let detail = match error.detail() {
        ManagementScopeDetail::Error { error: message } => message,
        ManagementScopeDetail::Message(message) => {
            return ModelInfoError::message(error.status_code(), message);
        }
    };
    ModelInfoError::error(error.status_code(), detail)
}

#[async_trait]
impl Effects for World {
    async fn enrich(&self, model: JsonObject) -> Result<JsonObject, ModelInfoError> {
        let Some(router) = &self.router else {
            return Err(ModelInfoError::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                ROUTER_MISSING,
            ));
        };
        let source = RouterPorts {
            router: Arc::clone(router),
        };
        let enriched = {
            let registry = router
                .registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let context = EnrichContext {
                registry: &registry,
                catalog: &source,
                router: Some(&source),
            };
            let answer = enrich_model_info(&model, false, &context).now_or_never();
            // significant_drop_tightening cannot see that the context borrows the guard through the call
            drop(registry);
            answer
        };
        let Some(result) = enriched else {
            return Err(ModelInfoError::message(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the model info read did not finish synchronously".to_owned(),
            ));
        };
        result.map_err(|error| {
            ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
        })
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
        let scope_caller = ScopeCaller::from_auth(caller).map_err(|error| scope_error(&error))?;
        let rows = read_caller_rows(&scope_caller, &reads)
            .await
            .map_err(|error| scope_error(&error))?;
        let Some(router) = &self.router else {
            return Err(ModelInfoError::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                ROUTER_MISSING,
            ));
        };
        let snapshot = router.catalog_snapshot();
        let queries = router.catalog_queries(&snapshot);
        let specs = models
            .iter()
            .map(spec_of_row)
            .collect::<Result<Vec<_>, _>>()?;
        let scoped = scope_caller
            .accessible_models(
                specs,
                visible_only,
                rows,
                (&queries.lookup, queries.access_groups),
            )
            .map_err(|error| scope_error(&error))?;
        Ok(scoped.iter().map(DeploymentSpec::to_json).collect())
    }

    async fn without_foreign_byok(
        &self,
        models: Vec<JsonObject>,
        caller: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonObject>, ModelInfoError> {
        Ok(keep_byok_rows(
            models,
            caller_team_scope(self, caller).await.as_ref(),
        ))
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
            .map_err(|error| {
                let status = error.status_code();
                match error.detail() {
                    TeamScopeDetail::Error { error: message } => {
                        ModelInfoError::error(status, message)
                    }
                    TeamScopeDetail::Message(message) => ModelInfoError::message(status, message),
                }
            })
    }

    // without a routing Runtime or a router there is no health state, so the listing fails open as LiteLLM's does
    async fn hidden_unhealthy(
        &self,
        healthy_only: bool,
    ) -> Result<BTreeSet<String>, ModelInfoError> {
        let reader = self
            .health_states
            .as_deref()
            .zip(self.router.as_deref())
            .map(|(cache, router)| RouterHealthCache {
                cache,
                router,
                allowed_fails_policy: self.allowed_fails_policy,
            });
        hidden_unhealthy_model_names(Some(healthy_only), self.health, reader.as_ref()).await
    }

    async fn hidden_by_callbacks(
        &self,
        caller: &UserAPIKeyAuth,
        names: &[String],
    ) -> Result<BTreeSet<String>, ModelInfoError> {
        self.filters
            .hidden_listing_names(caller, names)
            .await
            .map_err(|error| {
                ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            })
    }

    async fn row_hidden_by_callbacks(
        &self,
        caller: &UserAPIKeyAuth,
        row: &JsonObject,
    ) -> Result<bool, ModelInfoError> {
        let translated = translate_for_response(row);
        let Some(Json::Text(name)) = translated.get("model_name") else {
            return Ok(false);
        };
        let hidden = self
            .filters
            .hidden_listing_names(caller, from_ref(name))
            .await
            .map_err(|error| {
                ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
            })?;
        Ok(hidden.contains(name))
    }

    async fn redact(&self, deployment: JsonObject) -> Result<JsonObject, ModelInfoError> {
        redact_deployment(deployment, &[CREDENTIAL_NAME_KEY.to_owned()]).map_err(|error| {
            ModelInfoError::message(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
        })
    }

    fn database_connected(&self) -> bool {
        self.store.is_some()
    }
}
