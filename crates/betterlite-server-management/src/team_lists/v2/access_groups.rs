use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::postgres_store::errors::backend;

use crate::team_list_query::TeamListQueryError;
use crate::team_list_query::read::unique_ids;
use crate::team_lists::team_session;
use crate::team_request_contracts::team_list::TeamListEntry;

// _batch_resolve_access_group_resources over the page's access groups, NULL lists read as empty
const ACCESS_GROUPS_SQL: &str = "SELECT g.\"access_group_id\", COALESCE(g.\"access_model_names\", ARRAY[]::text[]), COALESCE(g.\"access_mcp_server_ids\", ARRAY[]::text[]), COALESCE(g.\"access_agent_ids\", ARRAY[]::text[]) FROM \"LiteLLM_AccessGroupTable\" g WHERE g.\"access_group_id\" = ANY($1::text[])";

pub(super) async fn enrich_access_groups(
    client: PrismaClient<'_>,
    teams: &mut [TeamListEntry],
) -> Result<(), TeamListQueryError> {
    let mut wanted = Vec::new();
    for entry in teams.iter() {
        if let TeamListEntry::Enriched(item) = entry
            && let Some(ids) = item
                .team
                .fields
                .base
                .access_group_ids
                .as_deref()
                .filter(|ids| !ids.is_empty())
        {
            wanted.extend(ids.iter().cloned());
        }
    }
    if wanted.is_empty() {
        return Ok(());
    }
    let groups = access_groups(client, unique_ids(&wanted)).await?;
    for entry in teams.iter_mut() {
        let TeamListEntry::Enriched(item) = entry else {
            continue;
        };
        let Some(ids) = item
            .team
            .fields
            .base
            .access_group_ids
            .as_deref()
            .filter(|ids| !ids.is_empty())
        else {
            continue;
        };
        let resources = AccessGroupResources::union(ids.iter().filter_map(|id| groups.get(id)));
        item.access_group_models = Some(resources.models);
        item.access_group_mcp_server_ids = Some(resources.mcp_server_ids);
        item.access_group_agent_ids = Some(resources.agent_ids);
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AccessGroupResources {
    models: Vec<String>,
    mcp_server_ids: Vec<String>,
    agent_ids: Vec<String>,
}

impl AccessGroupResources {
    // list({m for group ...}), whose set order Python does not promise; the sorted union is stable
    fn union<'group>(groups: impl Iterator<Item = &'group Self>) -> Self {
        let mut models = BTreeSet::new();
        let mut mcp_server_ids = BTreeSet::new();
        let mut agent_ids = BTreeSet::new();
        for group in groups {
            models.extend(group.models.iter().cloned());
            mcp_server_ids.extend(group.mcp_server_ids.iter().cloned());
            agent_ids.extend(group.agent_ids.iter().cloned());
        }
        Self {
            models: models.into_iter().collect(),
            mcp_server_ids: mcp_server_ids.into_iter().collect(),
            agent_ids: agent_ids.into_iter().collect(),
        }
    }
}

async fn access_groups(
    client: PrismaClient<'_>,
    ids: Vec<String>,
) -> Result<BTreeMap<String, AccessGroupResources>, TeamListQueryError> {
    let session = team_session(client).await?;
    let rows = session
        .query(ACCESS_GROUPS_SQL, &[&ids])
        .await
        .map_err(backend)?;
    let mut groups = BTreeMap::new();
    for row in &rows {
        let group_id: String = row.try_get(0).map_err(backend)?;
        let models: Vec<String> = row.try_get(1).map_err(backend)?;
        let mcp_server_ids: Vec<String> = row.try_get(2).map_err(backend)?;
        let agent_ids: Vec<String> = row.try_get(3).map_err(backend)?;
        groups.insert(
            group_id,
            AccessGroupResources {
                models,
                mcp_server_ids,
                agent_ids,
            },
        );
    }
    Ok(groups)
}
