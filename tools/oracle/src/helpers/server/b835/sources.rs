use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
use betterlite_server_management::model_ptu_pricing::catalog::LoadedCatalog;
use betterlite_server_management::model_team_assignment::catalog::LiveCostMap;
use betterlite_server_management::model_team_assignment::types::{
    StoredDeployment, UpdateDeployment,
};
use betterlite_server_management::model_write_fields::member::{MemberRouterWrite, MemberWrite};

#[derive(Default)]
pub(super) struct NoLive;

#[async_trait]
impl LiveCostMap for NoLive {
    async fn cost_entry(
        &self,
        _cipher: &DbCipher,
        _stored_params: &JsonObject,
        _incoming_model_info: &JsonObject,
    ) -> JsonObject {
        JsonObject::new()
    }
}

#[derive(Default)]
pub(super) struct NoCatalog;

impl LoadedCatalog for NoCatalog {
    fn entry(&self, _key: &str) -> Option<JsonObject> {
        None
    }
}

pub(super) struct Flag {
    pub(super) enabled: bool,
}

#[async_trait]
impl PtuAttribution for Flag {
    async fn enabled(&self) -> bool {
        self.enabled
    }
}

// Every member router grant is allowed so the marker path runs without B378's dependency services.
pub(super) struct GrantingRouter;

#[async_trait]
impl MemberRouterWrite for GrantingRouter {
    type Patch = UpdateDeployment;
    type Stored = StoredDeployment;
    type Grant = ();
    type Refusal = Infallible;

    async fn authorize(
        &self,
        _caller: &TeamCaller,
        _team: &LiteLLMTeamTable,
        _write: MemberWrite<'_, Self::Patch, Self::Stored>,
    ) -> Result<Self::Grant, Self::Refusal> {
        Ok(())
    }
}
