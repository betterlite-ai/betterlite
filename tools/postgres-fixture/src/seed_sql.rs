use std::collections::BTreeSet;

use secrecy::ExposeSecret as _;
use tokio_postgres::{Client, types::ToSql};

use crate::{
    daily_usage, dashboard, dashboard_governance, discovery_skills, error::FixtureError, finops,
    pinned_schema, scim, search_tools, seed::FixtureSeed, sql::BASELINE,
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

const TEAMS_INSERT: &str =
    "INSERT INTO \"LiteLLM_TeamTable\" (\"team_id\",\"team_alias\",\"models\") VALUES ($1,$2,$3)";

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

const ROLE_UPDATE: &str =
    "UPDATE \"LiteLLM_UserTable\" SET \"user_role\" = $1 WHERE \"user_id\" = $2";

// one line per table, in the order the statements insert the rows
#[rustfmt::skip]
pub(crate) async fn seed_database(client: &Client, seed: &FixtureSeed) -> Result<(), FixtureError> {
    seed_base_rows(client, seed).await?;
    insert_rows!(client, &seed.access_groups, GROUPS_SQL, access_group_id, access_group_name, access_model_names);
    insert_rows!(client, &seed.budgets, BUDGET_INSERT, budget_id, max_budget, soft_budget, user_id, user_id);
    insert_rows!(client, &seed.memberships, MEMBERS_INSERT, user_id, team_id, budget_id);
    seed_keys(client, seed).await?;
    seed_pinned_columns(client, seed).await?;
    seed_extensions(client, seed).await
}

// the rows every other table's foreign keys point at come first
#[rustfmt::skip]
async fn seed_base_rows(client: &Client, seed: &FixtureSeed) -> Result<(), FixtureError> {
    insert_rows!(client, &seed.users, USERS_INSERT, user_id, user_email, models);
    insert_rows!(client, &seed.projects, PROJECTS_SQL, project_id, models, created_by, updated_by);
    insert_rows!(client, &seed.teams, TEAMS_INSERT, team_id, team_alias, models);
    Ok(())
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
    }
    Ok(())
}

pub(crate) fn validate_references(seed: &FixtureSeed) -> Result<(), FixtureError> {
    let users: BTreeSet<&str> = seed.users.iter().map(|row| row.user_id.as_str()).collect();
    let teams: BTreeSet<&str> = seed.teams.iter().map(|row| row.team_id.as_str()).collect();
    for key in &seed.keys {
        ensure_reference(&users, &key.user_id, "key")?;
        if let Some(team_id) = &key.team_id
            && !teams.contains(team_id.as_str())
        {
            return Err(FixtureError::MissingReference {
                relation: "key",
                kind: "team",
                identity: team_id.clone(),
            });
        }
    }
    for membership in &seed.memberships {
        ensure_reference(&users, &membership.user_id, "membership")?;
        ensure_reference(&teams, &membership.team_id, "membership")?;
    }
    for budget in &seed.budgets {
        ensure_reference(&users, &budget.user_id, "budget")?;
    }
    for mapping in &seed.jwt_mappings {
        ensure_reference(&users, &mapping.user_id, "JWT mapping")?;
    }
    Ok(())
}

fn ensure_reference(
    principals: &BTreeSet<&str>,
    identity: &str,
    relation: &'static str,
) -> Result<(), FixtureError> {
    if !principals.contains(identity) {
        return Err(FixtureError::MissingReference {
            relation,
            kind: "principal",
            identity: identity.to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn unique<T, I>(values: I, kind: &'static str) -> Result<(), FixtureError>
where
    T: Ord,
    I: IntoIterator<Item = T>,
{
    let mut seen = BTreeSet::new();
    for (index, value) in values.into_iter().enumerate() {
        if !seen.insert(value) {
            return Err(FixtureError::DuplicateIdentity { kind, index });
        }
    }
    Ok(())
}

// the project, access group and member budget columns exist only in the pinned schema, so their references are checked here
pub(crate) fn validate_grants(seed: &FixtureSeed) -> Result<(), FixtureError> {
    for key in &seed.keys {
        if let Some(project_id) = &key.project_id
            && !seed
                .projects
                .iter()
                .any(|row| row.project_id == *project_id)
        {
            return Err(FixtureError::MissingReference {
                relation: "key",
                kind: "project",
                identity: project_id.clone(),
            });
        }
        ensure_group_references(seed, &key.access_group_ids, "key")?;
    }
    for team in &seed.teams {
        ensure_group_references(seed, &team.access_group_ids, "team")?;
    }
    for membership in &seed.memberships {
        if let Some(budget_id) = &membership.budget_id
            && !seed.budgets.iter().any(|row| row.budget_id == *budget_id)
        {
            return Err(FixtureError::MissingReference {
                relation: "membership",
                kind: "budget",
                identity: budget_id.clone(),
            });
        }
    }
    Ok(())
}

fn ensure_group_references(
    seed: &FixtureSeed,
    access_group_ids: &[String],
    relation: &'static str,
) -> Result<(), FixtureError> {
    for id in access_group_ids {
        if !seed
            .access_groups
            .iter()
            .any(|row| row.access_group_id == *id)
        {
            return Err(FixtureError::MissingReference {
                relation,
                kind: "access group",
                identity: id.clone(),
            });
        }
    }
    Ok(())
}
