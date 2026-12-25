use std::collections::BTreeSet;

use crate::access_group_read::protocols::error::AccessGroupStoreError;
use crate::access_group_read::protocols::records::{AccessGroupRecord, KeyRecord, TeamRecord};
use crate::access_group_read::protocols::tables::TeamWhere;

use crate::access_group_write::effects::MembershipDirection;
use crate::access_group_write::error::AccessGroupWriteError;
use crate::access_group_write::session::MemberRow;

use super::state::FakeState;

#[derive(Clone, Copy)]
pub(super) enum GroupKey<'key> {
    Id(&'key str),
    Name(&'key str),
}

pub(super) fn group_where(state: &FakeState, key: GroupKey<'_>) -> Option<AccessGroupRecord> {
    state
        .groups
        .iter()
        .find(|group| match key {
            GroupKey::Id(access_group_id) => group.access_group_id == access_group_id,
            GroupKey::Name(access_group_name) => group.access_group_name == access_group_name,
        })
        .cloned()
}

pub(super) fn unknown_teams(state: &FakeState, team_ids: &[String]) -> Option<String> {
    let known: BTreeSet<&str> = state
        .teams
        .iter()
        .map(|team| team.team_id.as_str())
        .collect();
    let mut missing: BTreeSet<&str> = BTreeSet::new();
    for team_id in team_ids {
        if !known.contains(team_id.as_str()) {
            missing.insert(team_id.as_str());
        }
    }
    if missing.is_empty() {
        return None;
    }
    Some(missing.into_iter().collect::<Vec<&str>>().join(", "))
}

pub(super) fn teams_matching(state: &FakeState, filter: &TeamWhere) -> Vec<TeamRecord> {
    state
        .teams
        .iter()
        .filter(|team| team_matches(team, filter))
        .cloned()
        .collect()
}

pub(super) fn keys_carrying(state: &FakeState, access_group_id: &str) -> Vec<KeyRecord> {
    let carrying = state
        .keys
        .iter()
        .filter(|key| carries(key.access_group_ids.as_deref(), access_group_id));
    carrying.cloned().collect()
}

pub(super) fn team_matches(team: &TeamRecord, filter: &TeamWhere) -> bool {
    match filter {
        TeamWhere::IdIn(ids) => ids.contains(&team.team_id),
        TeamWhere::CarryingAny(groups) => groups
            .iter()
            .any(|group| carries(team.access_group_ids.as_deref(), group)),
        TeamWhere::CarryingAnyOrIdIn { groups, ids } => {
            ids.contains(&team.team_id)
                || groups
                    .iter()
                    .any(|group| carries(team.access_group_ids.as_deref(), group))
        }
    }
}

pub(super) fn carries(groups: Option<&[String]>, access_group_id: &str) -> bool {
    groups
        .unwrap_or_default()
        .iter()
        .any(|id| id.as_str() == access_group_id)
}

// The write side of the fake's membership rows; the production delete path only reads them
pub(super) trait SetGroups {
    fn set_groups(&mut self, groups: Option<Vec<String>>);
}

impl SetGroups for TeamRecord {
    fn set_groups(&mut self, groups: Option<Vec<String>>) {
        self.access_group_ids = groups;
    }
}

impl SetGroups for KeyRecord {
    fn set_groups(&mut self, groups: Option<Vec<String>>) {
        self.access_group_ids = groups;
    }
}

pub(super) fn assign<T>(
    rows: &mut [T],
    owner: &str,
    ids: &[String],
) -> Result<(), AccessGroupWriteError>
where
    T: MemberRow + SetGroups,
{
    let Some(row) = rows.iter_mut().find(|row| row.owner() == owner) else {
        return Err(AccessGroupWriteError::from(
            AccessGroupStoreError::RecordNotFound,
        ));
    };
    row.set_groups(Some(ids.to_vec()));
    Ok(())
}

pub(super) fn apply_memberships<T>(
    rows: &mut [T],
    ids: &[String],
    access_group_id: &str,
    direction: MembershipDirection,
) where
    T: MemberRow + SetGroups,
{
    for row_id in ids {
        let Some(row) = rows.iter_mut().find(|row| row.owner() == row_id) else {
            continue;
        };
        if let Some(groups) = updated_groups(row.groups(), access_group_id, direction) {
            row.set_groups(Some(groups));
        }
    }
}

fn updated_groups(
    existing: Option<&[String]>,
    access_group_id: &str,
    direction: MembershipDirection,
) -> Option<Vec<String>> {
    let mut groups = existing.unwrap_or_default().to_vec();
    let present = groups.iter().any(|id| id.as_str() == access_group_id);
    match (direction, present) {
        (MembershipDirection::Add, false) => groups.push(access_group_id.to_owned()),
        (MembershipDirection::Remove, true) => {
            groups.retain(|id| id.as_str() != access_group_id);
        }
        (MembershipDirection::Add, true) | (MembershipDirection::Remove, false) => return None,
    }
    Some(groups)
}
