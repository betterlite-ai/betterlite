use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError, decode_team_record};
use betterlite_db::team_rows::membership::{LiteLLMTeamMembership, MembershipBudget};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::team_access::caller::TeamCaller;
use rust_decimal::Decimal;
use serde::Serialize;
use serde::ser::Serializer;
use tokio_postgres::types::ToSql;

use crate::team_limits::memberships::all_team_memberships;
use crate::team_list_query::TeamListQueryError;
use crate::team_list_query::TeamListRejection;
use crate::team_list_query::lookup::org_admin_org_ids;

use super::params::LegacyParams;
use super::{TEAM_FLOAT_FIELDS, TeamListError, normalize_prisma_row, team_session};

// _raw_team_db(TeamRepository).find_many(include={"litellm_model_table": True})
const ORG_TEAMS_SQL: &str = "SELECT row_to_json(x)::text FROM (SELECT t.*, to_jsonb(m.*) AS litellm_model_table FROM \"LiteLLM_TeamTable\" t LEFT JOIN \"LiteLLM_ModelTable\" m ON t.\"model_id\" = m.\"id\" WHERE t.\"organization_id\" = ANY($1::text[])) x";
const ALL_TEAMS_SQL: &str = "SELECT row_to_json(x)::text FROM (SELECT t.*, to_jsonb(m.*) AS litellm_model_table FROM \"LiteLLM_TeamTable\" t LEFT JOIN \"LiteLLM_ModelTable\" m ON t.\"model_id\" = m.\"id\") x";
// _tokens_db(prisma_client).find_many(where={"team_id": team.team_id}), no expiry filter and no token stripping; a Prisma row without includes carries its relations as null
const TEAM_KEYS_SQL: &str = "SELECT (to_jsonb(t) || jsonb_build_object('litellm_budget_table', NULL, 'litellm_organization_table', NULL, 'litellm_project_table', NULL, 'object_permission', NULL, 'jwt_key_mappings', NULL))::text FROM \"LiteLLM_VerificationToken\" t WHERE t.\"team_id\" = $1";

const DEFAULT_ORGANIZATION: &str = "default_organization";

// Prisma hands the key Float columns to Python as floats, so a response writes 0.0 where jsonb writes 0
const KEY_FLOAT_FIELDS: [&str; 3] = ["spend", "total_spend", "max_budget"];

// TeamListResponseObject: the team row, its memberships and every stored key row
#[derive(Debug, Serialize)]
pub struct TeamListResponseObject {
    #[serde(flatten)]
    pub team: LiteLLMTeamTable,
    #[serde(serialize_with = "membership_rows")]
    pub team_memberships: Vec<LiteLLMTeamMembership>,
    pub keys: Vec<JsonData>,
}

pub async fn list_team(
    lookup: &UserLookup,
    caller: &UserAPIKeyAuth,
    client: PrismaClient<'_>,
    params: &LegacyParams,
) -> Result<Vec<TeamListResponseObject>, TeamListError> {
    let teams = authorized_teams(lookup, caller, client, params.user_id.as_deref()).await?;
    let team_ids: Vec<String> = teams.iter().filter_map(team_id_of).collect();
    let memberships =
        all_team_memberships(client.writer, &team_ids, params.user_id.as_deref()).await?;
    let mut responses = Vec::with_capacity(teams.len());
    for record in &teams {
        let Some(row) = response_row(client, record, &memberships).await? else {
            continue;
        };
        responses.push(row);
    }
    responses.sort_by(|left, right| {
        let left_alias = left.team.fields.base.team_alias.as_deref().unwrap_or("");
        let right_alias = right.team.fields.base.team_alias.as_deref().unwrap_or("");
        left_alias.cmp(right_alias)
    });
    Ok(filter_organization(
        responses,
        params.organization_id.as_deref(),
    ))
}

async fn response_row(
    client: PrismaClient<'_>,
    record: &TeamRecord,
    memberships: &[LiteLLMTeamMembership],
) -> Result<Option<TeamListResponseObject>, TeamListError> {
    let id = team_id_of(record);
    let keys = match id.as_deref() {
        Some(team_id) => read_keys(client, team_id).await?,
        None => Vec::new(),
    };
    let team = match decode_team_record(Some(record)) {
        Ok(Some(team)) => team,
        Ok(None) => return Ok(None),
        Err(error) => {
            let missing = id.as_deref().unwrap_or("");
            tracing::error!(
                "Invalid team object for team_id: {missing}. team_object={record:?}. Error: {error}"
            );
            return Ok(None);
        }
    };
    let team_memberships = memberships
        .iter()
        .filter(|membership| Some(membership.team_id.as_str()) == id.as_deref())
        .cloned()
        .collect();
    Ok(Some(TeamListResponseObject {
        team,
        team_memberships,
        keys,
    }))
}

// LiteLLM's membership model renders its Float columns as floats, while a stored Decimal keeps jsonb's integer text
#[derive(Serialize)]
struct MembershipRow<'a> {
    user_id: &'a str,
    team_id: &'a str,
    budget_id: Option<&'a str>,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    spend: Option<Decimal>,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    total_spend: Option<Decimal>,
    litellm_budget_table: Option<&'a MembershipBudget>,
}

fn membership_rows<S>(
    memberships: &[LiteLLMTeamMembership],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let rows: Vec<MembershipRow<'_>> = memberships
        .iter()
        .map(|membership| MembershipRow {
            user_id: &membership.user_id,
            team_id: &membership.team_id,
            budget_id: membership.budget_id.as_deref(),
            spend: membership.spend.0,
            total_spend: membership.total_spend.0,
            litellm_budget_table: membership.litellm_budget_table.as_ref(),
        })
        .collect();
    rows.serialize(serializer)
}

// a stored key row reaches the response the way Prisma's generated client reads it
fn stored_key_row(text: &str) -> Result<JsonData, TeamListError> {
    let mut record = TeamRecord::parse(text.as_bytes())
        .map_err(TeamListQueryError::from)?
        .ok_or_else(|| TeamListQueryError::from(TeamRecordError::NotAnObject))?;
    normalize_prisma_row(&mut record, &KEY_FLOAT_FIELDS);
    Ok(JsonData::Object(record.fields.into_iter().collect()))
}

fn filter_organization(
    responses: Vec<TeamListResponseObject>,
    organization_id: Option<&str>,
) -> Vec<TeamListResponseObject> {
    match organization_id {
        None => responses,
        Some(DEFAULT_ORGANIZATION) => responses
            .into_iter()
            .filter(|row| row.team.fields.base.organization_id.is_none())
            .collect(),
        Some(wanted) => responses
            .into_iter()
            .filter(|row| row.team.fields.base.organization_id.as_deref() == Some(wanted))
            .collect(),
    }
}

// _authorize_and_filter_teams: a proxy admin sees every team, an org admin their orgs or own membership union, an ordinary user only their own query
async fn authorized_teams(
    lookup: &UserLookup,
    caller: &UserAPIKeyAuth,
    client: PrismaClient<'_>,
    user_id: Option<&str>,
) -> Result<Vec<TeamRecord>, TeamListError> {
    let identity = TeamCaller::try_from(caller).map_err(TeamListQueryError::from)?;
    let is_own_query = matches!(
        (user_id, identity.user_id.as_deref()),
        (Some(wanted), Some(owner)) if wanted == owner
    );
    let allowed_org_ids = legacy_org_scope(lookup, caller, &identity, is_own_query).await?;
    let records = match allowed_org_ids.as_deref() {
        Some(org_ids) if !is_own_query => read_records(client, ORG_TEAMS_SQL, &[&org_ids]).await?,
        Some(_) | None => read_records(client, ALL_TEAMS_SQL, &[]).await?,
    };
    Ok(roster_filter(records, user_id))
}

async fn legacy_org_scope(
    lookup: &UserLookup,
    caller: &UserAPIKeyAuth,
    identity: &TeamCaller,
    is_own_query: bool,
) -> Result<Option<Vec<String>>, TeamListError> {
    if user_api_key_has_admin_view(caller) {
        return Ok(None);
    }
    // the caller's org-admin orgs, with a missing user row read as no scope at all
    if let Some(owner) = identity.user_id.as_deref()
        && let Some(org_ids) = org_admin_org_ids(lookup, owner).await?
    {
        return Ok(Some(org_ids));
    }
    if is_own_query {
        return Ok(None);
    }
    let role = identity
        .user_role
        .map_or_else(|| String::from("None"), |role| role.to_string());
    Err(TeamListError::Query(TeamListQueryError::Rejected(
        TeamListRejection::OtherTeams { role },
    )))
}

async fn read_records(
    client: PrismaClient<'_>,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<TeamRecord>, TeamListError> {
    let session = team_session(client).await?;
    let rows = session.query(sql, params).await.map_err(backend)?;
    let mut records = Vec::with_capacity(rows.len());
    for row in &rows {
        let text: String = row.try_get(0).map_err(backend)?;
        let mut record = TeamRecord::parse(text.as_bytes())
            .map_err(TeamListQueryError::from)?
            .ok_or_else(|| TeamListQueryError::from(TeamRecordError::NotAnObject))?;
        normalize_prisma_row(&mut record, &TEAM_FLOAT_FIELDS);
        records.push(record);
    }
    Ok(records)
}

fn roster_filter(records: Vec<TeamRecord>, user_id: Option<&str>) -> Vec<TeamRecord> {
    let Some(wanted) = user_id.filter(|value| !value.is_empty()) else {
        return records;
    };
    records
        .into_iter()
        .filter(|record| roster_has_member(record, wanted))
        .collect()
}

fn roster_has_member(record: &TeamRecord, user_id: &str) -> bool {
    let Some(JsonData::Array(members)) = record.fields.get("members_with_roles") else {
        return false;
    };
    members.iter().any(|member| {
        matches!(
            member,
            JsonData::Object(fields)
                if matches!(fields.get("user_id"), Some(JsonData::String(id)) if id == user_id)
        )
    })
}

fn team_id_of(record: &TeamRecord) -> Option<String> {
    match record.fields.get("team_id") {
        Some(JsonData::String(team_id)) => Some(team_id.clone()),
        Some(_) | None => None,
    }
}

async fn read_keys(
    client: PrismaClient<'_>,
    team_id: &str,
) -> Result<Vec<JsonData>, TeamListError> {
    let session = client.writer.session().await?;
    let rows = session
        .query(TEAM_KEYS_SQL, &[&team_id])
        .await
        .map_err(backend)?;
    let mut keys = Vec::with_capacity(rows.len());
    for row in &rows {
        let text: String = row.try_get(0).map_err(backend)?;
        keys.push(stored_key_row(&text)?);
    }
    Ok(keys)
}
