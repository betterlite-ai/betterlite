use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use super::error::ScimDirectoryError;
use super::filter::{ScimEqFilter, parse_scim_eq_filter, team_where_conditions};
use super::query::ScimListQuery;
use super::rows::{self, UserPredicate};
use betterlite_server_management::scim_projections::group::project_group;
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use betterlite_server_management::scim_projections::member::team_member_user_ids;
use betterlite_server_management::scim_projections::user::ScimUserSource;
use betterlite_server_management::scim_records::group::{Group, Member};
use betterlite_server_management::scim_records::list_response::{ListResponse, ListSchemas};
use betterlite_server_management::scim_records::user::User;

// LiteLLM maps only the two attributes it knows; any other or malformed expression leaves the directory unfiltered
fn user_predicate(filter: Option<&str>) -> UserPredicate {
    match parse_scim_eq_filter(filter.unwrap_or_default()) {
        Some(ScimEqFilter { attribute, value }) if attribute == "username" => {
            UserPredicate::EmailOrId(value)
        }
        Some(ScimEqFilter { attribute, value }) if attribute == "emails.value" => {
            UserPredicate::Email(value)
        }
        Some(_) | None => UserPredicate::Unfiltered,
    }
}

// the collection projection is the resource projection with the resolved roster LiteLLM's list rebuilds
fn group_with_members(
    team: &LiteLLMTeamTable,
    members: Vec<Member>,
) -> Result<Group, ScimDirectoryError> {
    let mut group = project_group(team)?;
    group.members = Some(members);
    Ok(group)
}

fn page<T>(query: &ScimListQuery, total_results: i64, resources: Vec<T>) -> ListResponse<T> {
    ListResponse {
        schemas: ListSchemas::default(),
        total_results: u64::try_from(total_results).unwrap_or_default(),
        start_index: query.start_index,
        items_per_page: u64::try_from(resources.len()).unwrap_or(u64::MAX),
        resources,
    }
}

async fn project_users(
    stores: &RoutedStores,
    users: &[LiteLLMUserTable],
) -> Result<Vec<User>, ScimDirectoryError> {
    let lookups = ScimLookups { stores };
    let mut resources = Vec::with_capacity(users.len());
    for user in users {
        resources.push(
            lookups
                .project_stored_user(&ScimUserSource::from(user))
                .await?
                .user,
        );
    }
    Ok(resources)
}

pub async fn list_users(
    stores: &RoutedStores,
    query: &ScimListQuery,
) -> Result<ListResponse<User>, ScimDirectoryError> {
    let store = stores.read_target();
    let predicate = user_predicate(query.filter.as_deref());
    let (offset, limit) = query.window();
    let users = rows::users_page(store, &predicate, offset, limit).await?;
    let total_results = rows::users_count(store, &predicate).await?;
    Ok(page(
        query,
        total_results,
        project_users(stores, &users).await?,
    ))
}

pub async fn list_groups(
    stores: &RoutedStores,
    query: &ScimListQuery,
) -> Result<ListResponse<Group>, ScimDirectoryError> {
    let store = stores.read_target();
    let conditions = team_where_conditions(query.filter.as_deref())?;
    let (offset, limit) = query.window();
    let teams = rows::teams_page(store, conditions.team_alias.as_deref(), offset, limit).await?;
    let total_results = rows::teams_count(store, conditions.team_alias.as_deref()).await?;
    let lookups = ScimLookups { stores };
    let mut resources = Vec::with_capacity(teams.len());
    for team in &teams {
        let members = lookups
            .get_team_members_display(&team_member_user_ids(team))
            .await?;
        resources.push(group_with_members(team, members)?);
    }
    Ok(page(query, total_results, resources))
}

pub async fn get_user(stores: &RoutedStores, user_id: &str) -> Result<User, ScimDirectoryError> {
    let lookups = ScimLookups { stores };
    let user = lookups.check_user_exists(user_id).await?;
    Ok(lookups
        .project_stored_user(&ScimUserSource::from(&user))
        .await?
        .user)
}

pub async fn get_group(stores: &RoutedStores, team_id: &str) -> Result<Group, ScimDirectoryError> {
    let lookups = ScimLookups { stores };
    let team = lookups.check_team_exists(team_id).await?;
    Ok(lookups.project_stored_group(&team)?)
}
