use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{TeamProvisioner, TeamSeed};
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_management::team_request_contracts::create::NewTeamRequest;

use crate::routes::team_create::{call_service, engine};
use crate::state::ServerState;

struct TeamCreator(Arc<engine::Engine>);

#[async_trait]
impl TeamProvisioner for TeamCreator {
    async fn create(&self, seed: TeamSeed) -> Result<LiteLLMTeamTable, PortError> {
        let request = NewTeamRequest::from_value(&JsonData::Object(BTreeMap::from([(
            String::from("team_id"),
            JsonData::String(seed.team_id),
        )])))
        .map_err(PortError::from_error)?;
        let principal = principal_from_key(
            &seed.principal,
            Projection {
                auth_method: AuthMethod::BearerJwt,
                issuer: None,
                subject_fallback: None,
                scopes: &[],
                credential_ref: None,
                network: None,
            },
        );
        call_service(&self.0, &request, &seed.principal, &principal, None)
            .await
            .map_err(PortError::from_error)
    }
}

pub(super) fn lookup(state: &Arc<ServerState>, shared: &TeamLookup) -> Arc<TeamLookup> {
    Arc::new(TeamLookup {
        cache: Arc::clone(&shared.cache),
        permission_cache: Arc::clone(&shared.permission_cache),
        database: shared.database.as_ref().map(|database| TeamDatabase {
            store: Arc::clone(&database.store),
            permission_reader: Arc::clone(&database.permission_reader),
            permission_writer: Arc::clone(&database.permission_writer),
        }),
        provisioner: shared
            .provisioner
            .clone()
            .or_else(|| Some(Arc::new(TeamCreator(Arc::new(engine::build(state)))))),
        cadence: Arc::clone(&shared.cadence),
        in_memory_ttl: shared.in_memory_ttl,
    })
}
