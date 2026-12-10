use super::error::SignupError;
use async_trait::async_trait;
use betterlite_db::postgres_store::{
    errors::backend,
    repository::Repository,
    rows::{Key, KeyColumn},
    session::PostgresStore,
};
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};
use betterlite_db::user_repository::tables::ORGANIZATION_TABLE;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

#[async_trait]
pub trait References: Send + Sync {
    async fn team_ids(&self, ids: &[String]) -> Result<BTreeSet<String>, SignupError>;
    async fn organization_exists(&self, id: &str) -> Result<bool, SignupError>;
}

#[async_trait]
impl References for PostgresStore {
    async fn team_ids(&self, ids: &[String]) -> Result<BTreeSet<String>, SignupError> {
        let client = self.session().await?;
        let rows = client.query("SELECT row_to_json(t)::text FROM \"LiteLLM_TeamTable\" t WHERE team_id = ANY($1::text[])", &[&ids]).await.map_err(backend::<Infallible>)?;
        let mut found = BTreeSet::new();
        for row in rows {
            let text: String = row.try_get(0).map_err(backend::<Infallible>)?;
            let record = TeamRecord::parse(text.as_bytes())?;
            if let Some(team) = decode_team_record(record.as_ref())? {
                found.insert(team.fields.base.team_id);
            }
        }
        Ok(found)
    }
    async fn organization_exists(&self, id: &str) -> Result<bool, SignupError> {
        let client = self.session().await?;
        let repository = Repository {
            client: Some(&client),
            table: ORGANIZATION_TABLE,
        };
        Ok(repository
            .exists(Key {
                column: KeyColumn::Id,
                value: &id,
            })
            .await?)
    }
}

pub async fn validate_teams(
    ids: &[String],
    database: Option<&dyn References>,
) -> Result<(), SignupError> {
    if ids.is_empty() {
        return Ok(());
    }
    let duplicates = duplicate_ids(ids);
    if !duplicates.is_empty() {
        return Err(SignupError::Reference(format!(
            "Duplicate default team id(s): {}. List each default team only once.",
            duplicates.join(", ")
        )));
    }
    let existing = database
        .ok_or(SignupError::NoDatabase)?
        .team_ids(ids)
        .await?;
    let missing: Vec<&str> = ids
        .iter()
        .filter(|id| !existing.contains(*id))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(SignupError::Reference(format!(
            "Team(s) not found: {}. A team must exist before it can be set as a default team for new users.",
            missing.join(", ")
        )));
    }
    Ok(())
}

fn duplicate_ids(ids: &[String]) -> Vec<&str> {
    let mut counts = BTreeMap::new();
    for id in ids {
        counts
            .entry(id)
            .and_modify(|repeated| *repeated = true)
            .or_insert(false);
    }
    let mut seen = BTreeSet::new();
    ids.iter()
        .filter(|id| counts.get(id).copied().unwrap_or_default() && seen.insert(*id))
        .map(String::as_str)
        .collect()
}

pub async fn validate_organization(
    id: Option<&str>,
    database: Option<&dyn References>,
) -> Result<(), SignupError> {
    let Some(organization) = id else {
        return Ok(());
    };
    let source = database.ok_or(SignupError::NoDatabase)?;
    if source.organization_exists(organization).await? {
        return Ok(());
    }
    Err(SignupError::Reference(format!(
        "Organization not found: {organization}. An organization must exist before it can be set as the default organization for new teams."
    )))
}
