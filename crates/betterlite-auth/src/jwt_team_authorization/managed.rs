use super::error::AuthorizationError;
use async_trait::async_trait;
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delegation {
    pub user_id: Option<String>,
    pub agent_id: String,
    pub selected_team: Option<String>,
    pub explicit_team: bool,
    pub allowed_team_ids: Option<BTreeSet<String>>,
}

#[async_trait]
pub trait ManagedAgentTeam: Send + Sync {
    async fn resolve(&self, request: Delegation) -> Result<Option<String>, AuthorizationError>;
}

use super::selection::{RequestFacts, Selection, check_route};
use super::{AuthorizationInput, Dependencies};
use crate::auth_team_lookup::lookup::{TeamRequest, TeamSource};
use crate::auth_team_lookup::team::get_team_object;
use crate::jwt_claims::claims::JwtClaims;
use crate::jwt_claims::teams::TeamClaims as _;
use crate::jwt_team_selection::error::TeamSelectionError;

pub(super) async fn select(
    selected: &mut Selection,
    input: &AuthorizationInput,
    claims: &JwtClaims<'_>,
    request: &RequestFacts,
    deps: &Dependencies<'_>,
) -> Result<(), AuthorizationError> {
    let Some(managed) = &input.managed else {
        return Ok(());
    };
    let delegation = Delegation {
        user_id: managed.user_id.clone(),
        agent_id: managed.agent_id.clone(),
        selected_team: selected.team.team_id.clone(),
        explicit_team: selected.header.is_some(),
        allowed_team_ids: scope(claims, selected.team.team_id.as_deref(), deps)?,
    };
    let granting = deps.managed.resolve(delegation).await?;
    if let Some(team_id) = granting
        && Some(&team_id) != selected.team.team_id.as_ref()
    {
        check_route(request, deps, AuthorizationError::GrantRouteDenied)?;
        let query = TeamRequest {
            team_id: &team_id,
            source: TeamSource::Writer,
            team_id_upsert: false,
        };
        selected.team.team = Some(
            get_team_object(deps.candidates.lookup, query)
                .await
                .map_err(|error| TeamSelectionError::Lookup(Box::new(error)))?
                .team,
        );
        selected.team.team_id = Some(team_id);
    }
    Ok(())
}

fn scope(
    claims: &JwtClaims<'_>,
    team_id: Option<&str>,
    deps: &Dependencies<'_>,
) -> Result<Option<BTreeSet<String>>, AuthorizationError> {
    if deps.settings.routing.fallback_to_db_teams {
        return Ok(None);
    }
    let claimed: BTreeSet<String> = claims.all_team_ids()?.into_iter().collect();
    if !claimed.is_empty() {
        return Ok(Some(claimed));
    }
    if claims.team_alias(None)?.is_some() {
        Ok(team_id.map(|id| BTreeSet::from([id.to_owned()])))
    } else {
        Ok(None)
    }
}
