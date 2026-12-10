use std::collections::{BTreeMap, BTreeSet};

use secrecy::ExposeSecret as _;
use serde::{Deserialize, Deserializer};
use tokio_postgres::{Client, types::ToSql};

use crate::dashboard::payload::JsonPayload;
use crate::{
    daily_usage, dashboard, dashboard_governance, discovery_skills,
    error::FixtureError,
    finops, pinned_schema, scim, search_tools,
    seed::{CallerRole, FixtureSeed, TeamRow},
    sql::BASELINE,
};

macro_rules! insert_rows {
    ($client:expr, $rows:expr, $sql:expr, $($field:ident),+) => {
        for row in $rows {
            let params: &[&(dyn ToSql + Sync)] = &[$(&row.$field),+];
            $client.execute($sql, params).await.map_err(FixtureError::Database)?;
        }
    };
}

const USERS_INSERT: &str =
    "INSERT INTO \"LiteLLM_UserTable\" (\"user_id\",\"user_email\",\"models\") VALUES ($1,$2,$3)";

// the project and access group tables exist only in the pinned schema, so a seed without those rows inserts nothing
const PROJECTS_SQL: &str = "INSERT INTO \"LiteLLM_ProjectTable\" (\"project_id\",\"models\",\"created_by\",\"updated_by\") VALUES ($1,$2,$3,$4)";

// the three list columns are the only team columns the pinned schema declares without a default, so NULL has to be written
const TEAMS_INSERT: &str = "INSERT INTO \"LiteLLM_TeamTable\" (\"team_id\",\"team_alias\",\"models\",\"admins\",\"members\") VALUES ($1,$2,$3,$4,$5)";

const GROUPS_SQL: &str = "INSERT INTO \"LiteLLM_AccessGroupTable\" (\"access_group_id\",\"access_group_name\",\"access_model_names\") VALUES ($1,$2,$3)";

// both the fixture seed and the HTTP scenario setup insert budgets through this one statement
pub(crate) const BUDGET_INSERT: &str = "INSERT INTO \"LiteLLM_BudgetTable\" (\"budget_id\",\"max_budget\",\"soft_budget\",\"created_by\",\"updated_by\") VALUES ($1,$2::numeric::float8,$3::numeric::float8,$4,$5)";

// the budget row exists before a membership names it, since the pinned schema declares that foreign key
const MEMBERS_INSERT: &str = "INSERT INTO \"LiteLLM_TeamMembership\" (\"user_id\",\"team_id\",\"budget_id\") VALUES ($1,$2,$3)";

const TEAM_GROUPS_UPDATE: &str =
    "UPDATE \"LiteLLM_TeamTable\" SET \"access_group_ids\" = $2 WHERE \"team_id\" = $1";

const BUDGET_MODELS_UPDATE: &str =
    "UPDATE \"LiteLLM_BudgetTable\" SET \"allowed_models\" = $2 WHERE \"budget_id\" = $1";

const KEY_INSERT: &str = "INSERT INTO \"LiteLLM_VerificationToken\" (\"token\",\"user_id\",\"team_id\",\"blocked\",\"expires\",\"models\") VALUES ($1,$2,$3,$4,$5,$6)";

// allowed_routes, access_group_ids and project_id are pinned-schema columns, so a row that sets none writes none
const KEY_PINNED_UPDATE: &str = "UPDATE \"LiteLLM_VerificationToken\" SET \"allowed_routes\" = COALESCE($2, \"allowed_routes\"), \"access_group_ids\" = COALESCE($3, \"access_group_ids\"), \"project_id\" = COALESCE($4, \"project_id\") WHERE \"token\" = $1";

const TEAM_METADATA_UPDATE: &str =
    "UPDATE \"LiteLLM_TeamTable\" SET \"metadata\" = $2::text::jsonb WHERE \"team_id\" = $1";

const KEY_METADATA_UPDATE: &str =
    "UPDATE \"LiteLLM_VerificationToken\" SET \"metadata\" = $2::text::jsonb WHERE \"token\" = $1";

const ROLE_UPDATE: &str =
    "UPDATE \"LiteLLM_UserTable\" SET \"user_role\" = $1 WHERE \"user_id\" = $2";

const ORGANIZATION_MEMBERS_INSERT: &str = "INSERT INTO \"LiteLLM_OrganizationMembership\" (\"user_id\",\"organization_id\",\"user_role\") VALUES ($1,$2,$3)";

// a team seed's null_lists rides on the row metadata until the insert, and seed_base_rows strips it before the metadata update
pub(crate) const NULL_LISTS_METADATA: &str = "$betterlite_null_lists";
const TEAM_LIST_COLUMNS: [&str; 3] = ["admins", "members", "models"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TeamRowWire {
    team_id: String,
    #[serde(default)]
    team_alias: Option<String>,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default, deserialize_with = "list_columns")]
    null_lists: Vec<String>,
    #[serde(default)]
    access_group_ids: Vec<String>,
    #[serde(default)]
    metadata: BTreeMap<String, JsonPayload>,
}

impl From<TeamRowWire> for TeamRow {
    fn from(wire: TeamRowWire) -> Self {
        let mut metadata = wire.metadata;
        if !wire.null_lists.is_empty() {
            let names = wire.null_lists.into_iter().map(JsonPayload::Text).collect();
            metadata.insert(NULL_LISTS_METADATA.to_owned(), JsonPayload::Array(names));
        }
        Self {
            team_id: wire.team_id,
            team_alias: wire.team_alias,
            models: wire.models,
            access_group_ids: wire.access_group_ids,
            metadata,
        }
    }
}

fn list_columns<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let names = Vec::<String>::deserialize(deserializer)?;
    let unknown = names
        .iter()
        .find(|name| !TEAM_LIST_COLUMNS.contains(&name.as_str()));
    if let Some(name) = unknown {
        return Err(serde::de::Error::custom(format!(
            "unknown team list column {name}"
        )));
    }
    Ok(names)
}

// one line per table, in the order the statements insert the rows
#[rustfmt::skip]
pub(crate) async fn seed_database(client: &Client, seed: &FixtureSeed) -> Result<(), FixtureError> {
    seed_base_rows(client, seed).await?;
    insert_rows!(client, &seed.access_groups, GROUPS_SQL, access_group_id, access_group_name, access_model_names);
    insert_rows!(client, &seed.budgets, BUDGET_INSERT, budget_id, max_budget, soft_budget, user_id, user_id);
    insert_rows!(client, &seed.memberships, MEMBERS_INSERT, user_id, team_id, budget_id);
    seed_keys(client, seed).await?;
    seed_pinned_columns(client, seed).await?;
    seed_extensions(client, seed).await?;
    // the organizations the memberships name come from the finops seed, which runs above
    seed_organization_memberships(client, seed).await
}

// the rows every other table's foreign keys point at come first
#[rustfmt::skip]
async fn seed_base_rows(client: &Client, seed: &FixtureSeed) -> Result<(), FixtureError> {
    insert_rows!(client, &seed.users, USERS_INSERT, user_id, user_email, models);
    insert_rows!(client, &seed.projects, PROJECTS_SQL, project_id, models, created_by, updated_by);
    // a row that names no NULL list keeps the legacy write: models from the seed, admins and members NULL
    for row in &seed.teams {
        let mut metadata = row.metadata.clone();
        let null_lists = take_null_lists(&mut metadata);
        let opted_in = !null_lists.is_empty();
        let no_lists: &[String] = &[];
        let models = (!null_lists.contains("models")).then_some(row.models.as_slice());
        let admins = (opted_in && !null_lists.contains("admins")).then_some(no_lists);
        let members = (opted_in && !null_lists.contains("members")).then_some(no_lists);
        let params: &[&(dyn ToSql + Sync)] = &[&row.team_id, &row.team_alias, &models, &admins, &members];
        execute(client, TEAMS_INSERT, params).await?;
        set_metadata(client, TEAM_METADATA_UPDATE, &row.team_id, &metadata).await?;
    }
    Ok(())
}

// the marker is ours, so a value of another shape is dropped with it rather than failed
fn take_null_lists(metadata: &mut BTreeMap<String, JsonPayload>) -> BTreeSet<String> {
    let Some(JsonPayload::Array(names)) = metadata.remove(NULL_LISTS_METADATA) else {
        return BTreeSet::new();
    };
    let mut columns = BTreeSet::new();
    for name in names {
        if let JsonPayload::Text(name) = name {
            columns.insert(name);
        }
    }
    columns
}

async fn execute(
    client: &Client,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<(), FixtureError> {
    client
        .execute(sql, params)
        .await
        .map_err(FixtureError::Database)?;
    Ok(())
}

// access_group_ids, allowed_models, allowed_routes and project_id are pinned-schema columns, so only a row that sets one writes it
async fn seed_pinned_columns(client: &Client, seed: &FixtureSeed) -> Result<(), FixtureError> {
    for row in &seed.teams {
        if !row.access_group_ids.is_empty() {
            execute(
                client,
                TEAM_GROUPS_UPDATE,
                &[&row.team_id, &row.access_group_ids],
            )
            .await?;
        }
    }
    for row in &seed.budgets {
        if !row.allowed_models.is_empty() {
            execute(
                client,
                BUDGET_MODELS_UPDATE,
                &[&row.budget_id, &row.allowed_models],
            )
            .await?;
        }
    }
    for row in &seed.keys {
        let routes = (!row.allowed_routes.is_empty()).then_some(&row.allowed_routes);
        let groups = (!row.access_group_ids.is_empty()).then_some(&row.access_group_ids);
        if routes.is_some() || groups.is_some() || row.project_id.is_some() {
            let hash = FixtureSeed::key_hash(row.token.expose_secret());
            execute(
                client,
                KEY_PINNED_UPDATE,
                &[&hash, &routes, &groups, &row.project_id],
            )
            .await?;
        }
    }
    Ok(())
}

pub(crate) async fn schema_statements(seed: &FixtureSeed) -> Result<Vec<String>, FixtureError> {
    if seed.dashboard.is_some() {
        return Ok(pinned_schema::statements().await?);
    }
    if seed.daily_usage.is_some() || seed.finops.is_some() {
        return Ok(vec![format!("{BASELINE}{}", daily_usage::SCHEMA)]);
    }
    Ok(vec![BASELINE.to_owned()])
}

async fn seed_extensions(client: &Client, seed: &FixtureSeed) -> Result<(), FixtureError> {
    if let Some(rows) = &seed.daily_usage {
        daily_usage::seed(client, rows, &seed.keys).await?;
    }
    if let Some(finops_seed) = &seed.finops {
        finops::seed(client, finops_seed).await?;
    }
    if let Some(scim_seed) = &seed.scim {
        scim::seed(client, scim_seed).await?;
    }
    if let Some(discovery) = &seed.discovery_skills {
        discovery_skills::seed(client, discovery).await?;
    }
    if let Some(search) = &seed.search_tools {
        search_tools::seed(client, search).await?;
    }
    if let Some(dashboard_seed) = &seed.dashboard {
        dashboard::seed(client, dashboard_seed, seed).await?;
    }
    if let Some(governance) = &seed.dashboard_governance {
        dashboard_governance::seed(client, governance, seed).await?;
    }
    Ok(())
}

async fn seed_organization_memberships(
    client: &Client,
    seed: &FixtureSeed,
) -> Result<(), FixtureError> {
    for row in &seed.organization_memberships {
        let role = row.user_role.map(CallerRole::as_wire);
        execute(
            client,
            ORGANIZATION_MEMBERS_INSERT,
            &[&row.user_id, &row.organization_id, &role],
        )
        .await?;
    }
    Ok(())
}

async fn seed_keys(client: &Client, seed: &FixtureSeed) -> Result<(), FixtureError> {
    for row in &seed.keys {
        let hash = FixtureSeed::key_hash(row.token.expose_secret());
        // expires is timestamp(3) without a time zone, so the UTC moment is bound naive
        let expires = row.expires.map(|at| at.naive_utc());
        let params: &[&(dyn ToSql + Sync)] = &[
            &hash,
            &row.user_id,
            &row.team_id,
            &row.blocked,
            &expires,
            &row.models,
        ];
        execute(client, KEY_INSERT, params).await?;
        if let Some(role) = row.role {
            execute(client, ROLE_UPDATE, &[&role.as_wire(), &row.user_id]).await?;
        }
        set_metadata(client, KEY_METADATA_UPDATE, &hash, &row.metadata).await?;
    }
    Ok(())
}

// an empty map is the column's default, so a row without metadata skips the update
async fn set_metadata(
    client: &Client,
    statement: &str,
    target: &str,
    metadata: &BTreeMap<String, JsonPayload>,
) -> Result<(), FixtureError> {
    if metadata.is_empty() {
        return Ok(());
    }
    let text = serde_json::to_string(metadata)
        .map_err(|source| FixtureError::MetadataNotSerializable { source })?;
    execute(client, statement, &[&target, &text]).await
}
