use betterlite_db::identity_rows::key::Expiry;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use chrono::{DateTime, FixedOffset, NaiveDateTime};
use rust_decimal::Decimal;
use secrecy::SecretString;
use tracing::debug;

use crate::auth_context_sources::sso::abbreviate_api_key;
use crate::auth_errors::conversion::AuthFailure;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::errors;
use super::ports::{Dependencies, ProjectSnapshot, TeamLookup, TeamSnapshot};

// LiteLLM's no-database team read raises a plain Exception, which the HTTPException catch does not take
const NO_DATABASE_TEAM: &str =
    "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys";

// Check 3: an expired token is rejected unless the expiry is exactly now
pub(super) fn check_expiry(
    token: &UserAPIKeyAuth,
    presented: Option<&SecretString>,
    minimum_custom_key_length: i64,
    now: DateTime<FixedOffset>,
) -> Result<(), AuthFailure> {
    let Some(expires) = token.view.token.expires.as_ref() else {
        return Ok(());
    };
    let expiry_time = expiry_moment(expires)?;
    debug!(
        expiry = %display_datetime(expiry_time),
        current = %display_datetime(now),
        "checking if token expired"
    );
    if expiry_time >= now {
        return Ok(());
    }
    let abbreviation = presented.map_or_else(
        || "sk-...".to_owned(),
        |key| abbreviate_api_key(key, minimum_custom_key_length),
    );
    let message = format!(
        "Authentication Error - Expired Key. Key Expiry time {} and current time {}",
        display_datetime(expiry_time),
        display_datetime(now)
    );
    Err(errors::expired_key(message, abbreviation))
}

// datetime.fromisoformat: an aware spelling keeps its offset, and a naive one becomes UTC
fn expiry_moment(expires: &Expiry) -> Result<DateTime<FixedOffset>, AuthFailure> {
    match expires {
        Expiry::DateTime(at) => Ok(*at),
        Expiry::Text(text) => parse_isoformat(text),
    }
}

fn parse_isoformat(text: &str) -> Result<DateTime<FixedOffset>, AuthFailure> {
    if let Ok(aware) = DateTime::parse_from_rfc3339(text) {
        return Ok(aware);
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_error| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f"));
    match naive {
        Ok(value) => Ok(value.and_utc().fixed_offset()),
        Err(_error) => Err(errors::other(format!("Invalid isoformat string: '{text}'"))),
    }
}

// the f-string's datetime text: a space separator, microseconds only when nonzero, and a numeric offset
fn display_datetime(at: DateTime<FixedOffset>) -> String {
    let base = at.format("%Y-%m-%d %H:%M:%S").to_string();
    let micros = at.timestamp_subsec_micros();
    let fraction = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    let offset = at.offset().local_minus_utc();
    let sign = if offset < 0 { '-' } else { '+' };
    let absolute = offset.unsigned_abs();
    format!(
        "{base}{fraction}{sign}{:02}:{:02}",
        absolute / 3600,
        (absolute % 3600) / 60
    )
}

// Check 6: a fetched team replaces its permission and metadata; an HTTP failure falls back to the token's fields
pub(super) async fn refresh_team(
    deps: &Dependencies<'_>,
    token: &mut UserAPIKeyAuth,
) -> Result<(), AuthFailure> {
    match fetch_team(deps, token.view.token.team_id.as_deref()).await? {
        TeamResolution::Fetched(team) => apply_team(token, team),
        TeamResolution::Unavailable => {
            token.extra.team_object_permission = resolve_permission(deps, token).await?;
            // the fallback team is built from the token's own metadata, so it stays as it is
        }
        TeamResolution::Absent => token.extra.team_object_permission = None,
    }
    Ok(())
}

enum TeamResolution {
    Fetched(TeamSnapshot),
    Unavailable,
    Absent,
}

async fn fetch_team(
    deps: &Dependencies<'_>,
    team_id: Option<&str>,
) -> Result<TeamResolution, AuthFailure> {
    let Some(team_id) = team_id else {
        return Ok(TeamResolution::Absent);
    };
    if team_id == UI_TEAM_ID {
        return Ok(TeamResolution::Unavailable);
    }
    let Some(source) = deps.teams else {
        return Err(errors::other(NO_DATABASE_TEAM.to_owned()));
    };
    match source.get(team_id).await? {
        TeamLookup::Found(snapshot) => Ok(TeamResolution::Fetched(snapshot)),
        TeamLookup::HttpFailure => Ok(TeamResolution::Unavailable),
    }
}

fn apply_team(token: &mut UserAPIKeyAuth, team: TeamSnapshot) {
    token.extra.team_object_permission = team.object_permission;
    token.view.team_metadata = team.metadata;
}

async fn resolve_permission(
    deps: &Dependencies<'_>,
    token: &UserAPIKeyAuth,
) -> Result<Option<betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable>, AuthFailure>
{
    let Some(permissions) = deps.permissions else {
        return Ok(None);
    };
    permissions
        .resolve(token.view.team_object_permission_id.as_deref())
        .await
}

// B879's project read refreshes metadata and alias only for a row it returns
pub(super) async fn refresh_project(
    deps: &Dependencies<'_>,
    token: &mut UserAPIKeyAuth,
) -> Result<(), AuthFailure> {
    let Some(project_id) = token.view.token.project_id.clone() else {
        return Ok(());
    };
    let Some(source) = deps.projects else {
        return Ok(());
    };
    if let Some(ProjectSnapshot { metadata, alias }) = source.get(&project_id).await? {
        token.view.project_metadata = metadata;
        token.view.project_alias = alias;
    }
    Ok(())
}

// a positive global maximum still reads the coordinated spend for a zero-cost model and alerts on a known value
pub(super) async fn schedule_global_alert(
    deps: &Dependencies<'_>,
    token: &UserAPIKeyAuth,
) -> Result<(), AuthFailure> {
    let budget_enforced = deps.global_max_budget > Decimal::ZERO && deps.has_database;
    if !budget_enforced {
        return Ok(());
    }
    let Some(source) = deps.global_spend else {
        return Ok(());
    };
    let spend = source.current_spend().await?;
    let Some(alerts) = deps.proxy_alerts else {
        return Ok(());
    };
    if let Some(spend) = spend {
        alerts.schedule(super::ports::ProxyBudgetEvent {
            token: token.view.token.token.clone(),
            spend,
            max_budget: deps.global_max_budget,
            user_id: deps.admin_name.to_owned(),
            team_id: token.view.token.team_id.clone(),
        });
    }
    Ok(())
}
