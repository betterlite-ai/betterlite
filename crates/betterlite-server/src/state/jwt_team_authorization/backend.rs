use super::Services;
use crate::auth::jwt_team_authorization::execution::authorize_work;
use crate::auth::jwt_team_authorization::rule::{VerifiedIdentity, Work};
use async_trait::async_trait;
use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::jwt_db_teams::admin::{AttachedTeam, attach_admin_header_team};
use betterlite_auth::jwt_db_teams::settings::DbTeamSettings;
use betterlite_auth::jwt_team_authorization::AuthorizationInput;
use betterlite_auth::jwt_team_authorization::error::AuthorizationError;
use betterlite_auth::jwt_team_authorization::managed::{Delegation, ManagedAgentTeam};
use betterlite_auth::jwt_team_authorization::selection::RequestFacts;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_team_authorization::Settings as Policy;
use betterlite_server_management::jwt_auth::admin::AdminTeamAttach;
use betterlite_server_management::jwt_auth::result::BuilderResult;
use betterlite_server_management::jwt_auth::settings::ClaimSettings;
use betterlite_server_management::jwt_auth::team::{TeamRequest, TeamStage, builder_result};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(crate) struct TeamBackend {
    pub services: Arc<Services>,
    pub settings: Settings,
    pub policy: Policy,
    pub max_recurse_depth: i64,
}
#[async_trait]
impl TeamStage for TeamBackend {
    async fn authorize(
        &self,
        input: TeamRequest,
        request: &RequestFacts,
    ) -> Result<BuilderResult, Box<AuthFailure>> {
        let claims = ClaimSettings::from_config(&self.settings);
        let work = Work {
            identity: VerifiedIdentity {
                input: AuthorizationInput {
                    claims: input.claims,
                    identity: input.identity,
                    team: input.team,
                    provisioning: input.provisioning,
                    token: input.token,
                    agent_id: input.agent_id,
                    managed: input.managed,
                },
                claim_settings: claims.auth,
                trusted_issuers: claims.trusted_issuers,
            },
            services: Arc::clone(&self.services),
            settings: self.settings.clone(),
            policy: self.policy,
            request: request.clone(),
            max_recurse_depth: self.max_recurse_depth,
        };
        authorize_work(&work)
            .await
            .map(builder_result)
            .map_err(|error| {
                Box::new(AuthFailure::Proxy {
                    exception: error.into_proxy_exception(),
                    invalid_virtual_key: false,
                })
            })
    }
}
#[async_trait]
impl AdminTeamAttach for TeamBackend {
    async fn attach(
        &self,
        route: &str,
        headers: &BTreeMap<String, String>,
        team_id_upsert: Option<bool>,
    ) -> Option<AttachedTeam> {
        let settings = DbTeamSettings::from_fields(&self.settings.teams, &self.settings.routes);
        attach_admin_header_team(
            route,
            Some(headers),
            team_id_upsert,
            &self.services.lookup,
            &settings,
        )
        .await
    }
}

pub(super) struct MissingManagedTeam;
#[async_trait]
impl ManagedAgentTeam for MissingManagedTeam {
    async fn resolve(&self, _request: Delegation) -> Result<Option<String>, AuthorizationError> {
        let failure =
            errors::missing("JWT managed delegation needs its agent team authorization service");
        Err(AuthorizationError::Managed(Box::new(
            as_proxy_exception(&failure).exception().clone(),
        )))
    }
}
