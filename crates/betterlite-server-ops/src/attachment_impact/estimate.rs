use super::{
    error::AttachmentImpactError,
    matching::{filter_by_tags, matches_any},
    store::{Row, Selection},
};
use betterlite_db::{
    key_repository::TokenTableAccess, postgres_store::session::PostgresStore,
    table_ops::TableSettings, team_repository::repository::TeamTable,
};
use betterlite_env::number;
use betterlite_policy::records::{
    attachment::PolicyAttachmentCreateRequest, resolution::AttachmentImpactResponse,
};
use std::collections::HashSet;

pub fn row_limit_from_env(value: Option<&str>) -> Result<u32, AttachmentImpactError> {
    number("MAX_POLICY_ESTIMATE_IMPACT_ROWS", value.unwrap_or_default())
        .map(|parsed| parsed.unwrap_or(1000))
        .map_err(AttachmentImpactError::Limit)
}

#[derive(Clone)]
pub struct AttachmentImpact {
    pub(super) keys: PostgresStore,
    pub(super) teams: PostgresStore,
    pub(super) row_limit: u32,
    pub(super) settings: TableSettings,
}

impl AttachmentImpact {
    #[must_use]
    pub fn new(keys: &dyn TokenTableAccess, teams: &TeamTable<'_>, row_limit: u32) -> Self {
        Self {
            keys: PostgresStore {
                pool: Some(keys.pool().clone()),
            },
            teams: teams.store.clone(),
            row_limit,
            settings: TableSettings::default(),
        }
    }

    pub async fn estimate(
        &self,
        request: &PolicyAttachmentCreateRequest,
    ) -> Result<AttachmentImpactResponse, AttachmentImpactError> {
        if request.scope.as_deref() == Some("*") {
            return Ok(AttachmentImpactResponse {
                affected_keys_count: -1,
                affected_teams_count: -1,
                sample_keys: vec!["(global scope \u{2014} affects all keys)".to_owned()],
                sample_teams: vec!["(global scope \u{2014} affects all teams)".to_owned()],
                unnamed_keys_count: 0,
                unnamed_teams_count: 0,
            });
        }
        let tags = request.tags.as_deref().unwrap_or_default();
        let teams = request.teams.as_deref().unwrap_or_default();
        let keys = request.keys.as_deref().unwrap_or_default();
        let mut result = AttachmentImpactResponse::default();
        if !tags.is_empty() || !teams.is_empty() {
            let rows = Selection::AllTeams.fetch(self).await?;
            if !tags.is_empty() {
                (result.sample_keys, result.unnamed_keys_count) =
                    filter_by_tags(&Selection::AllKeys.fetch(self).await?, tags);
                (result.sample_teams, result.unnamed_teams_count) = filter_by_tags(&rows, tags);
            }
            if !teams.is_empty() {
                self.add_teams(&rows, teams, &mut result).await?;
            }
        }
        if !keys.is_empty() {
            let rows = Selection::KeysByAlias(keys).fetch(self).await?;
            append_keys(&mut result, rows, Some(keys));
        }
        result.affected_keys_count =
            i64::try_from(result.sample_keys.len())?.saturating_add(result.unnamed_keys_count);
        result.affected_teams_count =
            i64::try_from(result.sample_teams.len())?.saturating_add(result.unnamed_teams_count);
        result.sample_keys.truncate(10);
        result.sample_teams.truncate(10);
        Ok(result)
    }

    async fn add_teams(
        &self,
        rows: &[Row],
        patterns: &[String],
        result: &mut AttachmentImpactResponse,
    ) -> Result<(), AttachmentImpactError> {
        let existing: HashSet<_> = result.sample_teams.iter().collect();
        let mut ids = Vec::new();
        let mut names = Vec::new();
        for row in rows {
            let Some(id) = row.team_id.as_deref() else {
                continue;
            };
            if !row.alias.is_empty()
                && matches_any(&row.alias, patterns)
                && !existing.contains(&row.alias)
            {
                ids.push(id);
                names.push(row.alias.clone());
            }
        }
        if !ids.is_empty() {
            let members = Selection::KeysInTeams(&ids).fetch(self).await?;
            append_keys(result, members, None);
            result.sample_teams.extend(names);
        }
        Ok(())
    }
}

pub(super) fn append_keys(
    result: &mut AttachmentImpactResponse,
    rows: Vec<Row>,
    patterns: Option<&[String]>,
) {
    // Each pass excludes only earlier passes, so duplicate aliases within this batch survive.
    let existing: HashSet<_> = result.sample_keys.iter().collect();
    let mut names = Vec::new();
    for row in rows {
        if row.alias.is_empty() {
            if patterns.is_none() {
                result.unnamed_keys_count = result.unnamed_keys_count.saturating_add(1);
            }
            continue;
        }
        if !existing.contains(&row.alias)
            && patterns.is_none_or(|items| matches_any(&row.alias, items))
        {
            names.push(row.alias);
        }
    }
    result.sample_keys.extend(names);
}
