use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::jwt_db_teams::admin::attach_team_from_header_for_admin;
use betterlite_auth::jwt_db_teams::membership::validate_header_team_in_db_membership;
use betterlite_auth::jwt_db_teams::settings::DbTeamSettings;
use betterlite_auth::jwt_db_teams::single::resolve_single_team_fallback;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_error::proxy_exception::ProxyException;

use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;

mod tests;

// which fallback B877 selected for this request; the database scan needs its router-backed view and stays with B877
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackOperation {
    AdminAttachment,
    SingleTeam,
    HeaderMembership,
}

// the caller facts and reads a fallback needs, built by the JWT identity stage
pub struct JwtDbTeamsRule {
    pub operation: FallbackOperation,
    pub user_teams: Vec<String>,
    pub user_id: Option<String>,
    pub team_id_upsert: Option<bool>,
    pub lookup: Arc<TeamLookup>,
    pub memberships: Arc<MembershipLookup>,
    pub header_value: Option<String>,
    pub resolved_team_id: Option<String>,
}

impl fmt::Debug for JwtDbTeamsRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JwtDbTeamsRule")
            .field("operation", &self.operation)
            .field("user_teams", &self.user_teams)
            .field("user_id", &self.user_id)
            .field("team_id_upsert", &self.team_id_upsert)
            .field("header_value", &self.header_value)
            .field("resolved_team_id", &self.resolved_team_id)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct JwtDbTeamsStageInput {
    pub context: AuthContext,
    pub rule: Option<Arc<JwtDbTeamsRule>>,
    pub settings: Option<DbTeamSettings>,
    pub headers: BTreeMap<String, String>,
    pub route: String,
    pub request_method: Option<String>,
}

// the auth loop builds one StageInput per backend; a request without a fallback rule passes through untouched
pub(crate) fn stage_input(
    request: &Request<Body>,
    authenticated: Option<&AuthContext>,
) -> Result<StageInput, StageFailure> {
    let context = authenticated
        .cloned()
        .ok_or(AuthenticationFailure::Missing)?;
    let rule = request.extensions().get::<Arc<JwtDbTeamsRule>>().cloned();
    let settings = request
        .extensions()
        .get::<Arc<ServerState>>()
        .map(|state| state.jwt_db_teams.settings.clone());
    let headers = if rule.is_some() {
        request_headers(request)
    } else {
        BTreeMap::new()
    };
    Ok(StageInput::JwtDbTeams(Box::new(JwtDbTeamsStageInput {
        context,
        rule,
        settings,
        headers,
        route: request.uri().path().to_owned(),
        request_method: Some(request.method().as_str().to_owned()),
    })))
}

fn request_headers(request: &Request<Body>) -> BTreeMap<String, String> {
    request
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}

// the fallback reads the cache, database and membership rows, so the caller awaits it on the owned input
pub(crate) async fn prefetch(stage: &JwtDbTeamsStageInput) -> Result<(), Box<ProxyException>> {
    let (Some(rule), Some(settings)) = (stage.rule.as_deref(), stage.settings.as_ref()) else {
        return Ok(());
    };
    match rule.operation {
        // the admin helper warns and continues itself; only an attached team changes the outcome
        FallbackOperation::AdminAttachment => {
            attach_team_from_header_for_admin(
                &stage.route,
                Some(&stage.headers),
                rule.team_id_upsert,
                &rule.lookup,
                settings,
            )
            .await;
            Ok(())
        }
        FallbackOperation::SingleTeam => resolve_single_team_fallback(
            &rule.user_teams,
            rule.user_id.as_deref(),
            rule.team_id_upsert,
            &rule.lookup,
            &rule.memberships,
        )
        .await
        .map(|_resolved| ())
        .map_err(|error| Box::new(error.into_proxy_exception())),
        FallbackOperation::HeaderMembership => {
            let team_id = rule.resolved_team_id.as_deref().unwrap_or_default();
            let header_value = rule.header_value.as_deref().unwrap_or_default();
            validate_header_team_in_db_membership(team_id, &rule.user_teams, header_value)
                .map_err(|error| Box::new(error.into_proxy_exception()))
        }
    }
}

pub(crate) async fn prefetched(
    stage: Box<JwtDbTeamsStageInput>,
) -> Result<StageInput, StageFailure> {
    prefetch(&stage).await.map_err(StageFailure::JwtDbTeams)?;
    Ok(StageInput::JwtDbTeams(stage))
}

pub(crate) fn run_stage(stage: &JwtDbTeamsStageInput) -> Result<AuthContext, StageFailure> {
    Ok(stage.context.clone())
}
