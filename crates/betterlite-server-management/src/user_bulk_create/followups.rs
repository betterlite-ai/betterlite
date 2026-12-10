use std::collections::BTreeMap;
use std::future::Future;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::member::MemberBase;
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::bulk_user_write::assignments::row_teams;
use crate::bulk_user_write::bounded::bounded;
use crate::bulk_user_write::contracts::{BULK_NEW_USER_CONCURRENCY, PreparedUser, TeamWrite};
use crate::bulk_user_write::error::BulkWriteError;
use crate::member_request_contracts::members::{
    OneOrMany, OrgMember, OrganizationMemberAddRequest,
};
use crate::user_contracts::bulk_new::UserCreateResult;

use super::key::KeyInput;
use super::ports::{Collaborators, KeyResponse, OrganizationCall};

struct CreatedUser<'user> {
    prepared: &'user PreparedUser,
    teams: Vec<String>,
    key: Option<SecretString>,
    errors: Vec<String>,
}

pub(super) async fn followups<B>(
    backend: &B,
    caller: &UserAPIKeyAuth,
    created: &[PreparedUser],
    writes: &IndexMap<String, TeamWrite>,
) -> Result<BTreeMap<usize, UserCreateResult>, BulkWriteError>
where
    B: Collaborators,
{
    let keyed: Vec<&PreparedUser> = created
        .iter()
        .filter(|user| user.pending.request.request.auto_create_key)
        .collect();
    let mut keys = per_user(&keyed, |user| {
        backend.generate_key(KeyInput::from(&user.row))
    })
    .await;
    let enrolled: Vec<&PreparedUser> = created
        .iter()
        .filter(|user| {
            user.row
                .organizations
                .as_ref()
                .is_some_and(|ids| !ids.is_empty())
        })
        .collect();
    let mut organizations =
        per_user(&enrolled, |user| add_organizations(backend, caller, user)).await;
    finish::<B>(created, writes, &mut keys, &mut organizations)
}

fn finish<B>(
    created: &[PreparedUser],
    writes: &IndexMap<String, TeamWrite>,
    keys: &mut BTreeMap<&str, Result<KeyResponse, B::Error>>,
    organizations: &mut BTreeMap<&str, Result<(), B::Error>>,
) -> Result<BTreeMap<usize, UserCreateResult>, BulkWriteError>
where
    B: Collaborators,
{
    let mut results = BTreeMap::new();
    for user in created {
        let (teams, errors) = row_teams(user, writes)?;
        let mut finished = CreatedUser {
            prepared: user,
            teams,
            key: None,
            errors,
        };
        apply_outcomes::<B>(
            &mut finished,
            keys.remove(user.row.user_id.as_str()),
            organizations.remove(user.row.user_id.as_str()),
        );
        results.insert(user.pending.index, to_result(finished));
    }
    Ok(results)
}

async fn per_user<'user, F, Fut, T, E>(
    chosen: &[&'user PreparedUser],
    action: F,
) -> BTreeMap<&'user str, Result<T, E>>
where
    F: Fn(&'user PreparedUser) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let outcomes = bounded(
        BULK_NEW_USER_CONCURRENCY,
        chosen.iter().map(|user| action(user)).collect(),
    )
    .await;
    chosen
        .iter()
        .map(|user| user.row.user_id.as_str())
        .zip(outcomes)
        .collect()
}

async fn add_organizations<B>(
    backend: &B,
    caller: &UserAPIKeyAuth,
    user: &PreparedUser,
) -> Result<(), B::Error>
where
    B: Collaborators,
{
    for organization_id in user.row.organizations.as_deref().unwrap_or_default() {
        backend
            .add_organization(OrganizationCall {
                request: OrganizationMemberAddRequest {
                    organization_id: organization_id.clone(),
                    member: OneOrMany::One(OrgMember {
                        base: MemberBase {
                            user_id: Some(user.row.user_id.clone()),
                            user_email: None,
                        },
                        role: UserRole::InternalUser,
                    }),
                    max_budget_in_organization: None,
                },
                path: "/user/bulk_new",
                caller,
            })
            .await?;
    }
    Ok(())
}

fn apply_outcomes<B>(
    created: &mut CreatedUser<'_>,
    key: Option<Result<KeyResponse, B::Error>>,
    organizations: Option<Result<(), B::Error>>,
) where
    B: Collaborators,
{
    match key {
        Some(Ok(response)) => created.key = Some(response.token),
        Some(Err(error)) => created.errors.push(format!(
            "Failed to create key: {}",
            B::failure_message(&error)
        )),
        None => (),
    }
    if let Some(Err(error)) = organizations {
        created.errors.push(format!(
            "Failed to add user to organizations: {}",
            B::failure_message(&error)
        ));
    }
}

fn to_result(created: CreatedUser<'_>) -> UserCreateResult {
    let row = &created.prepared.row;
    UserCreateResult {
        user_id: Some(row.user_id.clone()),
        user_email: row.user_email.clone(),
        success: true,
        teams: Some(created.teams),
        key: created.key,
        error: if created.errors.is_empty() {
            None
        } else {
            Some(created.errors.join("; "))
        },
    }
}
