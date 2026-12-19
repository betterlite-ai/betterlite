use std::collections::BTreeSet;

use crate::error::FixtureError;
use crate::seed::FixtureSeed;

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
